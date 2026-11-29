// Copyright (c) The nextest Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! The decisions of load-aware scheduling, as pure functions.
//!
//! * [`next_capacity`] moves the machine-wide capacity (the number of test
//!   threads that all participating runs together may use) in response to one
//!   reading of the machine's CPU and memory state.
//! * [`fair_shares`] divides that capacity between the participating runs.
//!
//! Both are evaluated by whichever run holds the ledger lock, so they must
//! give the same answer in every process for the same inputs.

use super::signals::{MemoryPressure, Reading};
use serde::{Deserialize, Serialize};

/// Below this many idle cores, the CPU is full.
const IDLE_CORES_LOW: f64 = 0.5;

/// At or above this many idle cores, the capacity may grow: one more
/// single-threaded test fits.
const IDLE_CORES_HIGH: f64 = 1.0;

/// The combined demand of all live runs, in test threads.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(super) struct TotalDemand {
    /// Threads held by running tests.
    pub(super) held: u32,
    /// Threads held plus threads wanted by tests waiting for admission.
    pub(super) wanted: u32,
    /// Whether some run has tests running and its next test does not fit its
    /// share of the current capacity. Weights above one may never add up to
    /// the capacity exactly, so this, too, means the capacity is in use.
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
/// [_The capacity_]: https://nexte.st/docs/design/architecture/load-aware-scheduling/#the-capacity
pub(super) fn next_capacity(current: u32, reading: &Reading, demand: TotalDemand) -> Decision {
    let idle_core = reading.idle_cores >= IDLE_CORES_HIGH;
    let oversubscribed = reading.idle_cores < IDLE_CORES_LOW;
    let draining = demand.held > current;
    let filled = demand.held >= current || demand.blocked;
    let memory = Some(HoldBack::MemoryPressure);
    let cpu = Some(HoldBack::CpuSaturated);

    let (next, hold_back) = match reading.memory {
        MemoryPressure::Severe if draining => (current, memory),
        _ if draining && oversubscribed => (current, cpu),
        MemoryPressure::Severe => (current / 2, memory),
        _ if oversubscribed => (current.saturating_sub((current / 8).max(1)), cpu),
        MemoryPressure::Elevated => (current, memory),
        MemoryPressure::Normal if idle_core && filled && demand.wanted > current => {
            // Truncation is intended: grow by whole threads.
            let step = (reading.idle_cores / 2.0) as u32;
            (current.saturating_add(step.max(1)), None)
        }
        MemoryPressure::Normal if idle_core => (current, None),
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
            wanted,
            blocked: false,
        }
    }

    /// A case name, the current capacity, the reading, the demand, and the
    /// expected decision.
    type CapacityCase<'a> = (&'a str, u32, Reading, TotalDemand, u32, Option<HoldBack>);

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
                demand(4, 100),
                7,
                None,
            ),
            (
                "grows by at least one with barely enough idle cores",
                4,
                idle(1.0),
                demand(4, 100),
                5,
                None,
            ),
            (
                "capped at what the runs want",
                4,
                idle(12.0),
                demand(4, 6),
                6,
                None,
            ),
            (
                "no growth without unmet demand",
                4,
                idle(12.0),
                demand(4, 4),
                4,
                None,
            ),
            (
                "unused capacity is given back",
                20,
                idle(12.0),
                demand(20, 3),
                3,
                None,
            ),
            (
                "never drops below one",
                20,
                idle(12.0),
                demand(20, 0),
                1,
                None,
            ),
            // An almost full CPU.
            ("almost full: holds", 9, idle(0.7), demand(9, 100), 9, cpu),
            (
                "almost full, without unmet demand: not held back",
                9,
                idle(0.7),
                demand(9, 9),
                9,
                None,
            ),
            // A full CPU.
            (
                "full: shrinks by an eighth",
                16,
                idle(0.2),
                demand(16, 100),
                14,
                cpu,
            ),
            (
                "shrinks by at least one",
                8,
                idle(0.2),
                demand(8, 100),
                7,
                cpu,
            ),
            (
                "shrinks by one from a small capacity",
                3,
                idle(0.2),
                demand(3, 100),
                2,
                cpu,
            ),
            (
                "does not drop below one",
                1,
                idle(0.2),
                demand(1, 100),
                1,
                cpu,
            ),
            // Memory pressure.
            (
                "elevated memory pressure holds",
                16,
                reading(8.0, Elevated),
                demand(16, 100),
                16,
                memory,
            ),
            (
                "elevated memory pressure without unmet demand: not held back",
                4,
                reading(8.0, Elevated),
                demand(4, 4),
                4,
                None,
            ),
            (
                "severe memory pressure halves",
                16,
                reading(8.0, Severe),
                demand(16, 100),
                8,
                memory,
            ),
            (
                "severe memory pressure does not drop below one",
                1,
                reading(8.0, Severe),
                demand(1, 100),
                1,
                memory,
            ),
            (
                "a full CPU still shrinks under elevated memory pressure",
                16,
                reading(0.1, Elevated),
                demand(16, 100),
                14,
                cpu,
            ),
            // Waiting for the last decision to take effect.
            (
                "full while the runs still hold more than the capacity: holds",
                8,
                idle(0.1),
                demand(10, 100),
                8,
                cpu,
            ),
            (
                "severe memory pressure while the runs still hold more than the capacity: holds",
                8,
                reading(4.0, Severe),
                demand(10, 100),
                8,
                memory,
            ),
            (
                "tests admitted under the last growth have not started yet: holds",
                8,
                idle(6.0),
                demand(5, 100),
                8,
                None,
            ),
            ("filled: grows", 8, idle(6.0), demand(8, 100), 11, None),
            (
                "weights that cannot fill the capacity exactly still count as filled",
                8,
                idle(6.0),
                blocked,
                11,
                None,
            ),
        ];
        for &(case, current, reading, demand, threads, hold_back) in cases {
            assert_eq!(
                next_capacity(current, &reading, demand),
                Decision { threads, hold_back },
                "{case}"
            );
        }
    }

    /// Simulates runs of single-threaded CPU-bound tests that fill whatever
    /// capacity they get, on a machine with `cores` cores and nothing else to
    /// run.
    fn simulate(cores: u32, steps: usize) -> Vec<u32> {
        let mut capacity = 1;
        let mut history = Vec::new();
        for _ in 0..steps {
            let held = capacity;
            let idle_cores = f64::from(cores.saturating_sub(held));
            capacity = next_capacity(capacity, &idle(idle_cores), demand(held, 64)).threads;
            history.push(capacity);
        }
        history
    }

    #[test]
    fn cpu_bound_tests_use_small_and_large_machines() {
        for cores in [2, 3, 4, 14, 64] {
            let history = simulate(cores, 200);
            let steady = &history[100..];
            let min = *steady.iter().min().unwrap();
            let max = *steady.iter().max().unwrap();
            // A full CPU shrinks the capacity by an eighth, and idle cores
            // grow it back.
            assert!(
                min + (cores / 8).max(1) >= cores && max <= cores,
                "{cores} cores: steady state between {min} and {max}, history {history:?}"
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
