// Copyright (c) The nextest Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Acquiring advisory file locks without blocking indefinitely.
//!
//! A blocking lock can hang forever, for example behind a process that was
//! suspended while holding the lock, or on a filesystem where locking does not
//! work properly (such as NFS). The helpers here poll with
//! [`File::try_lock`] and [`File::try_lock_shared`] instead, and give up after
//! a timeout.

use std::{
    fs::{File, TryLockError},
    io, thread,
    time::{Duration, Instant},
};

/// The kind of file lock to acquire.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum FileLockKind {
    /// A shared lock, which other shared locks can be held alongside.
    Shared,

    /// An exclusive lock.
    Exclusive,
}

/// An error returned by [`acquire_lock_with_retry`].
///
/// Callers map this into their own error types, which carry the path and,
/// where relevant, the timeout.
#[derive(Debug)]
pub(crate) enum FileLockError {
    /// The lock was held elsewhere for the whole timeout.
    Timeout,

    /// Acquiring the lock failed for another reason, for example because
    /// locking is not supported on this filesystem.
    Io(io::Error),
}

/// Acquires a lock of the given kind on `file`, retrying every
/// `retry_interval` while the lock is held elsewhere, and giving up once
/// `timeout` has elapsed.
pub(crate) fn acquire_lock_with_retry(
    file: &File,
    kind: FileLockKind,
    timeout: Duration,
    retry_interval: Duration,
) -> Result<(), FileLockError> {
    let start = Instant::now();
    loop {
        let result = match kind {
            FileLockKind::Shared => file.try_lock_shared(),
            FileLockKind::Exclusive => file.try_lock(),
        };

        match result {
            Ok(()) => return Ok(()),
            Err(TryLockError::WouldBlock) => {
                if start.elapsed() >= timeout {
                    return Err(FileLockError::Timeout);
                }
                thread::sleep(retry_interval);
            }
            Err(TryLockError::Error(error)) => return Err(FileLockError::Io(error)),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use FileLockKind::{Exclusive, Shared};
    use camino_tempfile::Utf8TempDir;

    const TIMEOUT: Duration = Duration::from_millis(20);
    const RETRY_INTERVAL: Duration = Duration::from_millis(2);

    #[test]
    fn locks_conflict_by_kind_and_time_out() {
        // Each file handle has a lock of its own, so two handles to the same
        // file contend even within one process.
        let cases = [
            (Shared, Shared, true),
            (Shared, Exclusive, false),
            (Exclusive, Shared, false),
            (Exclusive, Exclusive, false),
        ];
        let dir = Utf8TempDir::new().unwrap();
        let path = dir.path().join("lock");
        let open = || {
            File::options()
                .write(true)
                .create(true)
                .truncate(false)
                .open(&path)
                .unwrap()
        };
        for (held, wanted, acquired) in cases {
            let case = format!("{held:?} held, {wanted:?} wanted");
            let holder = open();
            acquire_lock_with_retry(&holder, held, TIMEOUT, RETRY_INTERVAL)
                .unwrap_or_else(|error| panic!("{case}: no lock is held yet: {error:?}"));

            let file = open();
            let start = Instant::now();
            let result = acquire_lock_with_retry(&file, wanted, TIMEOUT, RETRY_INTERVAL);
            if acquired {
                assert!(result.is_ok(), "{case}: {result:?}");
            } else {
                assert!(
                    matches!(result, Err(FileLockError::Timeout)),
                    "{case}: {result:?}"
                );
                assert!(start.elapsed() >= TIMEOUT, "{case}: waited for the timeout");
            }

            drop((holder, file));
            acquire_lock_with_retry(&open(), Exclusive, TIMEOUT, RETRY_INTERVAL)
                .unwrap_or_else(|error| panic!("{case}: dropping releases: {error:?}"));
        }
    }
}
