// Copyright (c) The nextest Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! How long a run's tests wait for a CPU.
//!
//! A CPU that is exactly full and one that is oversubscribed both have no
//! idle time. They differ in whether runnable threads wait for a CPU. Each run
//! measures this for its own test processes, and the run that updates the
//! capacity combines what every run measured (see the ledger).
//!
//! Linux and macOS report the cumulative times per thread since it started:
//! how long it was runnable, and how much of that time it ran. The rest was
//! spent waiting for a CPU. Windows only reports a snapshot of the threads
//! that are ready to run and that are running, whose shares over many samples
//! estimate the same shares of time. Either way, a sample is the average
//! number of runnable threads over the interval since the previous sample, and
//! how many of them waited. On Windows, that average is an exponentially
//! weighted one, over the snapshots of this and earlier samples.
//!
//! Only the test process itself is observed, not processes that it spawns.

use super::os;
use serde::{Deserialize, Serialize};
use std::{collections::HashMap, time::Instant};

/// The average number of runnable threads of some processes over an
/// interval, and how many of them waited for a CPU.
#[derive(Clone, Copy, Debug, Default, Deserialize, PartialEq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub(crate) struct CpuWait {
    /// Threads that were runnable: running, or waiting for a CPU.
    pub(crate) runnable: f64,
    /// Threads that waited for a CPU.
    pub(crate) waiting: f64,
}

/// Below this many runnable threads in total, the share of time the threads
/// waited says more about how often they wake up than about the CPU, so it is
/// not used.
const MIN_RUNNABLE_THREADS: f64 = 1.0;

/// The weight of each new snapshot in the average of snapshots, on platforms
/// that only report the thread states of a moment (Windows).
///
/// A snapshot of a run's few running tests is a coarse sample: with 4 runs of
/// 4 tests each on 16 CPUs, two ready threads in one run's snapshot already
/// read as 12.5%. The snapshots of consecutive samples were uncorrelated, so
/// averaging them removes that noise. On a 16-CPU Windows machine with 4
/// concurrent runs of CPU-bound tests, one test per CPU, single snapshots read
/// 10% or more in 4% of the capacity decisions, and each such reading shrank
/// the capacity by an eighth: 20 times in 15 benchmarks. With this weight, 1%
/// of the decisions read that, and the capacity did not shrink under full
/// demand at all, with no change in the total time. Replayed on the raw
/// snapshots at one test per CPU, the average read at most 7% with this
/// weight, and up to 11% with a weight of 1/2.
/// With samples every 250 ms while tests wait, 1/4 averages over about the
/// last second: lasting oversubscription still shows within two samples.
const SNAPSHOT_WEIGHT: f64 = 0.25;

impl CpuWait {
    /// The share of the combined runnable time of `waits` that was spent
    /// waiting for a CPU, or `None` if too little was runnable.
    ///
    /// Every sample is weighted by its runnable threads, so that a process
    /// that hardly uses the CPU says little about the CPU.
    pub(crate) fn share(waits: impl IntoIterator<Item = Self>) -> Option<f64> {
        let (runnable, waiting) =
            waits
                .into_iter()
                .fold((0.0, 0.0), |(runnable, waiting), wait| {
                    (
                        runnable + wait.runnable.max(0.0),
                        waiting + wait.waiting.max(0.0),
                    )
                });
        (runnable >= MIN_RUNNABLE_THREADS).then(|| (waiting / runnable).min(1.0))
    }
}

/// The cumulative times of one thread of a process, since the thread
/// started. A platform that only reports the process as a whole reports it as
/// a single thread.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) struct ThreadTimes {
    /// Identifies the thread within the process.
    pub(super) id: u64,
    /// Time spent runnable: running, or waiting for a CPU, in nanoseconds.
    pub(super) runnable_ns: u64,
    /// Time spent running, in nanoseconds.
    pub(super) running_ns: u64,
}

/// One observation of a test process.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(super) enum Observation {
    /// Cumulative times of the threads that are alive, sorted by thread ID.
    #[cfg_attr(
        not(any(target_os = "linux", target_os = "macos")),
        expect(dead_code, reason = "only Linux and macOS report times")
    )]
    Times(Vec<ThreadTimes>),
    /// The threads that are ready to run but not running, and that are
    /// running, at this moment.
    #[cfg_attr(
        not(windows),
        expect(dead_code, reason = "only Windows reports thread states")
    )]
    Threads { ready: u32, running: u32 },
}

/// A test process, opened while the test is known not to have been reaped,
/// so that a later observation cannot see another process that reuses its
/// process ID.
#[derive(Debug)]
pub(crate) struct TestProcess(os::Process);

impl TestProcess {
    /// Opens the process with ID `pid`, which must not have been reaped yet.
    ///
    /// Returns `None` if this platform (or this environment) has no
    /// machine-wide signals to go with the wait, or if the process cannot be
    /// opened.
    pub(crate) fn open(pid: u32) -> Option<Self> {
        if !os::supported() {
            return None;
        }
        os::Process::open(pid).map(Self)
    }
}

/// A process that is being sampled, and its times as of the sample that the
/// next one is measured from.
#[derive(Debug)]
struct Tracked {
    process: TestProcess,
    threads: Vec<ThreadTimes>,
    /// Its times as of the last sample, until that sample is kept.
    sampled: Option<Vec<ThreadTimes>>,
}

/// The test processes of a run, keyed by an ID chosen by the caller.
#[derive(Debug, Default)]
pub(crate) struct TestProcesses {
    tracked: HashMap<u64, Tracked>,
    observer: os::Observer,
    /// The time of the sample that the next one is measured from.
    kept_at: Option<Instant>,
    /// The time of the last sample, until it is kept.
    sampled_at: Option<Instant>,
    /// The average of the snapshots of thread states, on platforms that
    /// report them.
    snapshots: SnapshotAverage,
}

impl TestProcesses {
    pub(crate) fn insert(&mut self, id: u64, process: TestProcess) {
        self.tracked.insert(
            id,
            Tracked {
                process,
                threads: Vec::new(),
                sampled: None,
            },
        );
    }

    pub(crate) fn remove(&mut self, id: u64) {
        self.tracked.remove(&id);
    }

    /// Samples the processes, and returns how long they waited for a CPU
    /// since the last kept sample, or `None` if none of them could be
    /// observed.
    ///
    /// Until [`Self::keep`] keeps this sample, the next one is measured from
    /// the same sample as this one, so that the wait of a sample that could
    /// not be reported is reported with the next one.
    pub(crate) fn sample(&mut self, now: Instant) -> Option<CpuWait> {
        self.sampled_at = Some(now);
        let elapsed_ns = self
            .kept_at
            .map(|at| now.saturating_duration_since(at).as_nanos() as f64)
            .filter(|elapsed_ns| *elapsed_ns > 0.0);
        if self.tracked.is_empty() {
            // An average from before an idle period says nothing about the
            // next tests.
            self.snapshots = SnapshotAverage::default();
            return None;
        }
        self.observer.refresh();
        let mut total = None::<CpuWait>;
        let mut snapshot = false;
        for tracked in self.tracked.values_mut() {
            tracked.sampled = None;
            let wait = match self.observer.observe(&tracked.process.0) {
                Some(Observation::Times(threads)) => {
                    let wait = elapsed_ns
                        .map(|elapsed_ns| times_since(&tracked.threads, &threads, elapsed_ns));
                    tracked.sampled = Some(threads);
                    wait
                }
                Some(Observation::Threads { ready, running }) => {
                    snapshot = true;
                    Some(CpuWait {
                        runnable: f64::from(ready) + f64::from(running),
                        waiting: f64::from(ready),
                    })
                }
                None => None,
            };
            if let Some(wait) = wait {
                let total = total.get_or_insert_default();
                total.runnable += wait.runnable;
                total.waiting += wait.waiting;
            }
        }
        if snapshot && let Some(total) = &mut total {
            // While this thread takes a snapshot, it occupies a CPU. If the
            // tests fill every CPU, that makes one of their threads wait,
            // which is not counted.
            total.waiting = (total.waiting - 1.0).max(0.0);
            return Some(self.snapshots.add(*total));
        }
        total
    }

    /// Measures the next sample from the last one, once its wait was
    /// reported.
    pub(crate) fn keep(&mut self) {
        let Some(at) = self.sampled_at.take() else {
            return;
        };
        self.kept_at = Some(at);
        self.snapshots.keep();
        for tracked in self.tracked.values_mut() {
            if let Some(threads) = tracked.sampled.take() {
                tracked.threads = threads;
            }
        }
    }
}

/// An exponentially weighted average of snapshots of the run's thread states.
///
/// Like the times on other platforms, a snapshot that was not reported is
/// reported with the next sample: the next snapshot is added to the average
/// as of the last kept sample, not to that of the unreported one.
#[derive(Clone, Copy, Debug, Default)]
struct SnapshotAverage {
    /// The average as of the last kept sample.
    kept: Option<CpuWait>,
    /// The average as of the last sample, until it is kept.
    sampled: Option<CpuWait>,
}

impl SnapshotAverage {
    /// Adds a snapshot to the average as of the last kept sample, and returns
    /// the new average.
    fn add(&mut self, snapshot: CpuWait) -> CpuWait {
        let average = self.kept.map_or(snapshot, |kept| CpuWait {
            runnable: kept.runnable + SNAPSHOT_WEIGHT * (snapshot.runnable - kept.runnable),
            waiting: kept.waiting + SNAPSHOT_WEIGHT * (snapshot.waiting - kept.waiting),
        });
        self.sampled = Some(average);
        average
    }

    fn keep(&mut self) {
        if let Some(sampled) = self.sampled.take() {
            self.kept = Some(sampled);
        }
    }
}

/// The average runnable and waiting threads of a process over `elapsed_ns`,
/// from the times of its threads at the start (`before`) and at the end
/// (`now`) of the interval.
///
/// A thread that is new started within the interval, so it counts from zero.
/// A thread that exited during the interval is not counted for its last part.
fn times_since(before: &[ThreadTimes], now: &[ThreadTimes], elapsed_ns: f64) -> CpuWait {
    let (mut runnable_ns, mut waiting_ns) = (0u64, 0u64);
    for thread in now {
        let (runnable_before, running_before) = before
            .binary_search_by_key(&thread.id, |before| before.id)
            .map_or((0, 0), |at| (before[at].runnable_ns, before[at].running_ns));
        let runnable = thread.runnable_ns.saturating_sub(runnable_before);
        let running = thread.running_ns.saturating_sub(running_before);
        runnable_ns = runnable_ns.saturating_add(runnable);
        waiting_ns = waiting_ns.saturating_add(runnable.saturating_sub(running));
    }
    CpuWait {
        runnable: runnable_ns as f64 / elapsed_ns,
        waiting: waiting_ns as f64 / elapsed_ns,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        process::{Child, Command, Stdio},
        thread,
        time::Duration,
    };

    fn times(id: u64, runnable_ns: u64, running_ns: u64) -> ThreadTimes {
        ThreadTimes {
            id,
            runnable_ns,
            running_ns,
        }
    }

    #[test]
    fn times_between_two_observations() {
        // All intervals are 1 s long.
        let cases = [
            (
                "one thread, runnable for half the interval, a fifth of it waiting",
                vec![times(1, 1_000, 900)],
                vec![times(1, 500_001_000, 400_000_900)],
                CpuWait {
                    runnable: 0.5,
                    waiting: 0.1,
                },
            ),
            (
                "a new thread counts from zero",
                vec![times(1, 1_000, 1_000)],
                vec![times(1, 1_000, 1_000), times(2, 1_000_000_000, 750_000_000)],
                CpuWait {
                    runnable: 1.0,
                    waiting: 0.25,
                },
            ),
            (
                "a thread that exited is not counted",
                vec![times(1, 1_000, 1_000), times(2, 1_000, 1_000)],
                vec![times(2, 1_000_001_000, 1_000_001_000)],
                CpuWait {
                    runnable: 1.0,
                    waiting: 0.0,
                },
            ),
            (
                "running time that grew faster than runnable time is not a negative wait",
                vec![times(1, 1_000, 1_000)],
                vec![times(1, 1_000_001_000, 1_000_002_000)],
                CpuWait {
                    runnable: 1.0,
                    waiting: 0.0,
                },
            ),
        ];
        for (case, before, now, expected) in cases {
            assert_eq!(times_since(&before, &now, 1e9), expected, "{case}");
        }
    }

    #[test]
    fn shares_are_weighted_by_runnable_threads() {
        let wait = |runnable, waiting| CpuWait { runnable, waiting };
        let cases = [
            ("nothing", vec![], None),
            ("nothing runnable", vec![wait(0.0, 0.0)], None),
            (
                "too little runnable",
                vec![wait(0.5, 0.0), wait(0.4, 0.4)],
                None,
            ),
            ("one sample", vec![wait(4.0, 1.0)], Some(0.25)),
            (
                "a busy run outweighs an idle one",
                vec![wait(9.0, 0.0), wait(1.0, 1.0)],
                Some(0.1),
            ),
            (
                "negative samples are clamped",
                vec![wait(2.0, -1.0), wait(1.0, 5.0)],
                Some(1.0),
            ),
        ];
        for (case, waits, expected) in cases {
            assert_eq!(CpuWait::share(waits), expected, "{case}");
        }
    }

    #[test]
    fn snapshots_are_averaged() {
        let wait = |runnable, waiting| CpuWait { runnable, waiting };
        let share = |wait: CpuWait| CpuWait::share([wait]).expect("runnable threads");

        let mut average = SnapshotAverage::default();
        assert_eq!(
            average.add(wait(16.0, 2.0)),
            wait(16.0, 2.0),
            "the first snapshot is the average"
        );
        average = SnapshotAverage::default();
        for _ in 0..4 {
            average.add(wait(16.0, 0.0));
            average.keep();
        }
        let spike = average.add(wait(16.0, 2.0));
        assert!(
            share(spike) < 0.05,
            "one snapshot with 2 of 16 threads ready (12.5%) is a spike: {spike:?}"
        );

        // A snapshot that was not kept is not averaged in: the next one is
        // added to the average as of the last kept sample.
        let again = average.add(wait(16.0, 2.0));
        assert_eq!(again, spike, "the unkept snapshot was not averaged in");

        let mut shares = Vec::new();
        for _ in 0..3 {
            shares.push(share(average.add(wait(16.0, 6.0))));
            average.keep();
        }
        assert!(
            shares[0] < 0.10 && shares[1] >= 0.10,
            "lasting oversubscription (37.5%) shows by the second sample: {shares:?}"
        );
    }

    /// A child process that spins on a CPU until it is killed.
    struct Spinner(Child);

    impl Spinner {
        fn spawn() -> Self {
            let mut command = if cfg!(windows) {
                let mut command = Command::new("cmd");
                command.args(["/C", "for /L %i in (0,0,1) do @rem"]);
                command
            } else {
                let mut command = Command::new("sh");
                command.args(["-c", "while :; do :; done"]);
                command
            };
            let child = command
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
                .expect("spawned the spinner");
            Self(child)
        }
    }

    impl Drop for Spinner {
        fn drop(&mut self) {
            _ = self.0.kill();
            _ = self.0.wait();
        }
    }

    #[test]
    fn this_platform_samples_a_spinning_child() {
        let spinner = Spinner::spawn();
        let Some(process) = TestProcess::open(spinner.0.id()) else {
            // For example, Linux in a container with fewer CPUs than the host
            // has no machine-wide signals.
            assert!(!os::supported(), "opened the child");
            return;
        };
        let mut processes = TestProcesses::default();
        processes.insert(1, process);
        let start = Instant::now();
        let first = processes.sample(start);
        processes.keep();
        thread::sleep(Duration::from_millis(200));
        // A sample whose wait was not reported, for example because the sync
        // failed, is not kept: the next sample is measured again from the
        // baseline, not from this one. On Linux and macOS, measuring from this
        // one would give about twice the runnable threads for half the interval.
        processes.sample(start + Duration::from_millis(100));
        let end = Instant::now();
        let second = processes.sample(end).expect("the spinner was observed");
        // The times are read after the instant passed in, and a delay in
        // between (on a busy machine) adds runnable time to the interval.
        let read_by = start.elapsed().as_secs_f64() / end.duration_since(start).as_secs_f64();
        if cfg!(windows) {
            assert!(first.is_some(), "a snapshot needs no previous sample");
            assert!(
                second.runnable >= 1.0,
                "the spinning thread is running or ready: {second:?}"
            );
        } else {
            assert_eq!(first, None, "the first sample is only a baseline");
            assert!(
                (0.2..=read_by + 0.01).contains(&second.runnable),
                "the spinner was runnable for most of the interval, and at \
                 most for as long as it was observed ({read_by}): {second:?}"
            );
        }
        assert!(
            (0.0..=second.runnable).contains(&second.waiting),
            "the wait is part of the runnable time: {second:?}"
        );

        processes.remove(1);
        assert_eq!(processes.sample(Instant::now()), None, "nothing is tracked");
    }

    #[test]
    fn a_reaped_process_is_not_observed() {
        let mut spinner = Spinner::spawn();
        let Some(process) = TestProcess::open(spinner.0.id()) else {
            assert!(!os::supported(), "opened the child");
            return;
        };
        spinner.0.kill().unwrap();
        spinner.0.wait().unwrap();
        let mut processes = TestProcesses::default();
        processes.insert(1, process);
        let now = Instant::now();
        assert_eq!(processes.sample(now), None, "a baseline at most");
        processes.keep();
        assert_eq!(
            processes.sample(now + Duration::from_millis(100)),
            None,
            "the process is gone"
        );
    }
}
