// Copyright (c) The nextest Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! The ledger: a small file, shared by every participating nextest run on the
//! machine, that records each run's demand and the machine-wide capacity.
//!
//! Every access locks the file, reads it, applies one [`sync`](Ledger::sync),
//! and writes it back. The file needs no cleanup: runs whose heartbeat expired
//! are dropped, an unreadable file is read as empty, and a capacity that went
//! stale is reinitialized. For why, see [_Load-aware
//! scheduling_](https://nexte.st/docs/design/architecture/load-aware-scheduling/#the-ledger).
//!
//! Changes to the format must follow the rules in [_Compatibility_].
//!
//! [_Compatibility_]: https://nexte.st/docs/design/architecture/load-aware-scheduling/#compatibility

use super::{
    policy::{Claim, HoldBack, TotalDemand, fair_shares, next_capacity},
    priority::RaisedPriority,
    signals::{Counters, CpuWait, Interval, MemoryPressure, Reading, Sample},
};
use crate::helpers::file_lock::{FileLockError, FileLockKind, acquire_lock_with_retry};
use camino::{Utf8Path, Utf8PathBuf};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
#[cfg(unix)]
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt};
use std::{
    collections::BTreeMap,
    fs::{DirBuilder, File, OpenOptions},
    io::{self, Read, Seek, SeekFrom, Write},
    time::{Duration, Instant, SystemTime},
};
use thiserror::Error;
use tracing::{debug, warn};

/// The major version of the ledger format, which is part of the file name.
/// See the module documentation for when to bump it.
pub(super) const LEDGER_MAJOR_VERSION: u32 = 1;

/// The minor version of the ledger format, which is recorded in the file. See
/// the module documentation for when to bump it.
pub(super) const LEDGER_MINOR_VERSION: u32 = 0;

/// The file name of the ledger of format version `major`.
pub(super) fn ledger_file_name(major: u32) -> String {
    format!("ledger-v{major}.json")
}

/// The major format version of a ledger file name, if it is one.
fn ledger_major_version(file_name: &str) -> Option<u32> {
    file_name
        .strip_prefix("ledger-v")?
        .strip_suffix(".json")?
        .parse()
        .ok()
}

/// A run whose entry has not been updated for this long is no longer counted.
pub(super) const HEARTBEAT_EXPIRY_MS: u64 = 3_000;

/// A ledger of another major version that was modified within this long is in
/// use. Every sync rewrites the ledger, so its modification time is a
/// heartbeat of the most recent run.
const ACTIVE_LEDGER_MS: u64 = 2 * HEARTBEAT_EXPIRY_MS;

/// The minimum interval between two updates of the capacity, by any run.
pub(super) const CONTROL_INTERVAL_MS: u64 = 250;

/// A capacity that nobody has updated for this long is re-initialized.
pub(super) const CAPACITY_STALE_MS: u64 = 5_000;

/// How long to wait for the ledger lock before giving up. A sync that gives up
/// is retried later, so that the run never waits long on it.
const LOCK_TIMEOUT: Duration = Duration::from_millis(20);

/// The interval between attempts to take the ledger lock.
const LOCK_RETRY: Duration = Duration::from_millis(2);

/// The fields of the ledger file that this version of nextest knows.
#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "kebab-case")]
struct LedgerState {
    /// The newest minor format version that wrote the file.
    #[serde(default)]
    minor: u32,
    capacity: Option<CapacityState>,
    #[serde(default)]
    runs: BTreeMap<String, RunEntry>,
}

/// The machine-wide capacity and the sample it was last computed from.
#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Serialize)]
#[serde(rename_all = "kebab-case")]
struct CapacityState {
    /// Test threads that all runs together may use.
    threads: u32,
    /// When `threads` was last updated, in milliseconds since the Unix epoch.
    updated_ms: u64,
    /// The newest sample that carried information, or `None` on platforms
    /// without signals.
    counters: Option<Counters>,
    /// Why the last reading held the capacity back, if it did.
    hold_back: Option<HoldBack>,
    /// The most logical CPUs that a run which updated the capacity may use.
    /// Runs can differ in this (through CPU affinity or quotas), and the
    /// capacity must not depend on which run updates it.
    cores: u32,
}

impl CapacityState {
    /// Where the remainder of the division of the capacity starts. It moves
    /// on once a second, as the capacity is updated, so that no run is
    /// systematically favored. It comes from the ledger, so that runs that
    /// sync on either side of a second divide the same ledger the same way.
    fn rotation(&self) -> u64 {
        self.updated_ms / 1000
    }
}

/// One run's entry in the ledger.
#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Serialize)]
#[serde(rename_all = "kebab-case")]
struct RunEntry {
    /// Threads held by the run's running tests.
    held: u32,
    /// Threads held plus threads wanted by the run's waiting tests.
    wanted: u32,
    /// Threads needed by the next of the run's waiting tests, or zero if none
    /// waits.
    next_weight: u32,
    /// The number of the run's running tests.
    running: u32,
    /// When the run last synced, in milliseconds since the Unix epoch.
    heartbeat_ms: u64,
    /// How long the run's tests waited for a CPU between its last two syncs,
    /// or `None` if none ran. This is written even if it is `None`, so that
    /// the value from an earlier sync does not survive the merge into the
    /// entry.
    cpu_wait: Option<CpuWait>,
}

/// What a run reports to the ledger.
#[derive(Clone, Copy, Debug)]
pub(super) struct SyncInput<'a> {
    pub(super) key: &'a str,
    pub(super) held: u32,
    pub(super) wanted: u32,
    /// Threads needed by the next of the run's waiting tests, or zero if none
    /// waits.
    pub(super) next_weight: u32,
    pub(super) running: u32,
    /// How long the run's tests waited for a CPU since the last sync.
    pub(super) cpu_wait: Option<CpuWait>,
    /// The number of logical CPUs that the run may use.
    pub(super) cores: u32,
}

/// What a run learns from the ledger.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) struct SyncOutput {
    /// The run's share of the capacity, in test threads.
    pub(super) share: u32,
    /// The machine-wide capacity.
    pub(super) capacity: u32,
    /// When the capacity was last updated, by any run, in milliseconds since
    /// the Unix epoch.
    pub(super) updated_ms: u64,
    /// Why the last reading held the capacity back, if it did.
    pub(super) hold_back: Option<HoldBack>,
    /// The number of runs in the ledger, including this one.
    pub(super) runs: usize,
    /// The combined demand of those runs.
    pub(super) demand: TotalDemand,
    /// The reading the capacity was updated from, if this sync updated it.
    pub(super) reading: Option<Reading>,
    /// The share of their runnable time that the runs' tests waited for a
    /// CPU, as of this sync.
    pub(super) cpu_wait: Option<f64>,
}

/// An error accessing the ledger.
#[derive(Debug, Error)]
pub(super) enum LedgerError {
    /// The lock was held by someone else for longer than the timeout.
    #[error("timed out waiting for the lock on `{path}`")]
    LockTimeout { path: Utf8PathBuf },

    /// The ledger was written by a newer version of nextest, and its fields
    /// could not be read.
    #[error(
        "`{path}` was written by a newer version of nextest \
         (format version {major}.{minor}), and could not be read",
        major = LEDGER_MAJOR_VERSION,
    )]
    NewerVersion {
        path: Utf8PathBuf,
        minor: u64,
        #[source]
        error: serde_json::Error,
    },

    /// The ledger is not a regular file with a single link (checked on Unix
    /// only).
    #[cfg(unix)]
    #[error("`{path}` is not a regular file with a single link")]
    NotAFile { path: Utf8PathBuf },

    /// An I/O error.
    #[error("failed to access `{path}`")]
    Io {
        path: Utf8PathBuf,
        #[source]
        error: io::Error,
    },
}

/// A handle to the ledger file.
#[derive(Debug)]
pub(super) struct Ledger {
    path: Utf8PathBuf,
}

impl Ledger {
    /// Creates `dir` if necessary and returns a handle to the ledger in it.
    ///
    /// On Unix, the directory and the ledger are hardened against shared
    /// directories, as described in [_The ledger_]. On Windows, symbolic links
    /// are followed: creating one takes a privilege or Developer Mode, and the
    /// default directory is private to the user.
    ///
    /// [_The ledger_]: https://nexte.st/docs/design/architecture/load-aware-scheduling/#the-ledger
    pub(super) fn open(dir: &Utf8Path) -> Result<Self, LedgerError> {
        create_dir(dir).map_err(|error| LedgerError::Io {
            path: dir.to_owned(),
            error,
        })?;
        Ok(Self {
            path: dir.join(ledger_file_name(LEDGER_MAJOR_VERSION)),
        })
    }

    /// Records this run's demand and returns its share of the capacity.
    ///
    /// `now_ms` reads the wall-clock time, and is called once the lock is
    /// held, so that a wait for the lock does not age the heartbeat. `sample`
    /// reads the machine-wide counters. It is only called if the capacity is
    /// due for an update or (re)initialization, and with the lock held, so
    /// that the sample and the update are consistent.
    pub(super) fn sync(
        &self,
        input: SyncInput<'_>,
        now_ms: impl FnOnce() -> u64,
        sample: impl FnOnce() -> Sample,
    ) -> Result<SyncOutput, LedgerError> {
        self.with_locked(|state| state.sync(input, now_ms(), sample))
    }

    /// Removes this run from the ledger.
    pub(super) fn leave(&self, key: &str) -> Result<(), LedgerError> {
        self.with_locked(|state| {
            state.runs.remove(key);
        })
    }

    /// Returns whether a ledger of another major format version in the same
    /// directory is in use. Its runs do not coordinate with this run.
    ///
    /// This is best effort: a ledger that cannot be inspected is skipped.
    pub(super) fn incompatible(&self, now_ms: u64) -> bool {
        let Some(dir) = self.path.parent() else {
            return false;
        };
        let entries = match dir.read_dir_utf8() {
            Ok(entries) => entries,
            Err(error) => {
                debug!(
                    "failed to look for other load-aware scheduling ledgers in `{dir}`: {error}"
                );
                return false;
            }
        };
        entries.filter_map(Result::ok).any(|entry| {
            ledger_major_version(entry.file_name()).is_some_and(|major| major != LEDGER_MAJOR_VERSION)
                // This does not follow symbolic links.
                && entry.metadata().is_ok_and(|metadata| {
                    metadata.is_file()
                        && metadata.modified().is_ok_and(|modified| {
                            now_ms.abs_diff(unix_ms(modified)) <= ACTIVE_LEDGER_MS
                        })
                })
        })
    }

    fn with_locked<R>(&self, f: impl FnOnce(&mut LedgerState) -> R) -> Result<R, LedgerError> {
        let io_error = |error| LedgerError::Io {
            path: self.path.clone(),
            error,
        };
        // Every other run waits for this one while it holds the lock (see the
        // priority module). Declared first, so that it is dropped last, after
        // the file.
        let _priority = RaisedPriority::raise();

        // Reopen the file every time: if someone deletes it, a handle kept
        // open would lock a file nobody else can see.
        let open = || {
            open_options()
                .write(true)
                .create(true)
                .truncate(false)
                .open(&self.path)
        };
        let mut file = match open() {
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                // The directory was removed (for example, by a cache
                // cleanup): recreate it.
                if let Some(dir) = self.path.parent() {
                    create_dir(dir).map_err(io_error)?;
                }
                open()
            }
            other => other,
        }
        .map_err(io_error)?;
        self.check_file(&file)?;
        self.lock(&file)?;
        // The file may have been removed while this run waited for the lock.
        // Other runs then lock a new file, and a write to this one would be
        // lost: it has no link any more.
        self.check_file(&file)?;
        let locked_at = Instant::now();

        let mut bytes = Vec::new();
        file.read_to_end(&mut bytes).map_err(io_error)?;
        let mut document = Document::parse(&bytes, &self.path)?;
        let ret = f(&mut document.state);

        // Overwrite in place, then cut off what is left of a longer previous
        // version. A writer killed midway leaves the old contents or a mix
        // that does not parse (which is read as empty), never an empty file
        // for a successful write.
        let bytes = document.into_bytes();
        file.seek(SeekFrom::Start(0)).map_err(io_error)?;
        file.write_all(&bytes).map_err(io_error)?;
        file.set_len(bytes.len() as u64).map_err(io_error)?;
        // Release the lock before closing the file, so that whatever closing
        // involves (such as a file system filter that scans a modified file)
        // happens outside the lock. If this fails, closing the file releases
        // the lock.
        _ = file.unlock();
        let held = locked_at.elapsed();
        if held >= LOCK_TIMEOUT {
            debug!(
                "held the load-aware scheduling ledger lock for {:.1} ms, \
                 longer than other runs wait for it",
                held.as_secs_f64() * 1000.0
            );
        }
        Ok(ret)
    }

    /// Checks that `file` is a regular file with a single link (on Unix).
    #[cfg(unix)]
    fn check_file(&self, file: &File) -> Result<(), LedgerError> {
        let metadata = file.metadata().map_err(|error| LedgerError::Io {
            path: self.path.clone(),
            error,
        })?;
        if !metadata.is_file() || metadata.nlink() != 1 {
            return Err(LedgerError::NotAFile {
                path: self.path.clone(),
            });
        }
        Ok(())
    }

    #[cfg(not(unix))]
    fn check_file(&self, _file: &File) -> Result<(), LedgerError> {
        Ok(())
    }

    fn lock(&self, file: &File) -> Result<(), LedgerError> {
        acquire_lock_with_retry(file, FileLockKind::Exclusive, LOCK_TIMEOUT, LOCK_RETRY).map_err(
            |error| match error {
                FileLockError::Timeout => LedgerError::LockTimeout {
                    path: self.path.clone(),
                },
                FileLockError::Io(error) => LedgerError::Io {
                    path: self.path.clone(),
                    error,
                },
            },
        )
    }
}

/// Creates `dir` and any missing parents. On Unix, they are accessible only to
/// the current user.
fn create_dir(dir: &Utf8Path) -> io::Result<()> {
    let mut builder = DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    builder.mode(0o700);
    builder.create(dir)
}

/// The options that ledger files are opened for reading with. On Unix, they
/// do not follow a symbolic link, do not block on a FIFO, and a file they
/// create is accessible only to the current user.
fn open_options() -> OpenOptions {
    let mut options = OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    options
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .mode(0o600);
    options
}

/// Converts a wall-clock time to milliseconds since the Unix epoch, or zero
/// for a time before it.
pub(super) fn unix_ms(time: SystemTime) -> u64 {
    time.duration_since(SystemTime::UNIX_EPOCH)
        .map_or(0, |since| {
            u64::try_from(since.as_millis()).unwrap_or(u64::MAX)
        })
}

/// The ledger file as read: the fields that this version knows, and the whole
/// file, so that the fields it does not know survive a rewrite.
#[derive(Debug, Default)]
struct Document {
    root: Map<String, Value>,
    state: LedgerState,
    /// The capacity as read, to tell whether a sync updated it.
    read_capacity: Option<CapacityState>,
}

impl Document {
    fn parse(bytes: &[u8], path: &Utf8Path) -> Result<Self, LedgerError> {
        if bytes.is_empty() {
            return Ok(Self::default());
        }
        let root: Map<String, Value> = match serde_json::from_slice(bytes) {
            Ok(root) => root,
            Err(error) => {
                // Most likely a writer was killed mid-write. The ledger heals
                // itself (see the module documentation).
                debug!("discarding the unreadable load-aware scheduling ledger `{path}`: {error}");
                return Ok(Self::default());
            }
        };
        match serde_json::from_value::<LedgerState>(Value::Object(root.clone())) {
            Ok(state) => Ok(Self {
                read_capacity: state.capacity,
                root,
                state,
            }),
            Err(error) => {
                // This is not a torn write. If a newer version wrote fields
                // that this one cannot read, leave them alone.
                match root.get("minor").and_then(Value::as_u64) {
                    Some(minor) if minor > u64::from(LEDGER_MINOR_VERSION) => {
                        Err(LedgerError::NewerVersion {
                            path: path.to_owned(),
                            minor,
                            error,
                        })
                    }
                    _ => {
                        warn!("resetting the load-aware scheduling ledger `{path}`: {error}");
                        Ok(Self::default())
                    }
                }
            }
        }
    }

    fn into_bytes(self) -> Vec<u8> {
        let Self {
            mut root,
            state,
            read_capacity,
        } = self;
        #[expect(
            clippy::unnecessary_min_or_max,
            reason = "the minor version is still zero"
        )]
        let minor = state.minor.max(LEDGER_MINOR_VERSION);
        root.insert("minor".to_owned(), minor.into());
        if state.capacity != read_capacity {
            match state.capacity {
                Some(capacity) => {
                    let capacity = serde_json::to_value(capacity).expect("the capacity serializes");
                    root.insert("capacity".to_owned(), capacity);
                }
                None => {
                    root.remove("capacity");
                }
            }
        }
        let mut runs = match root.remove("runs") {
            Some(Value::Object(runs)) => runs,
            _ => Map::new(),
        };
        runs.retain(|key, _| state.runs.contains_key(key));
        for (key, entry) in state.runs {
            let Value::Object(fields) =
                serde_json::to_value(entry).expect("a run entry serializes")
            else {
                unreachable!("a run entry serializes to an object");
            };
            match runs.get_mut(&key) {
                Some(Value::Object(existing)) => existing.extend(fields),
                _ => {
                    runs.insert(key, Value::Object(fields));
                }
            }
        }
        root.insert("runs".to_owned(), Value::Object(runs));
        serde_json::to_vec(&root).expect("the ledger serializes")
    }
}

impl LedgerState {
    fn sync(
        &mut self,
        input: SyncInput<'_>,
        now: u64,
        sample: impl FnOnce() -> Sample,
    ) -> SyncOutput {
        // A clock that went back makes every entry look fresh or stale at
        // once; either way, every live run rewrites its entry within one sync
        // interval, so the absolute difference is enough here.
        self.runs.retain(|key, run| {
            key == input.key || now.abs_diff(run.heartbeat_ms) <= HEARTBEAT_EXPIRY_MS
        });
        self.runs.insert(
            input.key.to_owned(),
            RunEntry {
                held: input.held,
                wanted: input.wanted.max(input.held),
                next_weight: input.next_weight,
                running: input.running,
                heartbeat_ms: now,
                cpu_wait: input.cpu_wait,
            },
        );

        let demand = self.demand();
        // Only the waits reported since the capacity was last updated count,
        // as the design document's _Telling full from oversubscribed_ explains.
        let decided_ms = self.capacity.map_or(0, |capacity| capacity.updated_ms);
        let cpu_wait = CpuWait::share(
            self.runs
                .values()
                // A wait reported in the future was reported before the clock
                // went back, and possibly before the last update.
                .filter(|run| run.heartbeat_ms > decided_ms && run.heartbeat_ms <= now)
                .filter_map(|run| run.cpu_wait),
        );
        let (capacity, reading) = self.update_capacity(input, now, demand, cpu_wait, sample);

        let share = self
            .runs
            .keys()
            .zip(self.shares(&capacity))
            .find_map(|(key, share)| (key == input.key).then_some(share))
            .expect("this run's entry was just inserted");

        SyncOutput {
            share,
            capacity: capacity.threads,
            updated_ms: capacity.updated_ms,
            hold_back: capacity.hold_back,
            runs: self.runs.len(),
            demand,
            reading,
            cpu_wait,
        }
    }

    /// The shares of `capacity`, in the order of the runs.
    fn shares(&self, capacity: &CapacityState) -> Vec<u32> {
        let claims: Vec<_> = self
            .runs
            .iter()
            .map(|(key, run)| Claim {
                key,
                wanted: run.wanted,
            })
            .collect();
        fair_shares(capacity.threads, &claims, capacity.rotation())
    }

    /// The combined demand, as the capacity controller sees it. A run that runs
    /// a single test counts only up to its share, since it holds more than
    /// that only because of the floor (see [_The capacity_]).
    ///
    /// [_The capacity_]: https://nexte.st/docs/design/architecture/load-aware-scheduling/#the-capacity
    fn demand(&self) -> TotalDemand {
        let shares = self.capacity.map(|capacity| self.shares(&capacity));
        let mut demand = TotalDemand::default();
        for (i, run) in self.runs.values().enumerate() {
            let share = shares.as_ref().map(|shares| shares[i]);
            let held = match share {
                Some(share) if run.running == 1 => run.held.min(share),
                _ => run.held,
            };
            demand.held = demand.held.saturating_add(held);
            demand.wanted = demand.wanted.saturating_add(run.wanted);
            // A run with tests running is held back by its share if its next
            // test does not fit. A run reports what it held under the share of
            // its previous sync, so after the capacity grew, its tests may
            // wait only until its next sync: those do not count.
            demand.blocked |= run.held > 0
                && run.wanted > run.held
                && share.is_some_and(|share| run.held.saturating_add(run.next_weight) > share);
        }
        demand
    }

    /// Updates the capacity if it is due, and returns it with the reading it
    /// was updated from, if any.
    fn update_capacity(
        &mut self,
        input: SyncInput<'_>,
        now: u64,
        demand: TotalDemand,
        cpu_wait: Option<f64>,
        sample: impl FnOnce() -> Sample,
    ) -> (CapacityState, Option<Reading>) {
        let current = match self.capacity {
            Some(capacity) if now.abs_diff(capacity.updated_ms) <= CAPACITY_STALE_MS => capacity,
            _ => {
                // Start at half the machine: the first readings, a quarter
                // second apart, move it from there.
                let counters = match sample() {
                    Sample::Counters(counters) => Some(counters),
                    Sample::Unsupported | Sample::Failed => None,
                };
                let cores = self
                    .capacity
                    .map_or(0, |stale| stale.cores)
                    .max(input.cores);
                let threads = (cores / 2).max(1);
                return (self.set_capacity(threads, now, counters, None, cores), None);
            }
        };
        // A clock that went back by more than the interval makes the update
        // due too, instead of holding the capacity until the clock catches
        // up. The sample then starts over (the interval is invalid).
        if now.abs_diff(current.updated_ms) < CONTROL_INTERVAL_MS {
            return (current, None);
        }

        let cores = current.cores.max(input.cores).max(1);
        let sampled = match sample() {
            Sample::Counters(counters) => counters,
            // A run without signals, where another run has them (for example,
            // one that may use fewer CPUs than the host has, see the Linux
            // signals), leaves the capacity to that run.
            Sample::Unsupported if current.counters.is_some() => return (current, None),
            Sample::Unsupported => {
                // Without signals, the capacity is the machine's core count:
                // runs still share the machine fairly, but do not adapt to
                // load.
                return (self.set_capacity(cores, now, None, None, cores), None);
            }
            // Keep the capacity, and let the next sync try again.
            Sample::Failed => return (current, None),
        };

        let interval = current.counters.map_or(Interval::Invalid, |prev| {
            sampled.reading_since(&prev, cores)
        });
        match interval {
            Interval::Reading(mut reading) => {
                // VM counters from a cache say nothing about memory pressure,
                // so they do not end a hold for memory pressure either.
                let cached = current
                    .counters
                    .is_some_and(|prev| sampled.memory_may_be_cached(&prev));
                if cached && current.hold_back == Some(HoldBack::MemoryPressure) {
                    reading.memory = reading.memory.max(MemoryPressure::Elevated);
                }
                let decision = next_capacity(current.threads, &reading, cpu_wait, demand);
                let baseline = current
                    .counters
                    .map_or(sampled, |prev| sampled.baseline_after(&prev));
                let capacity = self.set_capacity(
                    decision.threads,
                    now,
                    Some(baseline),
                    decision.hold_back,
                    cores,
                );
                (capacity, Some(reading))
            }
            Interval::TooShort => {
                // Keep the older sample, so that the next interval is longer,
                // and leave `updated_ms` alone so that the next sync tries
                // again.
                (current, None)
            }
            Interval::Invalid => {
                // Start over from this sample, and wait a full interval before
                // the next reading, so that it does not cover only a moment.
                let capacity = self.set_capacity(
                    current.threads,
                    now,
                    Some(sampled),
                    current.hold_back,
                    cores,
                );
                (capacity, None)
            }
        }
    }

    fn set_capacity(
        &mut self,
        threads: u32,
        updated_ms: u64,
        counters: Option<Counters>,
        hold_back: Option<HoldBack>,
        cores: u32,
    ) -> CapacityState {
        let capacity = CapacityState {
            threads,
            updated_ms,
            counters,
            hold_back,
            cores,
        };
        self.capacity = Some(capacity);
        capacity
    }
}

#[cfg(test)]
mod tests {
    #[cfg(windows)]
    use super::super::priority::test_helpers::{current_thread_priority, set_priority_class};
    use super::*;
    use camino_tempfile::Utf8TempDir;
    use serde_json::json;
    #[cfg(unix)]
    use std::{ffi::CString, sync::mpsc};
    use std::{fs, thread, time::Instant};
    #[cfg(windows)]
    use windows_sys::Win32::System::Threading::{
        IDLE_PRIORITY_CLASS, THREAD_PRIORITY_TIME_CRITICAL,
    };

    /// The input of a run whose tests each take one thread.
    fn input(key: &str, held: u32, wanted: u32) -> SyncInput<'_> {
        SyncInput {
            key,
            held,
            wanted,
            next_weight: u32::from(wanted > held),
            running: held,
            cpu_wait: None,
            cores: 8,
        }
    }

    fn ledger_path(dir: &Utf8TempDir) -> Utf8PathBuf {
        dir.path().join(ledger_file_name(LEDGER_MAJOR_VERSION))
    }

    fn read_json(path: &Utf8Path) -> Value {
        serde_json::from_slice(&fs::read(path).unwrap()).unwrap()
    }

    /// Cumulative counters sampled at `at_ms`: `step` thousand CPU ticks in
    /// all, of which a share of `idle_share` was idle.
    fn counters(at_ms: u64, step: u64, idle_share: f64) -> Counters {
        let total = step * 1000;
        Counters {
            at_ms,
            cpu_idle: (total as f64 * idle_share) as u64,
            cpu_total: total,
            cpu_counter_bits: 64,
            ..Counters::default()
        }
    }

    #[test]
    fn the_capacity_updates_at_most_once_per_interval() {
        let mut state = LedgerState::default();
        let out = state.sync(input("a", 0, 14), 10_000, || {
            Sample::Counters(counters(10_000, 0, 0.0))
        });
        assert_eq!(
            (out.capacity, out.share, out.runs, out.reading),
            (4, 4, 1, None),
            "the first run initializes the capacity to half of 8 cores"
        );

        // Too early: the sampler must not even be called.
        let out = state.sync(input("b", 0, 14), 10_100, || -> Sample {
            panic!("sampled too early")
        });
        assert_eq!(out.capacity, 4);

        // Due: all 8 cores idle, so the capacity grows by 4.
        let out = state.sync(input("a", 4, 14), 10_300, || {
            Sample::Counters(counters(10_300, 1, 1.0))
        });
        assert_eq!(out.capacity, 8);
        let reading = out.reading.expect("the capacity was updated");
        assert_eq!(reading.idle_cores, 8.0);
        assert_eq!(reading.memory, MemoryPressure::Normal);

        // The other run sees the same capacity and gets an equal share.
        let out = state.sync(input("b", 0, 14), 10_350, || -> Sample {
            panic!("sampled too early")
        });
        assert_eq!((out.capacity, out.share, out.runs), (8, 4, 2));
    }

    #[test]
    fn an_interval_without_a_reading_is_retried() {
        // Each case has the CPU ticks (in thousands) of two samples that give
        // no reading, then the time, the threads held, and the sample of the
        // next sync, and the capacity that it leads to.
        type Case<'a> = (&'a str, [u64; 2], u64, u32, Counters, u32);
        let cases: [Case<'_>; 2] = [
            (
                "no CPU ticks moved: the old sample is kept, and the next sync \
                 tries again over the longer interval (saturated: shrinks by one)",
                [0, 0],
                10_400,
                0,
                counters(10_400, 1, 0.0),
                3,
            ),
            (
                "the counters went back: the sample becomes the new baseline, \
                 and the next interval reads from it",
                [5, 1],
                10_600,
                4,
                counters(10_600, 2, 1.0),
                8,
            ),
        ];
        for (case, [first, second], at_ms, held, next, expected) in cases {
            let mut state = LedgerState::default();
            state.sync(input("a", 0, 14), 10_000, || {
                Sample::Counters(counters(10_000, first, 0.0))
            });
            let out = state.sync(input("a", 0, 14), 10_300, || {
                Sample::Counters(counters(10_300, second, 0.0))
            });
            assert_eq!((out.capacity, out.reading), (4, None), "{case}");
            let out = state.sync(input("a", held, 14), at_ms, || Sample::Counters(next));
            assert!(out.reading.is_some(), "{case}");
            assert_eq!(out.capacity, expected, "{case}");
        }
    }

    #[test]
    fn runs_that_see_the_same_ledger_divide_it_the_same_way() {
        let mut state = LedgerState::default();
        state.set_capacity(5, 10_900, None, None, 8);
        // a and b want 10 each, and sync on either side of a second, before
        // the capacity is due for an update.
        state.sync(input("b", 0, 10), 10_900, || panic!("sampled too early"));
        let a = state.sync(input("a", 0, 10), 10_950, || panic!("sampled too early"));
        let b = state.sync(input("b", 0, 10), 11_050, || panic!("sampled too early"));
        assert_eq!((a.runs, b.runs), (2, 2));
        assert_eq!(a.share + b.share, 5, "the shares add up to the capacity");
    }

    #[test]
    fn stale_runs_are_dropped() {
        let mut state = LedgerState::default();
        state.sync(input("a", 2, 14), 10_000, || Sample::Unsupported);
        state.sync(input("b", 2, 14), 10_000, || Sample::Unsupported);
        let out = state.sync(input("a", 2, 14), 10_000 + HEARTBEAT_EXPIRY_MS, || {
            Sample::Unsupported
        });
        assert_eq!(out.runs, 2, "b is still within the expiry");
        let out = state.sync(input("a", 2, 14), 10_001 + HEARTBEAT_EXPIRY_MS, || {
            Sample::Unsupported
        });
        assert_eq!(out.runs, 1, "b expired");
        assert_eq!(
            out.demand,
            TotalDemand {
                held: 2,
                wanted: 14,
                // The next test fits the share of 8.
                blocked: false,
            }
        );
    }

    #[test]
    fn the_capacity_does_not_depend_on_which_run_updates_it() {
        // Run a may use 4 CPUs, and run b 8.
        let a = SyncInput {
            cores: 4,
            ..input("a", 0, 14)
        };
        let b = input("b", 0, 14);
        let mut state = LedgerState::default();
        let out = state.sync(a, 10_000, || Sample::Unsupported);
        assert_eq!(out.capacity, 2, "half of a's CPUs");
        // Without signals, the capacity is the core count, shared fairly.
        let out = state.sync(b, 10_300, || Sample::Unsupported);
        assert_eq!((out.capacity, out.share), (8, 4), "b's CPUs");
        let out = state.sync(a, 10_600, || Sample::Unsupported);
        assert_eq!(out.capacity, 8, "the most CPUs of a run");

        // b reads signals, and a does not.
        state.sync(b, 10_900, || Sample::Counters(counters(10_900, 0, 0.0)));
        let out = state.sync(a, 11_200, || Sample::Unsupported);
        assert_eq!(
            (out.capacity, out.updated_ms),
            (8, 10_900),
            "a leaves the capacity to b"
        );
        let out = state.sync(b, 11_500, || Sample::Counters(counters(11_500, 1, 0.0)));
        assert!(out.reading.is_some(), "b's readings go on");
        assert_eq!(out.capacity, 7, "saturated: shrinks by one");

        let later = 11_500 + CAPACITY_STALE_MS + 1;
        let out = state.sync(a, later, || Sample::Unsupported);
        assert_eq!(out.capacity, 4, "reinitialized to half of b's CPUs");
    }

    #[test]
    fn a_clock_that_went_back_does_not_hold_the_capacity() {
        let mut state = LedgerState::default();
        state.set_capacity(4, 10_000, Some(counters(10_000, 1, 0.0)), None, 8);
        let b = RunEntry {
            held: 4,
            wanted: 4,
            next_weight: 0,
            running: 4,
            heartbeat_ms: 10_000,
            cpu_wait: Some(CpuWait {
                runnable: 4.0,
                waiting: 2.0,
            }),
        };
        state.runs.insert("b".to_owned(), b);
        // The clock went back by a second.
        let out = state.sync(input("a", 4, 14), 9_000, || {
            Sample::Counters(counters(9_000, 2, 0.0))
        });
        assert_eq!(
            (out.updated_ms, out.reading),
            (9_000, None),
            "the sample starts over"
        );
        let out = state.sync(input("a", 4, 14), 9_300, || {
            Sample::Counters(counters(9_300, 3, 1.0))
        });
        assert_eq!(out.capacity, 8, "and the next reading updates the capacity");
        assert_eq!(
            out.cpu_wait, None,
            "a wait reported before the clock went back is ignored"
        );
    }

    #[test]
    fn swap_ins_served_from_a_cache_are_rated_over_the_time_they_cover() {
        // macOS: every core is idle, and the first two samples read the same
        // VM counters, as the cache serves them.
        let macos = |at_ms: u64, swapins: u64| Counters {
            swapins: Some(swapins),
            decompressions: Some(0),
            memory_at_ms: Some(at_ms),
            ..counters(at_ms, at_ms / 250, 1.0)
        };
        let mut state = LedgerState::default();
        state.sync(input("a", 4, 14), 10_000, || {
            Sample::Counters(macos(10_000, 1_000))
        });
        let out = state.sync(input("a", 4, 14), 10_250, || {
            Sample::Counters(macos(10_250, 1_000))
        });
        assert_eq!(out.capacity, 8, "no swap-ins: grows");
        // 200 swap-ins since the first sample are 400 per second, not 800.
        let out = state.sync(input("a", 4, 14), 10_500, || {
            Sample::Counters(macos(10_500, 1_200))
        });
        let reading = out.reading.expect("the capacity was updated");
        assert_eq!(reading.memory, MemoryPressure::Elevated);
        assert_eq!(out.capacity, 8, "elevated pressure holds");
        // The cache serves those counters again, while the runs fill the
        // capacity.
        let out = state.sync(input("a", 8, 14), 10_750, || {
            Sample::Counters(macos(10_750, 1_200))
        });
        assert!(out.reading.is_some(), "the capacity was updated");
        assert_eq!(
            (out.capacity, out.hold_back),
            (8, Some(HoldBack::MemoryPressure)),
            "the cache does not end the hold"
        );
    }

    #[test]
    fn a_stale_capacity_is_reinitialized() {
        let mut state = LedgerState::default();
        state.sync(input("a", 0, 14), 10_000, || {
            Sample::Counters(counters(10_000, 0, 0.0))
        });
        state.sync(input("a", 0, 14), 10_300, || {
            Sample::Counters(counters(10_300, 1, 1.0))
        });
        let later = 10_300 + CAPACITY_STALE_MS + 1;
        let out = state.sync(input("b", 0, 14), later, || {
            Sample::Counters(counters(later, 9, 0.0))
        });
        assert_eq!((out.capacity, out.reading), (4, None));
    }

    #[test]
    fn the_file_is_shared_and_survives_corruption() {
        let dir = Utf8TempDir::new().unwrap();
        let ledger = Ledger::open(dir.path()).unwrap();
        let other = Ledger::open(dir.path()).unwrap();

        let out = ledger
            .sync(input("a", 0, 14), || 10_000, || Sample::Unsupported)
            .unwrap();
        assert_eq!(out.runs, 1);
        let out = other
            .sync(input("b", 0, 14), || 10_000, || Sample::Unsupported)
            .unwrap();
        assert_eq!(out.runs, 2, "both handles see the same file");

        fs::write(ledger_path(&dir), b"{ not json").unwrap();
        let out = ledger
            .sync(input("a", 0, 14), || 10_100, || Sample::Unsupported)
            .unwrap();
        assert_eq!(out.runs, 1, "an unreadable file starts over");

        other.leave("b").unwrap();
        ledger.leave("a").unwrap();
        let out = ledger
            .sync(input("c", 0, 1), || 10_200, || Sample::Unsupported)
            .unwrap();
        assert_eq!(out.runs, 1, "a and b left");
    }

    #[test]
    fn the_capacity_waits_for_a_shrink_to_take_effect() {
        // Each run is (key, held, running), and wants 14. The first run syncs
        // with a saturated reading, from the given capacity.
        type Case<'a> = (&'a str, u32, &'a [(&'a str, u32, u32)], u32);
        let cases: [Case<'_>; 3] = [
            (
                "runs still hold the threads admitted before a shrink: holds",
                7,
                &[("a", 4, 4), ("b", 4, 4)],
                7,
            ),
            (
                "a run of several tests above its share: holds",
                4,
                &[("a", 6, 3)],
                4,
            ),
            (
                "a single test heavier than the share does not hold the capacity",
                4,
                &[("a", 6, 1)],
                3,
            ),
        ];
        for (case, threads, runs, expected) in cases {
            let mut state = LedgerState::default();
            state.set_capacity(threads, 10_000, Some(counters(10_000, 0, 0.0)), None, 8);
            for &(key, held, running) in runs {
                let entry = RunEntry {
                    held,
                    wanted: 14,
                    next_weight: 1,
                    running,
                    heartbeat_ms: 10_000,
                    cpu_wait: None,
                };
                state.runs.insert(key.to_owned(), entry);
            }
            let (key, held, running) = runs[0];
            let input = SyncInput {
                running,
                ..input(key, held, 14)
            };
            let out = state.sync(input, 10_300, || Sample::Counters(counters(10_300, 1, 0.0)));
            assert!(out.reading.is_some(), "{case}: the capacity was updated");
            assert_eq!(out.capacity, expected, "{case}");
            assert_eq!(out.hold_back, Some(HoldBack::CpuSaturated), "{case}");
        }
    }

    #[test]
    fn the_capacity_grows_again_only_once_the_last_growth_is_used() {
        // Runs a and b each hold 4 threads and want 14, with tests that need
        // `next_weight` threads waiting. Every core is idle.
        let cases = [
            (
                "tests that wait until their runs sync after a growth: holds",
                1,
                12,
            ),
            ("tests that do not fit the grown share: grows", 3, 16),
        ];
        for (case, next_weight, expected) in cases {
            let mut state = LedgerState::default();
            state.set_capacity(8, 10_000, Some(counters(10_000, 0, 1.0)), None, 8);
            let entry = RunEntry {
                held: 4,
                wanted: 14,
                next_weight,
                running: 4,
                heartbeat_ms: 10_000,
                cpu_wait: None,
            };
            state.runs.insert("b".to_owned(), entry);
            let input = |key| SyncInput {
                next_weight,
                ..input(key, 4, 14)
            };
            let out = state.sync(input("a"), 10_300, || {
                Sample::Counters(counters(10_300, 1, 1.0))
            });
            assert_eq!(out.capacity, 12, "{case}: the shares were full");
            // b reports what it held under its share of 4.
            let out = state.sync(input("b"), 10_600, || {
                Sample::Counters(counters(10_600, 2, 1.0))
            });
            assert!(out.reading.is_some(), "{case}: the capacity was updated");
            assert_eq!(out.capacity, expected, "{case}");
        }
    }

    #[test]
    fn the_capacity_follows_the_cpu_wait_of_every_run() {
        let wait = |runnable, waiting| Some(CpuWait { runnable, waiting });
        // Run a's tests wait half of their runnable time, and run b's do not.
        // With b's weight, the share is 2 / (4 + b's runnable threads). The
        // capacity was last updated at 10,000.
        let cases = [
            (
                "a larger run of busy tests: 5%, full",
                10_200,
                36.0,
                8,
                0.05,
            ),
            ("an equal run: 25%, oversubscribed", 10_200, 4.0, 7, 0.25),
            (
                "a wait reported before the last update is ignored: 50%",
                10_000,
                36.0,
                7,
                0.5,
            ),
        ];
        for (case, b_heartbeat_ms, b_runnable, expected, expected_share) in cases {
            let mut state = LedgerState::default();
            state.set_capacity(8, 10_000, Some(counters(10_000, 0, 0.0)), None, 8);
            let b = RunEntry {
                held: 4,
                wanted: 14,
                next_weight: 1,
                running: 4,
                heartbeat_ms: b_heartbeat_ms,
                cpu_wait: wait(b_runnable, 0.0),
            };
            state.runs.insert("b".to_owned(), b);
            let input = SyncInput {
                cpu_wait: wait(4.0, 2.0),
                ..input("a", 4, 14)
            };
            let out = state.sync(input, 10_300, || Sample::Counters(counters(10_300, 1, 0.0)));
            assert_eq!(out.capacity, expected, "{case}");
            assert_eq!(out.cpu_wait, Some(expected_share), "{case}");
            assert_eq!(out.hold_back, Some(HoldBack::CpuSaturated), "{case}");
        }
    }

    #[test]
    fn a_wait_that_is_gone_is_cleared() {
        let dir = Utf8TempDir::new().unwrap();
        let ledger = Ledger::open(dir.path()).unwrap();
        let wait = CpuWait {
            runnable: 2.0,
            waiting: 0.5,
        };
        let busy = SyncInput {
            cpu_wait: Some(wait),
            ..input("a", 2, 2)
        };
        ledger
            .sync(busy, || 10_000, || Sample::Unsupported)
            .unwrap();
        let json = read_json(&ledger_path(&dir));
        assert_eq!(
            json["runs"]["a"]["cpu-wait"],
            json!({ "runnable": 2.0, "waiting": 0.5 })
        );
        ledger
            .sync(input("a", 0, 0), || 10_100, || Sample::Unsupported)
            .unwrap();
        let json = read_json(&ledger_path(&dir));
        assert_eq!(
            json["runs"]["a"]["cpu-wait"],
            Value::Null,
            "a wait from an earlier sync does not survive the merge"
        );
    }

    #[test]
    fn fields_of_newer_versions_survive_a_rewrite() {
        let dir = Utf8TempDir::new().unwrap();
        let path = ledger_path(&dir);
        let run = |newer: u32| {
            json!({
                "held": 1, "wanted": 1, "next-weight": 0, "running": 1,
                "heartbeat-ms": 10_000, "newer": newer,
            })
        };
        let newer = json!({
            "minor": LEDGER_MINOR_VERSION + 1,
            "newer": true,
            "capacity": {
                "threads": 4, "updated-ms": 10_000, "counters": null,
                "hold-back": "a-newer-reason", "cores": 8, "newer": true,
            },
            "runs": { "a": run(1), "b": run(2) },
        });
        fs::write(&path, newer.to_string()).unwrap();
        let ledger = Ledger::open(dir.path()).unwrap();

        // Too early to update the capacity.
        let out = ledger
            .sync(input("a", 0, 3), || 10_100, || panic!("sampled too early"))
            .unwrap();
        assert_eq!(out.hold_back, Some(HoldBack::Other), "an unknown reason");
        let mut expected = newer.clone();
        expected["runs"]["a"]["held"] = 0.into();
        expected["runs"]["a"]["wanted"] = 3.into();
        expected["runs"]["a"]["next-weight"] = 1.into();
        expected["runs"]["a"]["running"] = 0.into();
        expected["runs"]["a"]["heartbeat-ms"] = 10_100.into();
        expected["runs"]["a"]["cpu-wait"] = Value::Null;
        // An optional field that this version knows, and that an entry lacks,
        // is written as `null`.
        expected["runs"]["b"]["cpu-wait"] = Value::Null;
        assert_eq!(
            read_json(&path),
            expected,
            "only this run's known fields changed"
        );

        // The capacity is due, and b expired.
        let now = 10_001 + HEARTBEAT_EXPIRY_MS;
        ledger
            .sync(input("a", 0, 3), || now, || Sample::Unsupported)
            .unwrap();
        let json = read_json(&path);
        assert_eq!(json["minor"], LEDGER_MINOR_VERSION + 1, "the minor is kept");
        assert_eq!(json["newer"], true);
        assert_eq!(
            json["capacity"],
            json!({
                "threads": 8, "updated-ms": now, "counters": null, "hold-back": null,
                "cores": 8,
            }),
            "an updated capacity is replaced"
        );
        assert_eq!(
            json["runs"].as_object().unwrap().keys().collect::<Vec<_>>(),
            ["a"],
            "b expired"
        );
        assert_eq!(json["runs"]["a"]["newer"], 1);
    }

    #[test]
    fn a_ledger_with_unreadable_fields_is_reset_unless_it_is_newer() {
        let cases = [
            ("no minor", json!({ "runs": 5 }), true),
            (
                "the same minor",
                json!({ "minor": LEDGER_MINOR_VERSION, "runs": 5 }),
                true,
            ),
            (
                "a newer minor",
                json!({ "minor": LEDGER_MINOR_VERSION + 1, "runs": 5 }),
                false,
            ),
        ];
        for (case, contents, reset) in cases {
            let dir = Utf8TempDir::new().unwrap();
            let path = ledger_path(&dir);
            fs::write(&path, contents.to_string()).unwrap();
            let ledger = Ledger::open(dir.path()).unwrap();
            let result = ledger.sync(input("a", 0, 1), || 10_000, || Sample::Unsupported);
            if reset {
                assert_eq!(result.unwrap().runs, 1, "{case}");
            } else {
                let error = result.unwrap_err();
                assert!(
                    matches!(error, LedgerError::NewerVersion { .. }),
                    "{case}: {error}"
                );
                assert_eq!(read_json(&path), contents, "{case}: left alone");
            }
        }
    }

    #[test]
    fn active_ledgers_of_other_versions_are_found() {
        let now = SystemTime::now();
        // Each case is a file name, and the age of a file by that name, or
        // `None` for a directory.
        let active = Some(Duration::ZERO);
        let stale = Some(Duration::from_millis(ACTIVE_LEDGER_MS + 1_000));
        let cases = [
            (
                "an active ledger of another version",
                "ledger-v2.json",
                active,
                true,
            ),
            ("a stale ledger", "ledger-v2.json", stale, false),
            ("not a ledger", "ledger-vx.json", active, false),
            ("a directory", "ledger-v2.json", None, false),
        ];
        for (case, name, age, expected) in cases {
            let dir = Utf8TempDir::new().unwrap();
            let ledger = Ledger::open(dir.path()).unwrap();
            fs::write(ledger_path(&dir), "{}").unwrap();
            let path = dir.path().join(name);
            match age {
                Some(age) => {
                    fs::write(&path, "{}").unwrap();
                    File::options()
                        .write(true)
                        .open(&path)
                        .unwrap()
                        .set_modified(now - age)
                        .unwrap();
                }
                None => fs::create_dir(&path).unwrap(),
            }
            assert_eq!(ledger.incompatible(unix_ms(now)), expected, "{case}");
        }
    }

    #[cfg(unix)]
    #[test]
    fn the_ledger_is_private_and_not_opened_through_a_link() {
        use std::os::unix::fs::{PermissionsExt, symlink};

        let dir = Utf8TempDir::new().unwrap();
        let ledger_dir = dir.path().join("a").join("b");
        let ledger = Ledger::open(&ledger_dir).unwrap();
        let mode = |path: &Utf8Path| fs::metadata(path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode(&ledger_dir), 0o700);
        ledger
            .sync(input("a", 0, 1), || 10_000, || Sample::Unsupported)
            .unwrap();
        let path = ledger_dir.join(ledger_file_name(LEDGER_MAJOR_VERSION));
        assert_eq!(mode(&path), 0o600);

        let target = dir.path().join("target");
        fs::write(&target, "target").unwrap();
        fs::remove_file(&path).unwrap();
        symlink(&target, &path).unwrap();
        let error = ledger
            .sync(input("a", 0, 1), || 10_000, || Sample::Unsupported)
            .unwrap_err();
        assert!(matches!(error, LedgerError::Io { .. }), "{error}");
        assert_eq!(fs::read_to_string(&target).unwrap(), "target");

        fs::remove_file(&path).unwrap();
        fs::hard_link(&target, &path).unwrap();
        let error = ledger
            .sync(input("a", 0, 1), || 10_000, || Sample::Unsupported)
            .unwrap_err();
        assert!(matches!(error, LedgerError::NotAFile { .. }), "{error}");
        assert_eq!(fs::read_to_string(&target).unwrap(), "target");
    }

    #[test]
    fn a_removed_directory_is_recreated() {
        let dir = Utf8TempDir::new().unwrap();
        let ledger_dir = dir.path().join("ledger");
        let ledger = Ledger::open(&ledger_dir).unwrap();
        ledger
            .sync(input("a", 0, 1), || 10_000, || Sample::Unsupported)
            .unwrap();
        fs::remove_dir_all(&ledger_dir).unwrap();
        let out = ledger
            .sync(input("b", 0, 1), || 10_100, || Sample::Unsupported)
            .unwrap();
        assert_eq!(out.runs, 1, "the ledger starts over");
        assert!(
            ledger_dir
                .join(ledger_file_name(LEDGER_MAJOR_VERSION))
                .is_file(),
            "and is written"
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_fifo_is_not_used_as_the_ledger() {
        let dir = Utf8TempDir::new().unwrap();
        let ledger = Ledger::open(dir.path()).unwrap();
        let path = CString::new(ledger_path(&dir).into_string()).unwrap();
        // SAFETY: the path is a valid C string.
        let ret = unsafe { libc::mkfifo(path.as_ptr(), 0o600) };
        assert_eq!(ret, 0, "{}", io::Error::last_os_error());

        // Opening a FIFO for reading and writing does not block on Linux or
        // macOS, so this checks that the ledger is used only if it is a
        // regular file. If the sync blocks anyway, its thread is left behind.
        let (sender, receiver) = mpsc::channel();
        thread::spawn(move || {
            _ = sender.send(ledger.sync(input("a", 0, 1), || 10_000, || Sample::Unsupported));
        });
        let error = receiver
            .recv_timeout(Duration::from_secs(10))
            .expect("the sync does not block")
            .unwrap_err();
        assert!(matches!(error, LedgerError::NotAFile { .. }), "{error}");
    }

    #[test]
    fn a_held_lock_times_out() {
        let dir = Utf8TempDir::new().unwrap();
        let ledger = Ledger::open(dir.path()).unwrap();
        let holder = File::options()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(ledger_path(&dir))
            .unwrap();
        holder.lock().unwrap();
        let start = Instant::now();
        let error = ledger.leave("a").unwrap_err();
        assert!(matches!(error, LedgerError::LockTimeout { .. }), "{error}");
        assert!(start.elapsed() >= LOCK_TIMEOUT);
        drop(holder);
        ledger.leave("a").unwrap();
    }

    #[test]
    fn contending_runs_all_sync() {
        // Each handle has a lock of its own, so threads with a handle each
        // contend for the lock the way runs in separate processes do.
        const RUNS: usize = 8;
        const SYNCS: usize = 25;
        let dir = Utf8TempDir::new().unwrap();
        // Far beyond what the syncs take, so that a lock that is never
        // released fails the test instead of hanging it.
        let deadline = Instant::now() + Duration::from_secs(30);
        let runs: Vec<_> = (0..RUNS)
            .map(|i| {
                let ledger = Ledger::open(dir.path()).unwrap();
                thread::spawn(move || {
                    let key = format!("run-{i}");
                    for _ in 0..SYNCS {
                        // A fixed clock, so that no entry expires.
                        while let Err(error) =
                            ledger.sync(input(&key, 1, 1), || 10_000, || Sample::Unsupported)
                        {
                            assert!(
                                matches!(error, LedgerError::LockTimeout { .. }),
                                "{key}: {error}"
                            );
                            assert!(Instant::now() < deadline, "{key}: the lock stays held");
                        }
                    }
                })
            })
            .collect();
        for run in runs {
            run.join().expect("the run synced");
        }
        let out = Ledger::open(dir.path())
            .unwrap()
            .sync(input("probe", 0, 0), || 10_000, || Sample::Unsupported)
            .unwrap();
        assert_eq!(out.runs, RUNS + 1, "no write lost another run's entry");
    }

    #[cfg(windows)]
    #[test]
    fn the_lock_is_held_at_a_raised_priority() {
        let dir = Utf8TempDir::new().unwrap();
        let ledger = Ledger::open(dir.path()).unwrap();
        // Raised only in a low priority class.
        set_priority_class(IDLE_PRIORITY_CLASS);
        let before = current_thread_priority();
        let during = ledger.with_locked(|_| current_thread_priority()).unwrap();
        assert_eq!(during, THREAD_PRIORITY_TIME_CRITICAL);
        assert_eq!(current_thread_priority(), before, "restored afterwards");
    }
}
