// Copyright (c) The nextest Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Machine-wide CPU and memory signals, and the CPU wait of a run's tests.
//!
//! Each platform module reads raw cumulative counters into [`Counters`]. The
//! interpretation of two samples ([`Counters::reading_since`]) is shared and
//! platform-independent, so that it can be tested on any host, and so that a
//! sample taken by one process can be compared with a sample taken later by
//! another (the counters are machine-wide, and the previous sample is stored
//! in the ledger).
//!
//! Each platform module also observes the run's test processes, to tell how
//! long they wait for a CPU ([`wait`]). That needs no privileges: only
//! processes of the same user are observed.
//!
//! See [_Signals per platform_](https://nexte.st/docs/design/architecture/load-aware-scheduling/#signals-per-platform)
//! for what each platform reads.

mod imp;
mod wait;

#[cfg(target_os = "linux")]
#[path = "linux.rs"]
mod os;

#[cfg(target_os = "macos")]
#[path = "macos.rs"]
mod os;

#[cfg(windows)]
#[path = "windows.rs"]
mod os;

#[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
#[path = "unsupported.rs"]
mod os;

// Linux PSI parsing is platform-independent text processing, tested on every
// host.
#[cfg(any(target_os = "linux", test))]
mod linux_text;

pub(super) use imp::{Counters, Interval, MemoryPressure, Reading, Sample, read};
pub(super) use wait::{CpuWait, TestProcess, TestProcesses};
