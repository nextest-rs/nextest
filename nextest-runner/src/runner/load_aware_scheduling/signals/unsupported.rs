// Copyright (c) The nextest Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Platforms without machine-wide signals: no counters are read, and the
//! capacity stays at the number of logical CPUs.

use super::Counters;

pub(super) fn supported() -> bool {
    false
}

pub(super) fn read(_at_ms: u64) -> Option<Counters> {
    None
}
