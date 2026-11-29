// Copyright (c) The nextest Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! macOS signals: CPU ticks from `host_statistics(HOST_CPU_LOAD_INFO)`, and
//! swap-ins and compressor decompressions from
//! `host_statistics64(HOST_VM_INFO64)`.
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

use super::Counters;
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
