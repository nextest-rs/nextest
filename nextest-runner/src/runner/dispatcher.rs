// Copyright (c) The nextest Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! The controller for the test runner.
//!
//! This module interfaces with the external world and the test executor. It
//! receives events from the executor and from other inputs (e.g. signal and
//! input handling), and sends events to the reporter.

use super::{
    RunUnitRequest, RunnerTaskState, ShutdownRequest,
    global_timeout::{GlobalTimeoutClock, InFlight},
};
use crate::{
    config::{
        elements::{FlakyResult, MaxFail, TerminateMode},
        scripts::{ScriptId, SetupScriptConfig},
    },
    errors::LoadAwareSchedulingError,
    input::{InputEvent, InputHandler},
    list::{OwnedTestInstanceId, TestInstance, TestInstanceId, TestInstanceIdKey, TestList},
    output_spec::LiveSpec,
    reporter::events::{
        CancelReason, ChildExecutionOutputDescription, ExecuteStatus, ExecutionResultDescription,
        ExecutionStatuses, FailureDescription, FinalRunStats, InfoResponse, ReporterEvent,
        RunFinishedStats, RunOutcome, RunStats, SchedulingProgress, SchedulingSummary,
        StressFinalRunStats, StressIndex, StressProgress, StressRunStats, TestEvent, TestEventKind,
        TestsNotSeen,
    },
    runner::{
        ExecutorEvent, RunUnitQuery, SchedulingSnapshot, SignalRequest, StressCondition,
        StressCount,
    },
    signal::{
        JobControlEvent, ShutdownEvent, ShutdownSignalEvent, SignalEvent, SignalHandler,
        SignalInfoEvent,
    },
    time::{StopwatchStart, local_now},
    usdt::fire_usdt,
};
use debug_ignore::DebugIgnore;
use futures::future::{Fuse, FusedFuture};
use iddqd::{IdOrdItem, IdOrdMap, id_upcast};
use quick_junit::ReportUuid;
use std::{
    collections::{BTreeSet, HashSet},
    env, future, mem,
    pin::Pin,
    time::Duration,
};
use tokio::{
    sync::{
        mpsc::{UnboundedReceiver, UnboundedSender, unbounded_channel},
        oneshot,
        watch::{self, error::RecvError},
    },
    time::MissedTickBehavior,
};
use tracing::{debug, error};

/// Context for the dispatcher.
///
/// This struct is responsible for coordinating events from the outside world
/// and communicating with the executor.
#[derive(Clone)]
#[derive_where::derive_where(Debug)]
pub(super) struct DispatcherContext<'a, F> {
    callback: DebugIgnore<F>,
    run_id: ReportUuid,
    profile_name: String,
    cli_args: Vec<String>,
    stopwatch: StopwatchStart,
    run_stats: RunStats,
    max_fail: MaxFail,
    global_timeout: Duration,
    // The global timeout's clock, if load-aware scheduling is enabled and a
    // global timeout is set: tests that wait for load-aware scheduling don't
    // count against it.
    global_timeout_clock: Option<GlobalTimeoutClock>,
    running_setup_script: Option<ContextSetupScript<'a>>,
    running_tests: IdOrdMap<ContextTestInstance<'a>>,
    // Tests waiting for load-aware scheduling before they start. These are
    // not counted as running.
    waiting_tests: IdOrdMap<WaitingTestInstance<'a>>,
    scheduling: Option<DispatcherSchedulingContext<'a>>,
    signal_count: Option<SignalCount>,
    stress_cx: DispatcherStressContext,
    tick_interval: Duration,
    rerun_cx: DispatcherRerunContext,
    #[cfg(test)]
    disable_signal_3_times_panic: bool,
}

impl<'a, F> DispatcherContext<'a, F>
where
    F: FnMut(ReporterEvent<'a>) + Send,
{
    #[expect(clippy::too_many_arguments)]
    pub(super) fn new(
        callback: F,
        run_id: ReportUuid,
        profile_name: &str,
        cli_args: Vec<String>,
        initial_run_count: usize,
        max_fail: MaxFail,
        global_timeout: Duration,
        stress_condition: Option<StressCondition>,
        expected_outstanding: Option<BTreeSet<OwnedTestInstanceId>>,
        scheduling: Option<watch::Receiver<SchedulingSnapshot>>,
    ) -> Self {
        // Tick every 50ms by default.
        let tick_interval_ms = env::var("NEXTEST_PROGRESS_TICK_INTERVAL_MS")
            .ok()
            .and_then(|interval| interval.parse::<u64>().ok())
            .unwrap_or(50);
        Self {
            callback: DebugIgnore(callback),
            run_id,
            stopwatch: crate::time::stopwatch(),
            profile_name: profile_name.to_owned(),
            cli_args,
            run_stats: RunStats {
                initial_run_count,
                ..RunStats::default()
            },
            max_fail,
            global_timeout,
            global_timeout_clock: None,
            running_setup_script: None,
            running_tests: IdOrdMap::new(),
            waiting_tests: IdOrdMap::new(),
            scheduling: scheduling.map(|snapshots| DispatcherSchedulingContext {
                snapshots,
                waited: HashSet::new(),
                summary: SchedulingSummary::default(),
            }),
            signal_count: None,
            stress_cx: DispatcherStressContext::new(stress_condition),
            tick_interval: Duration::from_millis(tick_interval_ms),
            rerun_cx: DispatcherRerunContext::new(expected_outstanding),
            #[cfg(test)]
            disable_signal_3_times_panic: false,
        }
    }

    /// Runs the dispatcher to completion, until `resp_rx` is closed.
    ///
    /// `executor_rx` is the main communication channel between the dispatcher
    /// and the executor. It receives events, but some of those events also
    /// include senders for the dispatcher to communicate back to the executor.
    ///
    /// This is expected to be spawned as a task via [`async_scoped`].
    pub(super) async fn run(
        &mut self,
        mut executor_rx: UnboundedReceiver<ExecutorEvent<'a>>,
        signal_handler: &mut SignalHandler,
        input_handler: &mut InputHandler,
        mut report_cancel_rx: Pin<&mut Fuse<oneshot::Receiver<()>>>,
    ) -> RunnerTaskState {
        let mut signals_done = false;
        let mut inputs_done = false;
        let mut scheduling_done = false;
        // For stress tests, this function is called for each sub-run -- in
        // other words, we reinitialize the global timeout for each sub-run.
        let mut global_timeout_sleep =
            std::pin::pin!(crate::time::pausable_sleep(self.global_timeout));
        let mut global_timeout_fired = false;
        self.global_timeout_clock = (self.scheduling.is_some()
            && GlobalTimeoutClock::is_set(self.global_timeout))
        .then(|| GlobalTimeoutClock::new(self.global_timeout, self.stopwatch.snapshot().active));

        // This is the interval at which tick events are sent to the reporter.
        let mut tick_interval = tokio::time::interval(self.tick_interval);
        tick_interval.set_missed_tick_behavior(MissedTickBehavior::Skip);

        loop {
            // Tests that started, finished or began or ended a wait for
            // load-aware scheduling change how fast the global timeout's clock
            // runs.
            if let Some(remaining) = self.update_global_timeout_clock() {
                global_timeout_sleep.as_mut().reset(remaining);
            }

            let internal_event = tokio::select! {
                _ = &mut global_timeout_sleep, if !global_timeout_fired => {
                    global_timeout_fired = true;
                    InternalEvent::GlobalTimeout
                },
                _ = tick_interval.tick() => {
                    InternalEvent::Tick
                },
                internal_event = executor_rx.recv() => {
                    match internal_event {
                        Some(event) => InternalEvent::Executor(event),
                        None => {
                            // All runs have been completed.
                            break RunnerTaskState::finished_no_children();
                        }
                    }
                },
                internal_event = signal_handler.recv(), if !signals_done => {
                    match internal_event {
                        Some(event) => InternalEvent::Signal(event),
                        None => {
                            signals_done = true;
                            continue;
                        }
                    }
                },
                res = scheduling_changed(&mut self.scheduling), if !scheduling_done => {
                    match res {
                        Ok(()) => InternalEvent::SchedulingChanged,
                        Err(_) => {
                            // Load-aware scheduling stopped during the run,
                            // which only happens if its thread panicked.
                            scheduling_done = true;
                            InternalEvent::SchedulingStopped
                        }
                    }
                }
                internal_event = input_handler.recv(), if !inputs_done => {
                    match internal_event {
                        Some(event) => InternalEvent::Input(event),
                        None => {
                            inputs_done = true;
                            continue;
                        }
                    }
                }
                res = &mut report_cancel_rx, if !report_cancel_rx.as_ref().is_terminated() => {
                    match res {
                        Ok(()) => {
                            InternalEvent::ReportCancel
                        }
                        Err(_) => {
                            // In normal operation, the sender is kept alive
                            // until the end of the run, so this should never
                            // fail. However there are circumstances around
                            // shutdown where it may be possible that the sender
                            // isn't kept alive. In those cases, we just ignore
                            // the error and carry on.
                            debug!(
                                "report_cancel_rx was dropped early: \
                                 shutdown ordering issue?",
                            );
                            continue;
                        }
                    }
                }
            };

            match self.handle_event(internal_event) {
                #[cfg(unix)]
                HandleEventResponse::JobControl(JobControlEvent::Stop) => {
                    // This is in reality bounded by the number of tests
                    // currently running.
                    let (status_tx, mut status_rx) = unbounded_channel();
                    self.broadcast_request(RunUnitRequest::Signal(SignalRequest::Stop(status_tx)));

                    debug!(
                        remaining = status_rx.sender_strong_count(),
                        "stopping tests"
                    );

                    // There's a possibility of a race condition between a test
                    // exiting and sending the message to the receiver. For that
                    // reason, don't wait more than 100ms on children to stop.
                    let mut sleep = std::pin::pin!(tokio::time::sleep(Duration::from_millis(100)));

                    loop {
                        tokio::select! {
                            res = status_rx.recv() => {
                                debug!(
                                    res = ?res,
                                    remaining = status_rx.sender_strong_count(),
                                    "test stopped",
                                );
                                if res.is_none() {
                                    // No remaining message in the channel's
                                    // buffer.
                                    break;
                                }
                            }
                            _ = &mut sleep => {
                                debug!(
                                    remaining = status_rx.sender_strong_count(),
                                    "timeout waiting for tests to stop, ignoring",
                                );
                                break;
                            }
                        };
                    }

                    // Restore the terminal state.
                    input_handler.suspend();

                    // Pause the global timeout while suspended.
                    global_timeout_sleep.as_mut().pause();

                    // Also pause the stress stopwatch while suspended.
                    self.stress_cx.pause_stopwatch();

                    // Now stop nextest itself.
                    super::os::raise_stop();
                }
                #[cfg(unix)]
                HandleEventResponse::JobControl(JobControlEvent::Continue) => {
                    // Nextest has been resumed. Resume the input handler, as well as all the tests.
                    input_handler.resume();

                    // Resume the global timeout.
                    global_timeout_sleep.as_mut().resume();

                    // Also resume the stress stopwatch.
                    self.stress_cx.resume_stopwatch();

                    self.broadcast_request(RunUnitRequest::Signal(SignalRequest::Continue));
                }
                HandleEventResponse::Info(_) => {
                    // In reality, this is bounded by the number of
                    // tests running at the same time.
                    let (sender, mut receiver) = unbounded_channel();
                    let total = self
                        .broadcast_request(RunUnitRequest::Query(RunUnitQuery::GetInfo(sender)));

                    self.info_started(total);
                    debug!(expected = total, "waiting for info responses");
                    self.collect_info_responses(&mut receiver, total).await;
                }
                HandleEventResponse::Cancel(cancel) => {
                    // A cancellation notice was received.
                    match cancel {
                        // Some of the branches here don't do anything, but are specified
                        // for readability.
                        CancelEvent::Report => {
                            // An error was produced by the reporter, and cancellation has
                            // begun.
                            self.broadcast_request(RunUnitRequest::OtherCancel);
                        }
                        CancelEvent::TestFailure => {
                            // A test failure has caused cancellation to begin.
                            self.broadcast_request(RunUnitRequest::OtherCancel);
                        }
                        CancelEvent::LoadAwareSchedulingFailure => {
                            // Load-aware scheduling failed. The running tests
                            // were admitted within the run's share, so they
                            // finish, but no more start.
                            self.broadcast_request(RunUnitRequest::OtherCancel);
                        }
                        CancelEvent::GlobalTimeout => {
                            // The global timeout has expired, causing cancellation to begin.
                            self.broadcast_request(RunUnitRequest::Signal(
                                SignalRequest::Shutdown(ShutdownRequest::Once(
                                    ShutdownEvent::TERMINATE,
                                )),
                            ));
                        }
                        CancelEvent::Signal(req) => {
                            // A signal has caused cancellation to begin. Let all the child
                            // processes know about the signal, and continue to handle
                            // events.
                            //
                            // Ignore errors here: if there are no receivers to cancel, so
                            // be it. Also note the ordering here: cancelled_ref is set
                            // *before* this is sent.
                            self.broadcast_request(RunUnitRequest::Signal(
                                SignalRequest::Shutdown(req),
                            ));
                        }
                    }
                }
                HandleEventResponse::None => {}
            }
        }
    }

    pub(super) fn run_started(&mut self, test_list: &'a TestList, test_threads: usize) {
        let (stress_count, stress_infinite, stress_duration_nanos) =
            match self.stress_cx.condition() {
                Some(StressCondition::Count(StressCount::Count { count })) => {
                    (Some(count.get()), false, None)
                }
                Some(StressCondition::Count(StressCount::Infinite)) => (None, true, None),
                Some(StressCondition::Duration(duration)) => {
                    (None, false, Some(duration.as_nanos() as u64))
                }
                None => (None, false, None),
            };
        fire_usdt!(UsdtRunStart {
            run_id: self.run_id,
            profile_name: self.profile_name.clone(),
            total_tests: test_list.test_count(),
            filter_count: test_list.run_count(),
            test_threads,
            stress_count,
            stress_infinite,
            stress_duration_nanos,
        });

        self.basic_callback(TestEventKind::RunStarted {
            test_list,
            run_id: self.run_id,
            profile_name: self.profile_name.clone(),
            cli_args: self.cli_args.clone(),
            stress_condition: self.stress_cx.condition(),
        });
        self.scheduling_updated();
    }

    pub(super) fn stress_sub_run_started(&mut self, progress: StressProgress) {
        // Reset run stats since we're starting over. Do this here rather than
        // in stress_sub_run_finished because we sometimes fetch run_stats after
        // stress_sub_run_finished and want it to be accurate until the next
        // sub-run starts.
        let sub_stats = self.run_stats;
        self.run_stats = RunStats {
            initial_run_count: sub_stats.initial_run_count,
            ..Default::default()
        };

        // Fire the USDT probe for stress sub-run start.
        let (stress_current, stress_total) = match &progress {
            StressProgress::Count {
                total,
                completed,
                elapsed: _,
            } => {
                let total = match total {
                    StressCount::Count { count } => Some(count.get()),
                    StressCount::Infinite => None,
                };
                (*completed, total)
            }
            StressProgress::Time {
                total: _,
                elapsed: _,
                completed,
            } => (*completed, None),
        };
        fire_usdt!(UsdtStressSubRunStart {
            stress_sub_run_id: progress.unique_id(self.run_id),
            run_id: self.run_id,
            profile_name: self.profile_name.clone(),
            stress_current,
            stress_total,
            elapsed_nanos: self.stopwatch.snapshot().active.as_nanos() as u64,
        });

        self.basic_callback(TestEventKind::StressSubRunStarted { progress })
    }

    pub(super) fn stress_sub_run_finished(&mut self) -> StressLoopAction {
        let sub_final_stats = self.run_stats.summarize_final();
        let sub_elapsed = self.stress_cx.mark_completed(sub_final_stats);
        let progress = self
            .stress_progress()
            .expect("stress_sub_run_finished called in non-stress test context");

        // Fire the USDT probe for stress sub-run done.
        let (stress_current, stress_total) = match &progress {
            StressProgress::Count {
                total,
                completed,
                elapsed: _,
            } => {
                let total = match total {
                    StressCount::Count { count } => Some(count.get()),
                    StressCount::Infinite => None,
                };
                (*completed - 1, total)
            }
            StressProgress::Time {
                total: _,
                elapsed: _,
                completed,
            } => (*completed - 1, None),
        };
        fire_usdt!(UsdtStressSubRunDone {
            stress_sub_run_id: progress.unique_id(self.run_id),
            run_id: self.run_id,
            profile_name: self.profile_name.clone(),
            stress_current,
            stress_total,
            elapsed_nanos: self.stopwatch.snapshot().active.as_nanos() as u64,
            sub_run_duration_nanos: sub_elapsed.as_nanos() as u64,
            total_tests: self.run_stats.initial_run_count,
            passed: self.run_stats.passed,
            failed: self.run_stats.failed_count(),
            skipped: self.run_stats.skipped,
        });

        self.basic_callback(TestEventKind::StressSubRunFinished {
            progress,
            sub_elapsed,
            sub_stats: self.run_stats,
        });

        // Re-read progress after the callback so reporter time counts toward
        // elapsed (this is a small detail).
        let next_progress = self
            .stress_progress()
            .expect("stress_sub_run_finished is called only in a stress run");
        StressLoopAction::after_sub_run(
            sub_final_stats,
            self.run_stats.cancel_reason,
            next_progress,
        )
    }

    pub(super) fn stress_index(&self) -> Option<StressIndex> {
        self.stress_cx.stress_index()
    }

    pub(super) fn stress_progress(&self) -> Option<StressProgress> {
        self.stress_cx.progress(self.stopwatch.snapshot().active)
    }

    #[inline]
    fn basic_callback(&mut self, kind: TestEventKind<'a>) {
        let snapshot = self.stopwatch.snapshot();
        let event = TestEvent {
            // We'd previously add up snapshot.start_time + snapshot.active +
            // paused, but that isn't resilient to clock changes. Instead, use
            // `local_now()` time (which isn't necessarily monotonic) along
            // with snapshot.active (which is almost always monotonic).
            timestamp: local_now(),
            elapsed: snapshot.active,
            kind,
        };
        (self.callback)(ReporterEvent::Test(Box::new(event)))
    }

    #[inline]
    fn callback_none_response(&mut self, kind: TestEventKind<'a>) -> HandleEventResponse {
        self.basic_callback(kind);
        HandleEventResponse::None
    }

    fn handle_event(&mut self, event: InternalEvent<'a>) -> HandleEventResponse {
        match event {
            InternalEvent::Tick => {
                (self.callback)(ReporterEvent::Tick);
                HandleEventResponse::None
            }
            InternalEvent::SchedulingChanged => {
                self.scheduling_updated();
                let failed = self
                    .scheduling
                    .as_ref()
                    .is_some_and(|scheduling| scheduling.snapshots.borrow().failed);
                if failed {
                    self.begin_cancel(
                        CancelReason::LoadAwareSchedulingFailure,
                        CancelEvent::LoadAwareSchedulingFailure,
                    )
                } else {
                    HandleEventResponse::None
                }
            }
            InternalEvent::SchedulingStopped => {
                // Tests that wait for admission would wait forever, and running
                // more tests unthrottled could oversubscribe the machine.
                error!(
                    "load-aware scheduling stopped unexpectedly: cancelling the run ({})",
                    LoadAwareSchedulingError::DISABLE_HINT
                );
                self.begin_cancel(
                    CancelReason::LoadAwareSchedulingFailure,
                    CancelEvent::LoadAwareSchedulingFailure,
                )
            }
            InternalEvent::Executor(ExecutorEvent::SetupScriptStarted {
                stress_index,
                script_id,
                config,
                program,
                index,
                total,
                req_rx_tx,
            }) => {
                if self.run_stats.cancel_reason.is_some() {
                    // The run has been cancelled: don't start any new units.
                    return HandleEventResponse::None;
                }

                let (req_tx, req_rx) = unbounded_channel();

                // Write the status line before unblocking the executor (same
                // reasoning as the Started case below).
                self.basic_callback(TestEventKind::SetupScriptStarted {
                    stress_index,
                    index,
                    total,
                    script_id: script_id.clone(),
                    program,
                    args: config.command.args.clone(),
                    no_capture: config.no_capture(),
                });

                match req_rx_tx.send(req_rx) {
                    Ok(_) => {}
                    Err(_) => {
                        // The test task died?
                        debug!(?script_id, "test task died, ignoring");
                        return HandleEventResponse::None;
                    }
                }
                self.new_setup_script(script_id, config, index, total, req_tx);
                HandleEventResponse::None
            }
            InternalEvent::Executor(ExecutorEvent::SetupScriptSlow {
                stress_index,
                script_id,
                config,
                program,
                elapsed,
                will_terminate,
            }) => {
                // Fire the USDT probe for setup script slow.
                fire_usdt!(UsdtSetupScriptSlow {
                    id: script_id.unique_id(self.run_id, stress_index.map(|s| s.current)),
                    run_id: self.run_id,
                    script_id: script_id.to_string(),
                    program: program.clone(),
                    args: config.command.args.clone(),
                    elapsed_nanos: elapsed.as_nanos() as u64,
                    will_terminate: will_terminate.is_some(),
                    stress_current: stress_index.map(|s| s.current),
                    stress_total: stress_index.and_then(|s| s.total_get()),
                });

                self.callback_none_response(TestEventKind::SetupScriptSlow {
                    stress_index,
                    script_id,
                    program,
                    args: config.command.args.clone(),
                    elapsed,
                    will_terminate: will_terminate.is_some(),
                })
            }
            InternalEvent::Executor(ExecutorEvent::SetupScriptFinished {
                stress_index,
                script_id,
                config,
                program,
                index,
                total,
                status,
            }) => {
                self.finish_setup_script();
                self.run_stats.on_setup_script_finished(&status);

                // Fire the setup-script-done probe, extracting the exit code
                // from the result if available.
                let exit_code = match &status.result {
                    ExecutionResultDescription::Fail {
                        failure: FailureDescription::ExitCode { code },
                        ..
                    } => Some(*code),
                    _ => None,
                };

                // Extract stdout and stderr lengths from the output.
                let (stdout_len, stderr_len) = match &status.output {
                    ChildExecutionOutputDescription::Output { output, .. } => {
                        output.stdout_stderr_len()
                    }
                    ChildExecutionOutputDescription::StartError(_) => (None, None),
                };

                fire_usdt!(UsdtSetupScriptDone {
                    id: script_id.unique_id(self.run_id, stress_index.map(|s| s.current)),
                    run_id: self.run_id,
                    script_id: script_id.to_string(),
                    program: program.clone(),
                    args: config.command.args.clone(),
                    result: status.result.as_static_str(),
                    exit_code,
                    duration_nanos: status.time_taken.as_nanos() as u64,
                    stress_current: stress_index.map(|s| s.current),
                    stress_total: stress_index.and_then(|s| s.total_get()),
                    stdout_len,
                    stderr_len,
                });

                // Setup scripts failing always cause the entire test run to be cancelled
                // (--no-fail-fast is ignored).
                let fail_cancel = !status.result.is_success();

                self.basic_callback(TestEventKind::SetupScriptFinished {
                    stress_index,
                    index,
                    total,
                    script_id,
                    program,
                    args: config.command.args.clone(),
                    no_capture: config.no_capture(),
                    junit_store_success_output: config.junit.store_success_output,
                    junit_store_failure_output: config.junit.store_failure_output,
                    run_status: status,
                });

                if fail_cancel {
                    self.begin_cancel(CancelReason::SetupScriptFailure, CancelEvent::TestFailure)
                } else {
                    HandleEventResponse::None
                }
            }
            InternalEvent::Executor(ExecutorEvent::WaitingForAdmission {
                stress_index,
                test_instance,
                threads,
                req_rx_tx,
            }) => {
                if self.run_stats.cancel_reason.is_some() {
                    // The run has been cancelled: dropping req_rx_tx ends the
                    // unit, as for Started below.
                    return HandleEventResponse::None;
                }

                let (req_tx, req_rx) = unbounded_channel();
                if req_rx_tx.send(req_rx).is_err() {
                    // The test task died?
                    debug!(test = ?test_instance.id(), "test task died, ignoring");
                    return HandleEventResponse::None;
                }
                self.new_waiting_test(test_instance, req_tx, threads);
                self.basic_callback(TestEventKind::TestWaiting {
                    stress_index,
                    test_instance: test_instance.id(),
                    running: self.running(),
                });
                self.scheduling_updated();
                HandleEventResponse::None
            }
            InternalEvent::Executor(ExecutorEvent::Started {
                stress_index,
                test_instance,
                threads,
                slot_assignment,
                command_line,
                req_rx_tx,
                flaky_result,
            }) => {
                if self.run_stats.cancel_reason.is_some() {
                    // The run has been cancelled: don't start any new units.
                    return HandleEventResponse::None;
                }

                // A test that waited for load-aware scheduling stops waiting:
                // dropping its request channel is fine, since the executor
                // already dropped the other end.
                let waited = self.finish_waiting_test(test_instance.id());

                let (req_tx, req_rx) = unbounded_channel();

                // Write the status line before unblocking the executor. The
                // executor spawns the child process immediately after receiving
                // this ack, and in no-capture / interceptor mode the child
                // inherits stderr. Writing the status line first prevents
                // interleaving between the status line and the child's output.
                //
                // Use running() + 1 because new_test hasn't been called yet (it
                // must happen after the successful send to avoid orphaned
                // state on failure).
                self.basic_callback(TestEventKind::TestStarted {
                    stress_index,
                    test_instance: test_instance.id(),
                    slot_assignment,
                    current_stats: self.run_stats,
                    running: self.running() + 1,
                    command_line,
                });

                match req_rx_tx.send(req_rx) {
                    Ok(_) => {}
                    Err(_) => {
                        // The test task died?
                        debug!(test = ?test_instance.id(), "test task died, ignoring");
                        return HandleEventResponse::None;
                    }
                }
                self.new_test(test_instance, req_tx, flaky_result, threads);
                if waited {
                    self.scheduling_updated();
                }
                HandleEventResponse::None
            }
            InternalEvent::Executor(ExecutorEvent::Slow {
                stress_index,
                test_instance,
                retry_data,
                elapsed,
                will_terminate,
            }) => {
                // Fire the test-slow probe.
                fire_usdt!(UsdtTestAttemptSlow {
                    attempt_id: test_instance.id().attempt_id(
                        self.run_id,
                        stress_index.map(|s| s.current),
                        retry_data.attempt,
                    ),
                    run_id: self.run_id,
                    binary_id: test_instance.suite_info.binary_id.clone(),
                    test_name: test_instance.name.to_owned(),
                    attempt: retry_data.attempt,
                    total_attempts: retry_data.total_attempts,
                    elapsed_nanos: elapsed.as_nanos() as u64,
                    will_terminate: will_terminate.is_some(),
                    stress_current: stress_index.map(|s| s.current),
                    stress_total: stress_index.and_then(|s| s.total_get()),
                });

                self.callback_none_response(TestEventKind::TestSlow {
                    stress_index,
                    test_instance: test_instance.id(),
                    retry_data,
                    elapsed,
                    will_terminate: will_terminate.is_some(),
                })
            }
            InternalEvent::Executor(ExecutorEvent::AttemptFailedWillRetry {
                stress_index,
                test_instance,
                failure_output,
                run_status,
                delay_before_next_attempt,
            }) => {
                self.test_attempt_failed_will_retry(test_instance.id(), run_status.clone());
                self.callback_none_response(TestEventKind::TestAttemptFailedWillRetry {
                    stress_index,
                    test_instance: test_instance.id(),
                    failure_output,
                    run_status,
                    delay_before_next_attempt,
                    running: self.running(),
                })
            }
            InternalEvent::Executor(ExecutorEvent::WaitingForReadmission {
                stress_index,
                test_instance,
            }) => {
                if self.run_stats.cancel_reason.is_some() {
                    // A cancelled run starts no retry. The unit may have
                    // missed the cancellation while its attempt ran, so end
                    // its wait by dropping its channel: it exits without a
                    // Finished event, so stop tracking it here, as for
                    // RetryStarted.
                    self.running_tests.remove(test_instance.id());
                    return HandleEventResponse::None;
                }

                let now = self.stopwatch.snapshot().active;
                self.running_tests
                    .get_mut(test_instance.id())
                    .expect("existing test instance expected but not found")
                    .start_waiting(now);
                self.basic_callback(TestEventKind::TestWaiting {
                    stress_index,
                    test_instance: test_instance.id(),
                    running: self.running(),
                });
                self.scheduling_updated();
                HandleEventResponse::None
            }
            InternalEvent::Executor(ExecutorEvent::RetryStarted {
                stress_index,
                test_instance,
                slot_assignment,
                retry_data,
                command_line,
                tx,
            }) => {
                if self.run_stats.cancel_reason.is_some() {
                    // The run has been cancelled: don't send a message over the tx and don't start
                    // any new units. The unit exits without sending a Finished
                    // event, so stop tracking it here.
                    self.running_tests.remove(test_instance.id());
                    return HandleEventResponse::None;
                }

                let waited = self.finish_readmission(test_instance.id());
                let now = self.stopwatch.snapshot().active;
                if let Some(mut test) = self.running_tests.get_mut(test_instance.id()) {
                    test.attempt_started = Some(now);
                }

                // Write the status line before unblocking the executor (same
                // reasoning as the Started case above).
                self.basic_callback(TestEventKind::TestRetryStarted {
                    stress_index,
                    test_instance: test_instance.id(),
                    slot_assignment,
                    retry_data,
                    running: self.running(),
                    command_line,
                });

                match tx.send(()) {
                    Ok(_) => {}
                    Err(_) => {
                        // The test task died?
                        debug!(test = ?test_instance.id(), "test task died, ignoring");
                    }
                }
                if waited {
                    self.scheduling_updated();
                }
                HandleEventResponse::None
            }
            InternalEvent::Executor(ExecutorEvent::Finished {
                stress_index,
                test_instance,
                success_output,
                failure_output,
                junit_store_success_output,
                junit_store_failure_output,
                junit_flaky_fail_status,
                last_run_status,
            }) => {
                let run_statuses = self.finish_test(test_instance.id(), last_run_status);
                self.run_stats.on_test_finished(&run_statuses);

                // Check if this run should be cancelled because of a failure.
                // is_exceeded returns Some(terminate_mode) if max-fail is exceeded.
                let terminate_mode = self.max_fail.is_exceeded(self.run_stats.failed_count());

                self.basic_callback(TestEventKind::TestFinished {
                    stress_index,
                    test_instance: test_instance.id(),
                    success_output,
                    failure_output,
                    junit_store_success_output,
                    junit_store_failure_output,
                    junit_flaky_fail_status,
                    run_statuses,
                    current_stats: self.run_stats,
                    running: self.running(),
                });

                if let Some(terminate_mode) = terminate_mode {
                    // A test failed: start cancellation if required.
                    // Check if we should terminate immediately or wait for running tests.
                    match terminate_mode {
                        TerminateMode::Immediate => {
                            // Terminate running tests immediately.
                            self.broadcast_request(RunUnitRequest::Signal(
                                SignalRequest::Shutdown(ShutdownRequest::Once(
                                    ShutdownEvent::TestFailureImmediate,
                                )),
                            ));
                            self.begin_cancel(
                                CancelReason::TestFailureImmediate,
                                CancelEvent::Signal(ShutdownRequest::Once(
                                    ShutdownEvent::TestFailureImmediate,
                                )),
                            )
                        }
                        TerminateMode::Wait => {
                            self.begin_cancel(CancelReason::TestFailure, CancelEvent::TestFailure)
                        }
                    }
                } else {
                    HandleEventResponse::None
                }
            }
            InternalEvent::Executor(ExecutorEvent::Skipped {
                stress_index,
                test_instance,
                reason,
                junit_report_skipped,
            }) => {
                if reason.is_substantive_skip() {
                    self.run_stats.skipped += 1;
                }
                self.callback_none_response(TestEventKind::TestSkipped {
                    stress_index,
                    test_instance: test_instance.id(),
                    reason,
                    junit_report_skipped,
                })
            }
            InternalEvent::Signal(event) => self.handle_signal_event(event),
            InternalEvent::GlobalTimeout => {
                // Report the time that the global timeout did not count, up to
                // now, before the cancellation.
                if self.global_timeout_clock.is_some() {
                    self.update_global_timeout_clock();
                    self.scheduling_updated();
                }
                self.begin_cancel(CancelReason::GlobalTimeout, CancelEvent::GlobalTimeout)
            }
            InternalEvent::Input(InputEvent::Info) => {
                // Print current statistics.
                HandleEventResponse::Info(InfoEvent::Input)
            }
            InternalEvent::Input(InputEvent::Enter) => {
                self.callback_none_response(TestEventKind::InputEnter {
                    current_stats: self.run_stats,
                    running: self.running(),
                })
            }
            InternalEvent::ReportCancel => {
                self.begin_cancel(CancelReason::ReportError, CancelEvent::Report)
            }
        }
    }

    fn new_setup_script(
        &mut self,
        id: ScriptId,
        config: &'a SetupScriptConfig,
        index: usize,
        total: usize,
        req_tx: UnboundedSender<RunUnitRequest<'a>>,
    ) {
        let prev = self.running_setup_script.replace(ContextSetupScript {
            id,
            config,
            index,
            total,
            req_tx,
        });
        debug_assert!(
            prev.is_none(),
            "new setup script expected, but already exists: {prev:?}",
        );
    }

    fn finish_setup_script(&mut self) {
        let prev = self.running_setup_script.take();
        debug_assert!(
            prev.is_some(),
            "existing setup script expected, but already exists: {prev:?}",
        );
    }

    fn new_test(
        &mut self,
        instance: TestInstance<'a>,
        req_tx: UnboundedSender<RunUnitRequest<'a>>,
        flaky_result: FlakyResult,
        threads: usize,
    ) {
        // Track this test as seen for rerun tracking.
        self.rerun_cx.mark_seen(instance.id());

        let attempt_started = Some(self.stopwatch.snapshot().active);
        if let Err(error) = self.running_tests.insert_unique(ContextTestInstance {
            instance,
            past_attempts: Vec::new(),
            req_tx,
            flaky_result,
            waiting_since: None,
            threads,
            attempt_started,
        }) {
            panic!(
                "new test instance expected, but already exists: {:?}",
                error.duplicates()
            );
        }
    }

    fn new_waiting_test(
        &mut self,
        instance: TestInstance<'a>,
        req_tx: UnboundedSender<RunUnitRequest<'a>>,
        threads: usize,
    ) {
        if let Err(error) = self.waiting_tests.insert_unique(WaitingTestInstance {
            instance,
            req_tx,
            waiting_since: self.stopwatch.snapshot().active,
            threads,
        }) {
            panic!(
                "new waiting test instance expected, but already exists: {:?}",
                error.duplicates()
            );
        }
    }

    /// Stops tracking a test that may have waited to start, and returns
    /// whether it did.
    fn finish_waiting_test(&mut self, key: TestInstanceId<'a>) -> bool {
        let Some(waiting) = self.waiting_tests.remove(key) else {
            return false;
        };
        self.record_wait(key, waiting.waiting_since);
        true
    }

    /// Ends the wait of a started test to be admitted again before a retry,
    /// and returns whether it waited.
    fn finish_readmission(&mut self, key: TestInstanceId<'a>) -> bool {
        let Some(waiting_since) = self
            .running_tests
            .get_mut(key)
            .expect("existing test instance expected but not found")
            .finish_waiting()
        else {
            return false;
        };
        self.record_wait(key, waiting_since);
        true
    }

    /// Ends the waits of all tests, those that wait to start and the retries
    /// that wait to be admitted again, by dropping their request channels.
    ///
    /// This is for a cancelled run, which starts no new units or retries: the
    /// tests' late Started and RetryStarted events would be dropped anyway.
    /// So these tests end without a result, and are no longer tracked.
    fn end_waiting_tests(&mut self) {
        let mut waits: Vec<_> = mem::take(&mut self.waiting_tests)
            .iter()
            .map(|waiting| (waiting.instance.id(), waiting.waiting_since))
            .collect();
        self.running_tests.retain(|mut test| {
            let key = test.instance.id();
            match test.finish_waiting() {
                Some(waiting_since) => {
                    waits.push((key, waiting_since));
                    false
                }
                None => true,
            }
        });
        if waits.is_empty() {
            return;
        }
        for (key, waiting_since) in waits {
            self.record_wait(key, waiting_since);
        }
        self.scheduling_updated();
    }

    /// Records a wait of the test `key` that began `waiting_since` into the
    /// run and ends now.
    fn record_wait(&mut self, key: TestInstanceId<'a>, waiting_since: Duration) {
        let wait = self
            .stopwatch
            .snapshot()
            .active
            .saturating_sub(waiting_since);
        if let Some(scheduling) = &mut self.scheduling {
            // A test can wait before it starts, before each retry, and in
            // each sub-run of a stress run, but the summary counts it once.
            let first_wait = scheduling.waited.insert(key);
            scheduling.summary.on_wait(wait, first_wait);
        }
    }

    /// Brings the global timeout's clock, if there is one, up to date with the
    /// tests in flight, and returns the time until the global timeout fires if
    /// that changed.
    fn update_global_timeout_clock(&mut self) -> Option<Duration> {
        self.global_timeout_clock.as_ref()?;
        // While nextest is stopped, and until it handles the continuation, the
        // stopwatch's time includes the stop: the clock catches up once the
        // stopwatch resumed, since it compares against the tests it saw last.
        if self.stopwatch.is_paused() {
            return None;
        }
        let threads = |threads: usize| u64::try_from(threads).unwrap_or(u64::MAX);
        let mut in_flight = InFlight::default();
        for test in &self.running_tests {
            if test.is_waiting() {
                in_flight.waiting = in_flight.waiting.saturating_add(threads(test.threads));
                continue;
            }
            // A test in the delay before a retry counts as running.
            in_flight.running = in_flight.running.saturating_add(threads(test.threads));
            if let Some(started) = test.attempt_started {
                in_flight.oldest_attempt = Some(
                    in_flight
                        .oldest_attempt
                        .map_or(started, |oldest| oldest.min(started)),
                );
            }
        }
        for test in &self.waiting_tests {
            in_flight.waiting = in_flight.waiting.saturating_add(threads(test.threads));
        }
        let now = self.stopwatch.snapshot().active;
        let clock = self.global_timeout_clock.as_mut()?;
        let (excluded, remaining) = clock.update(now, in_flight);
        if let Some(scheduling) = &mut self.scheduling {
            scheduling.summary.timeout_excluded += excluded;
        }
        remaining
    }

    /// Reports the state of load-aware scheduling, if it is enabled, with the
    /// latest snapshot.
    fn scheduling_updated(&mut self) {
        let Some(scheduling) = &mut self.scheduling else {
            return;
        };
        let snapshot = scheduling.snapshots.borrow_and_update().clone();
        scheduling.summary.on_snapshot(&snapshot);
        let progress = SchedulingProgress {
            waiting: self.waiting(),
            snapshot,
            timeout_excluded: self
                .global_timeout_clock
                .as_ref()
                .map_or(Duration::ZERO, GlobalTimeoutClock::excluded),
            timeout_stalled: self
                .global_timeout_clock
                .as_ref()
                .is_some_and(|clock| clock.stalled_out(self.stopwatch.snapshot().active)),
        };
        self.basic_callback(TestEventKind::SchedulingUpdated { progress });
    }

    /// Records a failed attempt that will be retried against a running test.
    fn test_attempt_failed_will_retry(
        &mut self,
        key: TestInstanceId<'a>,
        run_status: ExecuteStatus<LiveSpec>,
    ) {
        self.running_tests
            .get_mut(key)
            .expect("existing test instance expected but not found")
            .attempt_failed_will_retry(run_status);
    }

    fn finish_test(
        &mut self,
        key: TestInstanceId<'a>,
        last_run_status: ExecuteStatus<LiveSpec>,
    ) -> ExecutionStatuses<LiveSpec> {
        self.running_tests
            .remove(key)
            .unwrap_or_else(|| {
                panic!(
                    "existing test instance {key:?} expected, \
                     but not found"
                )
            })
            .finish(last_run_status)
    }

    fn setup_scripts_running(&self) -> usize {
        if self.running_setup_script.is_some() {
            1
        } else {
            0
        }
    }

    /// Returns the number of tests that run, not counting the retries that
    /// wait to be admitted again.
    fn running(&self) -> usize {
        self.running_tests
            .iter()
            .filter(|test| !test.is_waiting())
            .count()
    }

    /// Returns the number of tests that wait to start, or to be admitted again
    /// before a retry.
    fn waiting(&self) -> usize {
        self.waiting_tests.len() + (self.running_tests.len() - self.running())
    }

    /// Returns the number of units the request was broadcast to.
    fn broadcast_request(&self, req: RunUnitRequest<'a>) -> usize {
        let mut count = 0;

        if let Some(setup_script) = &self.running_setup_script {
            if setup_script.req_tx.send(req.clone()).is_err() {
                // The most likely reason for this error is that the setup
                // script has been marked as closed but we haven't processed the
                // exit event yet.
                debug!(?setup_script.id, "failed to send request to setup script (likely closed)");
            } else {
                count += 1;
            }
        }

        for instance in &self.running_tests {
            count += usize::from(send_to_test(&instance.req_tx, instance.instance, &req));
        }
        for instance in &self.waiting_tests {
            count += usize::from(send_to_test(&instance.req_tx, instance.instance, &req));
        }

        count
    }

    fn handle_signal_event(&mut self, event: SignalEvent) -> HandleEventResponse {
        match event {
            SignalEvent::Shutdown(event) => {
                // TestFailureImmediate doesn't participate in signal count escalation.
                // It can only happen once and doesn't escalate to Twice on repetition.
                let req = match event {
                    ShutdownEvent::TestFailureImmediate => ShutdownRequest::Once(event),
                    ShutdownEvent::Signal(_) => {
                        let signal_count = self.increment_signal_count();
                        signal_count.to_request(event)
                    }
                };
                let cancel_reason = event_to_cancel_reason(event);

                self.begin_cancel(cancel_reason, CancelEvent::Signal(req))
            }
            #[cfg(unix)]
            SignalEvent::JobControl(JobControlEvent::Stop) => {
                // Debounce stop signals.
                if !self.stopwatch.is_paused() {
                    self.basic_callback(TestEventKind::RunPaused {
                        setup_scripts_running: self.setup_scripts_running(),
                        running: self.running(),
                    });
                    self.stopwatch.pause();
                    HandleEventResponse::JobControl(JobControlEvent::Stop)
                } else {
                    HandleEventResponse::None
                }
            }
            #[cfg(unix)]
            SignalEvent::JobControl(JobControlEvent::Continue) => {
                // Debounce continue signals.
                if self.stopwatch.is_paused() {
                    self.stopwatch.resume();
                    self.basic_callback(TestEventKind::RunContinued {
                        setup_scripts_running: self.setup_scripts_running(),
                        running: self.running(),
                    });
                    HandleEventResponse::JobControl(JobControlEvent::Continue)
                } else {
                    HandleEventResponse::None
                }
            }
            SignalEvent::Info(event) => HandleEventResponse::Info(InfoEvent::Signal(event)),
        }
    }

    /// Forwards info responses to the reporter until all `total` expected
    /// responses have arrived, all senders are dropped, or a unit is too slow to
    /// respond, then reports how many responses are missing.
    async fn collect_info_responses(
        &mut self,
        receiver: &mut UnboundedReceiver<InfoResponse<'a>>,
        total: usize,
    ) {
        let mut index = 0;

        loop {
            // Don't wait too long for tasks to respond, to avoid a
            // hung unit task.
            let sleep = tokio::time::sleep(Duration::from_millis(100));
            tokio::select! {
                res = receiver.recv() => {
                    if let Some(info) = res {
                        debug!(
                            index,
                            expected = total,
                            remaining = total.saturating_sub(index + 1),
                            sender_strong_count = receiver.sender_strong_count(),
                            "received info response",
                        );

                        self.info_response(
                            index,
                            total,
                            info,
                        );
                        index += 1;
                    } else {
                        // All senders have been dropped.
                        break;
                    }
                }
                _ = sleep => {
                    debug!(
                        remaining = total.saturating_sub(index),
                        sender_strong_count = receiver.sender_strong_count(),
                        "timeout waiting for tests to stop, ignoring",
                    );
                    break;
                }
            };
        }

        self.info_finished(total.saturating_sub(index));
    }

    fn info_started(&mut self, total: usize) {
        self.basic_callback(TestEventKind::InfoStarted {
            // Due to a race between units exiting and the info request being
            // broadcast, we rely on the info event's receiver count to
            // determine how many responses we're expecting. We expect every
            // unit that gets a request to return a response.
            total,
            run_stats: self.run_stats,
        });
    }

    fn info_response(&mut self, index: usize, total: usize, response: InfoResponse<'a>) {
        self.basic_callback(TestEventKind::InfoResponse {
            index,
            total,
            response,
        });
    }

    fn info_finished(&mut self, missing: usize) {
        self.basic_callback(TestEventKind::InfoFinished { missing });
    }

    fn increment_signal_count(&mut self) -> SignalCount {
        let new_count = match self.signal_count {
            None => SignalCount::Once,
            Some(SignalCount::Once) => SignalCount::Twice,
            Some(SignalCount::Twice) => {
                // The process was signaled 3 times. Time to panic.
                #[cfg(test)]
                {
                    if self.disable_signal_3_times_panic {
                        SignalCount::Twice
                    } else {
                        // TODO: a panic here won't currently lead to other
                        // tasks being cancelled. This should be fixed.
                        panic!("Signaled 3 times, exiting immediately");
                    }
                }
                #[cfg(not(test))]
                panic!("Signaled 3 times, exiting immediately");
            }
        };
        self.signal_count = Some(new_count);
        new_count
    }

    /// Begin cancellation of a test run. Report it if the current cancel state
    /// is less than the required one.
    ///
    /// Returns the corresponding `HandleEventResponse`.
    fn begin_cancel(&mut self, reason: CancelReason, event: CancelEvent) -> HandleEventResponse {
        // TODO: combine reason and event? The Twice block ignoring the event
        // seems to indicate a data modeling issue.
        if event == CancelEvent::Signal(ShutdownRequest::Twice) {
            // Forcibly kill child processes in the case of a second shutdown
            // signal.
            self.run_stats.cancel_reason = Some(CancelReason::SecondSignal);
            self.basic_callback(TestEventKind::RunBeginKill {
                setup_scripts_running: self.setup_scripts_running(),
                current_stats: self.run_stats,
                running: self.running(),
            });
            self.end_waiting_tests();
            HandleEventResponse::Cancel(event)
        } else if self.run_stats.cancel_reason < Some(reason) {
            self.run_stats.cancel_reason = Some(reason);
            self.basic_callback(TestEventKind::RunBeginCancel {
                setup_scripts_running: self.setup_scripts_running(),
                current_stats: self.run_stats,
                running: self.running(),
            });
            self.end_waiting_tests();
            HandleEventResponse::Cancel(event)
        } else {
            HandleEventResponse::None
        }
    }

    pub(super) fn run_finished(&mut self) -> RunOutcome {
        let stopwatch_end = self.stopwatch.snapshot();

        let final_stats = self.run_stats.summarize_final();
        let outcome = self.stress_cx.final_outcome(final_stats);
        let stress_stats = self.stress_cx.run_stats(final_stats);
        if let Some(stats) = &stress_stats {
            // The summary and the outcome are computed separately. Currently,
            // they agree only because a cancelled sub-run is always last and
            // initial_run_count is fixed across sub-runs.
            debug_assert_eq!(
                stats.summarize_final(),
                stress_summary_for_outcome(outcome),
                "the reported stress summary agrees with the run outcome"
            );
        }
        let (stress_completed, stress_success, stress_failed) = match &stress_stats {
            Some(stats) => (
                Some(stats.completed.current),
                Some(stats.success_count),
                Some(stats.failed_count),
            ),
            None => (None, None, None),
        };

        fire_usdt!(UsdtRunDone {
            run_id: self.run_id,
            profile_name: self.profile_name.clone(),
            total_tests: self.run_stats.initial_run_count,
            passed: self.run_stats.passed,
            failed: self.run_stats.failed_count(),
            skipped: self.run_stats.skipped,
            duration_nanos: stopwatch_end.active.as_nanos() as u64,
            paused_nanos: stopwatch_end.paused.as_nanos() as u64,
            stress_completed,
            stress_success,
            stress_failed,
        });

        let rerun_cx = mem::replace(&mut self.rerun_cx, DispatcherRerunContext::InitialRun);
        let tests_not_seen = rerun_cx.into_tests_not_seen();

        if let Some(scheduling) = &mut self.scheduling {
            // The run can end before the latest snapshot was reported.
            scheduling
                .summary
                .on_snapshot(&scheduling.snapshots.borrow_and_update());
            let summary = scheduling.summary.clone();
            self.basic_callback(TestEventKind::SchedulingFinished { summary });
        }

        self.basic_callback(TestEventKind::RunFinished {
            start_time: stopwatch_end.start_time,
            run_id: self.run_id,
            elapsed: stopwatch_end.active,
            run_stats: stress_stats.map_or_else(
                || RunFinishedStats::Single(self.run_stats),
                RunFinishedStats::Stress,
            ),
            outstanding_not_seen: tests_not_seen,
        });

        outcome
    }
}

/// What the stress loop does after a sub-run finishes.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[must_use]
pub(super) enum StressLoopAction {
    Continue { next_progress: StressProgress },
    Stop,
}

impl StressLoopAction {
    fn after_sub_run(
        sub_final_stats: FinalRunStats,
        cancel_reason: Option<CancelReason>,
        next_progress: StressProgress,
    ) -> Self {
        match cancel_reason {
            // Any cancellation stops the stress run, including one caused by a
            // fail-fast failure.
            Some(_) => Self::Stop,
            None => match sub_final_stats {
                // Some tests didn't run even though no cancel reason was
                // recorded.
                FinalRunStats::Cancelled { .. } => Self::Stop,
                FinalRunStats::Success
                | FinalRunStats::NoTestsRun
                | FinalRunStats::Failed { .. } => match next_progress.remaining() {
                    Some(_) => Self::Continue { next_progress },
                    None => Self::Stop,
                },
            },
        }
    }
}

#[derive(Clone, Debug)]
enum DispatcherStressContext {
    None,
    Stress {
        condition: StressCondition,
        sub_stopwatch: StopwatchStart,
        completed: u32,
        failed: u32,
        cancelled: bool,
        // None until the first sub-run completes.
        outcome: Option<RunOutcome>,
    },
}

/// Context for rerun tracking.
///
/// This enum tracks whether the current run is an initial run or a rerun, and
/// maintains the necessary state for computing which expected tests were not
/// seen during a rerun.
#[derive(Clone, Debug)]
enum DispatcherRerunContext {
    /// This is an initial run, not a rerun. No tracking needed.
    InitialRun,
    /// This is a rerun of a previous run.
    ///
    /// Contains the set of tests expected to run. As tests are seen, they are
    /// removed from this set. At the end of the run, any remaining tests are
    /// reported as "not seen".
    Rerun(BTreeSet<OwnedTestInstanceId>),
}

impl DispatcherRerunContext {
    fn new(expected_outstanding: Option<BTreeSet<OwnedTestInstanceId>>) -> Self {
        match expected_outstanding {
            Some(expected) => Self::Rerun(expected),
            None => Self::InitialRun,
        }
    }

    /// Marks a test as seen during this run.
    fn mark_seen(&mut self, id: TestInstanceId<'_>) {
        if let Self::Rerun(expected) = self {
            expected.remove(&id as &dyn TestInstanceIdKey);
        }
    }

    /// Returns tests not seen, if this is a rerun and some tests were not seen.
    ///
    /// Returns `None` if this is an initial run.
    fn into_tests_not_seen(self) -> Option<TestsNotSeen> {
        let Self::Rerun(not_seen) = self else {
            return None;
        };

        let total_not_seen = not_seen.len();
        const MAX_DISPLAY: usize = 8;
        let sample: Vec<_> = not_seen.into_iter().take(MAX_DISPLAY).collect();
        Some(TestsNotSeen {
            not_seen: sample,
            total_not_seen,
        })
    }
}

impl DispatcherStressContext {
    fn new(condition: Option<StressCondition>) -> Self {
        if let Some(condition) = condition {
            Self::Stress {
                condition,
                sub_stopwatch: crate::time::stopwatch(),
                completed: 0,
                failed: 0,
                cancelled: false,
                outcome: None,
            }
        } else {
            Self::None
        }
    }

    fn condition(&self) -> Option<StressCondition> {
        match self {
            Self::None => None,
            Self::Stress { condition, .. } => Some(condition.clone()),
        }
    }

    fn progress(&self, total_elapsed: Duration) -> Option<StressProgress> {
        match self {
            Self::None => None,
            Self::Stress {
                condition,
                sub_stopwatch: _,
                completed,
                failed: _,
                cancelled: _,
                outcome: _,
            } => match condition {
                StressCondition::Count(total) => Some(StressProgress::Count {
                    total: *total,
                    elapsed: total_elapsed,
                    completed: *completed,
                }),
                StressCondition::Duration(total) => Some(StressProgress::Time {
                    total: *total,
                    elapsed: total_elapsed,
                    completed: *completed,
                }),
            },
        }
    }

    #[inline]
    fn stress_index(&self) -> Option<StressIndex> {
        match self {
            Self::None => None,
            Self::Stress {
                condition,
                completed,
                ..
            } => {
                // The index starts from 0 so it is the same as the number of
                // completed runs.
                let current = *completed;
                let total = match condition {
                    StressCondition::Count(StressCount::Count { count }) => Some(*count),
                    StressCondition::Count(StressCount::Infinite)
                    | StressCondition::Duration(_) => None,
                };
                Some(StressIndex { current, total })
            }
        }
    }

    fn mark_completed(&mut self, summary: FinalRunStats) -> Duration {
        match self {
            Self::None => {
                panic!("mark_completed called in a non-stress test context");
            }
            Self::Stress {
                condition: _,
                sub_stopwatch,
                completed,
                failed,
                cancelled,
                outcome,
            } => {
                *completed += 1;
                let sub_run_outcome = RunOutcome::from_final_stats(summary);
                *outcome = Some(match *outcome {
                    Some(so_far) => so_far.combine(sub_run_outcome),
                    None => sub_run_outcome,
                });
                match summary {
                    FinalRunStats::Success => {}
                    FinalRunStats::NoTestsRun => {
                        // TODO: We should figure out whether to terminate the
                        // test run based on this.
                    }
                    FinalRunStats::Failed { .. } => {
                        *failed += 1;
                    }
                    FinalRunStats::Cancelled { .. } => {
                        // In this case, we don't add to the failed count. The
                        // displayer will take care of displaying the
                        // cancellation message properly.
                        *cancelled = true;
                    }
                }
                let duration = sub_stopwatch.snapshot().active;
                *sub_stopwatch = crate::time::stopwatch();
                duration
            }
        }
    }

    /// Note that `final_stats` is only consulted for standard runs. Stress runs
    /// return the accumulated outcome across sub-runs.
    fn final_outcome(&self, final_stats: FinalRunStats) -> RunOutcome {
        match self {
            Self::None => RunOutcome::from_final_stats(final_stats),
            Self::Stress { outcome, .. } => {
                outcome.expect("a stress run completed at least one sub-run before finishing")
            }
        }
    }

    fn run_stats(&self, last_final_stats: FinalRunStats) -> Option<StressRunStats> {
        match self {
            Self::None => None,
            Self::Stress {
                condition: _,
                sub_stopwatch: _,
                completed,
                failed,
                cancelled,
                outcome: _,
            } => {
                let mut success_count = completed.saturating_sub(*failed);
                // If the run is cancelled, there's one less success than we
                // thought above.
                if *cancelled {
                    success_count = success_count.saturating_sub(1);
                }
                Some(StressRunStats {
                    completed: self.stress_index().expect("we're in the Self::Stress case"),
                    success_count,
                    failed_count: *failed,
                    last_final_stats,
                })
            }
        }
    }

    #[cfg(unix)]
    fn pause_stopwatch(&mut self) {
        match self {
            Self::None => {}
            Self::Stress { sub_stopwatch, .. } => {
                sub_stopwatch.pause();
            }
        }
    }

    #[cfg(unix)]
    fn resume_stopwatch(&mut self) {
        match self {
            Self::None => {}
            Self::Stress { sub_stopwatch, .. } => {
                sub_stopwatch.resume();
            }
        }
    }
}

fn stress_summary_for_outcome(outcome: RunOutcome) -> StressFinalRunStats {
    match outcome {
        RunOutcome::Success => StressFinalRunStats::Success,
        RunOutcome::NoTestsRun => StressFinalRunStats::NoTestsRun,
        RunOutcome::Cancelled { step: _ } => StressFinalRunStats::Cancelled,
        RunOutcome::Failed { step: _ } => StressFinalRunStats::Failed,
    }
}

fn event_to_cancel_reason(event: ShutdownEvent) -> CancelReason {
    match event {
        ShutdownEvent::Signal(sig) => match sig {
            #[cfg(unix)]
            ShutdownSignalEvent::Hangup | ShutdownSignalEvent::Term | ShutdownSignalEvent::Quit => {
                CancelReason::Signal
            }
            ShutdownSignalEvent::Interrupt => CancelReason::Interrupt,
        },
        ShutdownEvent::TestFailureImmediate => CancelReason::TestFailureImmediate,
    }
}

#[derive(Clone, Debug)]
struct ContextSetupScript<'a> {
    id: ScriptId,
    // Store these details primarily for debugging.
    #[expect(dead_code)]
    config: &'a SetupScriptConfig,
    #[expect(dead_code)]
    index: usize,
    #[expect(dead_code)]
    total: usize,
    req_tx: UnboundedSender<RunUnitRequest<'a>>,
}

#[derive(Clone, Debug)]
struct ContextTestInstance<'a> {
    instance: TestInstance<'a>,
    past_attempts: Vec<ExecuteStatus<LiveSpec>>,
    req_tx: UnboundedSender<RunUnitRequest<'a>>,
    flaky_result: FlakyResult,
    // While the test waits for load-aware scheduling to admit it again before
    // a retry, how long the run had been going for when it began to wait.
    waiting_since: Option<Duration>,
    // The test threads the test needs.
    threads: usize,
    // While an attempt of the test runs, how long the run had been going for
    // when the attempt started.
    attempt_started: Option<Duration>,
}

impl<'a> IdOrdItem for ContextTestInstance<'a> {
    type Key<'k>
        = TestInstanceId<'a>
    where
        Self: 'k;

    fn key(&self) -> Self::Key<'_> {
        self.instance.id()
    }

    id_upcast!();
}

impl ContextTestInstance<'_> {
    fn attempt_failed_will_retry(&mut self, run_status: ExecuteStatus<LiveSpec>) {
        self.past_attempts.push(run_status);
        self.attempt_started = None;
    }

    fn is_waiting(&self) -> bool {
        self.waiting_since.is_some()
    }

    /// Marks the test as waiting to be admitted again before a retry, since
    /// `now` into the run.
    fn start_waiting(&mut self, now: Duration) {
        debug_assert!(!self.is_waiting(), "the test is not waiting already");
        self.waiting_since = Some(now);
    }

    /// Ends the test's wait to be admitted again, if it waits, and returns
    /// when the wait began.
    fn finish_waiting(&mut self) -> Option<Duration> {
        self.waiting_since.take()
    }

    fn finish(self, last_run_status: ExecuteStatus<LiveSpec>) -> ExecutionStatuses<LiveSpec> {
        let mut attempts = self.past_attempts;
        attempts.push(last_run_status);
        ExecutionStatuses::new(attempts, self.flaky_result)
    }
}

#[derive(Clone, Debug)]
struct WaitingTestInstance<'a> {
    instance: TestInstance<'a>,
    req_tx: UnboundedSender<RunUnitRequest<'a>>,
    // How long the run had been going for when the test began to wait.
    waiting_since: Duration,
    // The test threads the test needs.
    threads: usize,
}

impl<'a> IdOrdItem for WaitingTestInstance<'a> {
    type Key<'k>
        = TestInstanceId<'a>
    where
        Self: 'k;

    fn key(&self) -> Self::Key<'_> {
        self.instance.id()
    }

    id_upcast!();
}

/// The dispatcher's view of load-aware scheduling.
#[derive(Clone, Debug)]
struct DispatcherSchedulingContext<'a> {
    /// The run's scheduling state, updated after each sync with the ledger.
    snapshots: watch::Receiver<SchedulingSnapshot>,
    /// The tests that waited so far.
    waited: HashSet<TestInstanceId<'a>>,
    summary: SchedulingSummary,
}

/// Waits until the state of load-aware scheduling changes, forever if it is
/// not enabled.
async fn scheduling_changed(
    scheduling: &mut Option<DispatcherSchedulingContext<'_>>,
) -> Result<(), RecvError> {
    match scheduling {
        Some(scheduling) => scheduling.snapshots.changed().await,
        None => future::pending().await,
    }
}

/// Sends `req` to a test, and returns whether it reached the test.
fn send_to_test<'a>(
    req_tx: &UnboundedSender<RunUnitRequest<'a>>,
    instance: TestInstance<'a>,
    req: &RunUnitRequest<'a>,
) -> bool {
    let sent = req_tx.send(req.clone()).is_ok();
    if !sent {
        // The most likely reason for this error is that the test instance has
        // been marked as closed but we haven't processed the exit event yet.
        debug!(
            key = ?instance.id(),
            "failed to send request to test instance (likely closed)"
        );
    }
    sent
}

// Almost all events are executor events, which is much larger than the others,
// so it doesn't make sense to optimize for the rare signal and input events.
#[expect(clippy::large_enum_variant)]
#[derive(Debug)]
enum InternalEvent<'a> {
    Tick,
    SchedulingChanged,
    SchedulingStopped,
    Executor(ExecutorEvent<'a>),
    Signal(SignalEvent),
    Input(InputEvent),
    ReportCancel,
    GlobalTimeout,
}

/// The return result of `handle_event`.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[must_use = "this enum should not be dropped on the floor"]
enum HandleEventResponse {
    /// Stop or continue the run.
    #[cfg_attr(not(unix), expect(dead_code))]
    JobControl(JobControlEvent),

    /// Request information from running units.
    Info(InfoEvent),

    /// Cancel the run.
    Cancel(CancelEvent),

    /// No response.
    ///
    /// We use `None` here rather than `Option` because we've found that
    /// `Option` enables using `?`, which can lead to incorrect results.
    None,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum InfoEvent {
    Signal(SignalInfoEvent),
    Input,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum CancelEvent {
    Report,
    TestFailure,
    LoadAwareSchedulingFailure,
    GlobalTimeout,
    Signal(ShutdownRequest),
}

#[derive(Copy, Clone, Debug, Eq, PartialEq, Ord, PartialOrd)]
enum SignalCount {
    Once,
    Twice,
}

impl SignalCount {
    fn to_request(self, event: ShutdownEvent) -> ShutdownRequest {
        match self {
            Self::Once => ShutdownRequest::Once(event),
            Self::Twice => ShutdownRequest::Twice,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        cargo_config::EnvironmentMap,
        config::elements::JunitFlakyFailStatus,
        list::{
            RustTestSuite, TestList,
            test_helpers::{make_test_artifact, make_test_suite, simple_build_meta, simple_ecx},
        },
        reporter::{
            TestOutputDisplay,
            events::{
                ChildOutputDescription, RetryData, RunFailureStep, RunStatsFailureKind,
                TestInfoResponse, UnitState,
            },
            test_helpers::global_slot_assignment,
        },
        run_mode::NextestRunMode,
        test_filter::{FilterBound, RunIgnored, TestFilter, TestFilterPatterns},
        test_output::{ChildExecutionOutput, ChildOutput, ChildSplitOutput},
    };
    use camino::Utf8PathBuf;
    use nextest_metadata::{
        FilterMatch, RustBinaryId, RustTestCaseSummary, RustTestKind, TestCaseName,
    };
    use std::{num::NonZero, sync::Mutex};
    use tokio::sync::mpsc::error::TryRecvError;

    fn info_test_response<'a>(
        binary_id: &'a RustBinaryId,
        test_name: &'a TestCaseName,
    ) -> InfoResponse<'a> {
        InfoResponse::Test(TestInfoResponse {
            stress_index: None,
            test_instance: TestInstanceId {
                binary_id,
                test_name,
            },
            retry_data: RetryData {
                attempt: 1,
                total_attempts: 1,
            },
            state: UnitState::Running {
                pid: 1,
                time_taken: Duration::ZERO,
                slow_after: None,
            },
            output: ChildExecutionOutput::Output {
                result: None,
                output: ChildOutput::Split(ChildSplitOutput {
                    stdout: None,
                    stderr: None,
                }),
                errors: None,
            }
            .into(),
        })
    }

    /// Returns the `missing` count of the `InfoFinished` event that follows
    /// `responses` info responses out of `total` expected, along with the
    /// number of `InfoResponse` events forwarded to the reporter.
    ///
    /// If `drop_sender` is false, the sender is kept alive, so the dispatcher
    /// gives up on the missing responses via its timeout.
    async fn info_finished_missing(
        total: usize,
        responses: usize,
        drop_sender: bool,
    ) -> (usize, usize) {
        let binary_id = RustBinaryId::new("my-binary");
        let test_name = TestCaseName::new("my_test");
        let events = Mutex::new(Vec::new());
        let mut cx = cancel_test_cx(&events);

        let (sender, mut receiver) = unbounded_channel();
        for _ in 0..responses {
            sender
                .send(info_test_response(&binary_id, &test_name))
                .unwrap();
        }
        let _kept_alive = (!drop_sender).then_some(sender);

        cx.collect_info_responses(&mut receiver, total).await;

        let events = events.lock().unwrap();
        let forwarded = events
            .iter()
            .filter(|e| matches!(e.kind, TestEventKind::InfoResponse { .. }))
            .count();
        let Some(TestEventKind::InfoFinished { missing }) = events.last().map(|e| &e.kind) else {
            panic!("expected a trailing InfoFinished event, found {events:?}");
        };
        (*missing, forwarded)
    }

    #[tokio::test]
    async fn info_finished_reports_exact_missing_count() {
        // Regression test: `missing` used to be one too low whenever any
        // response was missing.
        assert_eq!(info_finished_missing(2, 2, true).await, (0, 2));
        assert_eq!(info_finished_missing(2, 2, false).await, (0, 2));
        // All senders dropped before every unit responded.
        assert_eq!(info_finished_missing(3, 2, true).await, (1, 2));
        assert_eq!(info_finished_missing(3, 0, true).await, (3, 0));
        // A unit is too slow to respond and the dispatcher times out.
        assert_eq!(info_finished_missing(3, 2, false).await, (1, 2));
        assert_eq!(info_finished_missing(1, 0, false).await, (1, 0));
    }

    fn retry_started_event<'a>(
        test_instance: TestInstance<'a>,
        tx: oneshot::Sender<()>,
    ) -> InternalEvent<'a> {
        InternalEvent::Executor(ExecutorEvent::RetryStarted {
            stress_index: None,
            test_instance,
            slot_assignment: global_slot_assignment(0),
            retry_data: RetryData {
                attempt: 2,
                total_attempts: 2,
            },
            command_line: vec![],
            tx,
        })
    }

    #[test]
    fn retry_started_after_cancel_stops_tracking_test() {
        let artifact = make_test_artifact("pkg::binary");
        let filter = TestFilter::new(
            NextestRunMode::Test,
            RunIgnored::Default,
            TestFilterPatterns::default(),
            Vec::new(),
        )
        .unwrap();
        let ecx = simple_ecx();
        let test_list = TestList::new_with_outputs(
            [(artifact, "my_test: test\n", "")],
            Utf8PathBuf::from("/fake/path"),
            simple_build_meta(),
            &filter,
            None,
            EnvironmentMap::empty(),
            &ecx,
            FilterBound::All,
        )
        .expect("valid output");
        let instance = test_list.iter_tests().next().expect("one test is listed");

        let events = Mutex::new(Vec::new());
        let mut cx = cancel_test_cx(&events);
        let (req_tx, _req_rx) = unbounded_channel();
        cx.new_test(instance, req_tx, FlakyResult::default(), 1);
        assert_eq!(cx.running(), 1);

        // Before cancellation, a retry is accepted and the test stays tracked.
        let (tx, rx) = oneshot::channel();
        let response = cx.handle_event(retry_started_event(instance, tx));
        assert_eq!(response, HandleEventResponse::None);
        assert!(rx.blocking_recv().is_ok(), "the retry is allowed to start");
        assert_eq!(cx.running(), 1);

        // After cancellation, the unit exits without a Finished event, so it
        // must no longer count as running.
        cx.run_stats.cancel_reason = Some(CancelReason::Signal);
        let (tx, rx) = oneshot::channel();
        let response = cx.handle_event(retry_started_event(instance, tx));
        assert_eq!(response, HandleEventResponse::None);
        assert!(rx.blocking_recv().is_err(), "the retry is refused");
        assert_eq!(cx.running(), 0, "the refused unit is no longer running");
    }

    #[test]
    fn stress_outcome() {
        const TEST_FAILED: FinalRunStats = FinalRunStats::Failed {
            kind: RunStatsFailureKind::Test {
                initial_run_count: 1,
                not_run: 0,
            },
        };
        const SETUP_SCRIPT_FAILED: FinalRunStats = FinalRunStats::Failed {
            kind: RunStatsFailureKind::SetupScript,
        };
        const TEST_CANCELLED: FinalRunStats = FinalRunStats::Cancelled {
            reason: Some(CancelReason::Interrupt),
            kind: RunStatsFailureKind::Test {
                initial_run_count: 1,
                not_run: 1,
            },
        };
        const SETUP_SCRIPT_CANCELLED: FinalRunStats = FinalRunStats::Cancelled {
            reason: Some(CancelReason::Interrupt),
            kind: RunStatsFailureKind::SetupScript,
        };
        const FAILED_AT_TEST: RunOutcome = RunOutcome::Failed {
            step: RunFailureStep::Test,
        };
        const FAILED_AT_SETUP_SCRIPT: RunOutcome = RunOutcome::Failed {
            step: RunFailureStep::SetupScript,
        };

        let cases: &[(&str, &[FinalRunStats], u32, RunOutcome)] = &[
            (
                "all sub-runs pass",
                &[FinalRunStats::Success, FinalRunStats::Success],
                0,
                RunOutcome::Success,
            ),
            (
                "all sub-runs run no tests",
                &[FinalRunStats::NoTestsRun, FinalRunStats::NoTestsRun],
                0,
                RunOutcome::NoTestsRun,
            ),
            (
                "the first and third sub-runs fail and the last passes",
                &[
                    TEST_FAILED,
                    FinalRunStats::Success,
                    TEST_FAILED,
                    FinalRunStats::Success,
                ],
                2,
                FAILED_AT_TEST,
            ),
            (
                "the second and last sub-runs fail",
                &[
                    FinalRunStats::Success,
                    TEST_FAILED,
                    FinalRunStats::Success,
                    TEST_FAILED,
                ],
                2,
                FAILED_AT_TEST,
            ),
            (
                "a setup script failure after a test failure takes precedence",
                &[TEST_FAILED, SETUP_SCRIPT_FAILED],
                2,
                FAILED_AT_SETUP_SCRIPT,
            ),
            (
                "a setup script failure before a test failure takes precedence",
                &[SETUP_SCRIPT_FAILED, TEST_FAILED, FinalRunStats::Success],
                2,
                FAILED_AT_SETUP_SCRIPT,
            ),
            (
                "an earlier failure followed by no tests run",
                &[TEST_FAILED, FinalRunStats::NoTestsRun],
                1,
                FAILED_AT_TEST,
            ),
            (
                "an earlier failure followed by cancellation during tests",
                &[TEST_FAILED, TEST_CANCELLED],
                1,
                FAILED_AT_TEST,
            ),
            (
                "an earlier test failure outranks cancellation during setup scripts",
                &[TEST_FAILED, SETUP_SCRIPT_CANCELLED],
                1,
                FAILED_AT_TEST,
            ),
            (
                "cancellation during tests without failures",
                &[FinalRunStats::Success, TEST_CANCELLED],
                0,
                RunOutcome::Cancelled {
                    step: RunFailureStep::Test,
                },
            ),
            (
                "cancellation during setup scripts without failures",
                &[FinalRunStats::Success, SETUP_SCRIPT_CANCELLED],
                0,
                RunOutcome::Cancelled {
                    step: RunFailureStep::SetupScript,
                },
            ),
        ];

        for (description, sub_runs, expected_failed_count, expected_outcome) in cases {
            let mut stress_cx =
                DispatcherStressContext::new(Some(StressCondition::Count(StressCount::Infinite)));
            for sub_run in *sub_runs {
                stress_cx.mark_completed(*sub_run);
            }
            let last = *sub_runs.last().expect("at least one sub-run");
            let outcome = stress_cx.final_outcome(last);
            assert_eq!(
                outcome, *expected_outcome,
                "outcome for test case: {description}"
            );

            let stats = stress_cx
                .run_stats(last)
                .expect("stress context produces stress stats");
            assert_eq!(
                stats.failed_count, *expected_failed_count,
                "failed count for test case: {description}"
            );

            // The exit outcome and the reported summary (which drives the
            // summary line and the recorded status) are computed separately, so
            // ensure that they agree here.
            assert_eq!(
                stats.summarize_final(),
                stress_summary_for_outcome(outcome),
                "reported summary agrees with the outcome for test case: {description}"
            );
        }
    }

    #[test]
    fn stress_loop_action_after_sub_run() {
        const TEST_KIND: RunStatsFailureKind = RunStatsFailureKind::Test {
            initial_run_count: 2,
            not_run: 1,
        };
        const ALL_RUN_TEST_KIND: RunStatsFailureKind = RunStatsFailureKind::Test {
            initial_run_count: 2,
            not_run: 0,
        };
        const TOTAL_COUNT: StressCount = StressCount::Count {
            count: NonZero::new(3).expect("3 is non-zero"),
        };
        const COUNT_REMAINING: StressProgress = StressProgress::Count {
            total: TOTAL_COUNT,
            elapsed: Duration::from_secs(10),
            completed: 2,
        };
        const COUNT_EXHAUSTED: StressProgress = StressProgress::Count {
            total: TOTAL_COUNT,
            elapsed: Duration::from_secs(10),
            completed: 3,
        };
        const INFINITE: StressProgress = StressProgress::Count {
            total: StressCount::Infinite,
            elapsed: Duration::from_secs(10),
            completed: 3,
        };
        const TIME_REMAINING: StressProgress = StressProgress::Time {
            total: Duration::from_secs(60),
            elapsed: Duration::from_secs(59),
            completed: 3,
        };
        const TIME_EXHAUSTED: StressProgress = StressProgress::Time {
            total: Duration::from_secs(60),
            elapsed: Duration::from_secs(61),
            completed: 3,
        };

        let cases = [
            (
                "a passing sub-run with iterations remaining continues",
                FinalRunStats::Success,
                None,
                COUNT_REMAINING,
                StressLoopAction::Continue {
                    next_progress: COUNT_REMAINING,
                },
            ),
            (
                "a passing sub-run of an infinite run continues",
                FinalRunStats::Success,
                None,
                INFINITE,
                StressLoopAction::Continue {
                    next_progress: INFINITE,
                },
            ),
            (
                "a passing sub-run with time remaining continues",
                FinalRunStats::Success,
                None,
                TIME_REMAINING,
                StressLoopAction::Continue {
                    next_progress: TIME_REMAINING,
                },
            ),
            (
                "a passing sub-run with no iterations remaining stops",
                FinalRunStats::Success,
                None,
                COUNT_EXHAUSTED,
                StressLoopAction::Stop,
            ),
            (
                "a passing sub-run with no time remaining stops",
                FinalRunStats::Success,
                None,
                TIME_EXHAUSTED,
                StressLoopAction::Stop,
            ),
            (
                "a sub-run with no tests continues",
                FinalRunStats::NoTestsRun,
                None,
                COUNT_REMAINING,
                StressLoopAction::Continue {
                    next_progress: COUNT_REMAINING,
                },
            ),
            (
                "a sub-run with no tests and no iterations remaining stops",
                FinalRunStats::NoTestsRun,
                None,
                COUNT_EXHAUSTED,
                StressLoopAction::Stop,
            ),
            (
                "a failed sub-run that didn't cancel the run continues",
                FinalRunStats::Failed {
                    kind: ALL_RUN_TEST_KIND,
                },
                None,
                COUNT_REMAINING,
                StressLoopAction::Continue {
                    next_progress: COUNT_REMAINING,
                },
            ),
            (
                "a failed sub-run that didn't cancel the run, with no iterations remaining, stops",
                FinalRunStats::Failed {
                    kind: ALL_RUN_TEST_KIND,
                },
                None,
                COUNT_EXHAUSTED,
                StressLoopAction::Stop,
            ),
            (
                "a failed sub-run that cancelled the run stops",
                FinalRunStats::Failed { kind: TEST_KIND },
                Some(CancelReason::TestFailure),
                COUNT_REMAINING,
                StressLoopAction::Stop,
            ),
            (
                "a failed setup script stops",
                FinalRunStats::Failed {
                    kind: RunStatsFailureKind::SetupScript,
                },
                Some(CancelReason::SetupScriptFailure),
                COUNT_REMAINING,
                StressLoopAction::Stop,
            ),
            (
                "an interrupted sub-run stops",
                FinalRunStats::Cancelled {
                    reason: Some(CancelReason::Interrupt),
                    kind: TEST_KIND,
                },
                Some(CancelReason::Interrupt),
                COUNT_REMAINING,
                StressLoopAction::Stop,
            ),
            (
                "a signal received after every test finished stops",
                FinalRunStats::Success,
                Some(CancelReason::Signal),
                COUNT_REMAINING,
                StressLoopAction::Stop,
            ),
            (
                "a sub-run with tests not run and no cancel reason stops",
                FinalRunStats::Cancelled {
                    reason: None,
                    kind: TEST_KIND,
                },
                None,
                COUNT_REMAINING,
                StressLoopAction::Stop,
            ),
        ];

        for (description, sub_final_stats, cancel_reason, next_progress, expected) in cases {
            assert_eq!(
                StressLoopAction::after_sub_run(sub_final_stats, cancel_reason, next_progress),
                expected,
                "test case: {description}"
            );
        }
    }

    #[test]
    fn begin_cancel_report_signal_interrupt() {
        // TODO: also test TestFinished and SetupScriptFinished events.
        let events = Mutex::new(Vec::new());
        let mut cx = DispatcherContext::new(
            |event| match event {
                ReporterEvent::Test(event) => {
                    events.lock().unwrap().push(event);
                }
                ReporterEvent::Tick => {
                    // Ignore tick events here.
                }
            },
            ReportUuid::new_v4(),
            "default",
            vec![],
            0,
            MaxFail::All,
            crate::time::far_future_duration(),
            None, // stress_condition
            None, // expected_outstanding
            None, // scheduling
        );

        cx.disable_signal_3_times_panic = true;

        // Begin cancellation with a report error.
        let response = cx.handle_event(InternalEvent::ReportCancel);
        assert_eq!(
            response,
            HandleEventResponse::Cancel(CancelEvent::Report),
            "expected report"
        );
        {
            let mut events = events.lock().unwrap();
            assert_eq!(events.len(), 1, "expected 1 event");
            let event = events.pop().unwrap();
            let TestEventKind::RunBeginCancel {
                setup_scripts_running,
                current_stats,
                running,
            } = event.kind
            else {
                panic!("expected RunBeginCancel event, found {:?}", event.kind);
            };
            assert_eq!(setup_scripts_running, 0, "expected 0 setup scripts running");
            assert_eq!(running, 0, "expected 0 tests running");
            assert_eq!(
                current_stats.cancel_reason,
                Some(CancelReason::ReportError),
                "expected report error"
            );
        }

        // Send another report error, ensuring it's ignored.
        let response = cx.handle_event(InternalEvent::ReportCancel);
        assert_noop(response, &events);

        // Save a copy before TestFailureImmediate for later tests.
        let cx_before_test_failure = cx.clone();

        // Test TestFailureImmediate after ReportCancel - should upgrade.
        let response = cx.handle_event(InternalEvent::Signal(SignalEvent::Shutdown(
            ShutdownEvent::TestFailureImmediate,
        )));
        assert_eq!(
            response,
            HandleEventResponse::Cancel(CancelEvent::Signal(ShutdownRequest::Once(
                ShutdownEvent::TestFailureImmediate
            ))),
            "expected TestFailureImmediate"
        );
        {
            let mut events = events.lock().unwrap();
            assert_eq!(events.len(), 1, "expected 1 event");
            let event = events.pop().unwrap();
            let TestEventKind::RunBeginCancel {
                setup_scripts_running,
                current_stats,
                running,
            } = event.kind
            else {
                panic!("expected RunBeginCancel event, found {:?}", event.kind);
            };
            assert_eq!(setup_scripts_running, 0, "expected 0 setup scripts running");
            assert_eq!(running, 0, "expected 0 tests running");
            assert_eq!(
                current_stats.cancel_reason,
                Some(CancelReason::TestFailureImmediate),
                "expected test failure immediate"
            );
        }

        // Send another TestFailureImmediate, ensuring it's ignored (no escalation like signals).
        let response = cx.handle_event(InternalEvent::Signal(SignalEvent::Shutdown(
            ShutdownEvent::TestFailureImmediate,
        )));
        assert_noop(response, &events);

        // Send a report error after TestFailureImmediate, ensuring it's ignored.
        let response = cx.handle_event(InternalEvent::ReportCancel);
        assert_noop(response, &events);

        // The rules:
        // * Any one signal will cause that signal.
        // * Any two signals received will cause a SIGKILL.
        // * After a signal is received, any less-important cancel-worthy events
        //   are ignored.
        // * TestFailureImmediate acts like a signal but doesn't escalate on repetition.
        //
        // Interestingly, this state machine appears to function on Windows too
        // (though of course the only variant is an Interrupt so this only runs
        // one iteration.) Should it be different? No compelling reason to be
        // yet.
        for sig1 in ShutdownSignalEvent::ALL_VARIANTS {
            for sig2 in ShutdownSignalEvent::ALL_VARIANTS {
                eprintln!("** testing {sig1:?} -> {sig2:?}");
                // Separate test for each signal to avoid mixing up state.
                let mut cx = cx.clone();

                // First signal.
                let response = cx.handle_event(InternalEvent::Signal(SignalEvent::Shutdown(
                    ShutdownEvent::Signal(*sig1),
                )));
                assert_eq!(
                    response,
                    HandleEventResponse::Cancel(CancelEvent::Signal(ShutdownRequest::Once(
                        ShutdownEvent::Signal(*sig1)
                    ))),
                    "expected Once"
                );
                {
                    let mut events = events.lock().unwrap();
                    assert_eq!(events.len(), 1, "expected 1 event");
                    let event = events.pop().unwrap();
                    let TestEventKind::RunBeginCancel {
                        setup_scripts_running,
                        current_stats,
                        running,
                    } = event.kind
                    else {
                        panic!("expected RunBeginCancel event, found {:?}", event.kind);
                    };
                    assert_eq!(setup_scripts_running, 0, "expected 0 setup scripts running");
                    assert_eq!(running, 0, "expected 0 tests running");
                    assert_eq!(
                        current_stats.cancel_reason,
                        Some(event_to_cancel_reason(ShutdownEvent::Signal(*sig1))),
                        "expected signal"
                    );
                }

                // Another report error, ensuring it's ignored.
                let response = cx.handle_event(InternalEvent::ReportCancel);
                assert_noop(response, &events);

                // Second signal.
                let response = cx.handle_event(InternalEvent::Signal(SignalEvent::Shutdown(
                    ShutdownEvent::Signal(*sig2),
                )));
                assert_eq!(
                    response,
                    HandleEventResponse::Cancel(CancelEvent::Signal(ShutdownRequest::Twice)),
                    "expected kill"
                );
                {
                    let mut events = events.lock().unwrap();
                    assert_eq!(events.len(), 1, "expected 1 events");
                    let event = events.pop().unwrap();
                    let TestEventKind::RunBeginKill {
                        setup_scripts_running,
                        current_stats,
                        running,
                    } = event.kind
                    else {
                        panic!("expected RunBeginKill event, found {:?}", event.kind);
                    };
                    assert_eq!(setup_scripts_running, 0, "expected 0 setup scripts running");
                    assert_eq!(running, 0, "expected 0 tests running");
                    assert_eq!(
                        current_stats.cancel_reason,
                        Some(CancelReason::SecondSignal),
                        "expected second signal"
                    );
                }

                // Another report error, ensuring it's ignored.
                let response = cx.handle_event(InternalEvent::ReportCancel);
                assert_noop(response, &events);

                // TestFailureImmediate after signal should be ignored (signal is more severe).
                let response = cx.handle_event(InternalEvent::Signal(SignalEvent::Shutdown(
                    ShutdownEvent::TestFailureImmediate,
                )));
                assert_noop(response, &events);
            }
        }

        // Test that signals upgrade from TestFailureImmediate.
        for sig in ShutdownSignalEvent::ALL_VARIANTS {
            eprintln!("** testing TestFailureImmediate -> {sig:?}");
            // Separate test for each signal to avoid mixing up state.
            // Clone from before TestFailureImmediate was sent.
            let mut cx = cx_before_test_failure.clone();

            // First, send TestFailureImmediate.
            let response = cx.handle_event(InternalEvent::Signal(SignalEvent::Shutdown(
                ShutdownEvent::TestFailureImmediate,
            )));
            assert_eq!(
                response,
                HandleEventResponse::Cancel(CancelEvent::Signal(ShutdownRequest::Once(
                    ShutdownEvent::TestFailureImmediate
                ))),
                "expected TestFailureImmediate"
            );
            {
                let mut events = events.lock().unwrap();
                assert_eq!(events.len(), 1, "expected 1 event");
                let event = events.pop().unwrap();
                let TestEventKind::RunBeginCancel {
                    setup_scripts_running,
                    current_stats,
                    running,
                } = event.kind
                else {
                    panic!("expected RunBeginCancel event, found {:?}", event.kind);
                };
                assert_eq!(setup_scripts_running, 0, "expected 0 setup scripts running");
                assert_eq!(running, 0, "expected 0 tests running");
                assert_eq!(
                    current_stats.cancel_reason,
                    Some(CancelReason::TestFailureImmediate),
                    "expected test failure immediate"
                );
            }

            // Now send a signal - should upgrade.
            let response = cx.handle_event(InternalEvent::Signal(SignalEvent::Shutdown(
                ShutdownEvent::Signal(*sig),
            )));
            assert_eq!(
                response,
                HandleEventResponse::Cancel(CancelEvent::Signal(ShutdownRequest::Once(
                    ShutdownEvent::Signal(*sig)
                ))),
                "expected signal upgrade"
            );
            {
                let mut events = events.lock().unwrap();
                assert_eq!(events.len(), 1, "expected 1 event");
                let event = events.pop().unwrap();
                let TestEventKind::RunBeginCancel {
                    setup_scripts_running,
                    current_stats,
                    running,
                } = event.kind
                else {
                    panic!("expected RunBeginCancel event, found {:?}", event.kind);
                };
                assert_eq!(setup_scripts_running, 0, "expected 0 setup scripts running");
                assert_eq!(running, 0, "expected 0 tests running");
                assert_eq!(
                    current_stats.cancel_reason,
                    Some(event_to_cancel_reason(ShutdownEvent::Signal(*sig))),
                    "expected signal cancel reason"
                );
            }

            // A second signal should cause a kill.
            let response = cx.handle_event(InternalEvent::Signal(SignalEvent::Shutdown(
                ShutdownEvent::Signal(*sig),
            )));
            assert_eq!(
                response,
                HandleEventResponse::Cancel(CancelEvent::Signal(ShutdownRequest::Twice)),
                "expected kill"
            );
            {
                let mut events = events.lock().unwrap();
                assert_eq!(events.len(), 1, "expected 1 event");
                let event = events.pop().unwrap();
                let TestEventKind::RunBeginKill {
                    setup_scripts_running,
                    current_stats,
                    running,
                } = event.kind
                else {
                    panic!("expected RunBeginKill event, found {:?}", event.kind);
                };
                assert_eq!(setup_scripts_running, 0, "expected 0 setup scripts running");
                assert_eq!(running, 0, "expected 0 tests running");
                assert_eq!(
                    current_stats.cancel_reason,
                    Some(CancelReason::SecondSignal),
                    "expected second signal"
                );
            }
        }
    }

    #[test]
    fn begin_cancel_global_timeout_then_test_failure_immediate() {
        let events = Mutex::new(Vec::new());
        let mut cx = cancel_test_cx(&events);

        let response = cx.handle_event(InternalEvent::GlobalTimeout);
        assert_eq!(
            response,
            HandleEventResponse::Cancel(CancelEvent::GlobalTimeout),
            "the global timeout begins cancellation"
        );
        assert_eq!(
            pop_begin_cancel_reason(&events),
            Some(CancelReason::GlobalTimeout),
            "the global timeout is the reported cancel reason"
        );

        let cx_after_global_timeout = cx.clone();

        // Tests terminated by the global timeout count as failures, which trips
        // immediate fail-fast.
        let response = cx.handle_event(InternalEvent::Signal(SignalEvent::Shutdown(
            ShutdownEvent::TestFailureImmediate,
        )));
        assert_noop(response, &events);
        assert_eq!(
            cx.run_stats.cancel_reason,
            Some(CancelReason::GlobalTimeout),
            "an immediate test failure does not replace the global timeout"
        );

        for sig in ShutdownSignalEvent::ALL_VARIANTS {
            let mut cx = cx_after_global_timeout.clone();

            let response = cx.handle_event(InternalEvent::Signal(SignalEvent::Shutdown(
                ShutdownEvent::Signal(*sig),
            )));
            assert_eq!(
                response,
                HandleEventResponse::Cancel(CancelEvent::Signal(ShutdownRequest::Once(
                    ShutdownEvent::Signal(*sig)
                ))),
                "{sig:?} after the global timeout begins a signal cancellation"
            );
            assert_eq!(
                pop_begin_cancel_reason(&events),
                Some(event_to_cancel_reason(ShutdownEvent::Signal(*sig))),
                "{sig:?} replaces the global timeout"
            );
        }
    }

    #[test]
    fn begin_cancel_test_failure_immediate_then_global_timeout() {
        let events = Mutex::new(Vec::new());
        let mut cx = cancel_test_cx(&events);

        let response = cx.handle_event(InternalEvent::Signal(SignalEvent::Shutdown(
            ShutdownEvent::TestFailureImmediate,
        )));
        assert_eq!(
            response,
            HandleEventResponse::Cancel(CancelEvent::Signal(ShutdownRequest::Once(
                ShutdownEvent::TestFailureImmediate
            ))),
            "an immediate test failure begins cancellation"
        );
        assert_eq!(
            pop_begin_cancel_reason(&events),
            Some(CancelReason::TestFailureImmediate),
            "the immediate test failure is the reported cancel reason"
        );

        // XXX This upgrade makes run() broadcast a second shutdown, which kills
        // units still in the fail-fast grace period. We should fix this.
        let response = cx.handle_event(InternalEvent::GlobalTimeout);
        assert_eq!(
            response,
            HandleEventResponse::Cancel(CancelEvent::GlobalTimeout),
            "the global timeout upgrades an immediate test failure"
        );
        assert_eq!(
            pop_begin_cancel_reason(&events),
            Some(CancelReason::GlobalTimeout),
            "the global timeout replaces the immediate test failure"
        );
    }

    #[tokio::test]
    async fn global_timeout_fires_once() {
        let events = Mutex::new(Vec::new());
        let mut cx = cancel_test_cx(&events);
        // Set a global timeout of zero.
        cx.global_timeout = Duration::ZERO;

        let (_executor_tx, executor_rx) = unbounded_channel();
        let mut signal_handler = SignalHandler::noop();
        let mut input_handler = InputHandler::noop();
        let report_cancel_rx = std::pin::pin!(Fuse::terminated());
        let mut run = std::pin::pin!(cx.run(
            executor_rx,
            &mut signal_handler,
            &mut input_handler,
            report_cancel_rx,
        ));

        loop {
            assert!(
                futures::poll!(run.as_mut()).is_pending(),
                "the dispatcher runs until the executor channel is closed"
            );
            assert!(
                tokio::task::coop::has_budget_remaining(),
                "the dispatcher goes idle once the global timeout has fired"
            );
            if !events.lock().unwrap().is_empty() {
                break;
            }
            // Suspend this task until one of the dispatcher's timers wakes it.
            futures::pending!();
        }
        assert_eq!(
            pop_begin_cancel_reason(&events),
            Some(CancelReason::GlobalTimeout),
            "the reported cancel reason is the global timeout"
        );
    }

    #[test]
    fn the_scheduling_summary_includes_the_latest_snapshot() {
        let fixture = SchedulingFixture::new();
        let (publisher, snapshots) = fixture.snapshots();
        let events = Mutex::new(Vec::new());
        let mut cx = scheduling_test_cx(&events, snapshots);

        // The run ends before the dispatcher reports the latest snapshot.
        publisher.send_modify(|snapshot| {
            snapshot.capacity = 10;
            snapshot.runs = 3;
        });
        _ = cx.run_finished();
        assert_eq!(
            take_event_summaries(&events),
            ["0 tests waited, capacity 10..=10, up to 3 runs", "finished"],
        );
    }

    #[test]
    fn a_scheduling_failure_cancels_the_run() {
        let fixture = SchedulingFixture::new();
        let [first, _] = fixture.instances();
        let (publisher, snapshots) = fixture.snapshots();
        let events = Mutex::new(Vec::new());
        let mut cx = scheduling_test_cx(&events, snapshots);
        let mut first_rx = send_waiting(&mut cx, first);
        take_event_summaries(&events);

        publisher.send_modify(|snapshot| snapshot.runs = 2);
        assert_eq!(
            cx.handle_event(InternalEvent::SchedulingChanged),
            HandleEventResponse::None,
            "a sync does not cancel the run",
        );
        publisher.send_modify(|snapshot| snapshot.failed = true);
        assert_eq!(
            cx.handle_event(InternalEvent::SchedulingChanged),
            HandleEventResponse::Cancel(CancelEvent::LoadAwareSchedulingFailure),
        );
        assert_eq!(
            cx.run_stats.cancel_reason,
            Some(CancelReason::LoadAwareSchedulingFailure)
        );
        assert_eq!(
            first_rx.try_recv().unwrap_err(),
            TryRecvError::Disconnected,
            "the waiting test ends",
        );
    }

    #[test]
    fn a_scheduling_thread_that_stopped_cancels_the_run() {
        let fixture = SchedulingFixture::new();
        let (_publisher, snapshots) = fixture.snapshots();
        let events = Mutex::new(Vec::new());
        let mut cx = scheduling_test_cx(&events, snapshots);
        assert_eq!(
            cx.handle_event(InternalEvent::SchedulingStopped),
            HandleEventResponse::Cancel(CancelEvent::LoadAwareSchedulingFailure),
        );
        assert_eq!(
            cx.run_stats.cancel_reason,
            Some(CancelReason::LoadAwareSchedulingFailure)
        );
    }

    #[test]
    fn waiting_tests_are_tracked_apart_from_running_tests() {
        let fixture = SchedulingFixture::new();
        let [first, second] = fixture.instances();
        let (_publisher, snapshots) = fixture.snapshots();
        let events = Mutex::new(Vec::new());
        let mut cx = scheduling_test_cx(&events, snapshots);

        let _first_rx = send_waiting(&mut cx, first);
        let mut second_rx = send_waiting(&mut cx, second);
        assert_eq!(
            take_event_summaries(&events),
            [
                "first waits, 0 running",
                "1 waiting",
                "second waits, 0 running",
                "2 waiting"
            ],
            "each waiting test is reported, with the number of waiting tests",
        );

        let (info_tx, _info_rx) = unbounded_channel();
        assert_eq!(
            cx.broadcast_request(RunUnitRequest::Query(RunUnitQuery::GetInfo(info_tx))),
            2,
            "requests reach the waiting tests"
        );

        let _first_rx = send_started(&mut cx, first);
        assert_eq!(
            take_event_summaries(&events),
            ["first started, 1 running", "1 waiting"],
            "a test that waited moves from waiting to running",
        );

        let response = cx.handle_event(InternalEvent::ReportCancel);
        assert_eq!(response, HandleEventResponse::Cancel(CancelEvent::Report));
        assert_eq!(
            take_event_summaries(&events),
            ["cancelled, 1 running", "0 waiting"],
            "a cancellation ends the waiting tests",
        );
        assert!(
            matches!(
                second_rx.try_recv(),
                Ok(RunUnitRequest::Query(RunUnitQuery::GetInfo(_)))
            ),
            "the earlier query is still delivered",
        );
        assert_eq!(
            second_rx.try_recv().unwrap_err(),
            TryRecvError::Disconnected,
            "the dispatcher ends a waiting test by dropping its channel",
        );

        let (req_rx_tx, mut req_rx_rx) = oneshot::channel();
        let response = cx.handle_event(InternalEvent::Executor(
            ExecutorEvent::WaitingForAdmission {
                threads: 1,
                stress_index: None,
                test_instance: second,
                req_rx_tx,
            },
        ));
        assert_eq!(response, HandleEventResponse::None);
        assert!(
            req_rx_rx.try_recv().is_err(),
            "a cancelled run lets no test wait"
        );

        _ = cx.run_finished();
        assert_eq!(
            take_event_summaries(&events),
            ["2 tests waited, capacity 8..=8, up to 2 runs", "finished"],
            "the summary of load-aware scheduling precedes the end of the run",
        );
    }

    #[test]
    fn the_global_timeout_clock_follows_the_threads_in_flight() {
        let fixture = SchedulingFixture::new();
        let [first, second] = fixture.instances();
        let (_publisher, snapshots) = fixture.snapshots();
        let events = Mutex::new(Vec::new());
        let mut cx = scheduling_test_cx(&events, snapshots);
        cx.global_timeout_clock = Some(GlobalTimeoutClock::new(
            Duration::from_secs(60),
            cx.stopwatch.snapshot().active,
        ));

        let _first_rx = send_started(&mut cx, first);
        let _second_rx = send_waiting(&mut cx, second);
        assert!(
            cx.update_global_timeout_clock().is_some(),
            "the global timeout's deadline moves"
        );
        let in_flight = cx
            .global_timeout_clock
            .as_ref()
            .expect("the clock is set")
            .in_flight_for_test();
        assert_eq!((in_flight.running, in_flight.waiting), (1, 1));
        assert!(
            in_flight.oldest_attempt.is_some(),
            "the running attempt can cut the run"
        );
        assert_eq!(cx.update_global_timeout_clock(), None, "nothing changed");
        cx.stopwatch.pause();
        let _second_rx = send_started(&mut cx, second);
        assert_eq!(
            cx.update_global_timeout_clock(),
            None,
            "while nextest is stopped, the clock does not move"
        );
        cx.stopwatch.resume();
        assert!(
            cx.update_global_timeout_clock().is_some(),
            "after the continuation, the clock catches up with the second test's start"
        );
        take_event_summaries(&events);

        let response = cx.handle_event(InternalEvent::GlobalTimeout);
        assert_eq!(
            response,
            HandleEventResponse::Cancel(CancelEvent::GlobalTimeout)
        );
        assert_eq!(
            take_event_summaries(&events),
            ["0 waiting", "cancelled, 2 running"],
            "the time not counted is reported before the cancellation"
        );
        let excluded = cx
            .global_timeout_clock
            .as_ref()
            .expect("the clock is set")
            .excluded();
        assert_eq!(
            cx.scheduling
                .as_ref()
                .expect("scheduling is enabled")
                .summary
                .timeout_excluded,
            excluded,
            "the summary adds up what the clock did not count"
        );
    }

    #[test]
    fn retries_that_wait_are_counted_as_waiting() {
        let fixture = SchedulingFixture::new();
        let [first, second] = fixture.instances();
        let (_publisher, snapshots) = fixture.snapshots();
        let events = Mutex::new(Vec::new());
        let mut cx = scheduling_test_cx(&events, snapshots);

        // The first test waits to start, as well as for its retry.
        let _first_rx = send_waiting(&mut cx, first);
        let mut first_rx = send_started(&mut cx, first);
        let mut second_rx = send_started(&mut cx, second);
        assert_eq!(
            take_event_summaries(&events),
            [
                "first waits, 0 running",
                "1 waiting",
                "first started, 1 running",
                "0 waiting",
                "second started, 2 running"
            ],
        );
        send_waiting_for_readmission(&mut cx, first);
        send_waiting_for_readmission(&mut cx, second);
        assert_eq!(
            take_event_summaries(&events),
            [
                "first waits, 1 running",
                "1 waiting",
                "second waits, 0 running",
                "2 waiting"
            ],
            "retries that wait to be admitted again count as waiting, not running",
        );

        let (info_tx, _info_rx) = unbounded_channel();
        assert_eq!(
            cx.broadcast_request(RunUnitRequest::Query(RunUnitQuery::GetInfo(info_tx))),
            2,
            "requests reach the retries that wait"
        );

        send_retry_started(&mut cx, first)
            .try_recv()
            .expect("the retry starts");
        assert_eq!(
            take_event_summaries(&events),
            ["first retried, 1 running", "1 waiting"],
            "a retry that is admitted again runs",
        );

        let response = cx.handle_event(InternalEvent::ReportCancel);
        assert_eq!(response, HandleEventResponse::Cancel(CancelEvent::Report));
        assert_eq!(
            take_event_summaries(&events),
            ["cancelled, 1 running", "0 waiting"],
            "a cancellation ends the waits of retries",
        );
        assert!(
            matches!(
                second_rx.try_recv(),
                Ok(RunUnitRequest::Query(RunUnitQuery::GetInfo(_)))
            ),
            "the earlier query is still delivered",
        );
        assert_eq!(
            second_rx.try_recv().unwrap_err(),
            TryRecvError::Disconnected,
            "the dispatcher ends a retry that waits by dropping its channel",
        );
        let response = cx.handle_event(InternalEvent::Input(InputEvent::Enter));
        assert_eq!(response, HandleEventResponse::None);
        assert_eq!(
            take_event_summaries(&events),
            ["1 running"],
            "a retry whose wait was ended by the cancellation does not count as \
             running, since it never runs",
        );
        // The first test's retry missed the cancellation while its attempt
        // ran, and only then begins to wait.
        send_waiting_for_readmission(&mut cx, first);
        while first_rx.try_recv().is_ok() {}
        assert_eq!(
            first_rx.try_recv().unwrap_err(),
            TryRecvError::Disconnected,
            "the dispatcher ends a retry that begins to wait after the cancellation",
        );
        assert!(
            send_retry_started(&mut cx, second).try_recv().is_err(),
            "a cancelled run starts no retry",
        );

        _ = cx.run_finished();
        assert_eq!(
            take_event_summaries(&events),
            ["2 tests waited, capacity 8..=8, up to 2 runs", "finished"],
            "a cancelled run lets no retry wait, and each test that waited is \
             counted once",
        );
    }

    #[test]
    fn immediate_fail_fast_ends_waiting_tests() {
        let fixture = SchedulingFixture::new();
        let [first, second] = fixture.instances();
        let (_publisher, snapshots) = fixture.snapshots();
        let events = Mutex::new(Vec::new());
        let mut cx = scheduling_test_cx(&events, snapshots);
        cx.max_fail = MaxFail::Count {
            max_fail: 1,
            terminate: TerminateMode::Immediate,
        };

        let _first_rx = send_started(&mut cx, first);
        let mut second_rx = send_waiting(&mut cx, second);
        take_event_summaries(&events);

        let response = send_finished(
            &mut cx,
            first,
            ExecutionResultDescription::Fail {
                failure: FailureDescription::ExitCode { code: 1 },
                leaked: false,
            },
        );
        let shutdown = ShutdownRequest::Once(ShutdownEvent::TestFailureImmediate);
        assert_eq!(
            response,
            HandleEventResponse::Cancel(CancelEvent::Signal(shutdown)),
        );
        assert_eq!(
            take_event_summaries(&events),
            [
                "first finished, 0 running",
                "cancelled, 0 running",
                "0 waiting"
            ],
            "an immediate fail-fast ends the waiting tests",
        );
        assert!(
            matches!(
                second_rx.try_recv(),
                Ok(RunUnitRequest::Signal(SignalRequest::Shutdown(req))) if req == shutdown
            ),
            "the shutdown reaches the waiting test",
        );
        assert_eq!(
            second_rx.try_recv().unwrap_err(),
            TryRecvError::Disconnected,
            "the dispatcher then ends the waiting test by dropping its channel",
        );
    }

    #[test]
    fn second_signal_leaves_no_test_waiting() {
        let fixture = SchedulingFixture::new();
        let [first, second] = fixture.instances();
        let (_publisher, snapshots) = fixture.snapshots();
        let events = Mutex::new(Vec::new());
        let mut cx = scheduling_test_cx(&events, snapshots);

        let _first_rx = send_started(&mut cx, first);
        send_waiting_for_readmission(&mut cx, first);
        let mut second_rx = send_waiting(&mut cx, second);
        take_event_summaries(&events);

        let interrupt = ShutdownEvent::Signal(ShutdownSignalEvent::Interrupt);
        let response = cx.handle_event(InternalEvent::Signal(SignalEvent::Shutdown(interrupt)));
        assert_eq!(
            response,
            HandleEventResponse::Cancel(CancelEvent::Signal(ShutdownRequest::Once(interrupt))),
        );
        assert_eq!(
            take_event_summaries(&events),
            ["cancelled, 0 running", "0 waiting"],
            "the first signal ends the waiting tests",
        );
        assert_eq!(
            second_rx.try_recv().unwrap_err(),
            TryRecvError::Disconnected,
            "the dispatcher ends the waiting test by dropping its channel",
        );

        let response = cx.handle_event(InternalEvent::Signal(SignalEvent::Shutdown(interrupt)));
        assert_eq!(
            response,
            HandleEventResponse::Cancel(CancelEvent::Signal(ShutdownRequest::Twice)),
        );
        assert_eq!(
            take_event_summaries(&events),
            ["killed, 0 running"],
            "the second signal kills the running tests, and no test is left \
             waiting",
        );
    }

    #[test]
    fn a_test_that_waits_in_several_sub_runs_is_counted_once() {
        let fixture = SchedulingFixture::new();
        let [first, _] = fixture.instances();
        let (_publisher, snapshots) = fixture.snapshots();
        let events = Mutex::new(Vec::new());
        let mut cx = scheduling_test_cx(&events, snapshots);

        // As in each sub-run of a stress run, the test waits, runs, and
        // passes.
        for _ in 0..2 {
            let _first_rx = send_waiting(&mut cx, first);
            let _first_rx = send_started(&mut cx, first);
            let response = send_finished(&mut cx, first, ExecutionResultDescription::Pass);
            assert_eq!(response, HandleEventResponse::None);
        }
        take_event_summaries(&events);

        _ = cx.run_finished();
        assert_eq!(
            take_event_summaries(&events),
            ["1 tests waited, capacity 8..=8, up to 2 runs", "finished"],
            "a test that waited more than once is counted once",
        );
    }

    fn send_finished<'a, F>(
        cx: &mut DispatcherContext<'a, F>,
        test_instance: TestInstance<'a>,
        result: ExecutionResultDescription,
    ) -> HandleEventResponse
    where
        F: FnMut(ReporterEvent<'a>) + Send,
    {
        cx.handle_event(InternalEvent::Executor(ExecutorEvent::Finished {
            stress_index: None,
            test_instance,
            success_output: TestOutputDisplay::Never,
            failure_output: TestOutputDisplay::Never,
            junit_store_success_output: false,
            junit_store_failure_output: false,
            junit_flaky_fail_status: JunitFlakyFailStatus::default(),
            last_run_status: finished_status(result),
        }))
    }

    fn finished_status(result: ExecutionResultDescription) -> ExecuteStatus<LiveSpec> {
        ExecuteStatus {
            retry_data: RetryData {
                attempt: 1,
                total_attempts: 1,
            },
            output: ChildExecutionOutputDescription::Output {
                result: Some(result.clone()),
                output: ChildOutputDescription::Split {
                    stdout: None,
                    stderr: None,
                },
                errors: None,
            },
            result,
            start_time: local_now(),
            time_taken: Duration::ZERO,
            is_slow: false,
            delay_before_start: Duration::ZERO,
            error_summary: None,
            output_error_slice: None,
        }
    }

    /// Two test instances, `first` and `second`, and a snapshot of load-aware
    /// scheduling, for tests of how the dispatcher tracks tests that wait.
    struct SchedulingFixture {
        suite: RustTestSuite<'static>,
        test_info: RustTestCaseSummary,
        names: [TestCaseName; 2],
    }

    impl SchedulingFixture {
        fn new() -> Self {
            Self {
                suite: make_test_suite("my-binary"),
                test_info: RustTestCaseSummary {
                    kind: Some(RustTestKind::TEST),
                    ignored: false,
                    filter_match: FilterMatch::Matches,
                },
                names: [TestCaseName::new("first"), TestCaseName::new("second")],
            }
        }

        fn instances(&self) -> [TestInstance<'_>; 2] {
            self.names.each_ref().map(|name| TestInstance {
                name,
                suite_info: &self.suite,
                test_info: &self.test_info,
            })
        }

        fn snapshots(
            &self,
        ) -> (
            watch::Sender<SchedulingSnapshot>,
            watch::Receiver<SchedulingSnapshot>,
        ) {
            watch::channel(SchedulingSnapshot {
                share: 2,
                capacity: 8,
                runs: 2,
                ..SchedulingSnapshot::default()
            })
        }
    }

    fn scheduling_test_cx<'a>(
        events: &Mutex<Vec<Box<TestEvent<'a>>>>,
        snapshots: watch::Receiver<SchedulingSnapshot>,
    ) -> DispatcherContext<'a, impl FnMut(ReporterEvent<'a>) + Clone + Send> {
        DispatcherContext::new(
            |event| match event {
                ReporterEvent::Test(event) => events.lock().unwrap().push(event),
                ReporterEvent::Tick => {}
            },
            ReportUuid::new_v4(),
            "default",
            vec![],
            2,
            MaxFail::All,
            crate::time::far_future_duration(),
            None,
            None,
            Some(snapshots),
        )
    }

    fn send_started<'a, F>(
        cx: &mut DispatcherContext<'a, F>,
        test_instance: TestInstance<'a>,
    ) -> UnboundedReceiver<RunUnitRequest<'a>>
    where
        F: FnMut(ReporterEvent<'a>) + Send,
    {
        let (req_rx_tx, mut req_rx_rx) = oneshot::channel();
        let response = cx.handle_event(InternalEvent::Executor(ExecutorEvent::Started {
            threads: 1,
            stress_index: None,
            test_instance,
            slot_assignment: global_slot_assignment(0),
            command_line: vec![],
            req_rx_tx,
            flaky_result: FlakyResult::default(),
        }));
        assert_eq!(response, HandleEventResponse::None);
        req_rx_rx
            .try_recv()
            .expect("the started test gets a channel")
    }

    fn send_waiting_for_readmission<'a, F>(
        cx: &mut DispatcherContext<'a, F>,
        test_instance: TestInstance<'a>,
    ) where
        F: FnMut(ReporterEvent<'a>) + Send,
    {
        let response = cx.handle_event(InternalEvent::Executor(
            ExecutorEvent::WaitingForReadmission {
                stress_index: None,
                test_instance,
            },
        ));
        assert_eq!(response, HandleEventResponse::None);
    }

    fn send_retry_started<'a, F>(
        cx: &mut DispatcherContext<'a, F>,
        test_instance: TestInstance<'a>,
    ) -> oneshot::Receiver<()>
    where
        F: FnMut(ReporterEvent<'a>) + Send,
    {
        let (tx, rx) = oneshot::channel();
        let response = cx.handle_event(InternalEvent::Executor(ExecutorEvent::RetryStarted {
            stress_index: None,
            test_instance,
            slot_assignment: global_slot_assignment(0),
            retry_data: RetryData {
                attempt: 2,
                total_attempts: 2,
            },
            command_line: vec![],
            tx,
        }));
        assert_eq!(response, HandleEventResponse::None);
        rx
    }

    fn send_waiting<'a, F>(
        cx: &mut DispatcherContext<'a, F>,
        test_instance: TestInstance<'a>,
    ) -> UnboundedReceiver<RunUnitRequest<'a>>
    where
        F: FnMut(ReporterEvent<'a>) + Send,
    {
        let (req_rx_tx, mut req_rx_rx) = oneshot::channel();
        let response = cx.handle_event(InternalEvent::Executor(
            ExecutorEvent::WaitingForAdmission {
                threads: 1,
                stress_index: None,
                test_instance,
                req_rx_tx,
            },
        ));
        assert_eq!(response, HandleEventResponse::None);
        req_rx_rx
            .try_recv()
            .expect("the waiting test gets a channel")
    }

    /// Describes the events sent so far, and forgets them.
    fn take_event_summaries(events: &Mutex<Vec<Box<TestEvent<'_>>>>) -> Vec<String> {
        events
            .lock()
            .unwrap()
            .drain(..)
            .map(|event| match event.kind {
                TestEventKind::TestWaiting {
                    test_instance,
                    running,
                    ..
                } => format!("{} waits, {running} running", test_instance.test_name),
                TestEventKind::TestStarted {
                    test_instance,
                    running,
                    ..
                } => format!("{} started, {running} running", test_instance.test_name),
                TestEventKind::TestRetryStarted {
                    test_instance,
                    running,
                    ..
                } => format!("{} retried, {running} running", test_instance.test_name),
                TestEventKind::SchedulingUpdated { progress } => {
                    format!("{} waiting", progress.waiting)
                }
                TestEventKind::RunBeginCancel { running, .. } => {
                    format!("cancelled, {running} running")
                }
                TestEventKind::InputEnter { running, .. } => format!("{running} running"),
                TestEventKind::TestFinished {
                    test_instance,
                    running,
                    ..
                } => format!("{} finished, {running} running", test_instance.test_name),
                TestEventKind::RunBeginKill { running, .. } => {
                    format!("killed, {running} running")
                }
                TestEventKind::SchedulingFinished { summary } => format!(
                    "{} tests waited, capacity {:?}, up to {} runs",
                    summary.waited,
                    summary.capacity.expect("the run synced"),
                    summary.max_runs,
                ),
                TestEventKind::RunFinished { .. } => "finished".to_owned(),
                kind => panic!("unexpected event {kind:?}"),
            })
            .collect()
    }

    fn cancel_test_cx<'a>(
        events: &Mutex<Vec<Box<TestEvent<'a>>>>,
    ) -> DispatcherContext<'a, impl FnMut(ReporterEvent<'a>) + Clone + Send> {
        DispatcherContext::new(
            |event| match event {
                ReporterEvent::Test(event) => {
                    events.lock().unwrap().push(event);
                }
                ReporterEvent::Tick => {}
            },
            ReportUuid::new_v4(),
            "default",
            vec![],
            0,
            MaxFail::All,
            crate::time::far_future_duration(),
            None,
            None,
            None,
        )
    }

    #[track_caller]
    fn pop_begin_cancel_reason(events: &Mutex<Vec<Box<TestEvent<'_>>>>) -> Option<CancelReason> {
        let mut events = events.lock().unwrap();
        assert_eq!(events.len(), 1, "expected 1 event");
        let event = events.pop().expect("exactly 1 event is present");
        let TestEventKind::RunBeginCancel {
            setup_scripts_running: _,
            current_stats,
            running: _,
        } = event.kind
        else {
            panic!("expected RunBeginCancel event, found {:?}", event.kind);
        };
        current_stats.cancel_reason
    }

    #[track_caller]
    fn assert_noop(response: HandleEventResponse, events: &Mutex<Vec<Box<TestEvent<'_>>>>) {
        assert_eq!(response, HandleEventResponse::None, "expected no response");
        assert_eq!(events.lock().unwrap().len(), 0, "expected no new events");
    }
}
