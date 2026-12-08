// Copyright (c) The nextest Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Load-aware scheduling: test concurrency shared by all participating
//! nextest runs on a machine, adapting to CPU and memory load.
//!
//! A test waits after nextest's own scheduler has picked it, and before its
//! clock starts, until its run's share of the machine has room for it. For the
//! design, see [_Load-aware
//! scheduling_](https://nexte.st/docs/design/architecture/load-aware-scheduling/).
//!
//! * [`imp`] has [`LoadAwareScheduling`] and the run's actor, which owns the
//!   run's scheduling state on a thread of its own, since ledger access is
//!   blocking file I/O. Tests ask the actor for admission, and register their
//!   processes with it, over a channel.
//! * [`admission`] has the gate that a run's tests wait at.
//! * [`ledger`] is the file through which the runs share one machine-wide
//!   capacity.
//! * [`policy`] has the decisions, as pure functions: the next capacity, and
//!   each run's share of it.
//! * [`signals`] reads the machine's CPU and memory load, and how long a run's
//!   tests wait for a CPU.
//! * [`priority`] keeps the thread that holds the ledger lock from being
//!   descheduled for long.

mod admission;
mod imp;
mod ledger;
mod policy;
mod priority;
mod signals;

pub(crate) use admission::AdmissionGuard;
pub(crate) use imp::{LoadAwareScheduling, warn_disabled};
pub use imp::{
    LoadAwareSchedulingConfig, NEXTEST_LOAD_AWARE_SCHEDULING_DIR_ENV, SchedulingSnapshot,
};
pub(crate) use policy::HoldBack;
