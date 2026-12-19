// Copyright (c) The nextest Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! The per-run gate of load-aware scheduling, a form of admission control.
//!
//! A test that nextest's own scheduler has picked asks the run's actor for
//! admission, and waits for the reply, which carries an [`AdmissionGuard`]. The
//! actor keeps the run's [`Gate`], which admits waiting tests in order while
//! the run's share of the machine has room for them, and dropping a guard
//! releases the test's threads.
//!
//! A test holds its threads from its admission, but the load signals see it
//! only once its process runs: until then it uses no CPU, and the machine
//! looks idle around it. So the gate also counts the threads of the admitted
//! tests whose processes have not started yet, and the run reports them to the
//! ledger, which keeps them from growing the capacity.

use super::signals::TestProcess;
use std::{collections::VecDeque, sync::mpsc, time::Instant};
use tokio::sync::oneshot;
use tracing::debug;

/// Converts a count of test threads to the `u32` that the gate works in,
/// saturating at `u32::MAX`.
pub(super) fn threads_u32(threads: usize) -> u32 {
    u32::try_from(threads).unwrap_or(u32::MAX)
}

/// A request to the actor.
pub(super) enum Request {
    /// Admit a test that needs `weight` test threads, by sending its guard
    /// over `reply`. With `front`, the test goes ahead of the waiting tests.
    Admit {
        weight: u32,
        front: bool,
        reply: oneshot::Sender<AdmissionGuard>,
    },
    /// The process of an admitted test that needed `weight` test threads
    /// started, or failed to start.
    ProcessStarted { weight: u32 },
    /// An admitted test that needed `weight` test threads, whose process
    /// started, is about to start another one.
    ProcessStarting { weight: u32 },
    /// An admitted test that needed `weight` test threads is done.
    Release { weight: u32 },
    /// Sample how long the process of a test waits for a CPU, until it is
    /// untracked under the same `id`.
    Track { id: u64, process: TestProcess },
    /// The process tracked under `id` was reaped.
    Untrack { id: u64 },
    /// The run is over.
    Stop,
}

/// Held while an admitted test runs. Dropping it releases its threads.
#[derive(Debug)]
pub(crate) struct AdmissionGuard {
    requests: mpsc::Sender<Request>,
    weight: u32,
    /// Whether the test's process has not started yet.
    starting: bool,
}

impl AdmissionGuard {
    /// Notes that the test is about to start another process, for a retry.
    pub(crate) fn process_starting(&mut self) {
        if !self.starting {
            self.starting = true;
            // As in `process_started`.
            _ = self.requests.send(Request::ProcessStarting {
                weight: self.weight,
            });
        }
    }

    /// Notes that the test's process started, or failed to start. Later calls
    /// do nothing.
    pub(crate) fn process_started(&mut self) {
        if std::mem::take(&mut self.starting) {
            // This fails only if the actor is gone, and then nothing counts
            // the test.
            _ = self.requests.send(Request::ProcessStarted {
                weight: self.weight,
            });
        }
    }
}

impl Drop for AdmissionGuard {
    fn drop(&mut self) {
        // A test can end before its process started, if the run was
        // cancelled.
        self.process_started();
        // This fails only if the actor is gone, and then there is nothing to
        // release.
        _ = self.requests.send(Request::Release {
            weight: self.weight,
        });
    }
}

/// A test that waits for admission.
struct Waiter {
    weight: u32,
    reply: oneshot::Sender<AdmissionGuard>,
}

/// Asks the actor behind `requests` to admit a test that needs `weight` test
/// threads, and waits until it may start. With `front`, the test goes ahead of
/// the tests that already wait.
///
/// Dropping the future gives up the place in the queue, and dropping the
/// returned guard releases the threads.
pub(super) async fn request_admission(
    requests: &mpsc::Sender<Request>,
    weight: usize,
    front: bool,
) -> AdmissionGuard {
    let weight = threads_u32(weight).max(1);
    let started = Instant::now();
    let (reply, granted) = oneshot::channel();
    // If the actor is gone, the reply sender is dropped with the request.
    _ = requests.send(Request::Admit {
        weight,
        front,
        reply,
    });
    let guard = match granted.await {
        Ok(guard) => guard,
        // The actor only exits without replying if it panicked. Then the
        // dispatcher cancels the run, which ends this wait: running the test
        // unthrottled instead could oversubscribe the machine.
        Err(_) => std::future::pending().await,
    };
    debug!(
        weight,
        wait_ms = started.elapsed().as_secs_f64() * 1000.0,
        "admitted a test",
    );
    guard
}

/// The per-run gate, owned by the run's actor: the run's share of the
/// machine, what its admitted tests hold, and the tests that wait, in the
/// order they are admitted.
pub(super) struct Gate {
    /// Handed to admitted tests, whose guards release their threads through
    /// it.
    requests: mpsc::Sender<Request>,
    /// The run's share of the machine, in test threads.
    share: u32,
    /// Threads held by running tests.
    held: u32,
    /// Of `held`, the threads of tests whose processes have not started yet.
    starting: u32,
    /// The fewest threads that were starting at once since the last call to
    /// [`Self::reset_starting_low`].
    starting_low: u32,
    /// The number of running tests.
    running: u32,
    /// Waiting tests, in the order they are admitted.
    queue: VecDeque<Waiter>,
    /// Whether any test has asked for admission yet.
    seen_test: bool,
    /// If true, no more tests are admitted, because load-aware scheduling
    /// failed.
    closed: bool,
}

impl Gate {
    /// A gate whose guards release their threads through `requests`.
    pub(super) fn new(requests: mpsc::Sender<Request>) -> Self {
        Self {
            requests,
            // Until the first sync, start one test at a time.
            share: 1,
            held: 0,
            starting: 0,
            starting_low: 0,
            running: 0,
            queue: VecDeque::new(),
            seen_test: false,
            closed: false,
        }
    }

    /// Threads held by running tests whose processes have not started yet.
    #[cfg(test)]
    pub(super) fn starting(&self) -> u32 {
        self.starting
    }

    /// The fewest threads held by tests whose processes had not started yet
    /// at any moment since the last call to [`Self::reset_starting_low`].
    ///
    /// A run whose tests keep waiting for their processes to start never
    /// reads zero here, while tests that are only on their way to starting,
    /// as tests always briefly are, are not counted.
    pub(super) fn starting_low(&self) -> u32 {
        debug_assert!(self.starting_low <= self.held, "only held threads start");
        self.starting_low
    }

    /// Starts a new period for [`Self::starting_low`].
    pub(super) fn reset_starting_low(&mut self) {
        self.starting_low = self.starting;
    }

    /// Threads held by running tests.
    pub(super) fn held(&self) -> u32 {
        self.held
    }

    /// The number of running tests.
    pub(super) fn running(&self) -> u32 {
        self.running
    }

    /// The number of waiting tests.
    pub(super) fn waiting(&self) -> usize {
        self.queue.len()
    }

    /// The test threads that the next waiting test needs, or zero if no test
    /// waits.
    pub(super) fn next_weight(&self) -> u32 {
        self.queue.front().map_or(0, |waiter| waiter.weight)
    }

    /// The test threads the run wants: what it holds, and what its waiting
    /// tests need.
    pub(super) fn wanted(&self, test_threads: u32) -> u32 {
        // nextest never has more than its test threads in flight, so a run
        // never claims more than that. Until the first test arrives (setup
        // scripts may run first), claim the full width, so that the first
        // tests start at the run's real share instead of one at a time.
        if !self.seen_test {
            return test_threads;
        }
        let waiting = self
            .queue
            .iter()
            .fold(0u32, |acc, waiter| acc.saturating_add(waiter.weight));
        self.held
            .saturating_add(waiting)
            .min(test_threads.max(self.held))
    }

    /// The run's share of the machine, in test threads.
    pub(super) fn share(&self) -> u32 {
        self.share
    }

    /// Admits no more tests, because load-aware scheduling failed. The tests
    /// that wait keep waiting, until the run's cancellation ends them.
    pub(super) fn close(&mut self) {
        self.closed = true;
    }

    /// Sets the run's share of the machine, in test threads.
    pub(super) fn set_share(&mut self, share: u32) {
        self.share = share;
    }

    /// Queues a test that needs `weight` test threads, whose guard is sent
    /// over `reply` once it is admitted. With `front`, the test goes ahead of
    /// the waiting tests.
    pub(super) fn enqueue(
        &mut self,
        weight: u32,
        front: bool,
        reply: oneshot::Sender<AdmissionGuard>,
    ) {
        self.seen_test = true;
        let waiter = Waiter { weight, reply };
        if front {
            self.queue.push_front(waiter);
        } else {
            self.queue.push_back(waiter);
        }
    }

    /// Notes that the process of an admitted test that needed `weight` test
    /// threads started, or failed to start.
    pub(super) fn process_started(&mut self, weight: u32) {
        debug_assert!(self.starting >= weight, "the test was admitted");
        self.starting = self.starting.saturating_sub(weight);
        self.starting_low = self.starting_low.min(self.starting);
    }

    /// Notes that an admitted test that needed `weight` test threads, whose
    /// process started before, is about to start another, for a retry.
    pub(super) fn process_starting(&mut self, weight: u32) {
        self.starting = self.starting.saturating_add(weight);
    }

    /// Releases the threads of an admitted test that needed `weight` test
    /// threads.
    pub(super) fn release(&mut self, weight: u32) {
        self.held = self.held.saturating_sub(weight);
        self.running = self.running.saturating_sub(1);
    }

    /// Admits waiting tests in order, for as long as the head of the queue
    /// may start.
    pub(super) fn admit_waiters(&mut self) {
        // A test that stopped waiting leaves the queue.
        self.queue.retain(|waiter| !waiter.reply.is_closed());
        while self
            .queue
            .front()
            .is_some_and(|waiter| self.can_admit(waiter.weight))
        {
            let Waiter { weight, reply } = self.queue.pop_front().expect("the queue has a head");
            self.held = self.held.saturating_add(weight);
            self.starting = self.starting.saturating_add(weight);
            self.running += 1;
            let guard = AdmissionGuard {
                requests: self.requests.clone(),
                weight,
                starting: true,
            };
            // If the test stopped waiting just now, the guard comes back and
            // is dropped, which releases its threads again.
            _ = reply.send(guard);
        }
    }

    /// Whether the head of the queue may start: if the share has room for
    /// it, or if nothing of this run is running (so that every run makes
    /// progress, and a test heavier than the share can still run, alone).
    fn can_admit(&self, weight: u32) -> bool {
        !self.closed && (self.held == 0 || self.held.saturating_add(weight) <= self.share)
    }
}

#[cfg(test)]
impl Gate {
    /// Asks for admission, and returns where the guard arrives.
    pub(super) fn admit_for_test(
        &mut self,
        weight: u32,
        front: bool,
    ) -> oneshot::Receiver<AdmissionGuard> {
        let (reply, granted) = oneshot::channel();
        self.enqueue(weight, front, reply);
        self.admit_waiters();
        granted
    }

    /// Handles the process starts and releases that guards sent to
    /// `receiver`.
    pub(super) fn handle_requests_for_test(&mut self, receiver: &mpsc::Receiver<Request>) {
        while let Ok(request) = receiver.try_recv() {
            match request {
                Request::ProcessStarted { weight } => self.process_started(weight),
                Request::ProcessStarting { weight } => self.process_starting(weight),
                Request::Release { weight } => self.release(weight),
                _ => {}
            }
        }
        self.admit_waiters();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A gate with a fixed share, and the receiver of its guards' releases.
    fn new_gate(share: u32) -> (Gate, mpsc::Receiver<Request>) {
        let (requests, receiver) = mpsc::channel();
        let mut gate = Gate::new(requests);
        gate.set_share(share);
        (gate, receiver)
    }

    #[test]
    fn tests_are_admitted_at_once_while_they_fit() {
        let cases: [(&str, u32, &[u32], usize); 4] = [
            ("the share has room for two", 2, &[1, 1, 1], 2),
            ("a share of zero still admits one test", 0, &[1, 1], 1),
            ("a heavy test runs alone", 2, &[4, 1], 1),
            ("tests behind a heavy one wait", 2, &[1, 4, 1], 1),
        ];
        for (case, share, weights, expected) in cases {
            let (mut gate, _receiver) = new_gate(share);
            let mut granted: Vec<_> = weights
                .iter()
                .map(|&weight| gate.admit_for_test(weight, false))
                .collect();
            let admitted = granted
                .iter_mut()
                .map(|granted| granted.try_recv().is_ok())
                .take_while(|&admitted| admitted)
                .count();
            assert_eq!(admitted, expected, "{case}");
        }
    }

    #[test]
    fn a_test_is_not_admitted_without_the_actor() {
        // The actor only goes away if it panicked: the run is then cancelled,
        // which ends the wait, rather than admitting the test unthrottled.
        let (requests, receiver) = mpsc::channel();
        drop(receiver);
        let admission = std::pin::pin!(request_admission(&requests, 1, false));
        assert!(
            futures::FutureExt::now_or_never(admission).is_none(),
            "the test keeps waiting"
        );
    }

    #[test]
    fn releases_admit_waiting_tests_in_order() {
        let (mut gate, receiver) = new_gate(2);
        let heavy = gate.admit_for_test(4, false).try_recv().expect("the floor");
        let mut a = gate.admit_for_test(1, false);
        let mut b = gate.admit_for_test(1, false);
        let mut front = gate.admit_for_test(1, true);
        assert_eq!((gate.held(), gate.running()), (4, 1));
        assert_eq!(gate.wanted(6), 6, "capped at the test threads");
        drop(heavy);
        gate.handle_requests_for_test(&receiver);
        let front = front.try_recv().expect("went ahead of a and b");
        let a = a.try_recv().expect("a is next, and fits too");
        assert!(b.try_recv().is_err(), "the share is full");
        drop(front);
        gate.handle_requests_for_test(&receiver);
        let b = b.try_recv().expect("b is last");
        drop((a, b));
        gate.handle_requests_for_test(&receiver);
        assert_eq!((gate.held(), gate.running()), (0, 0));
    }

    #[test]
    fn a_test_that_stops_waiting_releases_its_place() {
        let (mut gate, receiver) = new_gate(1);
        let running = gate.admit_for_test(1, false).try_recv().expect("fits");
        let cancelled = gate.admit_for_test(1, false);
        let mut next = gate.admit_for_test(1, false);
        drop(cancelled);
        drop(running);
        gate.handle_requests_for_test(&receiver);
        let next = next.try_recv().expect("the cancelled test was skipped");
        assert_eq!((gate.held(), gate.running()), (1, 1));

        // A test that stops waiting after it was admitted, but before it saw
        // the guard, releases its threads too.
        gate.set_share(2);
        drop(gate.admit_for_test(1, false));
        assert_eq!((gate.held(), gate.running()), (2, 2), "admitted");
        drop(next);
        gate.handle_requests_for_test(&receiver);
        assert_eq!((gate.held(), gate.running()), (0, 0), "nothing leaked");
    }

    #[test]
    fn tests_count_as_starting_until_their_processes_start() {
        let (mut gate, receiver) = new_gate(4);
        let mut first = gate.admit_for_test(1, false).try_recv().expect("fits");
        let second = gate
            .admit_for_test(2, false)
            .try_recv()
            .expect("admitted, though the first test's process has not started");
        assert_eq!((gate.held(), gate.starting()), (3, 3));
        first.process_started();
        first.process_started();
        gate.handle_requests_for_test(&receiver);
        assert_eq!(
            (gate.held(), gate.starting()),
            (3, 2),
            "a process starts once"
        );
        // The run is cancelled before the second test's process starts.
        drop(second);
        gate.handle_requests_for_test(&receiver);
        assert_eq!((gate.held(), gate.starting()), (1, 0));
        drop(first);
        gate.handle_requests_for_test(&receiver);
        assert_eq!(
            (gate.held(), gate.starting(), gate.running()),
            (0, 0, 0),
            "nothing leaked"
        );
    }

    #[test]
    fn the_low_water_mark_counts_tests_that_keep_waiting_to_start() {
        let (mut gate, receiver) = new_gate(4);
        let mut first = gate.admit_for_test(1, false).try_recv().expect("fits");
        let mut second = gate.admit_for_test(1, false).try_recv().expect("fits");
        assert_eq!(
            gate.starting_low(),
            0,
            "tests on their way to starting are not counted"
        );
        gate.reset_starting_low();
        first.process_started();
        gate.handle_requests_for_test(&receiver);
        assert_eq!(
            gate.starting_low(),
            1,
            "the second test kept waiting to start"
        );
        second.process_started();
        gate.handle_requests_for_test(&receiver);
        assert_eq!(gate.starting_low(), 0);
        gate.reset_starting_low();
        // A retry that kept its threads starts another process.
        second.process_starting();
        second.process_starting();
        gate.handle_requests_for_test(&receiver);
        assert_eq!((gate.starting(), gate.starting_low()), (1, 0));
        drop((first, second));
        gate.handle_requests_for_test(&receiver);
        assert_eq!(
            (gate.held(), gate.starting(), gate.running()),
            (0, 0, 0),
            "nothing leaked"
        );
    }

    #[test]
    fn a_growing_share_admits_waiting_tests() {
        let (mut gate, _receiver) = new_gate(1);
        let first = gate.admit_for_test(1, false).try_recv().expect("fits");
        let mut second = gate.admit_for_test(1, false);
        assert!(second.try_recv().is_err(), "the share is full");
        gate.set_share(2);
        gate.admit_waiters();
        let second = second.try_recv().expect("the share has room now");
        drop((first, second));
    }
}
