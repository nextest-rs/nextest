// Copyright (c) The nextest Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Windows signals: CPU time from `GetSystemTimes`, available physical
//! memory from `GlobalMemoryStatusEx`, and the states of the threads of test
//! processes from `NtQuerySystemInformation(SystemProcessInformation)`.
//!
//! Windows has no cheap cumulative stall counter. Available physical memory
//! and thread states are levels, read as of each sample. The thread states
//! come from `SystemProcessInformation`, which is what Task Manager reads and
//! needs no privileges, unlike the event tracing that counts how long a thread
//! waited for a CPU.
//!
//! `GetSystemTimes` describes every CPU of the machine. When nextest may use
//! fewer (an affinity mask that does not cover them all, or more than one
//! processor group), no counters are read, as on Linux. A CPU rate limit or
//! memory limit of a job object is not seen.

use super::{Counters, wait::Observation};
use std::{
    collections::HashMap,
    mem,
    os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle},
    slice,
    sync::OnceLock,
    thread,
};
use tracing::debug;
use windows_sys::{
    Wdk::System::SystemInformation::{NtQuerySystemInformation, SystemProcessInformation},
    Win32::{
        Foundation::{FILETIME, STATUS_INFO_LENGTH_MISMATCH, WAIT_OBJECT_0},
        System::{
            SystemInformation::{GlobalMemoryStatusEx, MEMORYSTATUSEX},
            Threading::{
                ALL_PROCESSOR_GROUPS, GetActiveProcessorCount, GetCurrentProcess,
                GetProcessAffinityMask, GetSystemTimes, OpenProcess,
                PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_SYNCHRONIZE, WaitForSingleObject,
            },
            WindowsProgramming::{SYSTEM_PROCESS_INFORMATION, SYSTEM_THREAD_INFORMATION},
        },
    },
};

/// The `KTHREAD_STATE` of a running thread.
const THREAD_RUNNING: u32 = 2;

/// The `KTHREAD_STATE`s of a thread that is ready to run but is not running:
/// `Ready`, `Standby` (picked to run next on a processor), and
/// `DeferredReady`.
const THREAD_READY: [u32; 3] = [1, 3, 7];

/// The number of attempts to take a snapshot of the processes, which fails
/// if they outgrow the buffer between asking for its size and filling it.
const SNAPSHOT_ATTEMPTS: usize = 4;

/// Room for processes and threads that start between asking for the size of
/// a snapshot and taking it, in bytes.
const SNAPSHOT_SLACK: usize = 64 * 1024;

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

/// A test process: its process ID, and a handle to it, which keeps the ID from
/// being reused while the process is tracked, and tells whether it exited.
#[derive(Debug)]
pub(super) struct Process {
    pid: u32,
    handle: OwnedHandle,
}

impl Process {
    pub(super) fn open(pid: u32) -> Option<Self> {
        // SAFETY: OpenProcess has no preconditions, and returns null if it
        // fails.
        let handle = unsafe {
            OpenProcess(
                PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_SYNCHRONIZE,
                0,
                pid,
            )
        };
        if handle.is_null() {
            return None;
        }
        // SAFETY: the handle was just opened, and nothing else owns it.
        let handle = unsafe { OwnedHandle::from_raw_handle(handle) };
        Some(Self { pid, handle })
    }

    /// Whether the process exited.
    fn has_exited(&self) -> bool {
        // SAFETY: the handle is open, and has the SYNCHRONIZE access right.
        unsafe { WaitForSingleObject(self.handle.as_raw_handle(), 0) == WAIT_OBJECT_0 }
    }
}

/// Observes test processes through a snapshot of all processes on the
/// machine, taken once per sample.
#[derive(Debug, Default)]
pub(super) struct Observer {
    /// The snapshot, kept between samples since it is large (about 1 MB for
    /// 10,000 threads). It is made of `u64`s for the alignment of the
    /// structures in it.
    buffer: Vec<u64>,
    /// The ready and running threads of each process with threads, as of the
    /// last snapshot.
    threads: HashMap<u32, (u32, u32)>,
}

impl Observer {
    pub(super) fn refresh(&mut self) {
        self.threads.clear();
        let Some(len) = self.snapshot() else {
            return;
        };
        let bytes = &as_bytes(&self.buffer)[..len];
        let mut offset = 0;
        // Each entry is a SYSTEM_PROCESS_INFORMATION, followed by one
        // SYSTEM_THREAD_INFORMATION per thread.
        //
        // SAFETY: SYSTEM_PROCESS_INFORMATION is plain data, valid for any bit
        // pattern.
        while let Some(process) = unsafe { read_at::<SYSTEM_PROCESS_INFORMATION>(bytes, offset) } {
            let threads_at = offset + size_of::<SYSTEM_PROCESS_INFORMATION>();
            let states = (0..process.NumberOfThreads as usize).map_while(|i| {
                let at = threads_at + i * size_of::<SYSTEM_THREAD_INFORMATION>();
                // SAFETY: SYSTEM_THREAD_INFORMATION is plain data, valid for
                // any bit pattern.
                unsafe { read_at::<SYSTEM_THREAD_INFORMATION>(bytes, at) }
                    .map(|thread| thread.ThreadState)
            });
            let (ready, running) = count_states(states);
            if process.NumberOfThreads > 0 {
                // Process IDs are 32-bit values, stored in a handle.
                self.threads
                    .insert(process.UniqueProcessId as usize as u32, (ready, running));
            }
            if process.NextEntryOffset == 0 {
                break;
            }
            let Some(next) = offset.checked_add(process.NextEntryOffset as usize) else {
                break;
            };
            offset = next;
        }
    }

    /// The threads of the process that are ready and running, as of the last
    /// snapshot. A process that exited is not observed.
    ///
    /// A process that exited can still be in the snapshot with a thread that
    /// is running: the process is signaled as exited while its last thread is
    /// still on its way out of the kernel, so a snapshot taken right after a
    /// wait for the process can list that thread as running. So whether the
    /// process exited is checked through its handle, after the snapshot.
    pub(super) fn observe(&self, process: &Process) -> Option<Observation> {
        if process.has_exited() {
            return None;
        }
        let &(ready, running) = self.threads.get(&process.pid)?;
        Some(Observation::Threads { ready, running })
    }

    /// Takes a snapshot of the processes into the buffer, and returns its
    /// length in bytes.
    fn snapshot(&mut self) -> Option<usize> {
        for _ in 0..SNAPSHOT_ATTEMPTS {
            let size = u32::try_from(self.buffer.len() * size_of::<u64>()).ok()?;
            let mut needed = 0;
            // SAFETY: the buffer is valid for writes of `size` bytes.
            let status = unsafe {
                NtQuerySystemInformation(
                    SystemProcessInformation,
                    self.buffer.as_mut_ptr().cast(),
                    size,
                    &mut needed,
                )
            };
            if status == STATUS_INFO_LENGTH_MISMATCH {
                let bytes = (needed as usize).max(size as usize) + SNAPSHOT_SLACK;
                self.buffer.resize(bytes.div_ceil(size_of::<u64>()), 0);
                continue;
            }
            // Success codes are not negative.
            return (status >= 0).then(|| (needed as usize).min(size as usize));
        }
        None
    }
}

/// Counts the thread states that are ready to run, and that are running.
fn count_states(states: impl IntoIterator<Item = u32>) -> (u32, u32) {
    states.into_iter().fold((0, 0), |(ready, running), state| {
        if THREAD_READY.contains(&state) {
            (ready + 1, running)
        } else if state == THREAD_RUNNING {
            (ready, running + 1)
        } else {
            (ready, running)
        }
    })
}

/// The bytes of `words`.
fn as_bytes(words: &[u64]) -> &[u8] {
    // SAFETY: the bytes of a u64 are initialized, and the length is that of
    // `words`.
    unsafe { slice::from_raw_parts(words.as_ptr().cast(), mem::size_of_val(words)) }
}

/// Reads a `T` at `offset` in `bytes`, if it fits.
///
/// # Safety
///
/// `T` must be valid for any bit pattern.
unsafe fn read_at<T: Copy>(bytes: &[u8], offset: usize) -> Option<T> {
    let end = offset.checked_add(size_of::<T>())?;
    let bytes = bytes.get(offset..end)?;
    // SAFETY: `bytes` has room for a `T`, which is read without regard to
    // alignment.
    Some(unsafe { bytes.as_ptr().cast::<T>().read_unaligned() })
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows_sys::Win32::System::Threading::SetProcessAffinityMask;

    #[test]
    fn a_process_that_may_use_fewer_cpus_has_no_signals() {
        let mask = affinity_mask().expect("read the affinity mask");
        if mask.count_ones() < 2 {
            // This machine has a single CPU, or nextest already may not use
            // every CPU.
            return;
        }
        // nextest runs each test in a process of its own, so this restricts
        // this test only.
        //
        // SAFETY: the lowest CPU of the mask is a subset of the mask.
        let ok = unsafe { SetProcessAffinityMask(GetCurrentProcess(), mask & mask.wrapping_neg()) };
        assert_ne!(ok, 0, "restricted the affinity mask");
        assert!(!supported(), "the machine's load says little about one CPU");
    }

    #[test]
    fn thread_states() {
        // Initialized, Ready, Running, Standby, Terminated, Waiting,
        // Transition, and DeferredReady.
        assert_eq!(count_states([0, 1, 2, 3, 4, 5, 6, 7, 2, 5]), (3, 2));
    }
}
