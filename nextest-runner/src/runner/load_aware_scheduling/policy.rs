// Copyright (c) The nextest Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! The decisions of load-aware scheduling, as pure functions.
//!
//! * [`next_capacity`] moves the machine-wide capacity (the number of test
//!   threads that all participating runs together may use) in response to one
//!   reading of the machine's CPU and memory state.
//! * [`fair_shares`] divides that capacity between the participating runs.
//!
//! The capacity is updated by one run at a time, the leader, and every run
//! computes its own share, so both must give the same answer in every process
//! for the same inputs.

use super::signals::{MemoryPressure, Reading};
use serde::{Deserialize, Serialize};

/// Below this many idle cores, the CPU is full.
const IDLE_CORES_LOW: f64 = 0.5;

/// At or above this many idle cores, the capacity may grow: one more
/// single-threaded test fits.
const IDLE_CORES_HIGH: f64 = 1.0;

/// At or above this share of their runnable time spent waiting for a CPU, the
/// runs' tests are slowed down by more runnable threads than there are CPUs:
/// the CPU is oversubscribed, and the capacity shrinks.
///
/// This was chosen from CPU-bound tests, one thread each, on otherwise quiet
/// machines. On a 14-core Mac (10 performance and 4 efficiency cores, with
/// about 0.6 cores of background load), 13 tests waited 1.8% of the time, 14
/// tests 4.3%, 15 tests 11%, and 16 tests 17%. On 28 logical CPUs under
/// Linux, 28 tests waited 0.1%, 29 tests 3.5%, 30 tests 6.9%, and 32 tests
/// 13%. On 16 logical CPUs under Windows, with the sampler on the same
/// machine, 15 tests had threads ready to run 0.2% of the time, 16 tests 5.8%,
/// and 17 tests 11%. So below this threshold, the CPU is full, but no more
/// than a tenth oversubscribed.
const CPU_WAIT_HIGH: f64 = 0.10;

/// Below this share of their runnable time spent waiting for a CPU, the runs'
/// tests hardly wait: they run steadily, and idle cores are room that more
/// tests like them would use. The capacity then grows by all of the idle
/// cores, and grows with half an idle core already.
///
/// With the CPU-bound tests above, the wait stayed below this while there were
/// fewer tests than CPUs, and passed it about when there were as many. With 4
/// concurrent runs of such tests on the same Mac and Windows machines, growing
/// this way shortened the runs by 1-4% compared with growing only by half of
/// at least one idle core, and kept the median reported duration within 2% of
/// a lone run's. A threshold of 5% shortened them less.
const CPU_WAIT_LOW: f64 = 0.03;

/// The combined demand of all live runs, in test threads.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(super) struct TotalDemand {
    /// Threads held by running tests.
    pub(super) held: u32,
    /// Of `held`, the threads of tests whose processes have started. Until
    /// its process runs, a test uses no CPU, so only these fill the capacity.
    pub(super) started: u32,
    /// Threads held plus threads wanted by tests waiting for admission.
    pub(super) wanted: u32,
    /// Whether some run has tests running, all of them past the start of their
    /// processes at some moment since the run's previous sync, and its next
    /// test does not fit its share of the current capacity. Weights above one
    /// may never add up to the capacity exactly, so this, too, means the
    /// capacity is in use.
    pub(super) blocked: bool,
}

/// Why the capacity is held back from following demand.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub(crate) enum HoldBack {
    /// The CPU is saturated or oversubscribed.
    CpuSaturated,
    /// The machine is short of memory.
    MemoryPressure,
    /// A reason recorded by a newer version of nextest.
    #[serde(other)]
    Other,
}

/// The outcome of one reading: the next capacity, and why it does not follow
/// demand, if it does not.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) struct Decision {
    pub(super) threads: u32,
    pub(super) hold_back: Option<HoldBack>,
}

/// Computes the next machine-wide capacity from the current one, by the rules
/// in [_The capacity_].
///
/// `cpu_wait` is the share of the runnable time of the runs' tests that they
/// spent waiting for a CPU, if tests were running. With an idle core, that is
/// the time to wake up a thread: two threads that ping-pong over a pipe on an
/// otherwise idle Mac wait a quarter of the time.
///
/// [_The capacity_]: https://nexte.st/docs/design/architecture/load-aware-scheduling/#the-capacity
pub(super) fn next_capacity(
    current: u32,
    reading: &Reading,
    cpu_wait: Option<f64>,
    demand: TotalDemand,
) -> Decision {
    let idle_core = reading.idle_cores >= IDLE_CORES_HIGH;
    let steady = cpu_wait.is_some_and(|wait| wait < CPU_WAIT_LOW);
    let room = idle_core || (steady && reading.idle_cores >= IDLE_CORES_LOW);
    let oversubscribed = !idle_core
        && match cpu_wait {
            Some(wait) => wait >= CPU_WAIT_HIGH,
            None => reading.idle_cores < IDLE_CORES_LOW,
        };
    let draining = demand.held > current;
    let filled = demand.started >= current || demand.blocked;
    let memory = Some(HoldBack::MemoryPressure);
    let cpu = Some(HoldBack::CpuSaturated);

    let (next, hold_back) = match reading.memory {
        MemoryPressure::Severe if draining => (current, memory),
        _ if draining && oversubscribed => (current, cpu),
        MemoryPressure::Severe => (current / 2, memory),
        _ if oversubscribed => (current.saturating_sub((current / 8).max(1)), cpu),
        MemoryPressure::Elevated => (current, memory),
        MemoryPressure::Normal if room && filled && demand.wanted > current => {
            let idle = if steady {
                reading.idle_cores
            } else {
                reading.idle_cores / 2.0
            };
            // Truncation is intended: grow by whole threads.
            (current.saturating_add((idle as u32).max(1)), None)
        }
        MemoryPressure::Normal if room => (current, None),
        MemoryPressure::Normal => (current, cpu),
    };
    let threads = next.min(demand.wanted).max(1);
    Decision {
        threads,
        // The capacity is held back only if the runs want more.
        hold_back: hold_back.filter(|_| demand.wanted > threads),
    }
}

/// One run's claim on the capacity, as seen in the ledger.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) struct Claim<'a> {
    /// A key that orders runs the same way in every process.
    pub(super) key: &'a str,
    /// Threads held plus threads wanted, in test threads.
    pub(super) wanted: u32,
}

/// Divides `capacity` between `claims` by max-min fairness, and returns the
/// shares in the order of the claims.
///
/// Runs that want less than an equal share get what they want, and the rest
/// is split evenly between the others. Threads left over by integer division
/// go one each to runs in key order, starting at an offset given by
/// `rotation`, so that no run is systematically favored.
///
/// Every run with a nonzero claim gets at least one thread, even if that
/// exceeds the capacity: each run always makes progress.
pub(super) fn fair_shares(capacity: u32, claims: &[Claim<'_>], rotation: u64) -> Vec<u32> {
    let mut shares = vec![0; claims.len()];
    // The indexes of the nonzero claims, from the smallest claim.
    let mut active: Vec<usize> = (0..claims.len())
        .filter(|&i| claims[i].wanted > 0)
        .collect();
    active.sort_by_key(|&i| (claims[i].wanted, claims[i].key));

    // Satisfy the smallest claims while they fit under an equal split.
    let mut remaining = capacity;
    let mut start = 0;
    while start < active.len() {
        let unsatisfied = (active.len() - start) as u32;
        let claim = claims[active[start]];
        if claim.wanted > remaining / unsatisfied {
            break;
        }
        shares[active[start]] = claim.wanted;
        remaining -= claim.wanted;
        start += 1;
    }

    // Everyone left wants more than an equal split of what remains.
    let unsatisfied = &mut active[start..];
    if unsatisfied.is_empty() {
        return shares;
    }
    unsatisfied.sort_unstable_by_key(|&i| claims[i].key);
    let count = unsatisfied.len() as u32;
    let level = remaining / count;
    let extra = remaining % count;
    let count = u64::from(count);
    for (position, &i) in (0u64..).zip(unsatisfied.iter()) {
        let offset = (position + count - rotation % count) % count;
        let bonus = u32::from(offset < u64::from(extra));
        shares[i] = (level + bonus).max(1);
    }
    shares
}

#[cfg(test)]
mod tests {
    use super::*;
    use MemoryPressure::{Elevated, Severe};
    use proptest::{collection::vec, prelude::*};
    use test_strategy::proptest;

    fn reading(idle_cores: f64, memory: MemoryPressure) -> Reading {
        Reading { idle_cores, memory }
    }

    fn idle(idle_cores: f64) -> Reading {
        reading(idle_cores, MemoryPressure::Normal)
    }

    /// Demand from runs that hold `held` threads and want `wanted`.
    fn demand(held: u32, wanted: u32) -> TotalDemand {
        TotalDemand {
            held,
            started: held,
            wanted,
            blocked: false,
        }
    }

    /// A case name, the current capacity, the reading, the CPU wait of the
    /// tests, the demand, and the expected decision.
    type CapacityCase<'a> = (
        &'a str,
        u32,
        Reading,
        Option<f64>,
        TotalDemand,
        u32,
        Option<HoldBack>,
    );

    #[test]
    fn next_capacity_cases() {
        let blocked = TotalDemand {
            blocked: true,
            ..demand(6, 100)
        };
        let cpu = Some(HoldBack::CpuSaturated);
        let memory = Some(HoldBack::MemoryPressure);
        let cases: &[CapacityCase<'_>] = &[
            // Growth.
            (
                "grows by half the idle cores",
                4,
                idle(6.0),
                None,
                demand(4, 100),
                7,
                None,
            ),
            (
                "grows by at least one with barely enough idle cores",
                4,
                idle(1.0),
                None,
                demand(4, 100),
                5,
                None,
            ),
            (
                "capped at what the runs want",
                4,
                idle(12.0),
                None,
                demand(4, 6),
                6,
                None,
            ),
            (
                "no growth without unmet demand",
                4,
                idle(12.0),
                None,
                demand(4, 4),
                4,
                None,
            ),
            (
                "unused capacity is given back",
                20,
                idle(12.0),
                None,
                demand(20, 3),
                3,
                None,
            ),
            (
                "never drops below one",
                20,
                idle(12.0),
                None,
                demand(20, 0),
                1,
                None,
            ),
            (
                "tests that hardly wait: grows by all the idle cores",
                4,
                idle(6.0),
                Some(0.01),
                demand(4, 100),
                10,
                None,
            ),
            (
                "tests that hardly wait: grows by at least one",
                4,
                idle(1.0),
                Some(0.0),
                demand(4, 100),
                5,
                None,
            ),
            (
                "tests that hardly wait, almost full: grows by one",
                9,
                idle(0.7),
                Some(0.0),
                demand(9, 100),
                10,
                None,
            ),
            (
                "tests that hardly wait, almost full, without unmet demand: not held back",
                9,
                idle(0.7),
                Some(0.0),
                demand(9, 9),
                9,
                None,
            ),
            (
                "with an idle core, a wait is wake-up latency: grows",
                16,
                idle(3.0),
                Some(0.4),
                demand(16, 100),
                17,
                None,
            ),
            // A full CPU.
            (
                "full, with tests that hardly wait: holds",
                16,
                idle(0.2),
                Some(0.04),
                demand(16, 100),
                16,
                cpu,
            ),
            (
                "almost full, with tests that wait a little: holds",
                9,
                idle(0.7),
                Some(0.05),
                demand(9, 100),
                9,
                cpu,
            ),
            (
                "almost full, without a wait: holds",
                9,
                idle(0.7),
                None,
                demand(9, 100),
                9,
                cpu,
            ),
            (
                "full, without unmet demand: not held back",
                9,
                idle(0.2),
                Some(0.0),
                demand(9, 9),
                9,
                None,
            ),
            // An oversubscribed CPU.
            (
                "tests that wait: shrinks by an eighth",
                16,
                idle(0.2),
                Some(0.11),
                demand(16, 100),
                14,
                cpu,
            ),
            (
                "almost full, with tests that wait: shrinks",
                16,
                idle(0.7),
                Some(0.2),
                demand(16, 100),
                14,
                cpu,
            ),
            (
                "full, without a wait: shrinks by an eighth",
                16,
                idle(0.2),
                None,
                demand(16, 100),
                14,
                cpu,
            ),
            (
                "shrinks by at least one",
                8,
                idle(0.2),
                Some(0.5),
                demand(8, 100),
                7,
                cpu,
            ),
            (
                "shrinks by one from a small capacity",
                3,
                idle(0.2),
                None,
                demand(3, 100),
                2,
                cpu,
            ),
            (
                "does not drop below one",
                1,
                idle(0.2),
                Some(0.5),
                demand(1, 100),
                1,
                cpu,
            ),
            // Memory pressure.
            (
                "elevated memory pressure holds",
                16,
                reading(8.0, Elevated),
                None,
                demand(16, 100),
                16,
                memory,
            ),
            (
                "elevated memory pressure without unmet demand: not held back",
                4,
                reading(8.0, Elevated),
                None,
                demand(4, 4),
                4,
                None,
            ),
            (
                "severe memory pressure halves",
                16,
                reading(8.0, Severe),
                None,
                demand(16, 100),
                8,
                memory,
            ),
            (
                "severe memory pressure does not drop below one",
                1,
                reading(8.0, Severe),
                None,
                demand(1, 100),
                1,
                memory,
            ),
            (
                "an oversubscribed CPU still shrinks under elevated memory pressure",
                16,
                reading(0.1, Elevated),
                Some(0.3),
                demand(16, 100),
                14,
                cpu,
            ),
            (
                "a full CPU under elevated memory pressure holds for memory",
                16,
                reading(0.1, Elevated),
                Some(0.0),
                demand(16, 100),
                16,
                memory,
            ),
            // Waiting for the last decision to take effect.
            (
                "oversubscribed while the runs still hold more than the capacity: holds",
                8,
                idle(0.1),
                Some(0.3),
                demand(10, 100),
                8,
                cpu,
            ),
            (
                "severe memory pressure while the runs still hold more than the capacity: holds",
                8,
                reading(4.0, Severe),
                None,
                demand(10, 100),
                8,
                memory,
            ),
            (
                "tests admitted under the last growth have not started yet: holds",
                8,
                idle(6.0),
                None,
                demand(5, 100),
                8,
                None,
            ),
            (
                "filled: grows",
                8,
                idle(6.0),
                None,
                demand(8, 100),
                11,
                None,
            ),
            (
                "weights that cannot fill the capacity exactly still count as filled",
                8,
                idle(6.0),
                None,
                blocked,
                11,
                None,
            ),
        ];
        for &(case, current, reading, cpu_wait, demand, threads, hold_back) in cases {
            assert_eq!(
                next_capacity(current, &reading, cpu_wait, demand),
                Decision { threads, hold_back },
                "{case}"
            );
        }
    }

    /// Simulates runs of single-threaded CPU-bound tests that fill whatever
    /// capacity they get, on a machine with `cores` cores that also runs
    /// `outside` CPU-bound threads of other programs, all scheduled fairly.
    fn simulate(cores: u32, outside: u32, steps: usize) -> Vec<u32> {
        let mut capacity = 1;
        let mut history = Vec::new();
        for _ in 0..steps {
            let held = capacity;
            let runnable = held + outside;
            let idle_cores = f64::from(cores.saturating_sub(runnable));
            let cpu_wait = f64::from(runnable.saturating_sub(cores)) / f64::from(runnable);
            capacity = next_capacity(
                capacity,
                &idle(idle_cores),
                Some(cpu_wait),
                demand(held, 64),
            )
            .threads;
            history.push(capacity);
        }
        history
    }

    #[test]
    fn cpu_bound_tests_fill_the_cpu_and_stay() {
        for (cores, outside, expected) in [
            (2, 0, 2),
            (3, 0, 3),
            (4, 0, 4),
            (14, 0, 14),
            (64, 0, 64),
            (14, 4, 10),
            (14, 14, 1),
            (64, 100, 1),
        ] {
            let history = simulate(cores, outside, 200);
            assert!(
                history[100..].iter().all(|&capacity| capacity == expected),
                "{cores} cores, {outside} outside threads: expected a steady {expected}, \
                 history {history:?}"
            );
        }
    }

    fn claims<'a>(list: &'a [(&'a str, u32)]) -> Vec<Claim<'a>> {
        list.iter()
            .map(|(key, wanted)| Claim {
                key,
                wanted: *wanted,
            })
            .collect()
    }

    fn shares(capacity: u32, list: &[(&str, u32)], rotation: u64) -> Vec<u32> {
        fair_shares(capacity, &claims(list), rotation)
    }

    /// A case name, the capacity, the claims, the rotation, and the expected
    /// shares.
    type FairShareCase<'a> = (&'a str, u32, &'a [(&'a str, u32)], u64, &'a [u32]);

    #[test]
    fn fair_share_cases() {
        let equal = [("a", 14), ("b", 14), ("c", 14)];
        let cases: [FairShareCase<'_>; 9] = [
            ("equal runs split evenly", 12, &equal, 0, &[4, 4, 4]),
            (
                "a small claim gets what it wants, and the others split the rest",
                14,
                &[("a", 14), ("b", 2), ("c", 14)],
                0,
                &[6, 2, 6],
            ),
            (
                "the remainder can meet a claim in full",
                42,
                &[("a", 12), ("b", 7), ("c", 12), ("d", 12)],
                0,
                &[12, 7, 12, 11],
            ),
            (
                "everybody fits",
                14,
                &[("a", 3), ("b", 2), ("c", 4)],
                0,
                &[3, 2, 4],
            ),
            (
                "an idle run gets nothing",
                10,
                &[("a", 14), ("b", 0)],
                0,
                &[10, 0],
            ),
            (
                "the remainder goes to b at rotation 1",
                13,
                &equal,
                1,
                &[4, 5, 4],
            ),
            ("the rotation wraps around", 13, &equal, 3, &[5, 4, 4]),
            ("every run gets at least one", 2, &equal, 0, &[1, 1, 1]),
            (
                "a run gets one even with no capacity",
                0,
                &[("a", 14)],
                0,
                &[1],
            ),
        ];
        for (case, capacity, list, rotation, expected) in cases {
            assert_eq!(shares(capacity, list, rotation), expected, "{case}");
        }
    }

    /// The invariants of max-min fairness, for arbitrary claims.
    #[proptest]
    fn fair_share_invariants(
        #[strategy(0u32..80)] capacity: u32,
        #[strategy(vec(0u32..32, 1..8))] wanted: Vec<u32>,
        rotation: u64,
    ) {
        let keys: Vec<String> = (0..wanted.len()).map(|i| format!("run-{i}")).collect();
        let list: Vec<(&str, u32)> = keys
            .iter()
            .map(String::as_str)
            .zip(wanted.iter().copied())
            .collect();
        let shares = shares(capacity, &list, rotation);

        let active = u32::try_from(wanted.iter().filter(|&&wanted| wanted > 0).count()).unwrap();
        let total_wanted: u32 = wanted.iter().sum();
        let total: u32 = shares.iter().sum();
        prop_assert_eq!(
            total,
            capacity.min(total_wanted).max(active),
            "the shares ({:?}) use all of the capacity that the runs want, and \
             exceed it only for the floor",
            shares
        );

        for (&wanted, &share) in wanted.iter().zip(&shares) {
            if wanted == 0 {
                prop_assert_eq!(share, 0, "an idle run gets nothing");
            } else {
                prop_assert!(
                    (1..=wanted).contains(&share),
                    "a share ({share}) is at least one and at most what the run wants ({wanted})"
                );
            }
        }

        // Runs that get less than they want share equally, up to the
        // remainder. A run that gets all it wants gets at most one more than
        // they do: one more only if its claim was met by the remainder.
        let short: Vec<u32> = wanted
            .iter()
            .zip(&shares)
            .filter(|&(&wanted, &share)| wanted > share)
            .map(|(_, &share)| share)
            .collect();
        if let (Some(&min), Some(&max)) = (short.iter().min(), short.iter().max()) {
            prop_assert!(
                max - min <= 1,
                "the shares of runs that want more ({short:?}) differ by at most one"
            );
            for (&wanted, &share) in wanted.iter().zip(&shares) {
                if wanted > 0 && wanted == share {
                    prop_assert!(
                        share <= min + 1,
                        "a satisfied run ({share}) gets at most one more than a run \
                         that wants more ({min})"
                    );
                }
            }
        }
    }
}
