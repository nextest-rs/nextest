// Copyright (c) The nextest Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

use super::{
    admission::{AdmissionGuard, Gate, Request, request_admission, threads_u32},
    ledger::{
        CAPACITY_STALE_MS, CONTROL_INTERVAL_MS, HEARTBEAT_EXPIRY_MS, Ledger, SyncInput, SyncOutput,
        unix_ms,
    },
    policy::HoldBack,
    signals::{self, Sample, TestProcess, TestProcesses},
};
use crate::{
    errors::{DisplayErrorChain, LoadAwareSchedulingDirError, LoadAwareSchedulingError},
    helpers::plural,
    test_command::SPAWNS_ARE_SERIAL,
};
use camino::Utf8PathBuf;
use etcetera::{BaseStrategy, HomeDirError, choose_base_strategy};
use rand::{RngExt, distr::OpenClosed01};
use std::{
    env, mem,
    ops::ControlFlow,
    path::PathBuf,
    sync::{
        atomic::{AtomicU64, Ordering},
        mpsc::{self, RecvTimeoutError},
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant, SystemTime},
};
use tokio::sync::{Semaphore, SemaphorePermit, watch};
use tracing::{debug, error, trace, warn};

/// While a run has tests waiting for admission, it syncs this often, so that
/// it notices capacity that other runs freed. The run that updates the
/// machine-wide capacity (the leader) always syncs this often.
const CONTENDED_SYNC: Duration = Duration::from_millis(CONTROL_INTERVAL_MS);

/// While a run has no tests waiting, it syncs only this often, to keep its
/// entry in the ledger alive. Must be well below [`HEARTBEAT_EXPIRY_MS`].
const IDLE_SYNC: Duration = Duration::from_millis(1_000);

// Leave room for at least one missed heartbeat.
const _: () = assert!(2 * IDLE_SYNC.as_millis() <= HEARTBEAT_EXPIRY_MS as u128);

/// A change in what the run holds or wants is synced this long after it
/// happened, unless it was undone by then. This collapses the brief dip
/// between one test finishing and the next one starting into no sync at all.
const CHANGE_SYNC: Duration = Duration::from_millis(100);

/// After a sync failed, the first retry is this soon.
const RETRY_MIN: Duration = Duration::from_millis(50);

/// Retries of a sync that keeps failing back off up to this interval, which
/// leaves room for at least two retries before the run fails.
const RETRY_MAX: Duration = IDLE_SYNC;

const _: () = assert!(2 * RETRY_MAX.as_millis() <= FAIL_AFTER.as_millis());

/// After syncs have failed for this long, the run warns, once until it syncs
/// again: by then, it has missed a heartbeat.
const WARN_AFTER: Duration = IDLE_SYNC;

/// After this many samples of the machine-wide signals in a row failed, the
/// run no longer offers to update the capacity, so that a run that can read
/// them takes over. At the rate the leader syncs, this is a second.
const SAMPLE_FAILURES_TO_YIELD: u32 = 4;

/// After this long without a successful sync, the run fails. Until then, it
/// keeps the share of its last successful sync, which the other runs still
/// count. By then, its file has expired: the other runs no longer count its
/// tests, and divide the capacity among themselves, so that running tests on
/// that share would oversubscribe the machine.
///
/// The actor decides this after each attempt, though, so a file system that
/// does not answer (such as a hard-mounted network file system whose server
/// is gone) blocks the actor, and with it every test that waits for admission.
const FAIL_AFTER: Duration = Duration::from_millis(HEARTBEAT_EXPIRY_MS);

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
    /// Lets one of the run's test processes start at a time where process
    /// creation is serialized anyway.
    process_starts: Semaphore,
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
    /// Whether load-aware scheduling failed, because the ledger could not be
    /// used for so long that the other runs no longer count this one. The
    /// dispatcher then cancels the run.
    pub(crate) failed: bool,
    /// Whether a ledger of another format version is in use. Its runs do not
    /// share the machine with this one.
    pub(crate) incompatible: bool,
}

impl LoadAwareScheduling {
    /// Joins the ledger in `config.dir` and starts syncing with it.
    ///
    /// `key` identifies this run in the ledger, and `test_threads` is the most
    /// this run would use on its own. Returns an error if the ledger cannot be
    /// used: the run must then fail, rather than go on unthrottled.
    pub(crate) fn start(
        config: &LoadAwareSchedulingConfig,
        key: String,
        test_threads: usize,
    ) -> Result<Self, LoadAwareSchedulingError> {
        let ledger = Ledger::open(&config.dir)?;
        let cores = thread::available_parallelism().map_or(1, |n| threads_u32(n.get()));
        // Whether this run reads the machine-wide signals decides which run
        // updates the capacity.
        let signals = !matches!(signals::read(now_ms()), Sample::Unsupported);
        let (requests, receiver) = mpsc::channel();
        let (publisher, snapshot) = watch::channel(SchedulingSnapshot::default());
        let mut actor = Actor::new(
            ledger,
            key,
            cores,
            signals,
            threads_u32(test_threads).max(1),
            requests.clone(),
            publisher,
        );
        // Sync once before any test is admitted, so that the first tests
        // start at the run's share instead of one at a time, and so that a
        // ledger that cannot be used fails the run before it starts.
        let now = Instant::now();
        let synced = actor.try_sync(now)?;
        actor.synced(now, synced);
        let handle = thread::Builder::new()
            .name("nextest-scheduling".to_owned())
            .spawn(move || actor.run(receiver))
            .map_err(LoadAwareSchedulingError::SpawnThread)?;
        Ok(Self {
            requests,
            snapshot,
            actor: Some(handle),
            next_process: AtomicU64::new(0),
            process_starts: Semaphore::new(if SPAWNS_ARE_SERIAL {
                1
            } else {
                test_threads.max(1)
            }),
        })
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

    /// Waits until an admitted test may start its process, and returns a
    /// permit to drop once the process has started, or failed to start.
    ///
    /// Where process creation is serialized within a process anyway (see
    /// [`SPAWNS_ARE_SERIAL`]), the run's test processes start one at a time,
    /// in the order the tests call this: starting a process can take long on
    /// a loaded machine, and without this, tests would wait for each other's
    /// processes to start inside the spawn, with their clocks running. The
    /// executor waits for the permit before it starts a test's clock instead.
    /// Elsewhere, this does not wait.
    pub(crate) async fn start_permit(&self) -> SemaphorePermit<'_> {
        self.process_starts
            .acquire()
            .await
            .expect("the semaphore is never closed")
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
            // The actor removes its file from the ledger on its way out. The
            // file I/O is not bounded.
            _ = actor.join();
        }
    }
}

/// What a run reports to the ledger.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct Report {
    held: u32,
    /// Of `held`, the threads of tests whose processes have not started yet.
    starting: u32,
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
    /// Whether this run reads the machine-wide signals.
    signals: bool,
    test_threads: u32,
    publisher: watch::Sender<SchedulingSnapshot>,
    /// The gate that the run's tests wait at.
    gate: Gate,
    /// The processes of the run's running tests.
    processes: TestProcesses,
    /// If true, load-aware scheduling failed: the gate admits no more tests,
    /// and the run is being cancelled.
    failed: bool,
    /// What the last successful sync reported, and when.
    last_reported: Option<(Report, Instant)>,
    /// Whether the last successful sync found this run to be the one that
    /// updates the capacity.
    leader: bool,
    /// When the report first differed from the last one synced.
    changed_at: Option<Instant>,
    /// After a failed sync, when to try again.
    retry_at: Option<Instant>,
    /// The number of syncs in a row that failed.
    failures: u32,
    /// Since when syncs have failed, if the last one did.
    failing_since: Option<Instant>,
    /// The number of samples of the machine-wide signals in a row that
    /// failed.
    sample_failures: u32,
    /// When the run stopped offering to update the capacity because its
    /// samples failed, or last checked whether it can read them again.
    yielded_at: Option<Instant>,
    /// When the last successful sync happened.
    last_success: Instant,
    /// Whether a sync has written this run's file, so that the runs that
    /// start with it can see it.
    announced: bool,
    /// Whether a sync has set the run's share: the first one only announces
    /// the run.
    sharing: bool,
    /// Whether the run was warned that it could not sync for a while, so that
    /// this is warned about once until it syncs again.
    warned: bool,
    /// When the directory was last looked at for ledgers of other format
    /// versions, and whether one was in use.
    scanned: Option<(Instant, bool)>,
}

impl Actor {
    fn new(
        ledger: Ledger,
        key: String,
        cores: u32,
        signals: bool,
        test_threads: u32,
        requests: mpsc::Sender<Request>,
        publisher: watch::Sender<SchedulingSnapshot>,
    ) -> Self {
        Self {
            ledger,
            key,
            cores,
            signals,
            test_threads,
            publisher,
            gate: Gate::new(requests),
            processes: TestProcesses::default(),
            failed: false,
            last_reported: None,
            leader: false,
            changed_at: None,
            retry_at: None,
            failures: 0,
            failing_since: None,
            sample_failures: 0,
            yielded_at: None,
            last_success: Instant::now(),
            announced: false,
            sharing: false,
            warned: false,
            scanned: None,
        }
    }

    /// Serves requests until the run is over, and syncs when something worth
    /// reporting changed, while tests wait (to notice freed capacity), and
    /// otherwise only as a heartbeat.
    fn run(mut self, receiver: mpsc::Receiver<Request>) {
        while self.serve(&receiver).is_continue() {}
        if let Err(error) = self.ledger.leave(&self.key) {
            // Harmless: the file expires on its own.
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
            Request::ProcessStarted { weight } => self.gate.process_started(weight),
            Request::ProcessStarting { weight } => self.gate.process_starting(weight),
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
            starting: self.gate.starting_low(),
            wanted: self.gate.wanted(self.test_threads),
            next_weight: self.gate.next_weight(),
            running: self.gate.running(),
        }
    }

    /// Records when the report first differed from the last one synced. A
    /// change that is undone before it is synced is not synced at all.
    ///
    /// More threads starting is no change: the run's tests start their
    /// processes all the time, and the next sync carries it anyway. Fewer is,
    /// since it may let the capacity grow.
    fn note_change(&mut self, now: Instant) {
        let current = self.report();
        let changed = self.last_reported.is_some_and(|(last, _)| {
            current.starting < last.starting
                || Report {
                    starting: 0,
                    ..last
                } != Report {
                    starting: 0,
                    ..current
                }
        });
        self.changed_at = changed.then(|| self.changed_at.unwrap_or(now));
    }

    /// When the next sync is due. A run whose scheduling failed goes on
    /// syncing, so that its remaining tests are counted again if the ledger
    /// recovers.
    fn next_sync(&self, now: Instant) -> Option<Instant> {
        if let Some(retry_at) = self.retry_at {
            return Some(retry_at);
        }
        let Some((last, at)) = self.last_reported else {
            return Some(now);
        };
        // Tests that were still starting when the run last synced, and still
        // are, are reported soon, though not as soon as a change.
        let starting_rose = self.gate.starting_low() > last.starting;
        let interval = if !self.sharing {
            // The run has only announced itself.
            CHANGE_SYNC
        } else if self.gate.waiting() == 0 && !self.leader && !starting_rose {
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

    /// Syncs once with the ledger, and handles a failure.
    fn sync(&mut self, now: Instant) {
        match self.try_sync(now) {
            Ok(synced) => self.synced(now, synced),
            Err(error) => self.sync_failed(now, &error),
        }
        // The share may have grown.
        self.gate.admit_waiters();
    }

    /// Syncs once with the ledger, and returns what was reported and learned.
    fn try_sync(&mut self, now: Instant) -> Result<(Report, SyncOutput), LoadAwareSchedulingError> {
        // Tests that stopped waiting are not reported.
        self.gate.admit_waiters();
        let report = self.report();
        let input = SyncInput {
            key: &self.key,
            held: report.held,
            starting: report.starting,
            wanted: report.wanted,
            next_weight: report.next_weight,
            running: report.running,
            cpu_wait: self.processes.sample(now),
            cores: self.cores,
            signals: self.signals,
        };
        let mut sample_failed = None;
        let out = self.ledger.sync(input, now_ms, || {
            let sample = signals::read(now_ms());
            sample_failed = Some(matches!(sample, Sample::Failed));
            sample
        })?;
        self.note_sample(now, sample_failed);
        Ok((report, out))
    }

    /// Notes whether a sample of the machine-wide signals failed, if this
    /// sync took one. After a second of failed samples, the run stops offering
    /// to update the capacity, so that a run that can read them takes over.
    fn note_sample(&mut self, now: Instant, failed: Option<bool>) {
        match failed {
            Some(true) => {
                self.sample_failures = self.sample_failures.saturating_add(1);
                if self.sample_failures >= SAMPLE_FAILURES_TO_YIELD && self.signals {
                    debug!(
                        "failed to read the machine-wide signals {} times in a row: \
                         letting another run update the load-aware scheduling capacity",
                        self.sample_failures
                    );
                    self.signals = false;
                    self.yielded_at = Some(now);
                }
            }
            Some(false) => self.sample_failures = 0,
            None => {}
        }
    }

    /// After the run stopped offering to update the capacity, checks every so
    /// often whether it can read the signals again, so that a brief failure
    /// does not take load adaptation away for good.
    fn recheck_signals(&mut self, now: Instant, read: impl FnOnce() -> Sample) {
        let Some(at) = self.yielded_at else {
            return;
        };
        if now.duration_since(at) < SCAN_INTERVAL {
            return;
        }
        if matches!(read(), Sample::Counters(_)) {
            self.signals = true;
            self.sample_failures = 0;
            self.yielded_at = None;
        } else {
            self.yielded_at = Some(now);
        }
    }

    fn synced(&mut self, now: Instant, (report, out): (Report, SyncOutput)) {
        self.processes.keep();
        self.last_reported = Some((report, now));
        self.gate.reset_starting_low();
        self.leader = out.leader;
        self.changed_at = None;
        if self.announced {
            self.gate.set_share(out.share);
            self.sharing = true;
        } else {
            // Runs that start at the same time read the ledger before any of
            // them has written its file, so each would find itself alone, and
            // take the whole capacity. So a run's first sync only announces
            // it: the run keeps starting one test at a time until its next
            // sync, shortly after, by when the runs that started with it have
            // announced themselves too.
            self.announced = true;
        }
        self.retry_at = None;
        self.failures = 0;
        self.failing_since = None;
        self.last_success = now;
        self.warned = false;
        self.recheck_signals(now, || signals::read(now_ms()));
        self.scan(now);
        self.publish(report, &out);
    }

    /// Handles a failed sync. The run keeps the share of its last successful
    /// sync, never more, and retries with backoff, until its file in the
    /// ledger has expired: then it fails.
    fn sync_failed(&mut self, now: Instant, error: &LoadAwareSchedulingError) {
        self.failures = self.failures.saturating_add(1);
        let failing_since = *self.failing_since.get_or_insert(now);
        let unsynced = now.duration_since(self.last_success);
        let jitter: f64 = rand::rng().sample(OpenClosed01);
        let retry_at = now + retry_delay(self.failures, jitter);
        if self.failed {
            debug!(
                "failed to sync with the load-aware scheduling ledger: {}",
                DisplayErrorChain::new(error)
            );
            self.retry_at = Some(retry_at);
            return;
        }
        // A sync that fails right after a long gap (for example, because the
        // machine slept, or this thread was not scheduled for a while) is
        // retried once before the run fails.
        if unsynced >= FAIL_AFTER && self.failures >= 2 {
            error!(
                "load-aware scheduling has not synced for {:.1}s, so the other runs \
                 no longer count this one: cancelling the run ({}): {}",
                unsynced.as_secs_f64(),
                LoadAwareSchedulingError::DISABLE_HINT,
                DisplayErrorChain::new(error)
            );
            self.failed = true;
            // No more tests start: the running ones finish.
            self.gate.close();
            self.publisher
                .send_if_modified(|current| !mem::replace(&mut current.failed, true));
            self.retry_at = Some(retry_at);
            return;
        }
        if now.duration_since(failing_since) >= WARN_AFTER && !self.warned {
            let share = self.gate.share();
            warn!(
                "load-aware scheduling has not synced for {:.1}s: this run keeps its \
                 share of {share} {} while it retries: {}",
                unsynced.as_secs_f64(),
                plural::test_threads_str(share),
                DisplayErrorChain::new(error)
            );
            self.warned = true;
        } else {
            debug!(
                "failed to sync with the load-aware scheduling ledger: {}",
                DisplayErrorChain::new(error)
            );
        }
        // Retry no later than the run's file expires, so that a run that
        // cannot sync stops starting tests on time.
        let deadline = self.last_success + FAIL_AFTER;
        self.retry_at = Some(if now < deadline {
            retry_at.min(deadline)
        } else {
            retry_at
        });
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

    fn publish(&self, report: Report, out: &SyncOutput) {
        let snapshot = SchedulingSnapshot {
            share: self.gate.share(),
            capacity: out.capacity,
            hold_back: out.hold_back,
            runs: out.runs,
            failed: self.failed,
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

fn log_synced(snapshot: &SchedulingSnapshot, report: Report, waiting: usize, out: &SyncOutput) {
    trace!(
        share = snapshot.share,
        capacity = snapshot.capacity,
        capacity_updated_ms = out.updated_ms,
        hold_back = ?snapshot.hold_back,
        runs = snapshot.runs,
        held = report.held,
        starting = report.starting,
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

/// The delay before the next attempt of a sync that failed `failures` times in
/// a row, given a `jitter` in (0, 1].
///
/// The delay doubles from [`RETRY_MIN`] up to [`RETRY_MAX`], and the jitter
/// picks a point in its upper half, so that runs that failed at the same time
/// (for example, because the disk was full) do not all retry at the same time.
fn retry_delay(failures: u32, jitter: f64) -> Duration {
    let base = 1u32
        .checked_shl(failures.saturating_sub(1))
        .map_or(RETRY_MAX, |factor| RETRY_MIN.saturating_mul(factor))
        .min(RETRY_MAX);
    base.mul_f64(0.5 + 0.5 * jitter.clamp(0.0, 1.0))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::runner::load_aware_scheduling::{
        ledger::{LEDGER_MAJOR_VERSION, ledger_dir_name},
        policy::TotalDemand,
    };
    use camino::Utf8Path;
    use camino_tempfile::Utf8TempDir;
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
                true,
                test_threads,
                requests,
                publisher,
            );
            actor.gate.set_share(share);
            Self {
                actor,
                receiver,
                snapshot,
                dir,
            }
        }

        /// Like [`Self::new`], for a run whose file has been in the ledger since
        /// an earlier sync, so that its syncs set its share.
        fn announced(test_threads: u32, share: u32) -> Self {
            let mut harness = Self::new(test_threads, share);
            harness.actor.announced = true;
            harness.actor.sharing = true;
            harness
        }

        /// Asks for admission, and returns where the guard arrives.
        fn admit(&mut self, weight: u32, front: bool) -> oneshot::Receiver<AdmissionGuard> {
            self.actor.gate.admit_for_test(weight, front)
        }

        /// Admits a test that fits, and starts its process.
        fn start(&mut self, weight: u32) -> AdmissionGuard {
            let mut guard = self.admit(weight, false).try_recv().expect("fits");
            guard.process_started();
            self.handle_requests();
            guard
        }

        /// Handles the process starts and releases sent by guards.
        fn handle_requests(&mut self) {
            self.actor.gate.handle_requests_for_test(&self.receiver);
        }

        fn ledger_dir(&self) -> Utf8PathBuf {
            self.dir.path().join(ledger_dir_name(LEDGER_MAJOR_VERSION))
        }

        /// Makes the ledger unusable, by putting a file where its directory
        /// should be, or usable again.
        fn set_usable(&self, usable: bool) {
            let dir = self.ledger_dir();
            if usable {
                fs::remove_file(&dir).unwrap();
            } else {
                fs::remove_dir_all(&dir).unwrap();
                fs::write(&dir, "").unwrap();
            }
        }
    }

    #[test]
    fn syncs_are_driven_by_changes_and_waiting() {
        let mut harness = Harness::announced(8, 4);
        let t0 = Instant::now();
        assert_eq!(harness.actor.next_sync(t0), Some(t0), "never synced");
        let first = harness.start(1);
        harness.actor.sync(t0);
        assert!(harness.actor.leader, "alone, the run updates the capacity");
        assert_eq!(
            harness.actor.next_sync(t0),
            Some(t0 + CONTENDED_SYNC),
            "and so syncs on the contended schedule"
        );
        // From here on, another run updates the capacity.
        harness.actor.leader = false;
        assert_eq!(
            harness.actor.next_sync(t0),
            Some(t0 + IDLE_SYNC),
            "a heartbeat only"
        );

        let t1 = t0 + Duration::from_millis(850);
        drop(first);
        harness.handle_requests();
        harness.actor.note_change(t1);
        assert_eq!(
            harness.actor.next_sync(t1),
            Some(t1 + CHANGE_SYNC),
            "a change is synced a while after it happened, not after the last sync"
        );
        let second = harness.start(1);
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
    fn a_test_is_reported_as_starting_until_its_process_started() {
        let mut harness = Harness::announced(8, 4);
        let mut first = harness.admit(2, false).try_recv().expect("fits");
        let mut second = harness.admit(1, false).try_recv().expect("fits");
        // As after a sync.
        harness.actor.gate.reset_starting_low();
        let report = harness.actor.report();
        assert_eq!(
            (report.held, report.starting, report.running),
            (3, 3, 2),
            "a test whose process has not started holds its threads, but uses no CPU yet"
        );
        harness.actor.last_reported = Some((report, Instant::now()));
        first.process_started();
        harness.handle_requests();
        let report = harness.actor.report();
        assert_eq!((report.held, report.starting, report.running), (3, 1, 2));
        harness.actor.note_change(Instant::now());
        assert!(
            harness.actor.changed_at.is_some(),
            "fewer threads starting may let the capacity grow: it is synced soon"
        );
        harness.actor.changed_at = None;
        harness.actor.last_reported = Some((
            Report {
                starting: 0,
                ..report
            },
            Instant::now(),
        ));
        harness.actor.note_change(Instant::now());
        assert_eq!(
            harness.actor.changed_at, None,
            "more threads starting alone is no change"
        );
        harness.actor.leader = false;
        let (_, at) = harness.actor.last_reported.unwrap();
        assert_eq!(
            harness.actor.next_sync(at),
            Some(at + CONTENDED_SYNC),
            "but it is synced within the contended interval, though nothing waits"
        );
        second.process_started();
        harness.handle_requests();
        drop(second);
        harness.handle_requests();
        drop(first);
        harness.handle_requests();
        let report = harness.actor.report();
        assert_eq!((report.held, report.starting, report.running), (0, 0, 0));
    }

    #[test]
    fn tests_that_a_sync_admits_are_synced_soon() {
        let mut harness = Harness::announced(8, 1);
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
        assert_eq!(
            harness.actor.gate.share(),
            1,
            "the first sync only announces the run"
        );
        // Even if no test arrives meanwhile.
        harness.actor.note_change(now);
        assert_eq!(
            harness.actor.next_sync(now),
            Some(now + CHANGE_SYNC),
            "the run syncs again shortly"
        );
        harness.actor.sync(now + CHANGE_SYNC);
        let (report, _) = harness.actor.last_reported.unwrap();
        assert_eq!(report.wanted, 6, "still no test: the claim stays");
        assert_eq!(harness.actor.gate.share(), 4, "half of 8 cores");
        drop(harness.admit(1, false));
        harness.handle_requests();
        harness.actor.sync(now);
        let (report, _) = harness.actor.last_reported.unwrap();
        assert_eq!(report.wanted, 0, "after the first test, real demand");
    }

    #[test]
    fn runs_that_start_together_do_not_each_take_the_whole_capacity() {
        let dir = Utf8TempDir::new().unwrap();
        let mut actors: Vec<_> = ["a", "b"]
            .into_iter()
            .map(|key| {
                let (requests, _receiver) = mpsc::channel();
                let (publisher, _snapshot) = watch::channel(SchedulingSnapshot::default());
                let ledger = Ledger::open(dir.path()).unwrap();
                Actor::new(ledger, key.to_owned(), 8, true, 8, requests, publisher)
            })
            .collect();
        let t0 = Instant::now();
        // a syncs before b has written its file, and so finds itself alone.
        for actor in &mut actors {
            actor.sync(t0);
            assert_eq!(actor.gate.share(), 1, "the first sync only announces");
        }
        for actor in &mut actors {
            actor.sync(t0 + CHANGE_SYNC);
        }
        let shares: Vec<_> = actors.iter().map(|actor| actor.gate.share()).collect();
        assert_eq!(shares, [2, 2], "each takes half of the capacity of 4");
    }

    #[test]
    fn syncs_publish_a_snapshot() {
        let mut harness = Harness::announced(6, 1);
        // An active ledger of another major version.
        let other = harness
            .dir
            .path()
            .join(ledger_dir_name(LEDGER_MAJOR_VERSION + 1));
        fs::create_dir(&other).unwrap();
        fs::write(other.join("run.json"), "{}").unwrap();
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
                failed: false,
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
            leader: true,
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
    fn a_failing_ledger_keeps_the_share_then_fails_the_run() {
        let mut harness = Harness::announced(6, 1);
        let t0 = harness.actor.last_success;
        harness.actor.sync(t0);
        assert_eq!(harness.actor.gate.share(), 4, "half of 8 cores");
        let running: Vec<_> = (0..4)
            .map(|_| harness.admit(1, false).try_recv().expect("fits"))
            .collect();
        let mut waiting = harness.admit(1, false);
        harness.snapshot.borrow_and_update();

        harness.set_usable(false);
        for (failures, at) in [
            (1, CONTENDED_SYNC),
            (2, WARN_AFTER),
            (3, WARN_AFTER + CONTENDED_SYNC),
        ] {
            let now = t0 + at;
            harness.actor.sync(now);
            let case = format!("after {failures} failed syncs");
            assert_eq!(harness.actor.gate.share(), 4, "{case}: the share is kept");
            assert!(waiting.try_recv().is_err(), "{case}: the test still waits");
            assert!(
                !harness.snapshot.has_changed().unwrap(),
                "{case}: nothing new is published"
            );
            assert_eq!(harness.actor.failures, failures, "{case}");
            assert_eq!(
                harness.actor.warned,
                at - CONTENDED_SYNC >= WARN_AFTER,
                "{case}: warned once syncs failed for long enough to miss a heartbeat"
            );
            let retry_in = harness.actor.next_sync(now).unwrap() - now;
            let full = retry_delay(failures, 1.0);
            assert!(
                retry_in > full / 2 && retry_in <= full,
                "{case}: retried in {retry_in:?}, within the upper half of {full:?}"
            );
        }

        let mut now = t0 + FAIL_AFTER - Duration::from_millis(100);
        harness.actor.sync(now);
        assert_eq!(
            harness.actor.next_sync(now),
            Some(t0 + FAIL_AFTER),
            "the last retry is when the run's file expires"
        );

        harness.set_usable(true);
        now += RETRY_MAX;
        harness.actor.sync(now);
        assert_eq!(harness.actor.failures, 0, "synced again");
        assert!(
            !harness.actor.warned,
            "a later episode is warned about again"
        );
        assert!(!harness.snapshot.borrow_and_update().failed);

        // A failure that lasts until the run's file expired fails the run.
        harness.set_usable(false);
        harness.actor.sync(now + CONTENDED_SYNC);
        assert!(!harness.actor.failed, "a brief failure does not");
        harness.actor.sync(now + FAIL_AFTER);
        assert!(harness.actor.failed, "a lasting failure does");
        assert!(
            harness.snapshot.borrow_and_update().failed,
            "and tells the dispatcher"
        );
        assert!(
            harness.actor.next_sync(now + FAIL_AFTER).is_some(),
            "the run goes on syncing, so that its running tests are counted again \
             if the ledger recovers"
        );
        drop(running);
        harness.handle_requests();
        assert!(
            waiting.try_recv().is_err(),
            "no more tests start, even with nothing running"
        );

        harness.set_usable(true);
        harness.actor.sync(now + FAIL_AFTER + RETRY_MAX);
        assert_eq!(harness.actor.failures, 0, "the ledger recovered");
        assert!(
            harness.snapshot.borrow().failed,
            "but the run is still cancelled"
        );
        assert!(waiting.try_recv().is_err(), "and starts no more tests");
    }

    #[test]
    fn a_failure_after_a_long_gap_is_retried_once() {
        // For example, the machine slept, or this thread was not scheduled.
        let mut harness = Harness::new(6, 1);
        let t0 = harness.actor.last_success;
        harness.actor.sync(t0);
        harness.set_usable(false);
        let late = t0 + FAIL_AFTER * 2;
        harness.actor.sync(late);
        assert!(!harness.actor.failed, "the first failure is retried");
        let retry_at = harness.actor.next_sync(late).unwrap();
        assert!(retry_at <= late + RETRY_MIN, "soon");
        harness.actor.sync(retry_at);
        assert!(harness.actor.failed, "the retry fails the run");
    }

    #[test]
    fn a_run_whose_samples_fail_lets_another_lead_for_a_while() {
        let mut harness = Harness::new(6, 1);
        let t0 = Instant::now();
        for _ in 1..SAMPLE_FAILURES_TO_YIELD {
            harness.actor.note_sample(t0, Some(true));
        }
        harness.actor.note_sample(t0, None);
        assert!(harness.actor.signals, "a few failed samples do not count");
        harness.actor.note_sample(t0, Some(true));
        assert!(!harness.actor.signals, "a second of them does");

        harness
            .actor
            .recheck_signals(t0 + CONTENDED_SYNC, || panic!("checked too early"));
        harness
            .actor
            .recheck_signals(t0 + SCAN_INTERVAL, || Sample::Failed);
        assert!(!harness.actor.signals, "the signals still fail");
        let later = t0 + SCAN_INTERVAL * 2;
        harness
            .actor
            .recheck_signals(later, || Sample::Counters(signals::Counters::default()));
        assert!(harness.actor.signals, "the run can lead again");
        harness
            .actor
            .recheck_signals(later + SCAN_INTERVAL, || panic!("no more checks"));
    }

    #[test]
    fn retries_back_off_with_jitter() {
        let cases = [
            ("the first retry", 1, 1.0, RETRY_MIN),
            ("the least jitter", 1, f64::MIN_POSITIVE, RETRY_MIN / 2),
            ("the second retry", 2, 1.0, RETRY_MIN * 2),
            ("some jitter", 3, 0.5, RETRY_MIN * 3),
            ("the cap", 6, 1.0, RETRY_MAX),
            ("many retries", u32::MAX, 1.0, RETRY_MAX),
        ];
        for (case, failures, jitter, expected) in cases {
            assert_eq!(retry_delay(failures, jitter), expected, "{case}");
        }
    }

    #[test]
    fn a_ledger_that_cannot_be_used_fails_the_run_at_start() {
        let dir = Utf8TempDir::new().unwrap();
        let file = dir.path().join("not-a-dir");
        fs::write(&file, b"").unwrap();
        // The directory, or the ledger directory in it, is a file.
        let ledger_dir = dir.path().join("dir");
        fs::create_dir(&ledger_dir).unwrap();
        fs::write(ledger_dir.join(ledger_dir_name(LEDGER_MAJOR_VERSION)), b"").unwrap();
        for dir in [file, ledger_dir] {
            let config = LoadAwareSchedulingConfig { dir: dir.clone() };
            let error = LoadAwareScheduling::start(&config, "run".to_owned(), 4)
                .expect_err("the ledger cannot be used");
            assert!(
                matches!(&error, LoadAwareSchedulingError::Io { path, .. } if path.starts_with(&dir)),
                "the error names the path: {error}"
            );
        }
    }

    #[tokio::test]
    async fn runs_are_admitted_through_their_actors() {
        let dir = Utf8TempDir::new().unwrap();
        let a = scheduling(&dir, "a", 4);
        let b = scheduling(&dir, "b", 4);
        let mut ledger = Ledger::open(dir.path()).unwrap();
        let mut probe = || {
            let input = SyncInput {
                key: "probe",
                held: 0,
                starting: 0,
                wanted: 0,
                next_weight: 0,
                running: 0,
                cpu_wait: None,
                cores: 8,
                signals: false,
            };
            let runs = ledger
                .sync(input, now_ms, || Sample::Unsupported)
                .expect("the probe synced")
                .runs;
            ledger.leave("probe").expect("the probe left");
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
