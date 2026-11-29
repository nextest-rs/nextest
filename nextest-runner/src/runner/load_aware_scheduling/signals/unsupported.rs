// Copyright (c) The nextest Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Platforms without machine-wide signals: no counters are read, and the
//! capacity stays at the number of logical CPUs.

use super::{Counters, wait::Observation};

pub(super) fn supported() -> bool {
    false
}

pub(super) fn read(_at_ms: u64) -> Option<Counters> {
    None
}

/// A test process, which cannot be opened here.
#[derive(Debug)]
pub(super) enum Process {}

impl Process {
    pub(super) fn open(_pid: u32) -> Option<Self> {
        None
    }
}

#[derive(Debug, Default)]
pub(super) struct Observer;

impl Observer {
    pub(super) fn refresh(&mut self) {}

    pub(super) fn observe(&self, process: &Process) -> Option<Observation> {
        match *process {}
    }
}
