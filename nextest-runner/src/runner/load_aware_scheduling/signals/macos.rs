// Copyright (c) The nextest Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! macOS signals: CPU ticks from `host_statistics(HOST_CPU_LOAD_INFO)`,
//! swap-ins and compressor decompressions from
//! `host_statistics64(HOST_VM_INFO64)`, and the runnable and CPU time of test
//! processes from `proc_pid_rusage`.
//!
//! macOS compresses memory before it swaps, so decompressions are the first
//! sign of pressure and swap-ins the stronger one. The kernel's own pressure
//! level is not used: it changes late and in coarse steps.
//!
//! The kernel rate-limits `host_statistics` and `host_statistics64` for
//! processes that are not part of the OS, and serves the others from a cache.
//! So the CPU ticks and the VM counters of one sample can each be stale,
//! independently. Stale CPU ticks look like an interval without ticks, which
//! is retried. Stale VM counters are recognized when they are taken as the
//! baseline of the next interval ([`Counters::baseline_after`]).

use super::{
    Counters,
    wait::{Observation, ThreadTimes},
};
use std::{mem, sync::OnceLock};

// The libc crate deprecates its Mach bindings in favor of the mach2 crate.
// These two calls do not justify a new dependency.
#[expect(deprecated)]
fn host() -> libc::mach_port_t {
    // Each call to mach_host_self adds a reference to the port, so look it up
    // once.
    static HOST: OnceLock<libc::mach_port_t> = OnceLock::new();
    // SAFETY: mach_host_self has no preconditions.
    *HOST.get_or_init(|| unsafe { libc::mach_host_self() })
}

pub(super) fn supported() -> bool {
    true
}

pub(super) fn read(at_ms: u64) -> Option<Counters> {
    let host = host();

    // SAFETY: host_cpu_load_info is plain data, and the count passed in is its
    // size in integer_t units, as host_statistics requires.
    let cpu = unsafe {
        let mut info: libc::host_cpu_load_info = mem::zeroed();
        let mut count = libc::HOST_CPU_LOAD_INFO_COUNT;
        let ret = libc::host_statistics(
            host,
            libc::HOST_CPU_LOAD_INFO,
            (&raw mut info).cast(),
            &mut count,
        );
        (ret == libc::KERN_SUCCESS).then_some(info)?
    };

    // SAFETY: as above, for vm_statistics64 and host_statistics64.
    let vm = unsafe {
        let mut info: libc::vm_statistics64 = mem::zeroed();
        let mut count = libc::HOST_VM_INFO64_COUNT;
        let ret = libc::host_statistics64(
            host,
            libc::HOST_VM_INFO64,
            (&raw mut info).cast(),
            &mut count,
        );
        (ret == libc::KERN_SUCCESS).then_some(info)?
    };

    // The tick counters are 32-bit in the kernel and wrap, so their sum is
    // taken with 32-bit wrapping too.
    let ticks = cpu.cpu_ticks;
    let total = ticks.iter().fold(0u32, |acc, t| acc.wrapping_add(*t));
    Some(Counters {
        at_ms,
        cpu_idle: u64::from(ticks[libc::CPU_STATE_IDLE as usize]),
        cpu_total: u64::from(total),
        cpu_counter_bits: 32,
        swapins: Some(vm.swapins),
        decompressions: Some(vm.decompressions),
        memory_at_ms: Some(at_ms),
        ..Counters::default()
    })
}

/// A test process: its process ID, and when it started, which tells it apart
/// from a later process that reuses the ID.
#[derive(Debug)]
pub(super) struct Process {
    pid: libc::pid_t,
    start_abstime: u64,
}

impl Process {
    pub(super) fn open(pid: u32) -> Option<Self> {
        let pid = libc::pid_t::try_from(pid).ok()?;
        let usage = rusage(pid)?;
        Some(Self {
            pid,
            start_abstime: usage.ri_proc_start_abstime,
        })
    }
}

/// Observes test processes. Each observation is a single system call, which
/// needs no privileges for processes of the same user.
#[derive(Debug, Default)]
pub(super) struct Observer;

impl Observer {
    pub(super) fn refresh(&mut self) {}

    /// The runnable time (`ri_runnable_time`, which includes running) and the
    /// CPU time of the process as a whole, including its threads that exited.
    pub(super) fn observe(&self, process: &Process) -> Option<Observation> {
        let usage = rusage(process.pid)?;
        if usage.ri_proc_start_abstime != process.start_abstime {
            return None;
        }
        let running = usage.ri_user_time.saturating_add(usage.ri_system_time);
        Some(Observation::Times(vec![ThreadTimes {
            id: 0,
            runnable_ns: mach_to_ns(usage.ri_runnable_time),
            running_ns: mach_to_ns(running),
        }]))
    }
}

fn rusage(pid: libc::pid_t) -> Option<libc::rusage_info_v4> {
    // SAFETY: rusage_info_v4 is plain data, and is the structure that the
    // RUSAGE_INFO_V4 flavor fills in.
    unsafe {
        let mut usage: libc::rusage_info_v4 = mem::zeroed();
        let ret = libc::proc_pid_rusage(pid, libc::RUSAGE_INFO_V4, (&raw mut usage).cast());
        (ret == 0).then_some(usage)
    }
}

/// Converts Mach absolute time units, in which `proc_pid_rusage` reports
/// times, to nanoseconds.
#[expect(deprecated)]
fn mach_to_ns(time: u64) -> u64 {
    static TIMEBASE: OnceLock<(u64, u64)> = OnceLock::new();
    let (numer, denom) = *TIMEBASE.get_or_init(|| {
        let mut info = libc::mach_timebase_info { numer: 0, denom: 0 };
        // SAFETY: the pointer is valid for writes of a mach_timebase_info.
        let ret = unsafe { libc::mach_timebase_info(&mut info) };
        if ret == libc::KERN_SUCCESS && info.numer > 0 && info.denom > 0 {
            (u64::from(info.numer), u64::from(info.denom))
        } else {
            // This does not fail in practice. Intel Macs count in
            // nanoseconds.
            (1, 1)
        }
    });
    // The product of a time and a timebase numerator fits in 128 bits.
    (u128::from(time) * u128::from(numer) / u128::from(denom)) as u64
}
