// Copyright (c) The nextest Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Linux signals: `/proc/stat` for CPU time, pressure stall information (PSI,
//! Linux 4.20 and later) for memory pressure, and the scheduler statistics of
//! the threads of test processes (`/proc/<pid>/task/<tid>/schedstat`). Without
//! PSI (disabled in the kernel, or not mounted), swap-ins from `/proc/vmstat`
//! stand in for memory pressure.
//!
//! These files describe the whole host, not the cgroup or CPU set nextest runs
//! in. When nextest may use fewer CPUs than the host has, no counters are
//! read. A container's memory limit is not seen either: every run that shares
//! a ledger must read the same counters, which only the host's are.

use super::{
    Counters,
    linux_text::{count_cpus, parse_proc_stat, parse_psi, parse_schedstat, parse_vmstat},
    wait::{Observation, ThreadTimes},
};
use std::{
    fs::{self, File},
    os::fd::AsRawFd,
    sync::OnceLock,
    thread,
};
use tracing::debug;

/// The host's signals are usable if `/proc/stat` can be read, and nextest may
/// use every CPU of the host.
pub(super) fn supported() -> bool {
    static SUPPORTED: OnceLock<bool> = OnceLock::new();
    *SUPPORTED.get_or_init(|| {
        let available = thread::available_parallelism().map_or(0, |n| n.get());
        let reason = match fs::read_to_string("/proc/stat") {
            Ok(stat) if parse_proc_stat(&stat).is_none() => {
                "`/proc/stat` has no aggregate CPU line".to_owned()
            }
            Ok(stat) => {
                let host = count_cpus(&stat);
                if available >= host {
                    return true;
                }
                format!("nextest may use {available} of the host's {host} CPUs")
            }
            Err(error) => format!("failed to read `/proc/stat`: {error}"),
        };
        debug!("{reason}: load-aware scheduling does not adapt to load");
        false
    })
}

pub(super) fn read(at_ms: u64) -> Option<Counters> {
    let stat = fs::read_to_string("/proc/stat").ok()?;
    let (cpu_idle, cpu_iowait, cpu_total) = parse_proc_stat(&stat)?;
    let memory_psi = fs::read_to_string("/proc/pressure/memory")
        .map(|text| parse_psi(&text))
        .unwrap_or_default();
    let swapins = if memory_psi.some_us.is_none() {
        fs::read_to_string("/proc/vmstat")
            .ok()
            .and_then(|text| parse_vmstat(&text, "pswpin"))
    } else {
        None
    };
    Some(Counters {
        at_ms,
        cpu_idle,
        cpu_total,
        cpu_counter_bits: 64,
        cpu_iowait: Some(cpu_iowait),
        memory_some_us: memory_psi.some_us,
        memory_full_us: memory_psi.full_us,
        swapins,
        ..Counters::default()
    })
}

/// A test process: its `/proc/<pid>` directory, opened before the process was
/// reaped. Once the process is gone, nothing can be read through it, even if
/// another process reuses the process ID.
#[derive(Debug)]
pub(super) struct Process {
    dir: File,
}

impl Process {
    pub(super) fn open(pid: u32) -> Option<Self> {
        File::open(format!("/proc/{pid}"))
            .ok()
            .map(|dir| Self { dir })
    }
}

/// Observes test processes, by reading a file per thread. The files are
/// readable by the same user.
#[derive(Debug, Default)]
pub(super) struct Observer;

impl Observer {
    pub(super) fn refresh(&mut self) {}

    /// The time on a CPU and waiting on a run queue of each thread of the
    /// process. These are counted per thread only: the times of threads that
    /// exited are lost, so they are compared thread by thread. A kernel without
    /// `CONFIG_SCHED_INFO` has no such files, or reports zeros: either way,
    /// nothing counts as runnable, and the run reports no wait.
    pub(super) fn observe(&self, process: &Process) -> Option<Observation> {
        // The directory is reached through the open descriptor, so that it is
        // this process's.
        let task = format!("/proc/self/fd/{}/task", process.dir.as_raw_fd());
        let mut threads: Vec<_> = fs::read_dir(&task)
            .ok()?
            .filter_map(|entry| {
                let entry = entry.ok()?;
                let id = entry.file_name().to_str()?.parse().ok()?;
                // A thread that exited meanwhile is skipped.
                let text = fs::read_to_string(entry.path().join("schedstat")).ok()?;
                let (running_ns, waiting_ns) = parse_schedstat(&text)?;
                Some(ThreadTimes {
                    id,
                    runnable_ns: running_ns.saturating_add(waiting_ns),
                    running_ns,
                })
            })
            .collect();
        threads.sort_unstable_by_key(|thread| thread.id);
        Some(Observation::Times(threads))
    }
}
