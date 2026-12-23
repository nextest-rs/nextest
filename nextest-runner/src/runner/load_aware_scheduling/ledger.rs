// Copyright (c) The nextest Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! The ledger: a directory, shared by every participating nextest run on the
//! machine, that holds one small file per run. A run's file records the run's
//! demand, and the machine-wide capacity as the run last saw it.
//!
//! Each run writes only its own file, by writing a temporary file and renaming
//! it over the old one, and reads the files of the others. Nothing is locked,
//! so no run ever waits for another. A sync reads every run's file, applies
//! one [`sync`](LedgerState::sync) to what it read, and writes the run's own
//! file. The ledger needs no cleanup: runs whose heartbeat expired are not
//! counted, and their files are removed after a while, a file that cannot be
//! read is skipped, and a capacity that went stale is reinitialized. For why,
//! see [_Load-aware
//! scheduling_](https://nexte.st/docs/design/architecture/load-aware-scheduling/#the-ledger).
//!
//! Changes to the format must follow the rules in [_Compatibility_].
//!
//! [_Compatibility_]: https://nexte.st/docs/design/architecture/load-aware-scheduling/#compatibility

use super::{
    policy::{Claim, HoldBack, TotalDemand, fair_shares, next_capacity},
    signals::{Counters, CpuWait, Interval, MemoryPressure, Reading, Sample},
};
use crate::errors::LoadAwareSchedulingError;
use camino::{Utf8Path, Utf8PathBuf};
use serde::{Deserialize, Serialize};
#[cfg(unix)]
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::{
    collections::BTreeMap,
    fs::{self, DirBuilder, OpenOptions},
    io::{self, Read, Write},
    mem,
    time::SystemTime,
};
use tracing::debug;

/// The major version of the ledger format, which is part of the name of the
/// ledger directory. See the module documentation for when to bump it.
pub(super) const LEDGER_MAJOR_VERSION: u32 = 1;

/// The name of the directory of the ledger of format version `major`.
pub(super) fn ledger_dir_name(major: u32) -> String {
    format!("runs-v{major}")
}

/// The major format version of a ledger directory name, if it is one.
fn ledger_major_version(dir_name: &str) -> Option<u32> {
    dir_name.strip_prefix("runs-v")?.parse().ok()
}

/// The extension of a run's file.
const RUN_FILE_EXTENSION: &str = "json";

/// The extension of the temporary file that a run's file is written to first.
const TEMP_FILE_EXTENSION: &str = "tmp";

/// A run whose file has not been updated for this long is no longer counted.
pub(super) const HEARTBEAT_EXPIRY_MS: u64 = 3_000;

/// A file in the ledger that has not been modified for this long is removed,
/// by any run: it belongs to a run that is gone, or was left behind by a
/// writer that was killed. This is well beyond the heartbeat expiry, so that
/// a run that was suspended for a while does not lose its file needlessly (and
/// if it does, it writes it again with its next sync).
const REMOVE_AFTER_MS: u64 = 10 * HEARTBEAT_EXPIRY_MS;

/// A ledger of another major version that was modified within this long is in
/// use. Every sync renames a file into the ledger, so the newest modification
/// time of its files is a heartbeat of its most recent run.
const ACTIVE_LEDGER_MS: u64 = 2 * HEARTBEAT_EXPIRY_MS;

/// The minimum interval between two updates of the capacity.
pub(super) const CONTROL_INTERVAL_MS: u64 = 250;

/// The leader syncs once per control interval, timed by a monotonic clock,
/// while the age of the capacity is measured on the wall clock, in whole
/// milliseconds. So an update is due this much early, so that the leader does
/// not skip every other interval.
const CONTROL_SLACK_MS: u64 = 25;

/// A capacity that nobody has updated for this long is reinitialized.
pub(super) const CAPACITY_STALE_MS: u64 = 5_000;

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
    /// How many times the capacity was updated since it was initialized. The
    /// newest capacity is the one with the most updates, not the most recent
    /// `updated_ms`: after the wall clock went back, an update is stamped
    /// earlier than the one before it.
    generation: u64,
    /// The most logical CPUs that any of the runs may use, as of the update.
    /// Runs can differ in this (through CPU affinity or quotas), and the
    /// capacity must not depend on which run updates it.
    cores: u32,
}

impl CapacityState {
    /// Where the remainder of the division of the capacity starts. It moves
    /// on once a second, as the capacity is updated, so that no run is
    /// systematically favored. It comes from the capacity, so that runs that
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
    /// Of `held`, the fewest threads of tests whose processes had not started
    /// yet since the run's previous sync. Until its process runs, a test uses
    /// no CPU.
    #[serde(default)]
    starting: u32,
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
    /// or `None` if none ran.
    cpu_wait: Option<CpuWait>,
    /// The number of logical CPUs that the run may use.
    cores: u32,
    /// Whether the run reads the machine-wide signals.
    signals: bool,
}

/// The contents of a run's file.
#[derive(Clone, Copy, Debug, Deserialize, Serialize)]
#[serde(rename_all = "kebab-case")]
struct RunFile {
    run: RunEntry,
    /// The newest capacity that the run knew of when it wrote the file, so
    /// that the capacity outlives the run that last updated it.
    capacity: Option<CapacityState>,
}

/// The ledger as one run sees it during a sync: the runs that are counted,
/// and the capacity.
#[derive(Debug, Default)]
struct LedgerState {
    /// The newest capacity that is not stale, if any.
    capacity: Option<CapacityState>,
    runs: BTreeMap<String, RunEntry>,
}

/// What a run reports to the ledger.
#[derive(Clone, Copy, Debug)]
pub(super) struct SyncInput<'a> {
    pub(super) key: &'a str,
    pub(super) held: u32,
    /// Of `held`, the threads of tests whose processes have not started yet.
    pub(super) starting: u32,
    pub(super) wanted: u32,
    /// Threads needed by the next of the run's waiting tests, or zero if none
    /// waits.
    pub(super) next_weight: u32,
    pub(super) running: u32,
    /// How long the run's tests waited for a CPU since the last sync.
    pub(super) cpu_wait: Option<CpuWait>,
    /// The number of logical CPUs that the run may use.
    pub(super) cores: u32,
    /// Whether the run reads the machine-wide signals.
    pub(super) signals: bool,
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
    /// Whether this run is the one that updates the capacity.
    pub(super) leader: bool,
    /// The combined demand of those runs.
    pub(super) demand: TotalDemand,
    /// The reading the capacity was updated from, if this sync updated it.
    pub(super) reading: Option<Reading>,
    /// The share of their runnable time that the runs' tests waited for a
    /// CPU, as of this sync.
    pub(super) cpu_wait: Option<f64>,
}

/// A handle to the ledger directory, for one run.
#[derive(Debug)]
pub(super) struct Ledger {
    dir: Utf8PathBuf,
    /// The files of the other runs as last read, by key. A file that cannot
    /// be read for a moment is taken to be unchanged.
    peers: BTreeMap<String, RunFile>,
    /// The capacity that this run last wrote.
    capacity: Option<CapacityState>,
    /// Whether this run has written its file.
    written: bool,
    /// Until when, in milliseconds since the Unix epoch, files that are
    /// missing are taken to be unchanged, after this run's own file was found
    /// missing.
    recovering_until: Option<u64>,
}

impl Ledger {
    /// Creates the ledger directory in `dir` if necessary, and returns a
    /// handle to it.
    ///
    /// On Unix, the directories that this creates are accessible only to the
    /// current user, and files in the ledger are not opened through a
    /// symbolic link, as described in [_The ledger_]. On Windows, symbolic
    /// links are followed: creating one takes a privilege or Developer Mode,
    /// and the default directory is private to the user.
    ///
    /// [_The ledger_]: https://nexte.st/docs/design/architecture/load-aware-scheduling/#the-ledger
    pub(super) fn open(dir: &Utf8Path) -> Result<Self, LoadAwareSchedulingError> {
        let dir = dir.join(ledger_dir_name(LEDGER_MAJOR_VERSION));
        create_dir(&dir).map_err(|error| LoadAwareSchedulingError::Io {
            action: "create the ledger directory",
            path: dir.clone(),
            error,
        })?;
        Ok(Self {
            dir,
            peers: BTreeMap::new(),
            capacity: None,
            written: false,
            recovering_until: None,
        })
    }

    /// Records this run's demand and returns its share of the capacity.
    ///
    /// `now_ms` reads the wall-clock time. `sample` reads the machine-wide
    /// counters. It is only called if this run is due to update or
    /// (re)initialize the capacity.
    pub(super) fn sync(
        &mut self,
        input: SyncInput<'_>,
        now_ms: impl FnOnce() -> u64,
        sample: impl FnOnce() -> Sample,
    ) -> Result<SyncOutput, LoadAwareSchedulingError> {
        let now = now_ms();
        self.read_peers(input.key, now)?;
        let mut state = LedgerState::default();
        let mut capacities = Vec::with_capacity(self.peers.len() + 1);
        capacities.extend(self.capacity);
        for (key, file) in &self.peers {
            state.runs.insert(key.clone(), file.run);
            // Only live runs pass the capacity on: the file of a run that is
            // gone could otherwise bring back a capacity from before the clock
            // went back.
            if now.abs_diff(file.run.heartbeat_ms) <= HEARTBEAT_EXPIRY_MS {
                capacities.extend(file.capacity);
            }
        }
        state.capacity = newest_capacity(capacities, now);
        let out = state.sync(input, now, sample);
        let file = RunFile {
            run: state.runs[input.key],
            capacity: state.capacity,
        };
        self.write(input.key, &file)?;
        self.written = true;
        self.capacity = state.capacity;
        Ok(out)
    }

    /// Removes this run's file from the ledger.
    pub(super) fn leave(&mut self, key: &str) -> Result<(), LoadAwareSchedulingError> {
        // A later sync writes the file anew, rather than find it gone.
        self.written = false;
        let path = self.run_path(key, RUN_FILE_EXTENSION);
        match fs::remove_file(&path) {
            Err(error) if error.kind() != io::ErrorKind::NotFound => {
                Err(LoadAwareSchedulingError::Io {
                    action: "remove",
                    path,
                    error,
                })
            }
            _ => Ok(()),
        }
    }

    /// Returns whether a ledger of another major format version next to this
    /// one is in use. Its runs do not coordinate with this run.
    ///
    /// This is best effort: a ledger that cannot be inspected is skipped.
    pub(super) fn incompatible(&self, now_ms: u64) -> bool {
        let Some(parent) = self.dir.parent() else {
            return false;
        };
        let entries = match parent.read_dir_utf8() {
            Ok(entries) => entries,
            Err(error) => {
                debug!(
                    "failed to look for other load-aware scheduling ledgers in \
                     `{parent}`: {error}"
                );
                return false;
            }
        };
        entries.filter_map(Result::ok).any(|entry| {
            ledger_major_version(entry.file_name()).is_some_and(|major| major != LEDGER_MAJOR_VERSION)
                // This does not follow symbolic links.
                && entry.metadata().is_ok_and(|metadata| metadata.is_dir())
                && entry.path().read_dir_utf8().is_ok_and(|mut files| {
                    files.any(|file| {
                        file.and_then(|file| file.metadata()).is_ok_and(|metadata| {
                            metadata.modified().is_ok_and(|modified| {
                                now_ms.abs_diff(unix_ms(modified)) <= ACTIVE_LEDGER_MS
                            })
                        })
                    })
                })
        })
    }

    /// Reads the files of the other runs into `self.peers`, and removes the
    /// files that have not been modified for a long time.
    fn read_peers(&mut self, own_key: &str, now_ms: u64) -> Result<(), LoadAwareSchedulingError> {
        let io_error = |action, path: &Utf8Path| {
            let path = path.to_owned();
            move |error| LoadAwareSchedulingError::Io {
                action,
                path,
                error,
            }
        };
        let entries = match self.dir.read_dir_utf8() {
            Ok(entries) => entries,
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                // The directory was removed (for example, by a cache cleanup):
                // recreate it. Its runs write their files again with their next
                // syncs.
                create_dir(&self.dir)
                    .map_err(io_error("create the ledger directory", &self.dir))?;
                self.recover(now_ms);
                return Ok(());
            }
            Err(error) => return Err(io_error("read the ledger directory", &self.dir)(error)),
        };
        let now = unix_ms(SystemTime::now());
        let mut peers = BTreeMap::new();
        let mut saw_own = false;
        for entry in entries {
            let entry = entry.map_err(io_error("read the ledger directory", &self.dir))?;
            let path = entry.path();
            // This does not follow symbolic links, and the file is skipped if
            // it is gone by now.
            let Ok(metadata) = entry.metadata() else {
                continue;
            };
            if !metadata.is_file() {
                continue;
            }
            let modified_ms = metadata.modified().map(unix_ms).ok();
            if modified_ms.is_some_and(|modified| now.abs_diff(modified) > REMOVE_AFTER_MS) {
                debug!("removing `{path}` from the load-aware scheduling ledger: it is stale");
                _ = fs::remove_file(path);
                continue;
            }
            let Some(key) = path
                .file_stem()
                .filter(|_| path.extension() == Some(RUN_FILE_EXTENSION))
            else {
                continue;
            };
            if key == own_key {
                saw_own = true;
                continue;
            }
            match read_run_file(path) {
                Ok(file) => {
                    peers.insert(key.to_owned(), file);
                }
                // The run left meanwhile.
                Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                Err(error) => {
                    // Possibly a moment's hiccup, such as a scanner that has the
                    // file open on Windows: take the file to be unchanged. If
                    // it stays unreadable, its last contents expire.
                    debug!("failed to read `{path}` in the load-aware scheduling ledger: {error}");
                    if let Some(file) = self.peers.remove(key) {
                        peers.insert(key.to_owned(), file);
                    }
                }
            }
        }
        if self.written && !saw_own {
            self.recover(now_ms);
        }
        if self
            .recovering_until
            .is_some_and(|until| now_ms < until && now_ms.abs_diff(until) <= HEARTBEAT_EXPIRY_MS)
        {
            for (key, file) in mem::take(&mut self.peers) {
                peers.entry(key).or_insert(file);
            }
        } else {
            self.recovering_until = None;
        }
        self.peers = peers;
        Ok(())
    }

    /// Notes that this run's own file is gone: the directory was removed (for
    /// example, by a cache cleanup), or the file was removed while this run
    /// was suspended. The other runs' files may be gone for the same reason
    /// until they write them again, so for a heartbeat's expiry, files that
    /// are missing are taken to be unchanged: forgetting them would widen this
    /// run's share. Their last contents expire meanwhile, like any others.
    fn recover(&mut self, now_ms: u64) {
        self.recovering_until = Some(now_ms.saturating_add(HEARTBEAT_EXPIRY_MS));
    }

    /// Writes this run's file: to a temporary file first, which is then
    /// renamed over the old file, so that other runs read either the old or
    /// the new contents, never a mix of both.
    fn write(&self, key: &str, file: &RunFile) -> Result<(), LoadAwareSchedulingError> {
        let bytes = serde_json::to_vec(file).expect("a run file serializes");
        let temp = self.run_path(key, TEMP_FILE_EXTENSION);
        let path = self.run_path(key, RUN_FILE_EXTENSION);
        let write = || -> Result<(), (&'static str, &Utf8Path, io::Error)> {
            let mut out = create_new(&temp).map_err(|error| ("create", temp.as_path(), error))?;
            out.write_all(&bytes)
                .map_err(|error| ("write", temp.as_path(), error))?;
            drop(out);
            fs::rename(&temp, &path).map_err(|error| ("replace", path.as_path(), error))
        };
        let result = match write() {
            Err((_, _, error)) if error.kind() == io::ErrorKind::NotFound => {
                // The directory was removed: recreate it.
                create_dir(&self.dir)
                    .map_err(|error| ("create", self.dir.as_path(), error))
                    .and_then(|()| write())
            }
            other => other,
        };
        result.map_err(|(action, path, error)| {
            // Do not leave the temporary file behind. If this fails too, the
            // file is removed once it is stale.
            _ = fs::remove_file(&temp);
            LoadAwareSchedulingError::Io {
                action,
                path: path.to_owned(),
                error,
            }
        })
    }

    fn run_path(&self, key: &str, extension: &str) -> Utf8PathBuf {
        self.dir.join(format!("{key}.{extension}"))
    }
}

/// Of `capacities`, the newest one that is not stale at `now`: the one with
/// the most updates, and of those, the most recent one.
fn newest_capacity(
    capacities: impl IntoIterator<Item = CapacityState>,
    now: u64,
) -> Option<CapacityState> {
    capacities
        .into_iter()
        // This also skips a capacity written before the clock went back by
        // more than the staleness, which would otherwise be the newest until
        // the clock caught up.
        .filter(|capacity| now.abs_diff(capacity.updated_ms) <= CAPACITY_STALE_MS)
        .max_by_key(|capacity| (capacity.generation, capacity.updated_ms))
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

/// The options that files in the ledger are opened with. On Unix, they do not
/// follow a symbolic link, do not block on a FIFO, and a file they create is
/// accessible only to the current user.
fn open_options() -> OpenOptions {
    #[cfg_attr(not(unix), expect(unused_mut, reason = "only Unix sets flags"))]
    let mut options = OpenOptions::new();
    #[cfg(unix)]
    options
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .mode(0o600);
    options
}

/// Reads and parses a run's file.
fn read_run_file(path: &Utf8Path) -> io::Result<RunFile> {
    let mut file = open_options().read(true).open(path)?;
    // On Unix, the file may have been replaced by something other than a
    // regular file since its metadata was read.
    if !file.metadata()?.is_file() {
        return Err(io::Error::other("not a regular file"));
    }
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes)?;
    serde_json::from_slice(&bytes).map_err(io::Error::other)
}

/// Creates `path`, which must not exist yet: a temporary file left behind
/// by a writer that was killed is removed first. Creating a new file never
/// writes through a link that someone else placed there.
fn create_new(path: &Utf8Path) -> io::Result<fs::File> {
    let create = || open_options().write(true).create_new(true).open(path);
    match create() {
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
            fs::remove_file(path)?;
            create()
        }
        other => other,
    }
}

/// Converts a wall-clock time to milliseconds since the Unix epoch, or zero
/// for a time before it.
pub(super) fn unix_ms(time: SystemTime) -> u64 {
    time.duration_since(SystemTime::UNIX_EPOCH)
        .map_or(0, |since| {
            u64::try_from(since.as_millis()).unwrap_or(u64::MAX)
        })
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
                starting: input.starting.min(input.held),
                wanted: input.wanted.max(input.held),
                next_weight: input.next_weight,
                running: input.running,
                heartbeat_ms: now,
                cpu_wait: input.cpu_wait,
                cores: input.cores,
                signals: input.signals,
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
            leader: self.leader() == Some(input.key),
            demand,
            reading,
            cpu_wait,
        }
    }

    /// The run that updates the capacity: of the runs that read the
    /// machine-wide signals, the one with the smallest key, or if none does,
    /// the run with the smallest key. Every run that sees the same runs agrees
    /// on it, and none waits for it: while runs disagree, for example right
    /// after a run joined, both may update the capacity, and the newest update
    /// wins.
    fn leader(&self) -> Option<&str> {
        self.runs
            .iter()
            .find(|(_, run)| run.signals)
            .or_else(|| self.runs.iter().next())
            .map(|(key, _)| key.as_str())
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
            demand.started = demand
                .started
                .saturating_add(held.saturating_sub(run.starting));
            demand.wanted = demand.wanted.saturating_add(run.wanted);
            // A run with tests running is held back by its share if its next
            // test does not fit. A run reports what it held under the share of
            // its previous sync, so after the capacity grew, its tests may
            // wait only until its next sync: those do not count. Nor does a
            // run whose admitted tests have not all started yet: those leave
            // the share in use, but not the machine.
            demand.blocked |= run.held > 0
                && run.next_weight > 0
                && run.starting == 0
                && share.is_some_and(|share| run.held.saturating_add(run.next_weight) > share);
        }
        demand
    }

    /// Updates the capacity if it is due and this run is the leader, and
    /// returns it with the reading it was updated from, if any. Any run
    /// (re)initializes a capacity that is missing or stale.
    fn update_capacity(
        &mut self,
        input: SyncInput<'_>,
        now: u64,
        demand: TotalDemand,
        cpu_wait: Option<f64>,
        sample: impl FnOnce() -> Sample,
    ) -> (CapacityState, Option<Reading>) {
        let cores = self
            .runs
            .values()
            .map(|run| run.cores)
            .max()
            .unwrap_or(input.cores)
            .max(1);
        let current = match self.capacity {
            Some(capacity) if now.abs_diff(capacity.updated_ms) <= CAPACITY_STALE_MS => capacity,
            _ => {
                // Start at half the machine: the first readings, a quarter
                // second apart, move it from there.
                let counters = match sample() {
                    Sample::Counters(counters) => Some(counters),
                    Sample::Unsupported | Sample::Failed => None,
                };
                let threads = (cores / 2).max(1);
                return (self.set_capacity(threads, now, counters, None, cores), None);
            }
        };
        // A clock that went back by more than the interval makes the update
        // due too, instead of holding the capacity until the clock catches
        // up. The sample then starts over (the interval is invalid).
        if now.abs_diff(current.updated_ms) < CONTROL_INTERVAL_MS - CONTROL_SLACK_MS
            || self.leader() != Some(input.key)
        {
            return (current, None);
        }

        let sampled = match sample() {
            Sample::Counters(counters) => counters,
            // The leader reads signals if any run does, as far as this run
            // knows: runs that see different sets of runs (for example, right
            // after one joined) may disagree on the leader. Leave the capacity
            // to the run that read them.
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
            generation: self
                .capacity
                .map_or(0, |previous| previous.generation.wrapping_add(1)),
            cores,
        };
        self.capacity = Some(capacity);
        capacity
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use camino_tempfile::Utf8TempDir;
    use serde_json::{Value, json};
    #[cfg(unix)]
    use std::{ffi::CString, sync::mpsc};
    use std::{fs::File, thread, time::Duration};

    /// The input of a run whose tests each take one thread.
    fn input(key: &str, held: u32, wanted: u32) -> SyncInput<'_> {
        SyncInput {
            key,
            held,
            starting: 0,
            wanted,
            next_weight: u32::from(wanted > held),
            running: held,
            cpu_wait: None,
            cores: 8,
            signals: true,
        }
    }

    /// The path of the file of the run `key` in the ledger in `dir`.
    fn run_path(dir: &Utf8Path, key: &str) -> Utf8PathBuf {
        dir.join(ledger_dir_name(LEDGER_MAJOR_VERSION))
            .join(format!("{key}.{RUN_FILE_EXTENSION}"))
    }

    /// Sets the modification time of `path` to `age` ago.
    fn age_file(path: &Utf8Path, age: Duration) {
        File::options()
            .write(true)
            .open(path)
            .unwrap()
            .set_modified(SystemTime::now() - age)
            .unwrap();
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
                started: 2,
                wanted: 14,
                // The next test fits the share of 8.
                blocked: false,
            }
        );
    }

    #[test]
    fn tests_whose_processes_have_not_started_do_not_fill_the_capacity() {
        let mut state = LedgerState::default();
        state.set_capacity(4, 10_000, None, None, 8);
        // a holds its share of 4, 3 threads of it for tests whose processes
        // have not started yet, and its next test does not fit.
        let starting = SyncInput {
            starting: 3,
            ..input("a", 4, 14)
        };
        let out = state.sync(starting, 10_000, || Sample::Unsupported);
        assert_eq!(
            out.demand,
            TotalDemand {
                held: 4,
                started: 1,
                wanted: 14,
                blocked: false,
            },
            "the share is in use, but not the machine"
        );
        let out = state.sync(input("a", 4, 14), 10_100, || Sample::Unsupported);
        assert_eq!(
            out.demand,
            TotalDemand {
                held: 4,
                started: 4,
                wanted: 14,
                blocked: true,
            },
            "once the processes started, the share fills the capacity"
        );
    }

    #[test]
    fn only_the_leader_updates_the_capacity() {
        // Run a may use 4 CPUs and reads no signals, and run b may use 8 and
        // reads them.
        let a = SyncInput {
            cores: 4,
            signals: false,
            ..input("a", 0, 14)
        };
        let b = input("b", 4, 14);
        let mut state = LedgerState::default();
        let out = state.sync(a, 10_000, || Sample::Unsupported);
        assert_eq!((out.capacity, out.leader), (2, true), "half of a's CPUs");
        let out = state.sync(a, 10_300, || Sample::Unsupported);
        assert_eq!(
            out.capacity, 4,
            "without signals, the capacity is the core count"
        );

        // b reads signals, so it leads once it joins.
        let out = state.sync(b, 10_400, || panic!("sampled too early"));
        assert!(out.leader, "b leads");
        let out = state.sync(a, 10_700, || panic!("only the leader samples"));
        assert_eq!((out.capacity, out.leader), (4, false));
        let out = state.sync(b, 10_700, || Sample::Counters(counters(10_700, 0, 0.0)));
        assert_eq!(
            (out.capacity, out.reading),
            (4, None),
            "b's first sample is a baseline"
        );
        let out = state.sync(b, 11_000, || Sample::Counters(counters(11_000, 1, 1.0)));
        assert!(out.reading.is_some(), "b's readings go on");
        assert_eq!(out.capacity, 8, "idle: grows, up to b's CPUs");

        // b is gone, and the capacity went stale: any run reinitializes it.
        let later = 11_000 + CAPACITY_STALE_MS + 1;
        let out = state.sync(a, later, || Sample::Unsupported);
        assert_eq!(
            (out.capacity, out.runs),
            (2, 1),
            "reinitialized to half of a's CPUs"
        );
    }

    #[test]
    fn a_clock_that_went_back_does_not_hold_the_capacity() {
        let mut state = LedgerState::default();
        state.set_capacity(4, 10_000, Some(counters(10_000, 1, 0.0)), None, 8);
        let b = RunEntry {
            held: 4,
            starting: 0,
            wanted: 4,
            next_weight: 0,
            running: 4,
            heartbeat_ms: 10_000,
            cores: 8,
            signals: true,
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
    fn runs_read_each_others_files_and_skip_unreadable_ones() {
        let dir = Utf8TempDir::new().unwrap();
        let mut a = Ledger::open(dir.path()).unwrap();
        let mut b = Ledger::open(dir.path()).unwrap();

        let out = a
            .sync(input("a", 0, 14), || 10_000, || Sample::Unsupported)
            .unwrap();
        assert_eq!(out.runs, 1);
        let out = b
            .sync(input("b", 0, 14), || 10_000, || panic!("sampled too early"))
            .unwrap();
        assert_eq!(out.runs, 2, "b reads a's file");

        fs::write(run_path(dir.path(), "a"), b"{ not json").unwrap();
        let out = b
            .sync(input("b", 0, 14), || 10_100, || panic!("sampled too early"))
            .unwrap();
        assert_eq!(
            out.runs, 2,
            "a file that cannot be read is taken to be unchanged"
        );
        let mut c = Ledger::open(dir.path()).unwrap();
        let out = c
            .sync(input("c", 0, 14), || 10_100, || panic!("sampled too early"))
            .unwrap();
        assert_eq!(out.runs, 2, "a run that never read it skips it");

        a.leave("a").unwrap();
        b.leave("b").unwrap();
        let out = c
            .sync(input("c", 0, 14), || 10_200, || panic!("sampled too early"))
            .unwrap();
        assert_eq!(out.runs, 1, "a and b left");
    }

    #[test]
    fn the_newest_capacity_survives_a_clock_that_went_back() {
        let dir = Utf8TempDir::new().unwrap();
        let mut a = Ledger::open(dir.path()).unwrap();
        let mut b = Ledger::open(dir.path()).unwrap();
        a.sync(input("a", 0, 14), || 20_000, || Sample::Unsupported)
            .unwrap();
        b.sync(input("b", 0, 14), || 20_100, || panic!("sampled too early"))
            .unwrap();

        // The clock went back by 2 seconds: every copy of the capacity is
        // stamped later than the leader's next update.
        let updated = a
            .sync(input("a", 0, 14), || 18_000, || Sample::Unsupported)
            .unwrap();
        assert_eq!(
            updated.updated_ms, 18_000,
            "the leader updated the capacity"
        );
        let out = b
            .sync(input("b", 0, 14), || 18_100, || panic!("sampled too early"))
            .unwrap();
        assert_eq!(out.updated_ms, 18_000, "and the update is the newest");
        let out = a
            .sync(input("a", 0, 14), || 18_300, || Sample::Unsupported)
            .unwrap();
        assert_eq!(out.updated_ms, 18_300, "the leader goes on from it");
    }

    #[test]
    fn the_capacity_outlives_the_run_that_updated_it() {
        let dir = Utf8TempDir::new().unwrap();
        let mut a = Ledger::open(dir.path()).unwrap();
        let mut b = Ledger::open(dir.path()).unwrap();
        a.sync(input("a", 0, 14), || 10_000, || Sample::Unsupported)
            .unwrap();
        let updated = a
            .sync(input("a", 0, 14), || 10_300, || Sample::Unsupported)
            .unwrap();
        assert_eq!(updated.capacity, 8, "the core count, without signals");
        b.sync(input("b", 0, 14), || 10_400, || panic!("sampled too early"))
            .unwrap();
        a.leave("a").unwrap();

        // A new run continues from the capacity that b passed on.
        let mut c = Ledger::open(dir.path()).unwrap();
        let out = c
            .sync(input("c", 0, 14), || 10_500, || panic!("sampled too early"))
            .unwrap();
        assert_eq!(
            (out.capacity, out.updated_ms),
            (updated.capacity, updated.updated_ms)
        );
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
                    starting: 0,
                    wanted: 14,
                    next_weight: 1,
                    running,
                    heartbeat_ms: 10_000,
                    cores: 8,
                    signals: true,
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
                starting: 0,
                wanted: 14,
                next_weight,
                running: 4,
                heartbeat_ms: 10_000,
                cores: 8,
                signals: true,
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
            // b reports what it held under its share of 4, and a, which leads,
            // updates the capacity.
            state.sync(input("b"), 10_450, || panic!("only the leader samples"));
            let out = state.sync(input("a"), 10_600, || {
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
                starting: 0,
                wanted: 14,
                next_weight: 1,
                running: 4,
                heartbeat_ms: b_heartbeat_ms,
                cores: 8,
                signals: true,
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
    fn a_run_file_holds_the_run_and_the_capacity() {
        let dir = Utf8TempDir::new().unwrap();
        let mut ledger = Ledger::open(dir.path()).unwrap();
        let busy = SyncInput {
            cpu_wait: Some(CpuWait {
                runnable: 2.0,
                waiting: 0.5,
            }),
            ..input("a", 2, 2)
        };
        ledger
            .sync(busy, || 10_000, || Sample::Unsupported)
            .unwrap();
        let json = read_json(&run_path(dir.path(), "a"));
        assert_eq!(
            json["run"]["cpu-wait"],
            json!({ "runnable": 2.0, "waiting": 0.5 })
        );
        assert_eq!(json["run"]["heartbeat-ms"], 10_000);
        assert_eq!(json["capacity"]["threads"], 4);
        assert!(
            !dir.path()
                .join(ledger_dir_name(LEDGER_MAJOR_VERSION))
                .join(format!("a.{TEMP_FILE_EXTENSION}"))
                .exists(),
            "the temporary file was renamed"
        );
    }

    #[test]
    fn fields_of_newer_versions_are_ignored() {
        let dir = Utf8TempDir::new().unwrap();
        let mut ledger = Ledger::open(dir.path()).unwrap();
        let newer = json!({
            "run": {
                "held": 1, "wanted": 3, "next-weight": 1, "running": 1,
                "heartbeat-ms": 10_000, "cpu-wait": null, "cores": 8,
                "signals": true, "new-field": [1, 2],
            },
            "capacity": null,
            "new-section": {},
        });
        fs::write(run_path(dir.path(), "b"), newer.to_string()).unwrap();
        let out = ledger
            .sync(input("a", 0, 14), || 10_000, || Sample::Unsupported)
            .unwrap();
        assert_eq!(out.runs, 2, "the newer run is counted");
        assert_eq!(out.demand.wanted, 17);
    }

    #[test]
    fn stale_files_are_removed() {
        let dir = Utf8TempDir::new().unwrap();
        let mut ledger = Ledger::open(dir.path()).unwrap();
        let ledger_dir = dir.path().join(ledger_dir_name(LEDGER_MAJOR_VERSION));
        let stale = Duration::from_millis(REMOVE_AFTER_MS + 1_000);
        // A run's file, a temporary file left behind by a writer that was
        // killed, and a file that is not a run's.
        let gone = run_path(dir.path(), "gone");
        let temp = ledger_dir.join(format!("gone.{TEMP_FILE_EXTENSION}"));
        let other = ledger_dir.join("other");
        for path in [&gone, &temp, &other] {
            fs::write(path, "{}").unwrap();
            age_file(path, stale);
        }
        let fresh = ledger_dir.join("fresh");
        fs::write(&fresh, "{}").unwrap();
        let out = ledger
            .sync(input("a", 0, 1), || 10_000, || Sample::Unsupported)
            .unwrap();
        assert_eq!(out.runs, 1);
        for path in [&gone, &temp, &other] {
            assert!(!path.exists(), "{path} was removed");
        }
        assert!(fresh.exists(), "a fresh file is left alone");
    }

    #[test]
    fn a_run_file_is_replaced_while_another_run_reads_it() {
        // On Windows, the rename must succeed while another process has the
        // old file open, as standard library files are by default.
        let dir = Utf8TempDir::new().unwrap();
        let mut ledger = Ledger::open(dir.path()).unwrap();
        ledger
            .sync(input("a", 0, 1), || 10_000, || Sample::Unsupported)
            .unwrap();
        let path = run_path(dir.path(), "a");
        let mut reader = File::open(&path).unwrap();
        ledger
            .sync(input("a", 1, 1), || 10_100, || Sample::Unsupported)
            .expect("the file was replaced while it was open");
        let mut old = String::new();
        reader.read_to_string(&mut old).unwrap();
        assert!(old.contains("\"heartbeat-ms\":10000"), "{old}");
        let new = fs::read_to_string(&path).unwrap();
        assert!(new.contains("\"heartbeat-ms\":10100"), "{new}");
    }

    #[test]
    fn concurrent_runs_all_sync() {
        // Each thread syncs as its own run, the way runs in separate processes
        // do: every sync must succeed, while the others replace their files
        // and read this one's.
        const RUNS: usize = 8;
        const SYNCS: usize = 25;
        let dir = Utf8TempDir::new().unwrap();
        let runs: Vec<_> = (0..RUNS)
            .map(|i| {
                let mut ledger = Ledger::open(dir.path()).unwrap();
                thread::spawn(move || {
                    let key = format!("run-{i}");
                    for _ in 0..SYNCS {
                        // A fixed clock, so that no entry expires.
                        ledger
                            .sync(input(&key, 1, 1), || 10_000, || Sample::Unsupported)
                            .unwrap_or_else(|error| panic!("{key}: {error}"));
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
        assert_eq!(out.runs, RUNS + 1, "every run's file is there");
    }

    #[test]
    fn active_ledgers_of_other_versions_are_found() {
        let now = SystemTime::now();
        let active = Duration::ZERO;
        let stale = Duration::from_millis(ACTIVE_LEDGER_MS + 1_000);
        // Each case is a name, and whether it is a directory with a file of
        // the given age in it (or an empty one), or a file.
        enum Entry {
            Dir(Option<Duration>),
            File,
        }
        let cases = [
            (
                "an active ledger of another version",
                "runs-v2",
                Entry::Dir(Some(active)),
                true,
            ),
            ("a stale ledger", "runs-v2", Entry::Dir(Some(stale)), false),
            ("an empty ledger", "runs-v2", Entry::Dir(None), false),
            ("not a ledger", "runs-vx", Entry::Dir(Some(active)), false),
            ("a file", "runs-v2", Entry::File, false),
        ];
        for (case, name, entry, expected) in cases {
            let dir = Utf8TempDir::new().unwrap();
            let ledger = Ledger::open(dir.path()).unwrap();
            let path = dir.path().join(name);
            match entry {
                Entry::Dir(age) => {
                    fs::create_dir(&path).unwrap();
                    if let Some(age) = age {
                        let file = path.join("run.json");
                        fs::write(&file, "{}").unwrap();
                        age_file(&file, age);
                    }
                }
                Entry::File => fs::write(&path, "{}").unwrap(),
            }
            assert_eq!(ledger.incompatible(unix_ms(now)), expected, "{case}");
        }
    }

    #[cfg(unix)]
    #[test]
    fn the_ledger_is_private_and_not_used_through_a_link() {
        use std::os::unix::fs::{PermissionsExt, symlink};

        let dir = Utf8TempDir::new().unwrap();
        let base = dir.path().join("a").join("b");
        let mut ledger = Ledger::open(&base).unwrap();
        let ledger_dir = base.join(ledger_dir_name(LEDGER_MAJOR_VERSION));
        let mode = |path: &Utf8Path| fs::metadata(path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode(&base), 0o700);
        assert_eq!(mode(&ledger_dir), 0o700);
        ledger
            .sync(input("a", 0, 1), || 10_000, || Sample::Unsupported)
            .unwrap();
        assert_eq!(mode(&run_path(&base, "a")), 0o600);

        // Links in place of the run's temporary file and of another run's
        // file are neither written through nor read.
        let target = dir.path().join("target");
        fs::write(&target, r#"{"run": "not a run"}"#).unwrap();
        symlink(&target, ledger_dir.join(format!("a.{TEMP_FILE_EXTENSION}"))).unwrap();
        symlink(&target, run_path(&base, "b")).unwrap();
        let out = ledger
            .sync(input("a", 0, 1), || 10_100, || Sample::Unsupported)
            .unwrap();
        assert_eq!(out.runs, 1, "the link is not read");
        assert_eq!(
            fs::read_to_string(&target).unwrap(),
            r#"{"run": "not a run"}"#,
            "the link is not written through"
        );
    }

    #[test]
    fn a_removed_directory_is_recreated_without_forgetting_the_runs() {
        let dir = Utf8TempDir::new().unwrap();
        let base = dir.path().join("ledger");
        let mut ledgers: Vec<_> = ["a", "b", "c"]
            .into_iter()
            .map(|key| {
                let mut ledger = Ledger::open(&base).unwrap();
                ledger
                    .sync(input(key, 1, 1), || 10_000, || Sample::Unsupported)
                    .unwrap();
                (key, ledger)
            })
            .collect();
        // Each run reads the others' files.
        for (key, ledger) in &mut ledgers {
            let out = ledger
                .sync(input(key, 1, 1), || 10_050, || Sample::Unsupported)
                .unwrap();
            assert_eq!(out.runs, 3);
        }
        fs::remove_dir_all(&base).unwrap();

        // b finds the directory gone, and then only its own file, but a and c
        // count until they write their files again or expire.
        let (_, b) = &mut ledgers[1];
        for at in [10_100, 10_200] {
            let out = b
                .sync(input("b", 1, 1), || at, || Sample::Unsupported)
                .unwrap();
            assert_eq!(out.runs, 3, "at {at}: the runs are not forgotten");
        }
        assert!(
            run_path(&base, "b").is_file(),
            "the directory was recreated"
        );
        let (_, a) = &mut ledgers[0];
        let out = a
            .sync(input("a", 1, 1), || 10_300, || Sample::Unsupported)
            .unwrap();
        assert_eq!(out.runs, 3, "a finds its own file gone too");
        let (_, b) = &mut ledgers[1];
        let out = b
            .sync(
                input("b", 1, 1),
                || 10_000 + HEARTBEAT_EXPIRY_MS + 1,
                || Sample::Unsupported,
            )
            .unwrap();
        assert_eq!(out.runs, 2, "c, which never wrote again, expired");
    }

    #[cfg(unix)]
    #[test]
    fn a_fifo_in_the_ledger_is_skipped() {
        let dir = Utf8TempDir::new().unwrap();
        let mut ledger = Ledger::open(dir.path()).unwrap();
        let path = CString::new(run_path(dir.path(), "b").into_string()).unwrap();
        // SAFETY: the path is a valid C string.
        let ret = unsafe { libc::mkfifo(path.as_ptr(), 0o600) };
        assert_eq!(ret, 0, "{}", io::Error::last_os_error());

        // Opening a FIFO for reading blocks until it has a writer, unless it
        // is opened without blocking. If the sync blocks anyway, its thread is
        // left behind.
        let (sender, receiver) = mpsc::channel();
        thread::spawn(move || {
            _ = sender.send(ledger.sync(input("a", 0, 1), || 10_000, || Sample::Unsupported));
        });
        let out = receiver
            .recv_timeout(Duration::from_secs(10))
            .expect("the sync does not block")
            .unwrap();
        assert_eq!(out.runs, 1, "the FIFO is not a run");
    }
}
