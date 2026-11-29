// Copyright (c) The nextest Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Windows signals: CPU time from `GetSystemTimes`, and available physical
//! memory from `GlobalMemoryStatusEx`.
//!
//! Windows has no cheap cumulative stall counter. Available physical memory is
//! a level, not a rate, so it is read as of the newer sample.
//!
//! `GetSystemTimes` describes every CPU of the machine. When nextest may use
//! fewer (an affinity mask that does not cover the whole machine, or more than
//! one processor group, which the core count from `available_parallelism`
//! does not span), the machine's load says little about the CPUs nextest may
//! use, so no counters are read, as on Linux. A CPU rate limit of a job object
//! is not detected.
//!
//! Available physical memory is the machine's too, so the memory limit of a
//! job object or container is not seen.

use super::Counters;
use std::{mem, sync::OnceLock, thread};
use tracing::debug;
use windows_sys::Win32::{
    Foundation::FILETIME,
    System::{
        SystemInformation::{GlobalMemoryStatusEx, MEMORYSTATUSEX},
        Threading::{
            ALL_PROCESSOR_GROUPS, GetActiveProcessorCount, GetCurrentProcess,
            GetProcessAffinityMask, GetSystemTimes,
        },
    },
};

fn filetime_to_u64(time: FILETIME) -> u64 {
    (u64::from(time.dwHighDateTime) << 32) | u64::from(time.dwLowDateTime)
}

/// The machine's signals are usable unless nextest may use fewer CPUs than
/// the machine has.
pub(super) fn supported() -> bool {
    static SUPPORTED: OnceLock<bool> = OnceLock::new();
    *SUPPORTED.get_or_init(|| {
        let available = thread::available_parallelism().map_or(0, |n| n.get());
        let available = affinity_mask().map_or(available, |mask| {
            (mask.count_ones() as usize).min(available)
        });
        // SAFETY: GetActiveProcessorCount has no preconditions.
        let machine = unsafe { GetActiveProcessorCount(ALL_PROCESSOR_GROUPS) } as usize;
        if available < machine {
            debug!(
                "nextest may use {available} of the machine's {machine} CPUs: \
                 load-aware scheduling does not adapt to load"
            );
            return false;
        }
        true
    })
}

/// The affinity mask of this process, or `None` if it cannot be read. The mask
/// of a process with threads in more than one processor group is empty.
fn affinity_mask() -> Option<usize> {
    let (mut process, mut system) = (0, 0);
    // SAFETY: the pseudo handle of the current process is always valid, and
    // the pointers are valid for writes of a usize each.
    let ok = unsafe { GetProcessAffinityMask(GetCurrentProcess(), &mut process, &mut system) };
    (ok != 0).then_some(process)
}

pub(super) fn read(at_ms: u64) -> Option<Counters> {
    let mut idle = FILETIME {
        dwLowDateTime: 0,
        dwHighDateTime: 0,
    };
    let mut kernel = idle;
    let mut user = idle;
    // SAFETY: the three pointers are valid for writes of a FILETIME each.
    let ok = unsafe { GetSystemTimes(&mut idle, &mut kernel, &mut user) };
    if ok == 0 {
        return None;
    }
    // Kernel time includes idle time.
    let cpu_idle = filetime_to_u64(idle);
    let cpu_total = filetime_to_u64(kernel).wrapping_add(filetime_to_u64(user));

    // SAFETY: MEMORYSTATUSEX is plain data. GlobalMemoryStatusEx requires
    // dwLength to be set to the size of the structure.
    let available_permille = unsafe {
        let mut status: MEMORYSTATUSEX = mem::zeroed();
        status.dwLength = size_of::<MEMORYSTATUSEX>() as u32;
        (GlobalMemoryStatusEx(&mut status) != 0 && status.ullTotalPhys > 0).then(|| {
            // Bounded by 1000, since available memory cannot exceed the total.
            (u128::from(status.ullAvailPhys) * 1000 / u128::from(status.ullTotalPhys)) as u32
        })
    };

    Some(Counters {
        at_ms,
        cpu_idle,
        cpu_total,
        cpu_counter_bits: 64,
        available_permille,
        ..Counters::default()
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows_sys::Win32::System::Threading::SetProcessAffinityMask;

    #[test]
    fn a_process_that_may_use_fewer_cpus_has_no_signals() {
        let (mut process, mut system) = (0, 0);
        // SAFETY: as in affinity_cpus.
        let ok = unsafe { GetProcessAffinityMask(GetCurrentProcess(), &mut process, &mut system) };
        assert_ne!(ok, 0, "read the affinity mask");
        if process.count_ones() < 2 {
            // This machine has a single CPU, or nextest already may not use
            // every CPU.
            return;
        }
        // nextest runs each test in a process of its own, so this restricts
        // this test only.
        //
        // SAFETY: the lowest CPU of the mask is a subset of the mask.
        let ok = unsafe {
            SetProcessAffinityMask(GetCurrentProcess(), process & process.wrapping_neg())
        };
        assert_ne!(ok, 0, "restricted the affinity mask");
        assert!(!supported(), "the machine's load says little about one CPU");
    }
}
