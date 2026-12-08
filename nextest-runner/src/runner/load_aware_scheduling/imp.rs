// Copyright (c) The nextest Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

use super::{
    admission::{AdmissionGuard, Gate, Request, request_admission, threads_u32},
    ledger::{
        CAPACITY_STALE_MS, CONTROL_INTERVAL_MS, HEARTBEAT_EXPIRY_MS, Ledger, LedgerError,
        SyncInput, SyncOutput, unix_ms,
    },
    policy::HoldBack,
    signals::{self, TestProcess, TestProcesses},
};
use crate::{
    errors::{DisplayErrorChain, LoadAwareSchedulingDirError},
    helpers::plural,
};
use camino::Utf8PathBuf;
use etcetera::{BaseStrategy, HomeDirError, choose_base_strategy};
use rand::{RngExt, distr::OpenClosed01};
use std::{
    env,
    error::Error,
    mem,
    ops::ControlFlow,
    path::PathBuf,
    sync::{
        atomic::{AtomicU64, Ordering},
        mpsc::{self, RecvTimeoutError},
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant, SystemTime},
};
use tokio::sync::watch;
use tracing::{debug, trace, warn};

/// While a run has tests waiting for admission, it syncs this often, so that
/// it notices capacity that other runs freed. This is also the rate at which
/// the machine-wide capacity is updated while it matters.
const CONTENDED_SYNC: Duration = Duration::from_millis(CONTROL_INTERVAL_MS);

/// While a run has no tests waiting, it syncs only this often, to keep its
/// entry in the ledger alive. Must be well below [`HEARTBEAT_EXPIRY_MS`].
const IDLE_SYNC: Duration = Duration::from_millis(1_000);

// A sync can be delayed by a lock wait, so leave room for at least one missed
// heartbeat.
const _: () = assert!(2 * IDLE_SYNC.as_millis() <= HEARTBEAT_EXPIRY_MS as u128);

/// A change in what the run holds or wants is synced this long after it
/// happened, unless it was undone by then. This collapses the brief dip
/// between one test finishing and the next one starting into no sync at all.
const CHANGE_SYNC: Duration = Duration::from_millis(100);

/// After a sync found the ledger locked by another run, the first retry is
/// this soon. The lock is held for a fraction of a millisecond, unless its
/// holder is descheduled.
const BUSY_RETRY_MIN: Duration = Duration::from_millis(50);

/// Retries of a sync that keeps finding the ledger locked back off up to this
/// interval, which leaves room for at least two retries before the run's entry
/// in the ledger expires.
const BUSY_RETRY_MAX: Duration = IDLE_SYNC;

const _: () = assert!(2 * BUSY_RETRY_MAX.as_millis() <= HEARTBEAT_EXPIRY_MS as u128);

/// After this long without a successful sync because the ledger was locked,
/// the run warns, once until it syncs again. By then, its entry has expired, so
/// the other runs no longer count its tests.
const BUSY_WARN_AFTER: Duration = Duration::from_millis(HEARTBEAT_EXPIRY_MS);

/// After this long without a successful sync because the ledger could not be
/// used (as opposed to being locked by another run), the run stops waiting
/// for the ledger. It resumes with the next successful sync.
///
/// Only the wait for the lock is bounded, though. The actor decides this after
/// each attempt, so a file system that does not answer (such as a hard-mounted
/// network file system whose server is gone) blocks the actor, and with it
/// every test that waits for admission.
const FAIL_OPEN_AFTER: Duration = Duration::from_millis(HEARTBEAT_EXPIRY_MS);

/// How often to look for active ledgers of other format versions.
const SCAN_INTERVAL: Duration = Duration::from_millis(CAPACITY_STALE_MS);

/// Configuration for load-aware scheduling.
#[derive(Clone, Debug)]
pub struct LoadAwareSchedulingConfig {
    /// The directory that holds the ledger. Every run that uses the same
    /// directory shares the machine with the others.
    pub dir: Utf8PathBuf,
}

/// Overrides the ledger directory. Runs share the machine with the runs that
/// use the same directory.
///
/// An empty value, or one that is not valid UTF-8, is treated as unset.
pub const NEXTEST_LOAD_AWARE_SCHEDULING_DIR_ENV: &str = "NEXTEST_LOAD_AWARE_SCHEDULING_DIR";

impl LoadAwareSchedulingConfig {
    /// The configuration for this user: the ledger lives in
    /// `$NEXTEST_LOAD_AWARE_SCHEDULING_DIR`, or in
    /// `nextest/load-aware-scheduling` under the user's cache directory. The
    /// ledger is per user (see [_Scope_]).
    ///
    /// Returns an error if the cache directory cannot be determined, or is not
    /// valid UTF-8.
    ///
    /// [_Scope_]: https://nexte.st/docs/design/architecture/load-aware-scheduling/#scope
    pub fn for_current_user() -> Result<Self, LoadAwareSchedulingDirError> {
        let dir = scheduling_dir(env::var(NEXTEST_LOAD_AWARE_SCHEDULING_DIR_ENV).ok(), || {
            choose_base_strategy().map(|strategy| strategy.cache_dir())
        })?;
        Ok(Self { dir })
    }
}

/// The ledger directory: `env_dir` unless it is unset or empty, and otherwise
/// `nextest/load-aware-scheduling` under the directory returned by `cache_dir`.
fn scheduling_dir(
    env_dir: Option<String>,
    cache_dir: impl FnOnce() -> Result<PathBuf, HomeDirError>,
) -> Result<Utf8PathBuf, LoadAwareSchedulingDirError> {
    if let Some(dir) = env_dir.filter(|dir| !dir.is_empty()) {
        return Ok(Utf8PathBuf::from(dir));
    }
    let cache_dir = cache_dir().map_err(LoadAwareSchedulingDirError::BaseDirStrategy)?;
    let cache_dir = Utf8PathBuf::from_path_buf(cache_dir)
        .map_err(|path| LoadAwareSchedulingDirError::CacheDirNotUtf8 { path })?;
    Ok(cache_dir.join("nextest").join("load-aware-scheduling"))
}

/// Load-aware scheduling for one run: tests wait here, after nextest's own
/// scheduler has picked them and before their clocks start, until the run's
/// share of the machine has room for them.
///
/// The run's scheduling state is owned by an actor on a thread of its own.
#[derive(Debug)]
pub(crate) struct LoadAwareScheduling {
    requests: mpsc::Sender<Request>,
    snapshot: watch::Receiver<SchedulingSnapshot>,
    actor: Option<JoinHandle<()>>,
    /// The ID of the next test process to track.
    next_process: AtomicU64,
}

/// The state of load-aware scheduling for a run, as of its last sync with
/// the ledger.
///
/// The dispatcher passes this on to the reporter in events, so the type is
/// public, but its contents are for nextest's own reporter only.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct SchedulingSnapshot {
    /// The run's share of the capacity, in test threads.
    pub(crate) share: u32,
    /// The machine-wide capacity, in test threads.
    pub(crate) capacity: u32,
    /// Why the capacity is held back, if it is.
    pub(crate) hold_back: Option<HoldBack>,
    /// The number of runs that share the capacity, including this one.
    pub(crate) runs: usize,
    /// Whether tests are admitted freely because the ledger is unusable: for
    /// a while, or for the rest of the run if a newer version of nextest
    /// wrote it in a way this one cannot read.
    pub(crate) suspended: bool,
    /// Whether a ledger of another format version is in use. Its runs do not
    /// share the machine with this one.
    pub(crate) incompatible: bool,
}

impl LoadAwareScheduling {
    /// Joins the ledger in `config.dir` and starts syncing with it.
    ///
    /// `key` identifies this run in the ledger, and `test_threads` is the most
    /// this run would use on its own. Returns `None`, after a warning, if the
    /// ledger cannot be used: the run then proceeds as it would without
    /// load-aware scheduling.
    pub(crate) fn start(
        config: &LoadAwareSchedulingConfig,
        key: String,
        test_threads: usize,
    ) -> Option<Self> {
        let ledger = match Ledger::open(&config.dir) {
            Ok(ledger) => ledger,
            Err(error) => {
                warn_disabled(&error);
                return None;
            }
        };
        let cores = thread::available_parallelism().map_or(1, |n| threads_u32(n.get()));
        let (requests, receiver) = mpsc::channel();
        let (publisher, snapshot) = watch::channel(SchedulingSnapshot::default());
        let mut actor = Actor::new(
            ledger,
            key,
            cores,
            threads_u32(test_threads).max(1),
            requests.clone(),
            publisher,
        );
        // Sync once before any test is admitted, so that the first tests
        // start at the run's share instead of one at a time. A sync that fails
        // is retried by the actor, like any other.
        actor.sync(Instant::now());
        if actor.disabled {
            return None;
        }
        let spawned = thread::Builder::new()
            .name("nextest-scheduling".to_owned())
            .spawn(move || actor.run(receiver));
        match spawned {
            Ok(handle) => Some(Self {
                requests,
                snapshot,
                actor: Some(handle),
                next_process: AtomicU64::new(0),
            }),
            Err(error) => {
                warn_disabled(&error);
                None
            }
        }
    }

    /// Returns a receiver of the run's scheduling state, which is updated after
    /// every sync with the ledger.
    pub(crate) fn subscribe(&self) -> watch::Receiver<SchedulingSnapshot> {
        self.snapshot.clone()
    }

    /// Waits until a test that needs `weight` test threads may start.
    ///
    /// Tests are admitted in the order they call this. With `front`, the test
    /// goes ahead of the tests that already wait: this is for a test that
    /// already started once, such as a retry. Dropping the future gives up the
    /// place in the queue, and dropping the returned guard releases the
    /// threads.
    pub(crate) async fn admit(&self, weight: usize, front: bool) -> AdmissionGuard {
        request_admission(&self.requests, weight, front).await
    }

    /// Samples how long the test process `pid` waits for a CPU, until the
    /// returned guard is dropped.
    ///
    /// The process must not have been reaped yet, and the guard should be
    /// dropped once it is. Returns `None` if the process cannot be observed
    /// on this platform.
    pub(crate) fn track(&self, pid: u32) -> Option<TrackedProcess> {
        let process = TestProcess::open(pid)?;
        let id = self.next_process.fetch_add(1, Ordering::Relaxed);
        self.requests.send(Request::Track { id, process }).ok()?;
        Some(TrackedProcess {
            requests: self.requests.clone(),
            id,
        })
    }
}

/// Held while a test process is sampled. Dropping it stops the sampling.
#[derive(Debug)]
pub(crate) struct TrackedProcess {
    requests: mpsc::Sender<Request>,
    id: u64,
}

impl Drop for TrackedProcess {
    fn drop(&mut self) {
        // This fails only if the actor is gone, and then nothing is sampled.
        _ = self.requests.send(Request::Untrack { id: self.id });
    }
}

impl Drop for LoadAwareScheduling {
    fn drop(&mut self) {
        _ = self.requests.send(Request::Stop);
        if let Some(actor) = self.actor.take() {
            // The actor leaves the ledger on its way out. This waits for the
            // lock at most twice (for a sync in progress, and for leaving),
            // but the file I/O itself is not bounded.
            _ = actor.join();
        }
    }
}

/// What a run reports to the ledger.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct Report {
    held: u32,
    wanted: u32,
    next_weight: u32,
    running: u32,
}

/// The owner of a run's scheduling state. It serves requests from the run's
/// tests between syncs with the ledger, on a thread of its own, since ledger
/// access is blocking file I/O.
struct Actor {
    ledger: Ledger,
    key: String,
    cores: u32,
    test_threads: u32,
    publisher: watch::Sender<SchedulingSnapshot>,
    /// The gate that the run's tests wait at.
    gate: Gate,
    /// The processes of the run's running tests.
    processes: TestProcesses,
    /// If true, the ledger is not synced with again, and the gate stays open.
    disabled: bool,
    /// What the last successful sync reported, and when.
    last_reported: Option<(Report, Instant)>,
    /// When the report first differed from the last one synced.
    changed_at: Option<Instant>,
    /// After a failed sync, when to try again.
    retry_at: Option<Instant>,
    /// The number of syncs in a row that found the ledger locked.
    busy_syncs: u32,
    /// When the last successful sync happened.
    last_success: Instant,
    /// Since when the ledger could not be used, for a reason other than
    /// another run holding its lock.
    unusable_since: Option<Instant>,
    /// Whether the run was warned that it could not sync for a while because
    /// the ledger was locked, so that this is warned about once until it
    /// syncs again.
    warned_busy: bool,
    /// Whether the run was warned that load-aware scheduling is suspended
    /// because the ledger could not be used, so that this is warned about once
    /// until it syncs again.
    warned_unusable: bool,
    /// When the directory was last looked at for ledgers of other format
    /// versions, and whether one was in use.
    scanned: Option<(Instant, bool)>,
}

impl Actor {
    fn new(
        ledger: Ledger,
        key: String,
        cores: u32,
        test_threads: u32,
        requests: mpsc::Sender<Request>,
        publisher: watch::Sender<SchedulingSnapshot>,
    ) -> Self {
        Self {
            ledger,
            key,
            cores,
            test_threads,
            publisher,
            gate: Gate::new(requests),
            processes: TestProcesses::default(),
            disabled: false,
            last_reported: None,
            changed_at: None,
            retry_at: None,
            busy_syncs: 0,
            last_success: Instant::now(),
            unusable_since: None,
            warned_busy: false,
            warned_unusable: false,
            scanned: None,
        }
    }

    /// Serves requests until the run is over, and syncs when something worth
    /// reporting changed, while tests wait (to notice freed capacity), and
    /// otherwise only as a heartbeat.
    fn run(mut self, receiver: mpsc::Receiver<Request>) {
        while self.serve(&receiver).is_continue() {}
        if !self.disabled
            && let Err(error) = self.ledger.leave(&self.key)
        {
            // Harmless: the entry expires on its own.
            debug!(
                "failed to leave the load-aware scheduling ledger: {}",
                DisplayErrorChain::new(&error)
            );
        }
    }

    /// Syncs if a sync is due, and otherwise waits for a request until one
    /// is. Then handles every request that arrived meanwhile, so that a slow
    /// sync cannot hold them up.
    fn serve(&mut self, receiver: &mpsc::Receiver<Request>) -> ControlFlow<()> {
        let now = Instant::now();
        let first = match self.next_sync(now) {
            Some(due) if due <= now => {
                self.sync(now);
                None
            }
            Some(due) => match receiver.recv_timeout(due - now) {
                Ok(request) => Some(request),
                Err(RecvTimeoutError::Timeout) => None,
                Err(RecvTimeoutError::Disconnected) => return ControlFlow::Break(()),
            },
            None => match receiver.recv() {
                Ok(request) => Some(request),
                Err(_) => return ControlFlow::Break(()),
            },
        };
        for request in first.into_iter().chain(receiver.try_iter()) {
            self.handle(request)?;
        }
        self.gate.admit_waiters();
        // This also notes the tests that a sync admitted.
        self.note_change(Instant::now());
        ControlFlow::Continue(())
    }

    fn handle(&mut self, request: Request) -> ControlFlow<()> {
        match request {
            Request::Admit {
                weight,
                front,
                reply,
            } => self.gate.enqueue(weight, front, reply),
            Request::Release { weight } => self.gate.release(weight),
            Request::Track { id, process } => self.processes.insert(id, process),
            Request::Untrack { id } => self.processes.remove(id),
            Request::Stop => return ControlFlow::Break(()),
        }
        ControlFlow::Continue(())
    }

    fn report(&self) -> Report {
        Report {
            held: self.gate.held(),
            wanted: self.gate.wanted(self.test_threads),
            next_weight: self.gate.next_weight(),
            running: self.gate.running(),
        }
    }

    /// Records when the report first differed from the last one synced. A
    /// change that is undone before it is synced is not synced at all.
    fn note_change(&mut self, now: Instant) {
        let changed = self
            .last_reported
            .is_some_and(|(last, _)| last != self.report());
        self.changed_at = changed.then(|| self.changed_at.unwrap_or(now));
    }

    /// When the next sync is due, or `None` if the ledger is not synced with
    /// any more.
    fn next_sync(&self, now: Instant) -> Option<Instant> {
        if self.disabled {
            return None;
        }
        if let Some(retry_at) = self.retry_at {
            return Some(retry_at);
        }
        let Some((_, at)) = self.last_reported else {
            return Some(now);
        };
        let interval = if self.gate.waiting() == 0 {
            IDLE_SYNC
        } else {
            CONTENDED_SYNC
        };
        let due = at + interval;
        Some(
            self.changed_at
                .map_or(due, |changed| due.min(changed + CHANGE_SYNC)),
        )
    }

    /// Syncs once with the ledger.
    fn sync(&mut self, now: Instant) {
        // Tests that stopped waiting are not reported.
        self.gate.admit_waiters();
        let report = self.report();
        let input = SyncInput {
            key: &self.key,
            held: report.held,
            wanted: report.wanted,
            next_weight: report.next_weight,
            running: report.running,
            cpu_wait: self.processes.sample(now),
            cores: self.cores,
        };
        match self.ledger.sync(input, now_ms, || signals::read(now_ms())) {
            Ok(out) => {
                self.processes.keep();
                self.gate.set_share(out.share);
                self.gate.set_open(false);
                self.last_reported = Some((report, now));
                self.changed_at = None;
                self.retry_at = None;
                self.busy_syncs = 0;
                self.last_success = now;
                self.unusable_since = None;
                self.warned_busy = false;
                self.warned_unusable = false;
                self.scan(now);
                self.publish(report, &out);
            }
            Err(error @ LedgerError::NewerVersion { .. }) => {
                warn!(
                    "load-aware scheduling is disabled for the rest of this run: {}",
                    DisplayErrorChain::new(&error)
                );
                self.gate.set_open(true);
                self.disabled = true;
                self.publish_suspended(true);
            }
            Err(error @ LedgerError::LockTimeout { .. }) => {
                // Other runs use the ledger, and the one that holds the lock
                // is slow to release it, most likely because the machine is
                // saturated. Starting more tests would make that worse, so the
                // run keeps the share of its last successful sync (or, before
                // the first one, starts a test at a time), and retries with
                // backoff. The ledger could be opened, so this also ends a
                // suspension because it could not be used.
                self.busy_syncs = self.busy_syncs.saturating_add(1);
                self.unusable_since = None;
                if self.gate.is_open() {
                    self.gate.set_open(false);
                    self.publish_suspended(false);
                }
                let unsynced = now.duration_since(self.last_success);
                if unsynced >= BUSY_WARN_AFTER && !self.warned_busy {
                    let share = self.gate.share();
                    warn!(
                        "load-aware scheduling has not synced for {:.1}s, and \
                         another run holds the lock on the ledger: this run keeps \
                         its share of {share} {} until it syncs again: {}",
                        unsynced.as_secs_f64(),
                        plural::test_threads_str(share),
                        DisplayErrorChain::new(&error)
                    );
                    self.warned_busy = true;
                } else {
                    debug!(
                        "failed to sync with the load-aware scheduling ledger: {}",
                        DisplayErrorChain::new(&error)
                    );
                }
                let jitter: f64 = rand::rng().sample(OpenClosed01);
                self.retry_at = Some(now + busy_retry_delay(self.busy_syncs, jitter));
            }
            Err(error) => {
                // Possibly transient (an I/O hiccup): keep the current share
                // for now, but stop depending on the ledger if it stays
                // unusable.
                self.busy_syncs = 0;
                let unusable_since = *self.unusable_since.get_or_insert(now);
                if now.duration_since(unusable_since) >= FAIL_OPEN_AFTER {
                    if !self.warned_unusable {
                        warn!(
                            "load-aware scheduling is suspended until the ledger \
                             is usable again: {}",
                            DisplayErrorChain::new(&error)
                        );
                        self.warned_unusable = true;
                    }
                    self.gate.set_open(true);
                    self.publish_suspended(true);
                } else {
                    debug!(
                        "failed to sync with the load-aware scheduling ledger: {}",
                        DisplayErrorChain::new(&error)
                    );
                }
                // Retry on the contended schedule, whether or not tests wait,
                // and whatever changed meanwhile.
                self.retry_at = Some(now + CONTENDED_SYNC);
            }
        }
        // The share may have grown, or the ledger become unusable.
        self.gate.admit_waiters();
    }

    /// Looks for active ledgers of other format versions, if that is due.
    fn scan(&mut self, now: Instant) {
        if self
            .scanned
            .is_some_and(|(at, _)| now.duration_since(at) < SCAN_INTERVAL)
        {
            return;
        }
        self.scanned = Some((now, self.ledger.incompatible(now_ms())));
    }

    fn publish_suspended(&self, suspended: bool) {
        self.publisher.send_if_modified(|current| {
            mem::replace(&mut current.suspended, suspended) != suspended
        });
    }

    fn publish(&self, report: Report, out: &SyncOutput) {
        let snapshot = SchedulingSnapshot {
            share: out.share,
            capacity: out.capacity,
            hold_back: out.hold_back,
            runs: out.runs,
            suspended: false,
            incompatible: self.scanned.is_some_and(|(_, found)| found),
        };
        log_synced(&snapshot, report, self.gate.waiting(), out);
        self.publisher.send_if_modified(|current| {
            let modified = *current != snapshot;
            *current = snapshot;
            modified
        });
    }
}

/// Warns that load-aware scheduling is disabled for this run because of
/// `error`.
pub(crate) fn warn_disabled(error: &dyn Error) {
    warn!(
        "load-aware scheduling is disabled for this run: {}",
        DisplayErrorChain::new(error)
    );
}

fn log_synced(snapshot: &SchedulingSnapshot, report: Report, waiting: usize, out: &SyncOutput) {
    trace!(
        share = snapshot.share,
        capacity = snapshot.capacity,
        capacity_updated_ms = out.updated_ms,
        hold_back = ?snapshot.hold_back,
        runs = snapshot.runs,
        held = report.held,
        wanted = report.wanted,
        waiting,
        incompatible = snapshot.incompatible,
        total_held = out.demand.held,
        total_wanted = out.demand.wanted,
        idle_cores = out.reading.map(|reading| reading.idle_cores),
        cpu_wait = out.cpu_wait,
        memory = ?out.reading.map(|reading| reading.memory),
        "synced with the load-aware scheduling ledger",
    );
}

fn now_ms() -> u64 {
    unix_ms(SystemTime::now())
}

/// The delay before the next attempt of a sync that found the ledger locked
/// `busy_syncs` times in a row, given a `jitter` in (0, 1].
///
/// The delay doubles from [`BUSY_RETRY_MIN`] up to [`BUSY_RETRY_MAX`], and the
/// jitter picks a point in its upper half, so that runs that found the lock
/// held at the same time do not all retry at the same time.
fn busy_retry_delay(busy_syncs: u32, jitter: f64) -> Duration {
    let base = 1u32
        .checked_shl(busy_syncs.saturating_sub(1))
        .map_or(BUSY_RETRY_MAX, |factor| {
            BUSY_RETRY_MIN.saturating_mul(factor)
        })
        .min(BUSY_RETRY_MAX);
    base.mul_f64(0.5 + 0.5 * jitter.clamp(0.0, 1.0))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::runner::load_aware_scheduling::{
        ledger::{LEDGER_MAJOR_VERSION, LEDGER_MINOR_VERSION, ledger_file_name},
        policy::TotalDemand,
    };
    use camino::Utf8Path;
    use camino_tempfile::Utf8TempDir;
    use serde_json::json;
    use std::fs;
    use tokio::{sync::oneshot, time::timeout};

    fn scheduling(dir: &Utf8TempDir, key: &str, test_threads: usize) -> LoadAwareScheduling {
        let config = LoadAwareSchedulingConfig {
            dir: dir.path().to_owned(),
        };
        LoadAwareScheduling::start(&config, key.to_owned(), test_threads).expect("ledger is usable")
    }

    /// An actor driven by the test instead of by its thread.
    struct Harness {
        actor: Actor,
        requests: mpsc::Sender<Request>,
        receiver: mpsc::Receiver<Request>,
        snapshot: watch::Receiver<SchedulingSnapshot>,
        dir: Utf8TempDir,
    }

    impl Harness {
        /// An actor on 8 cores with a fixed share, until it syncs.
        fn new(test_threads: u32, share: u32) -> Self {
            let dir = Utf8TempDir::new().unwrap();
            let (requests, receiver) = mpsc::channel();
            let (publisher, snapshot) = watch::channel(SchedulingSnapshot::default());
            let ledger = Ledger::open(dir.path()).unwrap();
            let mut actor = Actor::new(
                ledger,
                "run".to_owned(),
                8,
                test_threads,
                requests.clone(),
                publisher,
            );
            actor.gate.set_share(share);
            Self {
                actor,
                requests,
                receiver,
                snapshot,
                dir,
            }
        }

        /// Asks for admission, and returns where the guard arrives.
        fn admit(&mut self, weight: u32, front: bool) -> oneshot::Receiver<AdmissionGuard> {
            self.actor.gate.admit_for_test(weight, front)
        }

        /// Handles the releases sent by dropped guards.
        fn handle_releases(&mut self) {
            self.actor.gate.handle_releases_for_test(&self.receiver);
        }

        fn ledger_path(&self) -> Utf8PathBuf {
            self.dir.path().join(ledger_file_name(LEDGER_MAJOR_VERSION))
        }
    }

    #[test]
    fn syncs_are_driven_by_changes_and_waiting() {
        let mut harness = Harness::new(8, 4);
        let t0 = Instant::now();
        assert_eq!(harness.actor.next_sync(t0), Some(t0), "never synced");
        let first = harness.admit(1, false).try_recv().expect("fits");
        harness.actor.sync(t0);
        assert_eq!(
            harness.actor.next_sync(t0),
            Some(t0 + IDLE_SYNC),
            "a heartbeat only"
        );

        let t1 = t0 + Duration::from_millis(850);
        drop(first);
        harness.handle_releases();
        harness.actor.note_change(t1);
        assert_eq!(
            harness.actor.next_sync(t1),
            Some(t1 + CHANGE_SYNC),
            "a change is synced a while after it happened, not after the last sync"
        );
        let second = harness.admit(1, false).try_recv().expect("fits");
        harness.actor.note_change(t1 + Duration::from_millis(50));
        assert_eq!(
            harness.actor.next_sync(t1),
            Some(t0 + IDLE_SYNC),
            "a change that was undone is not synced"
        );

        let t2 = t1 + Duration::from_millis(100);
        let waiting = harness.admit(8, false);
        harness.actor.note_change(t2);
        assert_eq!(
            harness.actor.next_sync(t2),
            Some(t0 + CONTENDED_SYNC),
            "waiting tests poll for freed capacity"
        );
        drop((second, waiting));
    }

    #[test]
    fn tests_that_a_sync_admits_are_synced_soon() {
        let mut harness = Harness::new(8, 1);
        let running = harness.admit(1, false).try_recv().expect("fits");
        let mut waiting = harness.admit(1, false);
        // Never synced: this syncs, which grows the share to what the run
        // wants.
        harness
            .actor
            .serve(&harness.receiver)
            .continue_value()
            .expect("the run goes on");
        let waiting = waiting.try_recv().expect("the larger share admits it");
        assert!(
            harness.actor.changed_at.is_some(),
            "the new hold is synced after the change delay, not with the heartbeat"
        );
        drop((running, waiting));
    }

    #[test]
    fn the_first_sync_claims_the_full_width() {
        let mut harness = Harness::new(6, 1);
        let now = Instant::now();
        harness.actor.sync(now);
        let (report, _) = harness.actor.last_reported.unwrap();
        assert_eq!(report.wanted, 6);
        assert_eq!(harness.actor.gate.share(), 4, "half of 8 cores");
        harness.actor.sync(now);
        let (report, _) = harness.actor.last_reported.unwrap();
        assert_eq!(report.wanted, 6, "still no test: the claim stays");
        drop(harness.admit(1, false));
        harness.handle_releases();
        harness.actor.sync(now);
        let (report, _) = harness.actor.last_reported.unwrap();
        assert_eq!(report.wanted, 0, "after the first test, real demand");
    }

    #[test]
    fn syncs_publish_a_snapshot() {
        let mut harness = Harness::new(6, 1);
        // An active ledger of another major version.
        fs::write(harness.dir.path().join("ledger-v2.json"), "{}").unwrap();
        let running = harness.admit(1, false).try_recv().expect("fits");
        let _waiting = harness.admit(6, false);
        harness.actor.sync(Instant::now());

        let snapshot = harness.snapshot.borrow_and_update().clone();
        assert_eq!(
            snapshot,
            SchedulingSnapshot {
                share: 4,
                capacity: 4,
                hold_back: None,
                runs: 1,
                suspended: false,
                incompatible: true,
            }
        );
        drop(running);
    }

    #[test]
    fn a_sync_that_changes_nothing_shown_publishes_nothing() {
        let mut harness = Harness::new(6, 4);
        let out = SyncOutput {
            share: 4,
            capacity: 4,
            updated_ms: 10_000,
            hold_back: None,
            runs: 1,
            demand: TotalDemand::default(),
            reading: None,
            cpu_wait: None,
        };
        let first = harness.admit(1, false).try_recv().expect("fits");
        let before = harness.actor.report();
        harness.actor.publish(before, &out);
        harness.snapshot.borrow_and_update();

        // The run holds more, but the sync's outcome is the same.
        let second = harness.admit(1, false).try_recv().expect("fits");
        let after = harness.actor.report();
        assert_ne!(before, after);
        harness.actor.publish(after, &out);
        assert!(
            !harness.snapshot.has_changed().unwrap(),
            "the reporter is not woken up: {:?}",
            harness.snapshot.borrow()
        );
        drop((first, second));
    }

    #[test]
    fn an_unusable_ledger_fails_open_after_a_while_and_recovers() {
        let mut harness = Harness::new(6, 1);
        // A directory where the ledger file should be.
        let path = harness.ledger_path();
        fs::create_dir(&path).unwrap();
        let config = LoadAwareSchedulingConfig {
            dir: harness.dir.path().to_owned(),
        };
        let scheduling = LoadAwareScheduling::start(&config, "other".to_owned(), 4);
        assert!(scheduling.is_some(), "a failed first sync is retried");
        drop(scheduling);

        let t0 = harness.actor.last_success;
        harness.actor.sync(t0);
        assert!(
            !harness.actor.gate.is_open(),
            "a brief failure keeps the share"
        );
        assert_eq!(
            harness.actor.next_sync(t0),
            Some(t0 + CONTENDED_SYNC),
            "a failed sync is retried on the contended schedule"
        );
        harness.actor.sync(t0 + FAIL_OPEN_AFTER);
        assert!(
            harness.actor.gate.is_open(),
            "a lasting failure stops depending on the ledger"
        );
        assert!(harness.snapshot.borrow().suspended, "and says so");

        fs::remove_dir(&path).unwrap();
        harness.actor.sync(t0 + FAIL_OPEN_AFTER + CONTENDED_SYNC);
        assert!(!harness.actor.gate.is_open(), "back once the ledger works");
        assert!(!harness.snapshot.borrow().suspended);
        assert_eq!(harness.actor.gate.share(), 4);
    }

    #[test]
    fn a_busy_ledger_keeps_the_share_and_backs_off() {
        let mut harness = Harness::new(6, 1);
        let t0 = harness.actor.last_success;
        harness.actor.sync(t0);
        assert_eq!(harness.actor.gate.share(), 4, "half of 8 cores");
        let running: Vec<_> = (0..4)
            .map(|_| harness.admit(1, false).try_recv().expect("fits"))
            .collect();
        let mut waiting = harness.admit(1, false);
        harness.snapshot.borrow_and_update();

        let holder = fs::File::options()
            .read(true)
            .write(true)
            .open(harness.ledger_path())
            .unwrap();
        holder.lock().unwrap();
        let mut now = t0;
        for (busy_syncs, at) in [
            (1, CONTENDED_SYNC),
            (2, BUSY_WARN_AFTER),
            (3, FAIL_OPEN_AFTER * 4),
        ] {
            now = t0 + at;
            harness.actor.sync(now);
            let case = format!("after {busy_syncs} busy syncs");
            assert!(!harness.actor.gate.is_open(), "{case}: the gate stays shut");
            assert_eq!(harness.actor.gate.share(), 4, "{case}: the share is kept");
            assert!(waiting.try_recv().is_err(), "{case}: the test still waits");
            assert!(
                !harness.snapshot.has_changed().unwrap(),
                "{case}: nothing new is published"
            );
            assert_eq!(harness.actor.busy_syncs, busy_syncs, "{case}");
            assert_eq!(
                harness.actor.warned_busy,
                at >= BUSY_WARN_AFTER,
                "{case}: warned once the run's entry expired"
            );
            let retry_in = harness.actor.next_sync(now).unwrap() - now;
            let full = busy_retry_delay(busy_syncs, 1.0);
            assert!(
                retry_in > full / 2 && retry_in <= full,
                "{case}: retried in {retry_in:?}, within the upper half of {full:?}"
            );
        }

        drop(holder);
        harness.actor.sync(now + BUSY_RETRY_MAX);
        assert_eq!(harness.actor.busy_syncs, 0, "synced again");
        assert!(
            !harness.actor.warned_busy,
            "a later episode is warned about again"
        );
        assert!(!harness.snapshot.borrow().suspended);
        drop((running, waiting));
    }

    #[test]
    fn a_busy_ledger_is_not_an_unusable_one() {
        let mut harness = Harness::new(6, 1);
        let t0 = harness.actor.last_success;
        harness.actor.sync(t0);
        assert_eq!(harness.actor.gate.share(), 4, "half of 8 cores");
        let path = harness.ledger_path();
        // A directory where the ledger file should be.
        let make_unusable = || {
            fs::remove_file(&path).unwrap();
            fs::create_dir(&path).unwrap();
        };
        // The ledger file, locked by another run.
        let lock = || {
            fs::remove_dir(&path).unwrap();
            let holder = fs::File::create(&path).unwrap();
            holder.lock().unwrap();
            holder
        };

        make_unusable();
        let t1 = t0 + Duration::from_secs(1);
        harness.actor.sync(t1);
        assert!(
            !harness.actor.gate.is_open(),
            "a brief failure keeps the share"
        );
        harness.actor.sync(t1 + FAIL_OPEN_AFTER);
        assert!(
            harness.actor.gate.is_open(),
            "a lasting failure opens the gate"
        );
        assert!(harness.snapshot.borrow().suspended);

        let holder = lock();
        let t2 = t1 + FAIL_OPEN_AFTER + CONTENDED_SYNC;
        harness.actor.sync(t2);
        assert!(
            !harness.actor.gate.is_open(),
            "the ledger is usable again, if busy: the gate shuts"
        );
        assert_eq!(
            harness.actor.gate.share(),
            4,
            "at the share of the last sync"
        );
        assert!(!harness.snapshot.borrow().suspended, "and says so");

        drop(holder);
        make_unusable();
        harness.actor.sync(t2 + BUSY_RETRY_MAX);
        assert!(
            !harness.actor.gate.is_open(),
            "the time the ledger was busy does not count toward failing open"
        );
    }

    #[test]
    fn busy_retries_back_off_with_jitter() {
        let cases = [
            ("the first retry", 1, 1.0, BUSY_RETRY_MIN),
            ("the least jitter", 1, f64::MIN_POSITIVE, BUSY_RETRY_MIN / 2),
            ("the second retry", 2, 1.0, BUSY_RETRY_MIN * 2),
            ("some jitter", 3, 0.5, BUSY_RETRY_MIN * 3),
            ("the cap", 6, 1.0, BUSY_RETRY_MAX),
            ("many retries", u32::MAX, 1.0, BUSY_RETRY_MAX),
        ];
        for (case, busy_syncs, jitter, expected) in cases {
            assert_eq!(busy_retry_delay(busy_syncs, jitter), expected, "{case}");
        }
    }

    #[test]
    fn a_newer_ledger_that_cannot_be_read_is_left_alone() {
        let mut harness = Harness::new(6, 1);
        let path = harness.ledger_path();
        let newer = json!({ "minor": LEDGER_MINOR_VERSION + 1, "runs": 5 }).to_string();
        fs::write(&path, &newer).unwrap();
        let config = LoadAwareSchedulingConfig {
            dir: harness.dir.path().to_owned(),
        };
        assert!(
            LoadAwareScheduling::start(&config, "other".to_owned(), 4).is_none(),
            "a run that starts now proceeds without load-aware scheduling"
        );

        // A run that is under way admits freely for the rest of the run.
        let running = harness.admit(1, false).try_recv().expect("fits");
        let mut waiting = harness.admit(1, false);
        let now = Instant::now();
        harness.actor.sync(now);
        let waiting = waiting.try_recv().expect("the gate is open");
        assert!(harness.snapshot.borrow().suspended, "and says so");
        assert_eq!(harness.actor.next_sync(now), None, "and stops syncing");

        drop((running, waiting));
        let Harness {
            actor,
            requests,
            receiver,
            dir,
            ..
        } = harness;
        requests.send(Request::Stop).unwrap();
        actor.run(receiver);
        assert_eq!(fs::read_to_string(&path).unwrap(), newer, "left alone");
        drop(dir);
    }

    #[test]
    fn a_directory_that_is_a_file_disables_load_aware_scheduling() {
        let dir = Utf8TempDir::new().unwrap();
        let file = dir.path().join("not-a-dir");
        fs::write(&file, b"").unwrap();
        let config = LoadAwareSchedulingConfig { dir: file };
        assert!(LoadAwareScheduling::start(&config, "run".to_owned(), 4).is_none());
    }

    #[tokio::test]
    async fn runs_are_admitted_through_their_actors() {
        let dir = Utf8TempDir::new().unwrap();
        let a = scheduling(&dir, "a", 4);
        let b = scheduling(&dir, "b", 4);
        let ledger = Ledger::open(dir.path()).unwrap();
        let probe = || {
            let input = SyncInput {
                key: "probe",
                held: 0,
                wanted: 0,
                next_weight: 0,
                running: 0,
                cpu_wait: None,
                cores: 8,
            };
            // The actors sync in the background, so the lock may be busy.
            let runs = loop {
                match ledger.sync(input, now_ms, || signals::Sample::Unsupported) {
                    Ok(out) => break out.runs,
                    Err(LedgerError::LockTimeout { .. }) => {}
                    Err(error) => panic!("{error}"),
                }
            };
            while let Err(error) = ledger.leave("probe") {
                assert!(matches!(error, LedgerError::LockTimeout { .. }), "{error}");
            }
            runs
        };
        // Both runs synced once when they started.
        assert_eq!(probe(), 3, "a, b, and the probe");
        assert_eq!(b.subscribe().borrow().runs, 2, "b saw a and itself");

        // The floor admits both, whatever the share on this machine.
        timeout(Duration::from_secs(5), async {
            drop(a.admit(1, false).await);
            drop(a.admit(1, true).await);
        })
        .await
        .expect("admitted");

        drop(a);
        assert_eq!(probe(), 2, "a left the ledger when dropped");
        drop(b);
        assert_eq!(probe(), 1, "only the probe");
    }

    #[test]
    fn the_scheduling_dir_comes_from_the_environment_or_the_cache_dir() {
        let cache_dir = || Ok::<_, HomeDirError>(PathBuf::from("cache"));
        let default = Utf8Path::new("cache")
            .join("nextest")
            .join("load-aware-scheduling");
        let cases = [
            ("unset", None, default.clone()),
            ("empty", Some(String::new()), default),
            (
                "set",
                Some("custom".to_owned()),
                Utf8PathBuf::from("custom"),
            ),
        ];
        for (case, env_dir, expected) in cases {
            assert_eq!(
                scheduling_dir(env_dir, cache_dir).unwrap(),
                expected,
                "{case}"
            );
        }
    }
}
