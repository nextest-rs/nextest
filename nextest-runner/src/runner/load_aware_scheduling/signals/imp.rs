// Copyright (c) The nextest Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

use super::os;
use serde::{Deserialize, Serialize};

/// The result of sampling the machine-wide counters.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) enum Sample {
    /// This platform (or this environment, see the Linux module) has no
    /// usable signals.
    Unsupported,
    /// The counters could not be read this time.
    Failed,
    /// The counters.
    Counters(Counters),
}

/// Reads the machine-wide counters.
///
/// `at_ms` is the wall-clock time of the sample in milliseconds since the Unix
/// epoch.
pub(crate) fn read(at_ms: u64) -> Sample {
    if !os::supported() {
        return Sample::Unsupported;
    }
    match os::read(at_ms) {
        Some(counters) => Sample::Counters(counters),
        None => Sample::Failed,
    }
}

/// Swap-ins (pages per second) at which memory pressure is elevated.
const SWAPINS_ELEVATED: f64 = 50.0;

/// Swap-ins (pages per second) at which memory pressure is severe.
const SWAPINS_SEVERE: f64 = 500.0;

/// Compressor decompressions (pages per second) at which memory pressure is
/// elevated (macOS).
const DECOMPRESSIONS_ELEVATED: f64 = 50_000.0;

/// Share of time with some task stalled on memory (Linux PSI `memory some`) at
/// which memory pressure is elevated.
const PSI_MEMORY_SOME_ELEVATED: f64 = 0.05;

/// Share of time with all non-idle tasks stalled on memory (Linux PSI `memory
/// full`) at which memory pressure is severe.
const PSI_MEMORY_FULL_SEVERE: f64 = 0.10;

/// Available physical memory, in permille of the total, below which memory
/// pressure is elevated (Windows).
const AVAILABLE_PERMILLE_ELEVATED: u32 = 100;

/// Available physical memory, in permille of the total, below which memory
/// pressure is severe (Windows).
const AVAILABLE_PERMILLE_SEVERE: u32 = 50;

/// How long macOS may serve host statistics from its cache: the window of its
/// rate limit.
const HOST_STATISTICS_CACHE_MS: u64 = 1_000;

/// Raw machine-wide counters at one point in time.
///
/// Fields a platform does not provide are `None`. Cumulative counters are
/// compared with wrapping arithmetic where the kernel counter is known to wrap.
#[derive(Clone, Copy, Debug, Default, Deserialize, PartialEq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub(crate) struct Counters {
    /// Wall-clock time of the sample, in milliseconds since the Unix epoch.
    pub(crate) at_ms: u64,
    /// Cumulative idle CPU time, in platform units, summed over all CPUs.
    pub(crate) cpu_idle: u64,
    /// Cumulative total CPU time, in the same units as `cpu_idle`.
    pub(crate) cpu_total: u64,
    /// The width of the CPU counters in bits, for wrapping arithmetic.
    pub(crate) cpu_counter_bits: u32,
    /// Cumulative CPU time waiting for I/O, in the units of `cpu_idle`, where
    /// the platform reports it separately (Linux). It is neither in `cpu_idle`
    /// nor in `cpu_total`, because Linux documents that it can decrease: a
    /// decrease is read as no I/O wait, instead of invalidating the interval.
    pub(crate) cpu_iowait: Option<u64>,
    /// Cumulative time with some task stalled on memory, in microseconds
    /// (Linux PSI `memory some total`).
    pub(crate) memory_some_us: Option<u64>,
    /// Cumulative time with all non-idle tasks stalled on memory, in
    /// microseconds (Linux PSI `memory full total`).
    pub(crate) memory_full_us: Option<u64>,
    /// Cumulative pages swapped in.
    pub(crate) swapins: Option<u64>,
    /// Cumulative pages decompressed by the memory compressor (macOS).
    pub(crate) decompressions: Option<u64>,
    /// When `swapins` and `decompressions` were read, if that can be earlier
    /// than `at_ms` (macOS, see [`Counters::baseline_after`]). `None` means
    /// `at_ms`.
    pub(crate) memory_at_ms: Option<u64>,
    /// Available physical memory at the time of the sample, in permille of the
    /// total (Windows).
    pub(crate) available_permille: Option<u32>,
}

/// Memory pressure over a sample interval, ordered from the least to the
/// most pressure.
#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub(crate) enum MemoryPressure {
    /// No sign of pressure.
    Normal,
    /// Some pressure: the capacity stops growing.
    Elevated,
    /// Heavy pressure: the capacity shrinks fast.
    Severe,
}

/// The interpretation of two samples.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct Reading {
    /// Idle CPU over the interval, in cores.
    pub(crate) idle_cores: f64,
    /// Memory pressure over the interval.
    pub(crate) memory: MemoryPressure,
}

/// What two samples say about the interval between them.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) enum Interval {
    /// The interval carries a reading.
    Reading(Reading),
    /// No CPU time was counted yet: keep the older sample and try again later,
    /// over a longer interval. Some kernels advance their CPU counters less
    /// often than the sampling interval, and a zero delta must not be read as
    /// an idle machine.
    TooShort,
    /// The samples cannot be compared (the clock or a counter went backwards,
    /// or the samples come from different kinds of counters): start over from
    /// the newer sample.
    Invalid,
}

impl Counters {
    /// Interprets the interval from `prev` to `self` on a machine with `cores`
    /// logical CPUs.
    pub(crate) fn reading_since(&self, prev: &Self, cores: u32) -> Interval {
        if self.at_ms <= prev.at_ms || self.cpu_counter_bits != prev.cpu_counter_bits {
            return Interval::Invalid;
        }
        let elapsed_us = (self.at_ms - prev.at_ms) as f64 * 1000.0;

        let bits = self.cpu_counter_bits;
        let (Some(total), Some(idle)) = (
            counter_delta(self.cpu_total, prev.cpu_total, bits),
            counter_delta(self.cpu_idle, prev.cpu_idle, bits),
        ) else {
            return Interval::Invalid;
        };
        // A CPU waiting for I/O is free to run a test.
        let iowait = match (self.cpu_iowait, prev.cpu_iowait) {
            (Some(now), Some(before)) => now.saturating_sub(before),
            _ => 0,
        };
        let (idle, total) = (idle.saturating_add(iowait), total.saturating_add(iowait));
        if total == 0 {
            return Interval::TooShort;
        }
        let idle = idle.min(total);
        let idle_cores = idle as f64 / total as f64 * f64::from(cores);

        let share = |now: Option<u64>, before: Option<u64>| -> Option<f64> {
            let delta = now?.checked_sub(before?)?;
            Some((delta as f64 / elapsed_us).clamp(0.0, 1.0))
        };
        let memory_ms = self
            .memory_at()
            .checked_sub(prev.memory_at())
            .filter(|&ms| ms > 0);
        let rate = |now: Option<u64>, before: Option<u64>| -> Option<f64> {
            let delta = now?.checked_sub(before?)?;
            Some(delta as f64 * 1000.0 / memory_ms? as f64)
        };

        let psi_full = share(self.memory_full_us, prev.memory_full_us);
        let psi_some = share(self.memory_some_us, prev.memory_some_us);
        let stalls = if psi_full.is_some() || psi_some.is_some() {
            // PSI measures the stall directly, so swap rates are redundant.
            if psi_full.is_some_and(|full| full >= PSI_MEMORY_FULL_SEVERE) {
                MemoryPressure::Severe
            } else if psi_some.is_some_and(|some| some >= PSI_MEMORY_SOME_ELEVATED) {
                MemoryPressure::Elevated
            } else {
                MemoryPressure::Normal
            }
        } else {
            let swapins = match rate(self.swapins, prev.swapins) {
                Some(swapins) if swapins >= SWAPINS_SEVERE => MemoryPressure::Severe,
                Some(swapins) if swapins >= SWAPINS_ELEVATED => MemoryPressure::Elevated,
                _ => MemoryPressure::Normal,
            };
            let decompressions = match rate(self.decompressions, prev.decompressions) {
                Some(rate) if rate >= DECOMPRESSIONS_ELEVATED => MemoryPressure::Elevated,
                _ => MemoryPressure::Normal,
            };
            swapins.max(decompressions)
        };
        let available = match self.available_permille {
            Some(available) if available < AVAILABLE_PERMILLE_SEVERE => MemoryPressure::Severe,
            Some(available) if available < AVAILABLE_PERMILLE_ELEVATED => MemoryPressure::Elevated,
            _ => MemoryPressure::Normal,
        };
        let memory = stalls.max(available);

        Interval::Reading(Reading { idle_cores, memory })
    }

    /// Whether the VM counters of this sample may be those of `prev`, served
    /// from the kernel's cache (macOS, see the macOS module): they equal those
    /// of `prev`, which read them less than the cache's lifetime ago. Then
    /// the interval says nothing about memory pressure.
    pub(crate) fn memory_may_be_cached(&self, prev: &Self) -> bool {
        self.memory_at_ms.is_some()
            && self.swapins == prev.swapins
            && self.decompressions == prev.decompressions
            && self.memory_at().saturating_sub(prev.memory_at()) < HOST_STATISTICS_CACHE_MS
    }

    /// This sample, as the baseline of the next interval after the interval
    /// from `prev`.
    ///
    /// VM counters that may be cached keep the time that `prev` read them.
    /// Otherwise, the next interval would divide the swap-ins and
    /// decompressions since `prev` by the time since this sample, and
    /// overstate their rates.
    pub(crate) fn baseline_after(self, prev: &Self) -> Self {
        if self.memory_may_be_cached(prev) {
            Self {
                memory_at_ms: Some(prev.memory_at()),
                ..self
            }
        } else {
            self
        }
    }

    fn memory_at(&self) -> u64 {
        self.memory_at_ms.unwrap_or(self.at_ms)
    }
}

/// The increase of a cumulative counter. Counters narrower than 64 bits wrap
/// in the kernel, so their difference is taken modulo their width. A 64-bit
/// counter never wraps in practice, so a decrease means that the counter is
/// not monotonic and gives `None`.
fn counter_delta(now: u64, before: u64, bits: u32) -> Option<u64> {
    if bits >= 64 {
        now.checked_sub(before)
    } else {
        Some(now.wrapping_sub(before) & ((1u64 << bits) - 1))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn reading(interval: Interval) -> Reading {
        match interval {
            Interval::Reading(reading) => reading,
            other => panic!("expected a reading, got {other:?}"),
        }
    }

    fn sample(at_ms: u64, idle: u64, total: u64) -> Counters {
        Counters {
            at_ms,
            cpu_idle: idle,
            cpu_total: total,
            cpu_counter_bits: 64,
            ..Counters::default()
        }
    }

    fn wrapping(counters: Counters) -> Counters {
        Counters {
            cpu_counter_bits: 32,
            ..counters
        }
    }

    fn iowait(iowait: u64, counters: Counters) -> Counters {
        Counters {
            cpu_iowait: Some(iowait),
            ..counters
        }
    }

    #[test]
    fn idle_cores() {
        let cases = [
            (
                "250 idle ticks of 500 on 8 cores",
                sample(1_000, 500, 500),
                sample(1_100, 750, 1_000),
                8,
                4.0,
            ),
            (
                "500 I/O wait ticks of 1,000 count as idle",
                iowait(100, sample(1_000, 500, 1_000)),
                iowait(600, sample(1_100, 500, 1_500)),
                8,
                4.0,
            ),
            (
                "decreasing I/O wait is read as none: 250 idle ticks of 500",
                iowait(100, sample(1_000, 500, 1_000)),
                iowait(50, sample(1_100, 750, 1_500)),
                8,
                4.0,
            ),
            (
                "32-bit counters wrap: 20 idle ticks of 40 on 4 cores",
                wrapping(sample(
                    1_000,
                    u64::from(u32::MAX) - 9,
                    u64::from(u32::MAX) - 19,
                )),
                wrapping(sample(1_200, 10, 20)),
                4,
                2.0,
            ),
        ];
        for (case, prev, now, cores, expected) in cases {
            let reading = reading(now.reading_since(&prev, cores));
            assert_eq!(reading.idle_cores, expected, "{case}");
            assert_eq!(reading.memory, MemoryPressure::Normal, "{case}");
        }
    }

    #[test]
    fn an_interval_without_information_gives_no_reading() {
        let prev = sample(1_000, 500, 500);
        let cases = [
            ("no ticks", sample(1_100, 500, 500), Interval::TooShort),
            ("no time", sample(1_000, 600, 700), Interval::Invalid),
            ("clock went back", sample(900, 600, 700), Interval::Invalid),
            (
                "64-bit idle went back",
                sample(1_100, 400, 700),
                Interval::Invalid,
            ),
            (
                "64-bit total went back",
                sample(1_100, 600, 400),
                Interval::Invalid,
            ),
            (
                "different counter widths",
                wrapping(sample(1_100, 600, 700)),
                Interval::Invalid,
            ),
        ];
        for (case, now, expected) in cases {
            assert_eq!(now.reading_since(&prev, 8), expected, "{case}");
        }
    }

    #[test]
    fn memory_pressure() {
        // Swap-ins and decompressions over a 2 s interval, so rates are half
        // the deltas.
        let rates = |swapins: u64, decompressions: u64| Counters {
            swapins: Some(swapins),
            decompressions: Some(decompressions),
            ..sample(0, 0, 0)
        };
        let swap_prev = rates(1_000, 0);
        let swap_at = |swapins: u64, decompressions: u64| Counters {
            at_ms: 2_000,
            cpu_idle: 10,
            cpu_total: 100,
            ..rates(swapins, decompressions)
        };
        // PSI over a 1 s interval, or 1,000,000 us. Swap-ins are ignored when
        // PSI is present.
        let psi = |some: u64, full: u64, swapins: u64| Counters {
            memory_some_us: Some(some),
            memory_full_us: Some(full),
            swapins: Some(swapins),
            ..sample(0, 0, 0)
        };
        let psi_prev = psi(0, 0, 0);
        let psi_at = |some: u64, full: u64| Counters {
            at_ms: 1_000,
            cpu_idle: 10,
            cpu_total: 100,
            ..psi(some, full, 1_000_000)
        };
        let available_at = |available: u32| Counters {
            available_permille: Some(available),
            ..sample(1_000, 10, 100)
        };
        let none = sample(0, 0, 0);

        let cases = [
            (
                "49 swap-ins per second",
                swap_prev,
                swap_at(1_098, 0),
                MemoryPressure::Normal,
            ),
            (
                "50 swap-ins per second",
                swap_prev,
                swap_at(1_100, 0),
                MemoryPressure::Elevated,
            ),
            (
                "500 swap-ins per second",
                swap_prev,
                swap_at(2_000, 0),
                MemoryPressure::Severe,
            ),
            (
                "50,000 decompressions per second",
                swap_prev,
                swap_at(1_000, 100_000),
                MemoryPressure::Elevated,
            ),
            (
                "the most severe signal wins",
                swap_prev,
                swap_at(2_000, 100_000),
                MemoryPressure::Severe,
            ),
            (
                "PSI some below the threshold, despite swap-ins",
                psi_prev,
                psi_at(10_000, 0),
                MemoryPressure::Normal,
            ),
            (
                "PSI some at 5%",
                psi_prev,
                psi_at(50_000, 0),
                MemoryPressure::Elevated,
            ),
            (
                "PSI full at 10%",
                psi_prev,
                psi_at(200_000, 100_000),
                MemoryPressure::Severe,
            ),
            (
                "30% available",
                none,
                available_at(300),
                MemoryPressure::Normal,
            ),
            (
                "9.9% available",
                none,
                available_at(99),
                MemoryPressure::Elevated,
            ),
            (
                "4.9% available",
                none,
                available_at(49),
                MemoryPressure::Severe,
            ),
        ];
        for (case, prev, now, expected) in cases {
            assert_eq!(
                reading(now.reading_since(&prev, 1)).memory,
                expected,
                "{case}"
            );
        }
    }

    #[test]
    fn only_vm_counters_that_may_be_cached_keep_their_time() {
        let macos = |at_ms: u64, swapins: u64| Counters {
            swapins: Some(swapins),
            decompressions: Some(0),
            memory_at_ms: Some(at_ms),
            ..sample(at_ms, 0, at_ms)
        };
        let cases = [
            (
                "unchanged within the cache's lifetime",
                macos(1_000, 5),
                macos(1_250, 5),
                Some(1_000),
            ),
            ("changed", macos(1_000, 5), macos(1_250, 6), Some(1_250)),
            (
                "unchanged for longer than the cache's lifetime",
                macos(1_000, 5),
                macos(2_000, 5),
                Some(2_000),
            ),
            (
                "read when the CPU was (Linux)",
                Counters {
                    memory_at_ms: None,
                    ..macos(1_000, 5)
                },
                Counters {
                    memory_at_ms: None,
                    ..macos(1_250, 5)
                },
                None,
            ),
        ];
        for (case, prev, now, expected) in cases {
            assert_eq!(now.baseline_after(&prev).memory_at_ms, expected, "{case}");
        }
    }

    #[test]
    fn this_platform_reads_counters_if_supported() {
        if cfg!(target_os = "macos") {
            assert!(os::supported(), "macOS always has signals");
        }
        let sample = read(1);
        if !os::supported() {
            assert_eq!(sample, Sample::Unsupported);
            return;
        }
        let Sample::Counters(counters) = sample else {
            panic!("expected counters, got {sample:?}");
        };
        assert!(counters.cpu_total > 0, "{counters:?}");
        assert!(counters.cpu_idle <= counters.cpu_total || counters.cpu_counter_bits < 64);
    }
}
