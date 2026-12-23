// Copyright (c) The nextest Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! The clock of a run's global timeout under load-aware scheduling.
//!
//! Waiting for load-aware scheduling must not count against the global
//! timeout. The run's time counts in proportion to the share of its test
//! threads in flight that run rather than wait: fully while no test waits, and
//! not at all while tests wait and none runs. Two rules keep the global timeout
//! a bound: a single test attempt that has run for the global timeout cuts the
//! run, as it would without load-aware scheduling, and so does a stall, in
//! which tests wait and none runs, that lasts for the global timeout.

use crate::time::far_future_duration;
use std::time::Duration;

/// The test threads of the run's tests in flight, as the dispatcher sees them.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(super) struct InFlight {
    /// Threads of tests reported as running.
    pub(super) running: u64,
    /// Threads of tests reported as waiting for load-aware scheduling, to
    /// start or to be admitted again before a retry.
    pub(super) waiting: u64,
    /// When the oldest attempt that is running now started, on the run's
    /// clock.
    pub(super) oldest_attempt: Option<Duration>,
}

impl InFlight {
    /// Whether tests wait and none runs: the run makes no progress.
    fn is_stalled(&self) -> bool {
        self.running == 0 && self.waiting > 0
    }
}

/// The global timeout's clock. All times are on the dispatcher's stopwatch,
/// which does not advance while nextest is stopped.
#[derive(Clone, Debug)]
pub(super) struct GlobalTimeoutClock {
    budget: Duration,
    /// The time counted toward the global timeout so far.
    counted: Duration,
    /// The time not counted, because tests waited.
    excluded: Duration,
    /// When `counted` and `excluded` were last brought up to date.
    settled_at: Duration,
    in_flight: InFlight,
    /// Since when tests wait and none runs, if they do.
    stalled_since: Option<Duration>,
}

impl GlobalTimeoutClock {
    /// A clock for a global timeout of `budget`, started at `now`.
    pub(super) fn new(budget: Duration, now: Duration) -> Self {
        Self {
            budget,
            counted: Duration::ZERO,
            excluded: Duration::ZERO,
            settled_at: now,
            in_flight: InFlight::default(),
            stalled_since: None,
        }
    }

    /// Whether a global timeout of `budget` is set at all: the default is
    /// so long that scaling it could overflow, and nothing needs to be
    /// excluded from it.
    pub(super) fn is_set(budget: Duration) -> bool {
        budget < far_future_duration()
    }

    /// The time not counted toward the global timeout so far.
    pub(super) fn excluded(&self) -> Duration {
        self.excluded
    }

    /// Whether, as of the last update at `now`, tests have waited and none
    /// has run for the global timeout: the stall rule cuts the run.
    pub(super) fn stalled_out(&self, now: Duration) -> bool {
        self.stalled_since
            .is_some_and(|since| now.saturating_sub(since) >= self.budget)
    }

    /// Counts the time until `now` at the rate of the tests that were in
    /// flight until then, and switches to `in_flight`.
    ///
    /// Returns the time newly excluded, and, if `in_flight` differs from
    /// before, the time from `now` until the global timeout, unless something
    /// changes again.
    pub(super) fn update(
        &mut self,
        now: Duration,
        in_flight: InFlight,
    ) -> (Duration, Option<Duration>) {
        let elapsed = now.saturating_sub(self.settled_at);
        let counted = self.counted_of(elapsed);
        self.counted = self.counted.saturating_add(counted);
        let excluded = elapsed - counted;
        self.excluded = self.excluded.saturating_add(excluded);
        // Time never runs backwards here, so that it is counted only once.
        self.settled_at = self.settled_at.max(now);
        if in_flight == self.in_flight {
            return (excluded, None);
        }
        self.in_flight = in_flight;
        self.stalled_since = if in_flight.is_stalled() {
            Some(self.stalled_since.unwrap_or(now))
        } else {
            None
        };
        (excluded, Some(self.remaining(now)))
    }

    /// The part of `elapsed` that counts at the current rate: all of it
    /// while no test waits, otherwise the share of the threads in flight that
    /// run (none while none runs).
    fn counted_of(&self, elapsed: Duration) -> Duration {
        let InFlight {
            running, waiting, ..
        } = self.in_flight;
        if waiting == 0 {
            return elapsed;
        }
        let total = u128::from(running.saturating_add(waiting));
        let nanos = elapsed.as_nanos() * u128::from(running) / total;
        duration_from_nanos(nanos)
    }

    /// The time from `now` (the last update) until the global timeout fires,
    /// if nothing changes.
    fn remaining(&self, now: Duration) -> Duration {
        let InFlight {
            running,
            waiting,
            oldest_attempt,
        } = self.in_flight;
        let left = self.budget.saturating_sub(self.counted);
        let wall = if waiting == 0 {
            left
        } else if running == 0 {
            far_future_duration()
        } else {
            let total = u128::from(running.saturating_add(waiting));
            duration_from_nanos(left.as_nanos() * total / u128::from(running))
        };
        let until = |since: Duration| since.saturating_add(self.budget).saturating_sub(now);
        // A test attempt that has run for the global timeout cuts the run, and
        // so does a stall that has lasted for it.
        [oldest_attempt, self.stalled_since]
            .into_iter()
            .flatten()
            .map(until)
            .fold(wall, Duration::min)
    }
}

#[cfg(test)]
impl GlobalTimeoutClock {
    pub(super) fn in_flight_for_test(&self) -> InFlight {
        self.in_flight
    }
}

/// Converts nanoseconds to a duration, capped at the far future.
fn duration_from_nanos(nanos: u128) -> Duration {
    let cap = far_future_duration();
    match u64::try_from(nanos) {
        Ok(nanos) => Duration::from_nanos(nanos).min(cap),
        Err(_) => cap,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const fn secs(secs: u64) -> Duration {
        Duration::from_secs(secs)
    }

    fn in_flight(running: u64, waiting: u64, oldest_attempt: Option<u64>) -> InFlight {
        InFlight {
            running,
            waiting,
            oldest_attempt: oldest_attempt.map(secs),
        }
    }

    #[test]
    fn without_waiting_tests_the_clock_is_the_wall_clock() {
        let mut clock = GlobalTimeoutClock::new(secs(100), secs(0));
        assert_eq!(
            clock.update(secs(10), in_flight(4, 0, Some(5))),
            (Duration::ZERO, Some(secs(90))),
            "the run's own budget is earlier than the attempt's"
        );
        assert_eq!(
            clock.update(secs(30), in_flight(4, 0, Some(5))),
            (Duration::ZERO, None)
        );
        assert_eq!(clock.excluded(), Duration::ZERO);
    }

    #[test]
    fn waiting_threads_are_excluded_in_proportion() {
        let mut clock = GlobalTimeoutClock::new(secs(100), secs(0));
        // 1 of 4 threads in flight runs: a quarter of the time counts.
        assert_eq!(
            clock.update(secs(0), in_flight(1, 3, Some(0))),
            (Duration::ZERO, Some(secs(100))),
            "the attempt that runs cuts the run at the global timeout first"
        );
        assert_eq!(
            clock.update(secs(40), in_flight(1, 3, None)),
            (secs(30), Some(secs(360))),
            "10 s of 40 counted; 90 s left take 360 s at a quarter"
        );
        // Nothing runs: nothing counts, but a stall can last only for the
        // global timeout.
        assert_eq!(
            clock.update(secs(80), in_flight(0, 4, None)),
            (secs(30), Some(secs(100))),
            "80 s left would never pass; the stall is cut at 180 s"
        );
        assert_eq!(
            clock.update(secs(120), in_flight(2, 0, None)),
            (secs(40), Some(secs(80))),
            "the stall counted nothing, and ended"
        );
        assert_eq!(clock.excluded(), secs(100));
    }

    #[test]
    fn time_is_counted_once() {
        let mut clock = GlobalTimeoutClock::new(secs(100), secs(0));
        clock.update(secs(0), in_flight(1, 1, None));
        assert_eq!(
            clock.update(secs(40), in_flight(1, 1, None)),
            (secs(20), None)
        );
        // An earlier time counts nothing, and the time up to 40 s is not
        // counted again.
        assert_eq!(
            clock.update(secs(30), in_flight(1, 1, None)),
            (Duration::ZERO, None)
        );
        assert_eq!(
            clock.update(secs(50), in_flight(1, 1, None)),
            (secs(5), None)
        );
        assert_eq!(clock.excluded(), secs(25));
    }

    #[test]
    fn a_stall_that_lasts_for_the_global_timeout_cuts_the_run() {
        let mut clock = GlobalTimeoutClock::new(secs(100), secs(0));
        assert_eq!(
            clock.update(secs(10), in_flight(0, 2, None)),
            (Duration::ZERO, Some(secs(100)))
        );
        // The stall goes on as other tests begin to wait.
        assert_eq!(
            clock.update(secs(50), in_flight(0, 5, None)),
            (secs(40), Some(secs(60))),
            "the stall began at 10 s"
        );
        assert!(!clock.stalled_out(secs(50)));
        let mut stalled = clock.clone();
        stalled.update(secs(110), in_flight(0, 5, None));
        assert!(stalled.stalled_out(secs(110)), "the stall lasted for 100 s");

        // A test runs, at a share of one thread: no stall, and a fifth of the
        // time counts.
        assert_eq!(
            clock.update(secs(60), in_flight(1, 4, Some(60))),
            (secs(10), Some(secs(100))),
            "only the attempt's own time can cut the run now"
        );
        assert!(!clock.stalled_out(secs(60)));
        assert_eq!(
            clock.update(secs(70), in_flight(0, 5, None)),
            (secs(8), Some(secs(100))),
            "a new stall starts over"
        );
    }

    #[test]
    fn a_run_at_a_share_of_one_is_never_cut_for_its_waiting_tests() {
        let mut clock = GlobalTimeoutClock::new(secs(100), secs(0));
        let mut now = 0;
        // One test runs at a time for 10 s each, 15 more wait: a sixteenth
        // of the time counts.
        for _ in 0..100 {
            let (_, remaining) = clock.update(secs(now), in_flight(1, 15, Some(now)));
            let remaining = remaining.expect("a new attempt");
            assert!(remaining >= secs(10), "not cut at {now} s");
            now += 10;
        }
        assert_eq!(
            clock.excluded(),
            Duration::from_millis(990_000 * 15 / 16),
            "15/16 of the 990 s up to the last update"
        );
    }

    #[test]
    fn a_test_attempt_that_runs_for_the_global_timeout_cuts_the_run() {
        let mut clock = GlobalTimeoutClock::new(secs(100), secs(0));
        // A test that started at 20 s hangs, with 7 threads waiting behind it.
        let (_, remaining) = clock.update(secs(30), in_flight(1, 7, Some(20)));
        assert_eq!(remaining, Some(secs(90)), "120 s, not 30 + 70 x 8");
    }

    #[test]
    fn the_default_global_timeout_is_not_scaled() {
        // The default global timeout, from the default config.
        assert!(!GlobalTimeoutClock::is_set(secs(946_728_000)));
        assert!(GlobalTimeoutClock::is_set(secs(45 * 60)));
        // Scaling a long timeout by many threads is capped, not overflowed.
        let mut clock = GlobalTimeoutClock::new(far_future_duration() / 2, secs(0));
        let (_, remaining) = clock.update(secs(0), in_flight(1, 1_000, None));
        assert_eq!(remaining, Some(far_future_duration()));
    }
}
