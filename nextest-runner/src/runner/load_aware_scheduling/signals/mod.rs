// Copyright (c) The nextest Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Machine-wide CPU and memory signals.
//!
//! Each platform module reads raw cumulative counters into [`Counters`]. The
//! interpretation of two samples ([`Counters::reading_since`]) is shared and
//! platform-independent, so that it can be tested on any host, and so that a
//! sample taken by one process can be compared with a sample taken later by
//! another (the counters are machine-wide, and the previous sample is stored
//! in the ledger).
//!
//! The signals per platform are:
//!
//! | Platform | CPU idle | Memory pressure |
//! |----------|----------|-----------------|
//! | Linux    | `/proc/stat` | PSI `memory some`/`full`, or `pswpin` without PSI |
//! | macOS    | `host_statistics` ticks | swap-ins and compressor decompressions |
//! | Windows  | `GetSystemTimes` | available physical memory |
//!
//! On other platforms, no counters are read, and test concurrency is not limited by
//! load.

mod imp;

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
