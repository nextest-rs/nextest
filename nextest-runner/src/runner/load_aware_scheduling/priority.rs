// Copyright (c) The nextest Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Raising the scheduling priority of the thread that holds the ledger lock.
//!
//! Every participating run waits for the ledger lock, so a holder that is
//! descheduled while it holds the lock holds up all of them: a priority
//! inversion. That happens when nextest runs in a low priority class on a
//! saturated machine. On Windows, a thread of a process in the idle or
//! below-normal priority class gets no CPU at all while threads of normal
//! priority are ready, until the scheduler's boost for starved threads picks
//! it up, after about four seconds. So in those classes, the thread that uses
//! the ledger runs at the highest priority of its class for as long as it
//! does, which is a fraction of a millisecond unless it is descheduled. In
//! higher classes, a thread is not starved by threads of normal priority, so
//! its priority is left alone.
//!
//! On Unix, an unprivileged process cannot raise its priority again once it
//! was lowered. A lower priority (a higher `nice` value) shrinks a thread's
//! share of the CPU there, rather than starving it, so nothing is done.

#[cfg(windows)]
use std::io;
use std::marker::PhantomData;
#[cfg(windows)]
use tracing::debug;
#[cfg(windows)]
use windows_sys::Win32::System::Threading::{
    BELOW_NORMAL_PRIORITY_CLASS, GetCurrentProcess, GetCurrentThread, GetPriorityClass,
    GetThreadPriority, IDLE_PRIORITY_CLASS, SetThreadPriority, THREAD_PRIORITY_TIME_CRITICAL,
};

/// What `GetThreadPriority` returns if it fails.
#[cfg(windows)]
const THREAD_PRIORITY_ERROR_RETURN: i32 = 0x7fff_ffff;

/// The current thread's priority is raised while this is held, and restored
/// when it is dropped.
#[derive(Debug)]
pub(super) struct RaisedPriority {
    /// The priority to restore, if it was raised.
    #[cfg(windows)]
    previous: Option<i32>,
    /// The priority is a property of the thread that raised it, so it must be
    /// restored on that thread.
    _not_send: PhantomData<*const ()>,
}

impl RaisedPriority {
    /// Raises the priority of the current thread, if its process is in a
    /// priority class where the thread could be starved (see the module
    /// documentation).
    ///
    /// On Windows, the priority is `THREAD_PRIORITY_TIME_CRITICAL`: in the
    /// idle and below-normal priority classes, that is as high as any thread
    /// of the normal priority class gets. A failure leaves the priority alone.
    pub(super) fn raise() -> Self {
        Self {
            #[cfg(windows)]
            previous: raise_current_thread(),
            _not_send: PhantomData,
        }
    }
}

impl Drop for RaisedPriority {
    fn drop(&mut self) {
        #[cfg(windows)]
        if let Some(previous) = self.previous {
            // SAFETY: the pseudo handle of the current thread is always valid,
            // and this is the thread whose priority was raised.
            let ok = unsafe { SetThreadPriority(GetCurrentThread(), previous) };
            if ok == 0 {
                debug!(
                    "failed to restore the priority of the load-aware scheduling thread: {}",
                    io::Error::last_os_error()
                );
            }
        }
    }
}

/// Raises the priority of the current thread if its process is in the idle or
/// below-normal priority class, and returns the priority to restore, or
/// `None` if it was not raised.
#[cfg(windows)]
fn raise_current_thread() -> Option<i32> {
    // SAFETY: the pseudo handle of the current process is always valid.
    let class = unsafe { GetPriorityClass(GetCurrentProcess()) };
    // Zero is a failure.
    if class != IDLE_PRIORITY_CLASS && class != BELOW_NORMAL_PRIORITY_CLASS {
        return None;
    }
    // SAFETY: the pseudo handle of the current thread is always valid.
    let thread = unsafe { GetCurrentThread() };
    // SAFETY: as above.
    let previous = unsafe { GetThreadPriority(thread) };
    if previous == THREAD_PRIORITY_ERROR_RETURN || previous >= THREAD_PRIORITY_TIME_CRITICAL {
        return None;
    }
    // SAFETY: as above.
    if unsafe { SetThreadPriority(thread, THREAD_PRIORITY_TIME_CRITICAL) } == 0 {
        debug!(
            "failed to raise the priority of the load-aware scheduling thread: {}",
            io::Error::last_os_error()
        );
        return None;
    }
    Some(previous)
}

/// Test helpers. Nextest runs each test in a process of its own, so a test
/// may change the priority class of its process.
#[cfg(all(test, windows))]
pub(super) mod test_helpers {
    use windows_sys::Win32::System::Threading::{
        GetCurrentProcess, GetCurrentThread, GetThreadPriority, PROCESS_CREATION_FLAGS,
        SetPriorityClass,
    };

    /// The priority of the current thread.
    pub(in super::super) fn current_thread_priority() -> i32 {
        // SAFETY: the pseudo handle of the current thread is always valid.
        unsafe { GetThreadPriority(GetCurrentThread()) }
    }

    /// Puts the current process in the priority class `class`.
    pub(in super::super) fn set_priority_class(class: PROCESS_CREATION_FLAGS) {
        // SAFETY: the pseudo handle of the current process is always valid.
        let ok = unsafe { SetPriorityClass(GetCurrentProcess(), class) };
        assert_ne!(ok, 0, "{}", std::io::Error::last_os_error());
    }
}

#[cfg(all(test, windows))]
mod tests {
    use super::{test_helpers::*, *};
    use windows_sys::Win32::System::Threading::NORMAL_PRIORITY_CLASS;

    #[test]
    fn the_priority_is_raised_in_low_priority_classes_only() {
        let before = current_thread_priority();
        assert_ne!(
            before, THREAD_PRIORITY_TIME_CRITICAL,
            "test threads start lower"
        );
        let cases = [
            ("idle", IDLE_PRIORITY_CLASS, THREAD_PRIORITY_TIME_CRITICAL),
            (
                "below normal",
                BELOW_NORMAL_PRIORITY_CLASS,
                THREAD_PRIORITY_TIME_CRITICAL,
            ),
            ("normal", NORMAL_PRIORITY_CLASS, before),
        ];
        for (case, class, expected) in cases {
            set_priority_class(class);
            let raised = RaisedPriority::raise();
            assert_eq!(current_thread_priority(), expected, "{case}");
            drop(raised);
            assert_eq!(current_thread_priority(), before, "{case}: restored");
        }
    }
}
