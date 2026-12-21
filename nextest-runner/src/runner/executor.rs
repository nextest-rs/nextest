// Copyright (c) The nextest Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! The executor for tests.
//!
//! This component is responsible for running tests and reporting results to the
//! dispatcher.
//!
//! Note that the executor itself does not communicate directly with the outside
//! world. All communication is mediated by the dispatcher -- doing so is not
//! just a better abstraction, it also provides a better user experience (less
//! inconsistent state).

use super::{
    ChildPid, HandleSignalResult, Interceptor, VersionEnvVars,
    load_aware_scheduling::{AdmissionGuard, LoadAwareScheduling},
};
use crate::{
    config::{
        core::EvaluatableProfile,
        elements::{
            FlakyResult, LeakTimeout, LeakTimeoutResult, RetryPolicy, SlowTimeoutResult, TestGroup,
        },
        overrides::TestSettings,
        scripts::{
            ScriptId, SetupScriptCommand, SetupScriptConfig, SetupScriptExecuteData,
            SetupScriptSlowTimeout,
        },
    },
    double_spawn::DoubleSpawnInfo,
    errors::{ChildError, ChildFdError, ChildStartError, ErrorList},
    list::{TestExecuteContext, TestInstance, TestInstanceWithSettings, TestList},
    reporter::events::{
        ExecutionResult, ExecutionResultDescription, FailureStatus, InfoResponse, RetryData,
        SetupScriptInfoResponse, StressIndex, TestInfoResponse, TestSlotAssignment, UnitKind,
        UnitState,
    },
    runner::{
        ExecutorEvent, InternalExecuteStatus, InternalSetupScriptExecuteStatus,
        InternalTerminateReason, RunUnitQuery, RunUnitRequest, SignalRequest, UnitExecuteStatus,
        parse_env_file,
    },
    target_runner::TargetRunner,
    test_command::{ChildAccumulator, ChildFds},
    test_output::{CaptureStrategy, ChildExecutionOutput, ChildOutput, ChildSplitOutput},
    time::{PausableSleep, StopwatchStart},
    usdt::fire_usdt,
};
use future_queue::FutureQueueContext;
use nextest_metadata::FilterMatch;
use quick_junit::ReportUuid;
use rand::{RngExt, distr::OpenClosed01};
use std::{
    fmt,
    num::NonZeroUsize,
    ops::ControlFlow,
    pin::Pin,
    process::{ExitStatus, Stdio},
    sync::Arc,
    time::Duration,
};
use tokio::{
    process::Child,
    sync::{
        SemaphorePermit,
        mpsc::{UnboundedReceiver, UnboundedSender},
        oneshot,
    },
};
use tracing::{debug, instrument};

#[derive(Debug)]
pub(super) struct ExecutorContext<'a> {
    run_id: ReportUuid,
    profile: &'a EvaluatableProfile<'a>,
    test_list: &'a TestList<'a>,
    test_threads: usize,
    double_spawn: DoubleSpawnInfo,
    target_runner: TargetRunner,
    capture_strategy: CaptureStrategy,
    // This is Some if the user specifies a retry policy over the command-line.
    force_retries: Option<RetryPolicy>,
    // This is Some if the user specifies flaky result behavior over the
    // command-line.
    force_flaky_result: Option<FlakyResult>,
    interceptor: Interceptor,
    version_env_vars: VersionEnvVars,
    load_aware_scheduling: Option<Arc<LoadAwareScheduling>>,
}

impl<'a> ExecutorContext<'a> {
    #[expect(clippy::too_many_arguments)]
    pub(super) fn new(
        run_id: ReportUuid,
        profile: &'a EvaluatableProfile<'a>,
        test_list: &'a TestList<'a>,
        test_threads: usize,
        double_spawn: DoubleSpawnInfo,
        target_runner: TargetRunner,
        capture_strategy: CaptureStrategy,
        force_retries: Option<RetryPolicy>,
        force_flaky_result: Option<FlakyResult>,
        interceptor: Interceptor,
        version_env_vars: VersionEnvVars,
        load_aware_scheduling: Option<Arc<LoadAwareScheduling>>,
    ) -> Self {
        Self {
            run_id,
            profile,
            test_list,
            test_threads,
            double_spawn,
            target_runner,
            capture_strategy,
            force_retries,
            force_flaky_result,
            interceptor,
            version_env_vars,
            load_aware_scheduling,
        }
    }

    fn test_execute_context(&self) -> TestExecuteContext<'_> {
        TestExecuteContext {
            run_id: self.run_id,
            version_env_vars: &self.version_env_vars,
            profile_name: self.profile.name(),
            double_spawn: &self.double_spawn,
            target_runner: &self.target_runner,
        }
    }

    /// Run scripts, returning data about each successfully executed script.
    pub(super) async fn run_setup_scripts(
        &self,
        stress_index: Option<StressIndex>,
        resp_tx: UnboundedSender<ExecutorEvent<'a>>,
    ) -> SetupScriptExecuteData<'a> {
        let setup_scripts = self.profile.setup_scripts(self.test_list);
        let total = setup_scripts.len();
        debug!("running {} setup scripts", total);

        let mut setup_script_data = SetupScriptExecuteData::new();

        // Run setup scripts one by one.
        for (index, script) in setup_scripts.into_iter().enumerate() {
            let this_resp_tx = resp_tx.clone();

            let script_id = script.id.clone();
            let config = script.config;
            let program = config.command.program(
                self.test_list.workspace_root(),
                &self.test_list.rust_build_meta().target_directory,
            );

            let script_fut = async move {
                let (req_rx_tx, req_rx_rx) = oneshot::channel();
                let _ = this_resp_tx.send(ExecutorEvent::SetupScriptStarted {
                    stress_index,
                    script_id: script_id.clone(),
                    config,
                    program: program.clone(),
                    index,
                    total,
                    req_rx_tx,
                });
                let mut req_rx = match req_rx_rx.await {
                    Ok(req_rx) => req_rx,
                    Err(_) => {
                        // The receiver was dropped -- the dispatcher has
                        // signaled that this unit should exit.
                        return None;
                    }
                };

                let packet = SetupScriptPacket {
                    stress_index,
                    script_id: script_id.clone(),
                    config,
                    program: program.clone(),
                };

                let status = self
                    .run_setup_script(packet, &this_resp_tx, &mut req_rx)
                    .await;

                // Drain the request receiver, responding to any final requests
                // that may have been sent.
                drain_req_rx(req_rx, UnitExecuteStatus::SetupScript(&status));

                let status = status.into_external();
                let env_map = status.env_map.clone();

                let _ = this_resp_tx.send(ExecutorEvent::SetupScriptFinished {
                    stress_index,
                    script_id,
                    config,
                    program,
                    index,
                    total,
                    status,
                });

                env_map.map(|env_map| (script, env_map))
            };

            // Run this setup script to completion.
            if let Some((script, env_map)) = script_fut.await {
                setup_script_data.add_script(script, env_map);
            }
        }

        setup_script_data
    }

    /// Returns a future that runs all attempts of a single test instance.
    pub(super) async fn run_test_instance(
        &self,
        stress_index: Option<StressIndex>,
        test: TestInstanceWithSettings<'a>,
        cx: FutureQueueContext,
        resp_tx: UnboundedSender<ExecutorEvent<'a>>,
        setup_script_data: Arc<SetupScriptExecuteData<'a>>,
    ) {
        debug!(test_name = %test.instance.name, "running test");

        let settings = Arc::new(test.settings);

        let retry_policy = self.force_retries.unwrap_or_else(|| settings.retries());
        let flaky_result = self
            .force_flaky_result
            .unwrap_or_else(|| settings.flaky_result());
        let total_attempts = retry_policy.count() + 1;
        let mut backoff_iter = BackoffIter::new(retry_policy);

        if let FilterMatch::Mismatch { reason } = test.instance.test_info.filter_match {
            debug_assert!(
                false,
                "this test should already have been skipped in a filter step"
            );
            // Failure to send means the receiver was dropped.
            let _ = resp_tx.send(ExecutorEvent::Skipped {
                stress_index,
                test_instance: test.instance,
                reason,
                junit_report_skipped: settings.junit_report_skipped(),
            });
            return;
        }

        let (req_rx_tx, req_rx_rx) = oneshot::channel();

        // nextest's own scheduler caps a test's threads at the test threads.
        let threads = settings
            .threads_required()
            .compute(self.test_threads)
            .min(self.test_threads)
            .max(1);

        let slot_assignment = TestSlotAssignment {
            global_slot: cx.global_slot(),
            group_slot: cx.group_slot(),
            test_group: settings.test_group().clone(),
        };

        let ctx = self.test_execute_context();
        let command_line = test.instance.command_line(
            &ctx,
            self.test_list,
            settings.run_wrapper(),
            settings.run_extra_args(),
        );

        // Some of this information is only useful for event reporting, but
        // it's a lot easier to pass it in than to try and hook on additional
        // information later.
        let new_packet = |retry_data, delay_before_start| TestPacket {
            stress_index,
            test_instance: test.instance,
            cx: cx.clone(),
            retry_data,
            settings: settings.clone(),
            setup_script_data: setup_script_data.clone(),
            delay_before_start,
        };

        // Wait for load-aware scheduling before the test is reported as
        // started, so that the time spent waiting for other runs counts
        // neither toward the test's timeouts nor toward its reported duration.
        //
        // The admission is held across retries, except during a backoff delay
        // between attempts that is not zero (it is zero by default).
        let mut admission = match &self.load_aware_scheduling {
            Some(scheduling) => {
                let packet = new_packet(
                    RetryData {
                        attempt: 1,
                        total_attempts,
                    },
                    Duration::ZERO,
                );
                match self
                    .admit_before_start(scheduling, &packet, threads, &resp_tx)
                    .await
                {
                    Some(admission) => Some(admission),
                    // The run was cancelled while the test waited.
                    None => return,
                }
            }
            None => None,
        };

        // Wait for the Started event to be processed by the
        // execution future.
        _ = resp_tx.send(ExecutorEvent::Started {
            stress_index,
            test_instance: test.instance,
            threads,
            slot_assignment: slot_assignment.clone(),
            command_line: command_line.clone(),
            req_rx_tx,
            flaky_result,
        });
        let mut req_rx = match req_rx_rx.await {
            Ok(rx) => rx,
            Err(_) => {
                // The receiver was dropped -- the dispatcher has signaled that this unit should
                // exit.
                return;
            }
        };

        let mut attempt = 0;
        let mut delay = Duration::ZERO;

        let last_run_status = loop {
            attempt += 1;
            let retry_data = RetryData {
                attempt,
                total_attempts,
            };

            if retry_data.attempt > 1 {
                // Ensure that the dispatcher believes the run is still ongoing.
                // If the run is cancelled, the dispatcher will let us know by
                // dropping the receiver.
                let (tx, rx) = oneshot::channel();
                _ = resp_tx.send(ExecutorEvent::RetryStarted {
                    stress_index,
                    test_instance: test.instance,
                    slot_assignment: slot_assignment.clone(),
                    retry_data,
                    command_line: command_line.clone(),
                    tx,
                });

                match rx.await {
                    Ok(()) => {}
                    Err(_) => {
                        // The receiver was dropped -- the dispatcher has
                        // signaled that this unit should exit.
                        return;
                    }
                }
            }

            let packet = new_packet(retry_data, delay);

            // A retry that kept its threads starts another process.
            if let Some(admission) = &mut admission {
                admission.process_starting();
            }
            let run_status = self
                .run_test(packet.clone(), admission.as_mut(), &resp_tx, &mut req_rx)
                .await;

            if run_status.result.is_success() {
                // The test succeeded.
                break run_status;
            } else if retry_data.attempt < retry_data.total_attempts {
                // Retry this test: send a retry event, then retry the loop.
                delay = backoff_iter
                    .next()
                    .expect("backoff delay must be non-empty");

                // Convert the internal result to a platform-independent
                // description before converting to external.
                let previous_result = ExecutionResultDescription::from(run_status.result);
                let run_status = run_status.into_external();
                let previous_slow = run_status.is_slow;

                let _ = resp_tx.send(ExecutorEvent::AttemptFailedWillRetry {
                    stress_index,
                    test_instance: test.instance,
                    failure_output: settings.failure_output(),
                    run_status,
                    delay_before_next_attempt: delay,
                });

                // Unless the delay is zero, let other tests use this test's
                // threads meanwhile. With a zero delay, the retry would
                // otherwise have to wait behind this run's waiting tests.
                let release = !delay.is_zero();
                if release && let Some(admission) = &mut admission {
                    admission.release();
                }

                let delayed = handle_delay_between_attempts(
                    &packet,
                    previous_result,
                    previous_slow,
                    delay,
                    &mut req_rx,
                )
                .await;

                // Wait to be admitted again before RetryStarted, so that the
                // retry's clock starts after the wait. If the delay was cut
                // short by a cancellation, the dispatcher drops RetryStarted,
                // which ends the unit.
                if release
                    && delayed.is_continue()
                    && let Some(admission) = &mut admission
                {
                    let cx = UnitContext {
                        packet: UnitPacket::Test(new_packet(
                            RetryData {
                                attempt: attempt + 1,
                                total_attempts,
                            },
                            delay,
                        )),
                        slow_after: None,
                    };
                    let report_waiting = || {
                        _ = resp_tx.send(ExecutorEvent::WaitingForReadmission {
                            stress_index,
                            test_instance: test.instance,
                        });
                    };
                    if admission
                        .readmit(&cx, &mut req_rx, report_waiting)
                        .await
                        .is_break()
                    {
                        // The run was cancelled while the test waited: as
                        // during the delay, the unit ends without a result.
                        return;
                    }
                }
            } else {
                // This test failed and is out of retries.
                break run_status;
            }
        };

        drain_req_rx(req_rx, UnitExecuteStatus::Test(&last_run_status));

        // At this point, either:
        // * the test has succeeded, or
        // * the test has failed and we've run out of retries.
        // In either case, the test is finished.
        let last_run_status = last_run_status.into_external();
        let _ = resp_tx.send(ExecutorEvent::Finished {
            stress_index,
            test_instance: test.instance,
            success_output: settings.success_output(),
            failure_output: settings.failure_output(),
            junit_store_success_output: settings.junit_store_success_output(),
            junit_store_failure_output: settings.junit_store_failure_output(),
            junit_flaky_fail_status: settings.junit_flaky_fail_status(),
            last_run_status,
        });
    }

    // ---
    // Helper methods
    // ---

    /// Waits until load-aware scheduling admits the test in `packet`, before
    /// the test is reported as started.
    ///
    /// Returns `None` if the dispatcher ends the unit meanwhile, because the
    /// run was cancelled.
    async fn admit_before_start<'s>(
        &self,
        scheduling: &'s LoadAwareScheduling,
        packet: &TestPacket<'a>,
        weight: usize,
        resp_tx: &UnboundedSender<ExecutorEvent<'a>>,
    ) -> Option<TestAdmission<'s>> {
        let admitted = |guard| TestAdmission {
            scheduling,
            weight,
            guard: Some(guard),
        };
        let mut admit = std::pin::pin!(scheduling.admit(weight, false));
        if let Ok(guard) = tokio::time::timeout(SHOW_WAITING_AFTER, admit.as_mut()).await {
            return Some(admitted(guard));
        }

        // The test waits for other tests, of this run or of others, so let the
        // dispatcher know. From now on, it can reach this unit, to query it or
        // to end it.
        let (req_rx_tx, req_rx_rx) = oneshot::channel();
        _ = resp_tx.send(ExecutorEvent::WaitingForAdmission {
            stress_index: packet.stress_index,
            test_instance: packet.test_instance,
            threads: weight,
            req_rx_tx,
        });
        // The receiver is dropped if the run is already cancelled.
        let mut req_rx = req_rx_rx.await.ok()?;
        let cx = UnitContext {
            packet: UnitPacket::Test(packet.clone()),
            slow_after: None,
        };
        // Once the test is admitted, this channel is dropped, and Started
        // sets up a new one. Requests that the dispatcher sends meanwhile are
        // lost, as are those sent to a unit that exits.
        wait_for_admission(admit, &cx, &mut req_rx)
            .await
            .map(admitted)
    }

    /// Run an individual setup script in its own process.
    #[instrument(level = "debug", skip(self, resp_tx, req_rx))]
    async fn run_setup_script(
        &self,
        script: SetupScriptPacket<'a>,
        resp_tx: &UnboundedSender<ExecutorEvent<'a>>,
        req_rx: &mut UnboundedReceiver<RunUnitRequest<'a>>,
    ) -> InternalSetupScriptExecuteStatus<'a> {
        let mut stopwatch = crate::time::stopwatch();

        match self
            .run_setup_script_inner(script.clone(), &mut stopwatch, resp_tx, req_rx)
            .await
        {
            Ok(status) => status,
            Err(error) => InternalSetupScriptExecuteStatus {
                script,
                slow_after: None,
                output: ChildExecutionOutput::StartError(error),
                result: ExecutionResult::ExecFail,
                stopwatch_end: stopwatch.snapshot(),
                env_map: None,
            },
        }
    }

    #[instrument(level = "debug", skip(self, resp_tx, req_rx))]
    async fn run_setup_script_inner(
        &self,
        script: SetupScriptPacket<'a>,
        stopwatch: &mut StopwatchStart,
        resp_tx: &UnboundedSender<ExecutorEvent<'a>>,
        req_rx: &mut UnboundedReceiver<RunUnitRequest<'a>>,
    ) -> Result<InternalSetupScriptExecuteStatus<'a>, ChildStartError> {
        let mut cmd =
            script.make_command(self.profile.name(), &self.double_spawn, self.test_list)?;
        let command_mut = cmd.command_mut();

        command_mut.env("NEXTEST_RUN_ID", self.run_id.to_string());
        command_mut.env("NEXTEST_RUN_MODE", self.test_list.mode().to_string());
        command_mut.env("NEXTEST_TEST_THREADS", self.test_threads.to_string());
        command_mut.env(
            "NEXTEST_WORKSPACE_ROOT",
            self.test_list.workspace_root().as_str(),
        );
        self.version_env_vars.apply_env(command_mut);
        command_mut.stdin(Stdio::null());
        super::os::set_process_group(command_mut);

        // If creating a job fails, we might be on an old system. Ignore this -- job objects are a
        // best-effort thing.
        let job = super::os::create_job().ok();

        // The --no-capture CLI argument overrides the config.
        let capture = self.capture_strategy != CaptureStrategy::None;
        let (mut child, env_path) = cmd
            .spawn(
                capture && script.config.capture_stdout,
                capture && script.config.capture_stderr,
            )
            .map_err(|error| ChildStartError::Spawn(Arc::new(error)))?;
        let child_pid = child
            .id()
            .expect("child has never been polled so must return a PID");

        // Debuggers are not supported for setup scripts, so we always create a
        // new process group.
        #[cfg(unix)]
        let child_pid_for_kill = ChildPid::ProcessGroup(child_pid);
        #[cfg(not(unix))]
        let child_pid_for_kill = ChildPid::Process(child_pid);

        // Fire the USDT probe for setup script start.
        fire_usdt!(UsdtSetupScriptStart {
            id: script
                .script_id
                .unique_id(self.run_id, script.stress_index.map(|s| s.current)),
            run_id: self.run_id,
            script_id: script.script_id.to_string(),
            pid: child_pid,
            program: script.program.clone(),
            args: script.config.command.args.clone(),
            stress_current: script.stress_index.map(|s| s.current),
            stress_total: script.stress_index.and_then(|s| s.total_get()),
        });

        // If assigning the child to the job fails, ignore this. This can happen if the process has
        // exited.
        let _ = super::os::assign_process_to_job(&child, job.as_ref());

        let mut status: Option<ExecutionResult> = None;
        // Unlike with tests, we don't automatically assume setup scripts are slow if they take a
        // long time. For example, consider a setup script that performs a cargo build -- it can
        // take an indeterminate amount of time. That's why we set a very large slow timeout rather
        // than the test default of 60 seconds.
        let slow_timeout = script
            .config
            .slow_timeout
            .unwrap_or(SetupScriptSlowTimeout::VERY_LARGE);
        let leak_timeout = script.config.leak_timeout.unwrap_or_default();

        let mut interval_sleep = std::pin::pin!(crate::time::pausable_sleep(slow_timeout.period));

        let mut timeout_hit = 0;

        let child_fds = ChildFds::new_split(child.stdout.take(), child.stderr.take());
        let mut child_acc = ChildAccumulator::new(child_fds);

        let mut cx = UnitContext {
            packet: UnitPacket::SetupScript(script.clone()),
            slow_after: None,
        };

        let (res, leak_info) = {
            let res = loop {
                tokio::select! {
                    () = child_acc.fill_buf(), if !child_acc.fds.is_done() => {}
                    res = child.wait() => {
                        // The setup script finished executing.
                        break res;
                    }
                    _ = &mut interval_sleep, if status.is_none() => {
                        // Mark the script as slow.
                        cx.slow_after = Some(slow_timeout.period);

                        timeout_hit += 1;
                        let will_terminate = if let Some(terminate_after) = slow_timeout.terminate_after {
                            NonZeroUsize::new(timeout_hit as usize)
                                .expect("timeout_hit was just incremented")
                                >= terminate_after
                        } else {
                            false
                        };

                        if !slow_timeout.grace_period.is_zero() {
                            let _ = resp_tx.send(script.slow_event(
                                // Pass in the slow timeout period times timeout_hit, since
                                // stopwatch.elapsed() tends to be slightly longer.
                                timeout_hit * slow_timeout.period,
                                will_terminate.then_some(slow_timeout.grace_period),
                            ));
                        }

                        if will_terminate {
                            // Attempt to terminate the slow script. As there is
                            // a race between shutting down a slow test and its
                            // own completion, we silently ignore errors to
                            // avoid printing false warnings.
                            //
                            // The return result of terminate_child is not used
                            // here, since it is always marked as a timeout.
                            _ = super::os::terminate_child(
                                &cx,
                                &mut child,
                                &mut child_acc,
                                child_pid_for_kill,
                                InternalTerminateReason::Timeout,
                                stopwatch,
                                req_rx,
                                job.as_ref(),
                                slow_timeout.grace_period,
                            ).await;
                            // A timed-out setup script always fails (on-timeout
                            // = "pass" is rejected at the config layer).
                            status = Some(ExecutionResult::Timeout {
                                result: SlowTimeoutResult::Fail,
                            });
                            if slow_timeout.grace_period.is_zero() {
                                break child.wait().await;
                            }
                            // Don't break here to give the wait task a chance to finish.
                        } else {
                            interval_sleep.as_mut().reset_last_duration();
                        }
                    }
                    recv = req_rx.recv() => {
                        // The sender stays open longer than the whole loop, and the buffer is big
                        // enough for all messages ever sent through this channel, so a RecvError
                        // should never happen.
                        let req = recv.expect("a RecvError should never happen here");

                        match req {
                            RunUnitRequest::Signal(req) => {
                                #[cfg_attr(not(windows), expect(unused_variables))]
                                let res = handle_signal_request(
                                    &cx,
                                    &mut child,
                                    &mut child_acc,
                                    child_pid_for_kill,
                                    self.interceptor.should_send_sigtstp(),
                                    req,
                                    stopwatch,
                                    interval_sleep.as_mut(),
                                    req_rx,
                                    job.as_ref(),
                                    slow_timeout.grace_period
                                ).await;

                                // On Unix, the signal the process exited with
                                // will be picked up by child.wait. On Windows,
                                // termination by job object will show up as
                                // exit code 1 -- we need to be clearer about
                                // that in the UI.
                                //
                                // TODO: Can we do something useful with res on
                                // Unix? For example, it's possible that the
                                // signal we send is not the same as the signal
                                // the child exits with. This might be a good
                                // thing to store in whatever test event log we
                                // end up building.
                                #[cfg(windows)]
                                {
                                    if matches!(
                                        res,
                                        HandleSignalResult::Terminated(super::TerminateChildResult::Killed)
                                    ) {
                                        status = Some(ExecutionResult::Fail {
                                            failure_status: FailureStatus::Abort(
                                                crate::reporter::events::AbortStatus::JobObject,
                                            ),
                                            leaked: false,
                                        });
                                    }
                                }
                            }
                            RunUnitRequest::OtherCancel => {
                                // Ignore non-signal cancellation requests --
                                // let the script finish.
                            }
                            RunUnitRequest::Query(RunUnitQuery::GetInfo(sender)) => {
                                _ = sender.send(script.info_response(
                                    UnitState::Running {
                                        pid: child_pid,
                                        time_taken:             stopwatch.snapshot().active,
                                        slow_after: cx.slow_after,
                                    },
                                    child_acc.snapshot_in_progress(UnitKind::WAITING_ON_SCRIPT_MESSAGE),
                                ));
                            }
                        }
                    }
                }
            };

            // Build a tentative status using status and the exit status,
            // then convert to a platform-independent description for info
            // responses.
            let tentative_status = status
                .or_else(|| {
                    res.as_ref().ok().map(|res| {
                        create_execution_result(
                            Some(*res),
                            &child_acc.errors,
                            false,
                            LeakTimeoutResult::Pass,
                        )
                    })
                })
                .map(ExecutionResultDescription::from);

            let leak_info = detect_fd_leaks(
                &cx,
                child_pid,
                &mut child_acc,
                tentative_status,
                leak_timeout,
                stopwatch,
                req_rx,
            )
            .await;

            (res, leak_info)
        };

        let exit_status = match res {
            Ok(exit_status) => Some(exit_status),
            Err(err) => {
                child_acc.errors.push(ChildFdError::Wait(Arc::new(err)));
                None
            }
        };

        let leaked = matches!(leak_info, LeakDetectInfo::Leaked);
        let exec_result = status.unwrap_or_else(|| {
            create_execution_result(exit_status, &child_acc.errors, leaked, leak_timeout.result)
        });

        // Read from the environment map. If there's an error here, add it to
        // the list of child errors and treat the setup script as failed.
        let mut errors: Vec<_> = child_acc.errors.into_iter().map(ChildError::from).collect();
        let (env_map, exec_result) = if exec_result.is_success() {
            match parse_env_file(&env_path).await {
                Ok(env_map) => (Some(env_map), exec_result),
                Err(error) => {
                    errors.push(ChildError::SetupScriptOutput(error));
                    // ExecFail isn't *quite* right but it's close enough.
                    (None, ExecutionResult::ExecFail)
                }
            }
        } else {
            (None, exec_result)
        };

        Ok(InternalSetupScriptExecuteStatus {
            script,
            slow_after: cx.slow_after,
            output: ChildExecutionOutput::Output {
                result: Some(exec_result),
                output: child_acc.output.freeze(),
                errors: ErrorList::new(UnitKind::WAITING_ON_SCRIPT_MESSAGE, errors),
            },
            result: exec_result,
            stopwatch_end: stopwatch.snapshot(),
            env_map,
        })
    }

    /// Run an individual test in its own process.
    #[instrument(level = "debug", skip(self, admission, resp_tx, req_rx))]
    async fn run_test(
        &self,
        test: TestPacket<'a>,
        admission: Option<&mut TestAdmission<'_>>,
        resp_tx: &UnboundedSender<ExecutorEvent<'a>>,
        req_rx: &mut UnboundedReceiver<RunUnitRequest<'a>>,
    ) -> InternalExecuteStatus<'a> {
        // With load-aware scheduling, wait for the turn to start the test's
        // process before the test's clock starts, so that waiting for other
        // tests' processes to start counts neither toward the test's timeouts
        // nor toward its duration. Holders release the permit right after a
        // spawn, which does not wait for anything else, so this wait cannot
        // deadlock. It lasts as long as the spawns ahead of it, during which
        // the test does not serve the dispatcher's requests (as it would not
        // inside a spawn that waits for another): queries go unanswered, and
        // a cancellation or a signal takes effect once the process started.
        let start_permit = match &admission {
            Some(admission) => Some(admission.start_permit().await),
            None => None,
        };
        let mut stopwatch = crate::time::stopwatch();

        match self
            .run_test_inner(
                test.clone(),
                admission,
                start_permit,
                &mut stopwatch,
                resp_tx,
                req_rx,
            )
            .await
        {
            Ok(run_status) => run_status,
            Err(error) => InternalExecuteStatus {
                test,
                slow_after: None,
                output: ChildExecutionOutput::StartError(error),
                result: ExecutionResult::ExecFail,
                stopwatch_end: stopwatch.snapshot(),
            },
        }
    }

    async fn run_test_inner(
        &self,
        test: TestPacket<'a>,
        admission: Option<&mut TestAdmission<'_>>,
        start_permit: Option<SemaphorePermit<'_>>,
        stopwatch: &mut StopwatchStart,
        resp_tx: &UnboundedSender<ExecutorEvent<'a>>,
        req_rx: &mut UnboundedReceiver<RunUnitRequest<'a>>,
    ) -> Result<InternalExecuteStatus<'a>, ChildStartError> {
        let ctx = self.test_execute_context();
        let mut cmd = test.test_instance.make_command(
            &ctx,
            self.test_list,
            test.settings.run_wrapper(),
            test.settings.run_extra_args(),
            &self.interceptor,
        );

        let attempt_id = test.test_instance.id().attempt_id(
            self.run_id,
            test.stress_index.map(|s| s.current),
            test.retry_data.attempt,
        );

        let command_mut = cmd.command_mut();

        // Test-related environment variables.
        command_mut.env("NEXTEST_RUN_ID", self.run_id.to_string());
        command_mut.env("NEXTEST_RUN_MODE", self.test_list.mode().to_string());
        command_mut.env(
            "NEXTEST_BINARY_ID",
            test.test_instance.suite_info.binary_id.as_str(),
        );
        command_mut.env("NEXTEST_TEST_NAME", test.test_instance.name.as_str());
        command_mut.env("NEXTEST_ATTEMPT", test.retry_data.attempt.to_string());
        command_mut.env(
            "NEXTEST_TOTAL_ATTEMPTS",
            test.retry_data.total_attempts.to_string(),
        );
        command_mut.env("NEXTEST_ATTEMPT_ID", &attempt_id);

        let stress_current = test
            .stress_index
            .map(|s| s.current.to_string())
            .unwrap_or_else(|| "none".to_owned());
        let stress_total = match test.stress_index {
            Some(stress_index) => stress_index
                .total
                .map_or_else(|| "unknown".to_owned(), |total| total.to_string()),
            None => "none".to_owned(),
        };
        command_mut.env("NEXTEST_STRESS_CURRENT", stress_current);
        command_mut.env("NEXTEST_STRESS_TOTAL", stress_total);

        // Set group and slot environment variables.
        command_mut.env(
            "NEXTEST_TEST_GLOBAL_SLOT",
            test.cx.global_slot().to_string(),
        );
        match test.settings.test_group() {
            TestGroup::Custom(name) => {
                debug_assert!(
                    test.cx.group_slot().is_some(),
                    "test_group being set implies group_slot is set"
                );
                command_mut.env("NEXTEST_TEST_GROUP", name.as_str());
            }
            TestGroup::Global => {
                debug_assert!(
                    test.cx.group_slot().is_none(),
                    "test_group being unset implies group_slot is unset"
                );
                command_mut.env("NEXTEST_TEST_GROUP", nextest_metadata::GLOBAL_TEST_GROUP);
            }
        }
        if let Some(group_slot) = test.cx.group_slot() {
            command_mut.env("NEXTEST_TEST_GROUP_SLOT", group_slot.to_string());
        } else {
            command_mut.env("NEXTEST_TEST_GROUP_SLOT", "none");
        }

        command_mut.env("NEXTEST_TEST_THREADS", self.test_threads.to_string());
        command_mut.env(
            "NEXTEST_WORKSPACE_ROOT",
            self.test_list.workspace_root().as_str(),
        );
        self.version_env_vars.apply_env(command_mut);

        test.setup_script_data.apply(
            &test.test_instance.to_test_query(),
            &self.profile.filterset_ecx(),
            command_mut,
        );
        if self.interceptor.should_create_process_group() {
            // If a debugger is active, we want the child (debugger) process to
            // have terminal control. In order to do that, we must ensure that a
            // process group is *not* created for the child. (The alternative is
            // to do a tcsetpgrp dance which seems both unnecessarily
            // complicated and somewhat unreliable, particularly around SIGTSTP
            // and SIGCONT).
            //
            // Tracers work fine with process groups, so we create one for them.
            super::os::set_process_group(command_mut);
        }

        // If creating a job fails, we might be on an old system. Ignore this --
        // job objects are a best-effort thing.
        let job = super::os::create_job().ok();

        // Capture program and args before spawn moves cmd
        let program = cmd.program().to_owned();
        let args = cmd.args().to_owned();

        if self.interceptor.should_show_wrapper_command() {
            // Print out the command being executed -- this can be helpful to
            // tell how an interceptor (debugger or tracer) is being invoked.
            let command = cmd.command_mut();
            let actual_program = command.get_program().to_string_lossy();
            let actual_args = command
                .get_args()
                .map(|arg| arg.to_string_lossy())
                .collect::<Vec<_>>();
            tracing::info!(
                "executing debugger command: {}",
                shell_words::join(std::iter::once(&actual_program).chain(&actual_args))
            );
        }

        let spawned = cmd.spawn(
            self.capture_strategy,
            self.interceptor.should_passthrough_stdin(),
        );
        // The process started, or failed to start: let the run's next test
        // start its process, and count this test's threads as held by a
        // process.
        drop(start_permit);
        if let Some(admission) = admission {
            admission.process_started();
        }
        let crate::test_command::Child {
            mut child,
            child_fds,
        } = spawned.map_err(|error| ChildStartError::Spawn(Arc::new(error)))?;

        // Note: The PID stored here must be used with care -- it might be
        // outdated and have been reused by the kernel in case the process
        // has exited. If using for any real logic (not just reporting) it
        // might be best to always check child.id().
        let child_pid = child
            .id()
            .expect("child has never been polled so must return a PID");

        // If we did not create a process group (e.g. for debuggers), we must
        // ensure that kill is called with a positive PID (process) rather than
        // a negative one (process group).
        #[cfg(unix)]
        let child_pid_for_kill = if !self.interceptor.should_create_process_group() {
            ChildPid::Process(child_pid)
        } else {
            ChildPid::ProcessGroup(child_pid)
        };
        #[cfg(not(unix))]
        let child_pid_for_kill = ChildPid::Process(child_pid);

        fire_usdt!(UsdtTestAttemptStart {
            attempt_id,
            run_id: self.run_id,
            binary_id: test.test_instance.suite_info.binary_id.clone(),
            test_name: test.test_instance.name.to_owned(),
            pid: child_pid,
            program,
            args,
            attempt: test.retry_data.attempt,
            total_attempts: test.retry_data.total_attempts,
            stress_current: test.stress_index.map(|s| s.current),
            stress_total: test.stress_index.and_then(|s| s.total_get()),
            global_slot: test.cx.global_slot(),
            group_slot: test.cx.group_slot(),
            test_group: test
                .settings
                .test_group()
                .custom_name()
                .map(|s| s.to_owned()),
        });

        // If assigning the child to the job fails, ignore this. This can happen if the process has
        // exited.
        let _ = super::os::assign_process_to_job(&child, job.as_ref());

        // Let load-aware scheduling sample how long the test waits for a CPU,
        // until the test is reaped.
        let tracked = self
            .load_aware_scheduling
            .as_ref()
            .and_then(|scheduling| scheduling.track(child_pid));

        let mut child_acc = ChildAccumulator::new(child_fds);

        let mut status: Option<ExecutionResult> = None;
        let slow_timeout = test.settings.slow_timeout();
        let leak_timeout = test.settings.leak_timeout();

        // When running under an interceptor (debugger or tracer), disable all timeouts.
        let should_disable_timeouts = self.interceptor.should_disable_timeouts();

        // Use a pausable_sleep rather than an interval here because it's much
        // harder to pause and resume an interval.
        let mut interval_sleep = std::pin::pin!(crate::time::pausable_sleep(slow_timeout.period));

        let mut timeout_hit = 0;

        let mut cx = UnitContext {
            packet: UnitPacket::Test(test.clone()),
            slow_after: None,
        };

        let (res, leak_info) = {
            let res = loop {
                tokio::select! {
                    () = child_acc.fill_buf(), if !child_acc.fds.is_done() => {}
                    res = child.wait() => {
                        // The test finished executing.
                        break res;
                    }
                    _ = &mut interval_sleep, if status.is_none() && !should_disable_timeouts => {
                        // Mark the test as slow.
                        cx.slow_after = Some(slow_timeout.period);

                        timeout_hit += 1;
                        let will_terminate = if let Some(terminate_after) = slow_timeout.terminate_after {
                            NonZeroUsize::new(timeout_hit as usize)
                                .expect("timeout_hit was just incremented")
                                >= terminate_after
                        } else {
                            false
                        };

                        if !slow_timeout.grace_period.is_zero() {
                            let _ = resp_tx.send(test.slow_event(
                                // Pass in the slow timeout period times timeout_hit, since
                                // stopwatch.elapsed() tends to be slightly longer.
                                timeout_hit * slow_timeout.period,
                                will_terminate.then_some(slow_timeout.grace_period),
                            ));
                        }

                        if will_terminate {
                            // Attempt to terminate the slow test. As there is a
                            // race between shutting down a slow test and its
                            // own completion, we silently ignore errors to
                            // avoid printing false warnings.
                            //
                            // The return result of terminate_child is not used
                            // here, since it is always marked as a timeout.
                            _ = super::os::terminate_child(
                                &cx,
                                &mut child,
                                &mut child_acc,
                                child_pid_for_kill,
                                InternalTerminateReason::Timeout,
                                stopwatch,
                                req_rx,
                                job.as_ref(),
                                slow_timeout.grace_period,
                            ).await;
                            status = Some(ExecutionResult::Timeout {result: slow_timeout.on_timeout});
                            if slow_timeout.grace_period.is_zero() {
                                break child.wait().await;
                            }
                            // Don't break here to give the wait task a chance to finish.
                        } else {
                            interval_sleep.as_mut().reset_last_duration();
                        }
                    }
                    recv = req_rx.recv() => {
                        // The sender stays open longer than the whole loop so a
                        // RecvError should never happen.
                        let req = recv.expect("req_rx sender is open");

                        match req {
                            RunUnitRequest::Signal(req) => {
                                #[cfg_attr(not(windows), expect(unused_variables))]
                                let res = handle_signal_request(
                                    &cx,
                                    &mut child,
                                    &mut child_acc,
                                    child_pid_for_kill,
                                    self.interceptor.should_send_sigtstp(),
                                    req,
                                    stopwatch,
                                    interval_sleep.as_mut(),
                                    req_rx,
                                    job.as_ref(),
                                    slow_timeout.grace_period,
                                ).await;

                                // On Unix, the signal the process exited with
                                // will be picked up by child.wait. On Windows,
                                // termination by job object will show up as
                                // exit code 1 -- we need to be clearer about
                                // that in the UI.
                                //
                                // TODO: Can we do something useful with res on
                                // Unix? For example, it's possible that the
                                // signal we send is not the same as the signal
                                // the child exits with. This might be a good
                                // thing to store in whatever test event log we
                                // end up building.
                                #[cfg(windows)]
                                {
                                    if matches!(
                                        res,
                                        HandleSignalResult::Terminated(super::TerminateChildResult::Killed)
                                    ) {
                                        status = Some(ExecutionResult::Fail {
                                            failure_status: FailureStatus::Abort(
                                                crate::reporter::events::AbortStatus::JobObject,
                                            ),
                                            leaked: false,
                                        });
                                    }
                                }
                            }
                            RunUnitRequest::OtherCancel => {
                                // Ignore non-signal cancellation requests --
                                // let the test finish.
                            }
                            RunUnitRequest::Query(RunUnitQuery::GetInfo(tx)) => {
                                _ = tx.send(test.info_response(
                                    UnitState::Running {
                                        pid: child_pid,
                                        time_taken: stopwatch.snapshot().active,
                                        slow_after: cx.slow_after,
                                    },
                                    child_acc.snapshot_in_progress(UnitKind::WAITING_ON_TEST_MESSAGE),
                                ));
                            }
                        }
                    }
                };
            };
            drop(tracked);

            // Build a tentative status using status and the exit status,
            // then convert to a platform-independent description for info
            // responses.
            let tentative_status = status
                .or_else(|| {
                    res.as_ref().ok().map(|res| {
                        create_execution_result(
                            Some(*res),
                            &child_acc.errors,
                            false,
                            LeakTimeoutResult::Pass,
                        )
                    })
                })
                .map(ExecutionResultDescription::from);

            let leak_info = if self.interceptor.should_skip_leak_detection() {
                // Skip leak detection when running under an interceptor.
                LeakDetectInfo::SkippedForInterceptor
            } else {
                detect_fd_leaks(
                    &cx,
                    child_pid,
                    &mut child_acc,
                    tentative_status,
                    leak_timeout,
                    stopwatch,
                    req_rx,
                )
                .await
            };

            (res, leak_info)
        };

        let exit_status = match res {
            Ok(exit_status) => Some(exit_status),
            Err(err) => {
                child_acc.errors.push(ChildFdError::Wait(Arc::new(err)));
                None
            }
        };

        let (leaked, time_to_close) = match leak_info {
            LeakDetectInfo::NoLeak { time_to_close } => (false, Some(time_to_close)),
            LeakDetectInfo::Leaked => (true, None),
            LeakDetectInfo::SkippedForInterceptor => (false, None),
        };

        let exec_result = status.unwrap_or_else(|| {
            create_execution_result(exit_status, &child_acc.errors, leaked, leak_timeout.result)
        });

        let stopwatch_end = stopwatch.snapshot();

        // Compute stdout and stderr lengths for USDT probe
        let (stdout_len, stderr_len) = child_acc.output.stdout_stderr_len();

        // Fire the test-attempt-done probe
        fire_usdt!(UsdtTestAttemptDone {
            attempt_id: test.test_instance.id().attempt_id(
                self.run_id,
                test.stress_index.map(|s| s.current),
                test.retry_data.attempt,
            ),
            run_id: self.run_id,
            binary_id: test.test_instance.suite_info.binary_id.clone(),
            test_name: test.test_instance.name.to_owned(),
            attempt: test.retry_data.attempt,
            total_attempts: test.retry_data.total_attempts,
            result: exec_result.as_static_str(),
            exit_code: exit_status.and_then(|exit_status| exit_status.code()),
            duration_nanos: stopwatch_end.active.as_nanos() as u64,
            leaked,
            time_to_close_fds_nanos: time_to_close.map(|d| d.as_nanos() as u64),
            stress_current: test.stress_index.map(|s| s.current),
            stress_total: test.stress_index.and_then(|s| s.total_get()),
            stdout_len,
            stderr_len,
        });

        Ok(InternalExecuteStatus {
            test,
            slow_after: cx.slow_after,
            output: ChildExecutionOutput::Output {
                result: Some(exec_result),
                output: child_acc.output.freeze(),
                errors: ErrorList::new(UnitKind::WAITING_ON_TEST_MESSAGE, child_acc.errors),
            },
            result: exec_result,
            stopwatch_end,
        })
    }
}

#[derive(Debug)]
struct BackoffIter {
    policy: RetryPolicy,
    current_factor: f64,
    remaining_attempts: u32,
}

impl BackoffIter {
    const BACKOFF_EXPONENT: f64 = 2.;

    fn new(policy: RetryPolicy) -> Self {
        let remaining_attempts = policy.count();
        Self {
            policy,
            current_factor: 1.,
            remaining_attempts,
        }
    }

    fn next_delay_and_jitter(&mut self) -> (Duration, bool) {
        match self.policy {
            RetryPolicy::Fixed { delay, jitter, .. } => (delay, jitter),
            RetryPolicy::Exponential {
                delay,
                jitter,
                max_delay,
                ..
            } => {
                let factor = self.current_factor;
                let exp_delay = delay.mul_f64(factor);

                // Stop multiplying the exponential factor if delay is greater than max_delay.
                if let Some(max_delay) = max_delay
                    && exp_delay > max_delay
                {
                    return (max_delay, jitter);
                }

                let next_factor = self.current_factor * Self::BACKOFF_EXPONENT;
                self.current_factor = next_factor;

                (exp_delay, jitter)
            }
        }
    }

    fn apply_jitter(duration: Duration) -> Duration {
        let jitter: f64 = rand::rng().sample(OpenClosed01);
        // Apply jitter in the range (0.5, 1].
        duration.mul_f64(0.5 + jitter / 2.)
    }
}

impl Iterator for BackoffIter {
    type Item = Duration;
    fn next(&mut self) -> Option<Self::Item> {
        if self.remaining_attempts > 0 {
            let (mut delay, jitter) = self.next_delay_and_jitter();
            if jitter {
                delay = Self::apply_jitter(delay);
            }
            self.remaining_attempts -= 1;
            Some(delay)
        } else {
            None
        }
    }
}

/// Either a test or a setup script, along with information about how long the
/// test took.
pub(super) struct UnitContext<'a> {
    packet: UnitPacket<'a>,
    // TODO: This is a bit of a mess. It isn't clear where this kind of state
    // should live -- many parts of the request-response system need various
    // pieces of this code.
    slow_after: Option<Duration>,
}

impl<'a> UnitContext<'a> {
    pub(super) fn packet(&self) -> &UnitPacket<'a> {
        &self.packet
    }

    pub(super) fn info_response(
        &self,
        state: UnitState,
        output: ChildExecutionOutput,
    ) -> InfoResponse<'a> {
        match &self.packet {
            UnitPacket::SetupScript(packet) => packet.info_response(state, output),
            UnitPacket::Test(packet) => packet.info_response(state, output),
        }
    }
}

#[derive(Clone, Debug)]
pub(super) enum UnitPacket<'a> {
    SetupScript(SetupScriptPacket<'a>),
    Test(TestPacket<'a>),
}

impl UnitPacket<'_> {
    pub(super) fn kind(&self) -> UnitKind {
        match self {
            Self::SetupScript(_) => UnitKind::Script,
            Self::Test(_) => UnitKind::Test,
        }
    }
}

#[derive(Clone)]
pub(super) struct TestPacket<'a> {
    stress_index: Option<StressIndex>,
    test_instance: TestInstance<'a>,
    cx: FutureQueueContext,
    retry_data: RetryData,
    settings: Arc<TestSettings<'a>>,
    setup_script_data: Arc<SetupScriptExecuteData<'a>>,
    delay_before_start: Duration,
}

impl<'a> TestPacket<'a> {
    fn slow_event(&self, elapsed: Duration, will_terminate: Option<Duration>) -> ExecutorEvent<'a> {
        ExecutorEvent::Slow {
            stress_index: self.stress_index,
            test_instance: self.test_instance,
            retry_data: self.retry_data,
            elapsed,
            will_terminate,
        }
    }

    pub(super) fn retry_data(&self) -> RetryData {
        self.retry_data
    }

    pub(super) fn delay_before_start(&self) -> Duration {
        self.delay_before_start
    }

    pub(super) fn info_response(
        &self,
        state: UnitState,
        output: ChildExecutionOutput,
    ) -> InfoResponse<'a> {
        InfoResponse::Test(TestInfoResponse {
            stress_index: self.stress_index,
            test_instance: self.test_instance.id(),
            state,
            retry_data: self.retry_data,
            output: output.into(),
        })
    }
}

impl fmt::Debug for TestPacket<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("TestPacket")
            .field("test_instance", &self.test_instance.id())
            .field("cx", &self.cx)
            .finish_non_exhaustive()
    }
}

#[derive(Clone, Debug)]
pub(super) struct SetupScriptPacket<'a> {
    stress_index: Option<StressIndex>,
    script_id: ScriptId,
    config: &'a SetupScriptConfig,
    program: String,
}

impl<'a> SetupScriptPacket<'a> {
    /// Turns self into a command that can be executed.
    fn make_command(
        &self,
        profile_name: &str,
        double_spawn: &DoubleSpawnInfo,
        test_list: &TestList<'_>,
    ) -> Result<SetupScriptCommand, ChildStartError> {
        SetupScriptCommand::new(self.config, profile_name, double_spawn, test_list)
    }

    fn slow_event(&self, elapsed: Duration, will_terminate: Option<Duration>) -> ExecutorEvent<'a> {
        ExecutorEvent::SetupScriptSlow {
            stress_index: self.stress_index,
            script_id: self.script_id.clone(),
            config: self.config,
            program: self.program.clone(),
            elapsed,
            will_terminate,
        }
    }

    pub(super) fn info_response(
        &self,
        state: UnitState,
        output: ChildExecutionOutput,
    ) -> InfoResponse<'a> {
        InfoResponse::SetupScript(SetupScriptInfoResponse {
            stress_index: self.stress_index,
            script_id: self.script_id.clone(),
            program: self.program.clone(),
            args: self.config.command.args.clone(),
            state,
            output: output.into(),
        })
    }
}

/// A test's admission by load-aware scheduling.
struct TestAdmission<'s> {
    scheduling: &'s LoadAwareScheduling,
    weight: usize,
    // Dropping this releases the test's threads.
    guard: Option<AdmissionGuard>,
}

impl<'s> TestAdmission<'s> {
    /// Waits until the test may start its process. See
    /// [`LoadAwareScheduling::start_permit`].
    async fn start_permit(&self) -> SemaphorePermit<'s> {
        self.scheduling.start_permit().await
    }

    /// Notes that the test is about to start another process. A test that was
    /// just admitted (again) is counted as starting already.
    fn process_starting(&mut self) {
        if let Some(guard) = &mut self.guard {
            guard.process_starting();
        }
    }

    /// Notes that the test's process started, or failed to start.
    fn process_started(&mut self) {
        if let Some(guard) = &mut self.guard {
            guard.process_started();
        }
    }

    /// Releases the test's threads, for other tests to use.
    fn release(&mut self) {
        self.guard = None;
    }

    /// Waits until the test, whose threads were released, is admitted again,
    /// ahead of the tests that already wait, while serving the dispatcher's
    /// requests over `req_rx`.
    ///
    /// If the test is not admitted within [`SHOW_WAITING_AFTER`], this calls
    /// `report_waiting`, as for a test that waits to start.
    ///
    /// Returns `ControlFlow::Break` if the run is cancelled meanwhile.
    async fn readmit<'a>(
        &mut self,
        cx: &UnitContext<'a>,
        req_rx: &mut UnboundedReceiver<RunUnitRequest<'a>>,
        report_waiting: impl FnOnce(),
    ) -> ControlFlow<()> {
        let admit = self.scheduling.admit(self.weight, true);
        let mut wait = std::pin::pin!(wait_for_admission(admit, cx, req_rx));
        let admitted = match tokio::time::timeout(SHOW_WAITING_AFTER, wait.as_mut()).await {
            Ok(admitted) => admitted,
            Err(_) => {
                report_waiting();
                wait.await
            }
        };
        match admitted {
            Some(guard) => {
                self.guard = Some(guard);
                ControlFlow::Continue(())
            }
            None => ControlFlow::Break(()),
        }
    }
}

/// Tests not admitted within this are reported as waiting; it also bounds how
/// long a cancellation takes to reach a test that waits.
const SHOW_WAITING_AFTER: Duration = Duration::from_millis(20);

/// Waits for `admit`, the admission of the test in `cx` by load-aware
/// scheduling, while serving the dispatcher's requests over `req_rx`.
///
/// Returns `None` without waiting further if the run is cancelled, or if the
/// dispatcher drops its end of `req_rx`, which is how it ends tests that wait.
async fn wait_for_admission<'a, G>(
    admit: impl Future<Output = G>,
    cx: &UnitContext<'a>,
    req_rx: &mut UnboundedReceiver<RunUnitRequest<'a>>,
) -> Option<G> {
    let mut admit = std::pin::pin!(admit);
    #[cfg_attr(not(unix), expect(unused_mut))]
    let mut waiting_stopwatch = crate::time::stopwatch();

    loop {
        tokio::select! {
            // Serve requests first, so that a test is not admitted after a
            // stop or a cancellation that was already sent to it.
            biased;

            recv = req_rx.recv() => {
                match recv? {
                    #[cfg(unix)]
                    RunUnitRequest::Signal(SignalRequest::Stop(tx)) => {
                        waiting_stopwatch.pause();
                        _ = tx.send(());
                    }
                    #[cfg(unix)]
                    RunUnitRequest::Signal(SignalRequest::Continue) => {
                        if waiting_stopwatch.is_paused() {
                            waiting_stopwatch.resume();
                        }
                    }
                    RunUnitRequest::Signal(SignalRequest::Shutdown(_))
                    | RunUnitRequest::OtherCancel => return None,
                    RunUnitRequest::Query(RunUnitQuery::GetInfo(tx)) => {
                        _ = tx.send(cx.info_response(
                            UnitState::Waiting {
                                waiting_duration: waiting_stopwatch.snapshot().active,
                            },
                            no_output(),
                        ));
                    }
                }
            }
            // A stopped test is not admitted until it continues.
            admission = &mut admit, if !waiting_stopwatch.is_paused() => {
                return Some(admission);
            }
        }
    }
}

/// The output of a test that has no process, for an info response: the data
/// model requires one, but it is not shown.
fn no_output() -> ChildExecutionOutput {
    ChildExecutionOutput::Output {
        result: None,
        output: ChildOutput::Split(ChildSplitOutput {
            stdout: None,
            stderr: None,
        }),
        errors: None,
    }
}

/// Drains the request receiver of any messages.
fn drain_req_rx<'a>(
    mut receiver: UnboundedReceiver<RunUnitRequest<'a>>,
    status: UnitExecuteStatus<'a, '_>,
) {
    // Mark the receiver closed so no further messages are sent.
    receiver.close();
    loop {
        // Receive anything that's left in the receiver.
        let message = receiver.try_recv();
        match message {
            Ok(message) => {
                message.drain(status);
            }
            Err(_) => {
                break;
            }
        }
    }
}

/// Waits out the delay before the next attempt of a test, while serving the
/// dispatcher's requests over `req_rx`.
///
/// Returns `ControlFlow::Break` if the run is cancelled meanwhile.
async fn handle_delay_between_attempts<'a>(
    packet: &TestPacket<'a>,
    previous_result: ExecutionResultDescription,
    previous_slow: bool,
    delay: Duration,
    req_rx: &mut UnboundedReceiver<RunUnitRequest<'a>>,
) -> ControlFlow<()> {
    let mut sleep = std::pin::pin!(crate::time::pausable_sleep(delay));
    #[cfg_attr(not(unix), expect(unused_mut))]
    let mut waiting_stopwatch = crate::time::stopwatch();

    loop {
        tokio::select! {
            _ = &mut sleep => {
                // The timer has expired.
                return ControlFlow::Continue(());
            }
            recv = req_rx.recv() => {
                let req = recv.expect("req_rx sender is open");

                match req {
                    #[cfg(unix)]
                    RunUnitRequest::Signal(SignalRequest::Stop(tx)) => {
                        sleep.as_mut().pause();
                        waiting_stopwatch.pause();
                        _ = tx.send(());
                    }
                    #[cfg(unix)]
                    RunUnitRequest::Signal(SignalRequest::Continue) => {
                        if sleep.is_paused() {
                            sleep.as_mut().resume();
                            waiting_stopwatch.resume();
                        }
                    }
                    RunUnitRequest::Signal(SignalRequest::Shutdown(_)) => {
                        // The run was cancelled, so go ahead and perform a
                        // shutdown.
                        return ControlFlow::Break(());
                    }
                    RunUnitRequest::OtherCancel => {
                        // A cancellation was requested, so stop waiting.
                        return ControlFlow::Break(());
                    }
                    RunUnitRequest::Query(RunUnitQuery::GetInfo(tx)) => {
                        let waiting_snapshot = waiting_stopwatch.snapshot();
                        _ = tx.send(
                            packet.info_response(
                                UnitState::DelayBeforeNextAttempt {
                                    previous_result: previous_result.clone(),
                                    previous_slow,
                                    waiting_duration: waiting_snapshot.active,
                                    remaining: delay
                                        .checked_sub(waiting_snapshot.active)
                                        .unwrap_or_default(),
                                },
                                no_output(),
                            ),
                        );
                    }
                }
            }
        }
    }
}

/// Information about file descriptor leak detection.
#[derive(Debug, Clone, Copy)]
enum LeakDetectInfo {
    /// No leak detected. File descriptors closed within the timeout period.
    NoLeak {
        /// Time taken for file descriptors to close.
        time_to_close: Duration,
    },
    /// Leak detected. File descriptors did not close before timeout.
    Leaked,
    /// Leak detection skipped because an interceptor (debugger or tracer) is active.
    SkippedForInterceptor,
}

/// After a child process has exited, detect if it leaked file handles by
/// leaving long-running grandchildren open.
///
/// This is done by waiting for a short period of time after the child has
/// exited, and checking if stdout and stderr are still open. In the future, we
/// could do more sophisticated checks around e.g. if any processes with the
/// same PGID are around.
async fn detect_fd_leaks<'a>(
    cx: &UnitContext<'a>,
    child_pid: u32,
    child_acc: &mut ChildAccumulator,
    tentative_result: Option<ExecutionResultDescription>,
    leak_timeout: LeakTimeout,
    stopwatch: &mut StopwatchStart,
    req_rx: &mut UnboundedReceiver<RunUnitRequest<'a>>,
) -> LeakDetectInfo {
    let mut sleep = std::pin::pin!(tokio::time::sleep(leak_timeout.period));
    let waiting_stopwatch = crate::time::stopwatch();

    loop {
        // Ignore stop and continue events here since the leak timeout should be very small.
        // TODO: we may want to consider them.
        tokio::select! {
            biased;

            // All of the branches here need to check for
            // `!child_acc.fds.is_done()`, because if child_fds is done we want
            // to hit the `else` block right away.
            () = child_acc.fill_buf(), if !child_acc.fds.is_done() => {}
            () = &mut sleep, if !child_acc.fds.is_done() => {
                break LeakDetectInfo::Leaked;
            }
            recv = req_rx.recv(), if !child_acc.fds.is_done() => {
                // The sender stays open longer than the whole loop, and the
                // buffer is big enough for all messages ever sent through this
                // channel, so a RecvError should never happen.
                let req = recv.expect("a RecvError should never happen here");

                match req {
                    RunUnitRequest::Signal(_) => {
                        // The process is done executing, so signals are moot.
                    }
                    RunUnitRequest::OtherCancel => {
                        // Ignore non-signal cancellation requests -- let the
                        // unit finish.
                    }
                    RunUnitRequest::Query(RunUnitQuery::GetInfo(sender)) => {
                        let snapshot = waiting_stopwatch.snapshot();
                        let resp = cx.info_response(
                            UnitState::Exiting {
                                // Because we've polled that the child is done,
                                // child.id() will likely return None at this
                                // point. Use the cached PID since this is just
                                // for reporting.
                                pid: child_pid,
                                time_taken: stopwatch.snapshot().active,
                                slow_after: cx.slow_after,
                                tentative_result: tentative_result.clone(),
                                waiting_duration: snapshot.active,
                                remaining: leak_timeout.period
                                    .checked_sub(snapshot.active)
                                    .unwrap_or_default(),
                            },
                            child_acc.snapshot_in_progress(cx.packet.kind().waiting_on_message()),
                        );

                        _ = sender.send(resp);
                    }
                }
            }
            else => {
                let time_to_close = waiting_stopwatch.snapshot().active;
                break LeakDetectInfo::NoLeak { time_to_close };
            }
        }
    }
}

// It would be nice to fix this function to not have so many arguments, but this
// code is actively being refactored right now and imposing too much structure
// can cause more harm than good.
#[expect(clippy::too_many_arguments)]
async fn handle_signal_request<'a>(
    cx: &UnitContext<'a>,
    child: &mut Child,
    child_acc: &mut ChildAccumulator,
    child_pid_for_kill: ChildPid,
    #[cfg_attr(not(unix), expect(unused))] should_send_sigtstp: bool,
    req: SignalRequest,
    stopwatch: &mut StopwatchStart,
    #[cfg_attr(not(unix), expect(unused_mut, unused_variables))] mut interval_sleep: Pin<
        &mut PausableSleep,
    >,
    req_rx: &mut UnboundedReceiver<RunUnitRequest<'a>>,
    job: Option<&super::os::Job>,
    grace_period: Duration,
) -> HandleSignalResult {
    match req {
        #[cfg(unix)]
        SignalRequest::Stop(sender) => {
            // It isn't possible to receive a stop event twice since it gets
            // debounced in the main signal handler.
            stopwatch.pause();
            interval_sleep.as_mut().pause();

            // When a debugger is active, don't send SIGTSTP to the child. The
            // child (debugger) will receive it directly from the terminal.
            if should_send_sigtstp {
                super::os::job_control_child(
                    child,
                    child_pid_for_kill,
                    crate::signal::JobControlEvent::Stop,
                );
            }

            // The receiver being dead probably means the main thread panicked
            // or similar.
            let _ = sender.send(());
            HandleSignalResult::JobControl
        }
        #[cfg(unix)]
        SignalRequest::Continue => {
            // It's possible to receive a resume event right at the beginning of
            // test execution, so debounce it.
            if stopwatch.is_paused() {
                stopwatch.resume();
                interval_sleep.as_mut().resume();

                // Always send SIGCONT to the child, even when a debugger is
                // active. This avoids a race where the child wakes up before
                // the parent and receives SIGTTIN when trying to read from the
                // terminal.
                super::os::job_control_child(
                    child,
                    child_pid_for_kill,
                    crate::signal::JobControlEvent::Continue,
                );
            }
            HandleSignalResult::JobControl
        }
        SignalRequest::Shutdown(event) => {
            let res = super::os::terminate_child(
                cx,
                child,
                child_acc,
                child_pid_for_kill,
                InternalTerminateReason::Signal(event),
                stopwatch,
                req_rx,
                job,
                grace_period,
            )
            .await;
            HandleSignalResult::Terminated(res)
        }
    }
}

fn create_execution_result(
    exit_status: Option<ExitStatus>,
    child_errors: &[ChildFdError],
    leaked: bool,
    leak_timeout_result: LeakTimeoutResult,
) -> ExecutionResult {
    let Some(exit_status) = exit_status else {
        // No exit status means the wait failed.
        return ExecutionResult::ExecFail;
    };

    if !child_errors.is_empty() {
        // If an error occurred while waiting on the child handles, treat it as
        // an execution failure.
        ExecutionResult::ExecFail
    } else if exit_status.success() {
        if leaked {
            // Note: this is test passed (exited with code 0) + leaked handles,
            // not test failed and also leaked handles.
            ExecutionResult::Leak {
                result: leak_timeout_result,
            }
        } else {
            ExecutionResult::Pass
        }
    } else {
        ExecutionResult::Fail {
            failure_status: FailureStatus::extract(exit_status),
            leaked,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        config::scripts::{
            ScriptCommand, ScriptCommandEnvMap, ScriptCommandRelativeTo, SetupScriptJunitConfig,
        },
        reporter::events::ChildExecutionOutputDescription,
        runner::{LoadAwareSchedulingConfig, ShutdownRequest},
        signal::ShutdownEvent,
        test_command::pipe_reader_to_child_stdout,
    };
    use camino_tempfile::Utf8TempDir;
    use std::{
        future,
        io::{self, PipeWriter, Write},
        task::Poll,
        time::Instant,
    };
    use tokio::{sync::mpsc::unbounded_channel, time::timeout};

    #[test]
    fn execution_result_without_exit_status_is_exec_fail() {
        // The list of child errors passed in is empty, so only the None exit
        // status can produce ExecFail.
        let result_for =
            |exit_status| create_execution_result(exit_status, &[], false, LeakTimeoutResult::Pass);

        assert_eq!(result_for(None), ExecutionResult::ExecFail);
        assert_eq!(
            result_for(Some(ExitStatus::default())),
            ExecutionResult::Pass,
        );
    }

    /// Returns a dummy `SetupScriptConfig` -- this isn't actually used in the
    /// leak tests, it's just required by the types.
    fn leak_test_config() -> SetupScriptConfig {
        SetupScriptConfig {
            command: ScriptCommand {
                program: "unused".to_owned(),
                args: Vec::new(),
                env: ScriptCommandEnvMap::default(),
                relative_to: ScriptCommandRelativeTo::None,
            },
            slow_timeout: None,
            leak_timeout: None,
            capture_stdout: true,
            capture_stderr: false,
            junit: SetupScriptJunitConfig::default(),
        }
    }

    /// Returns a dummy `UnitContext` for use in leak tests.
    ///
    /// For this test we could use a TestPacket, but that's annoying to create
    /// compared to a SetupScriptPacket.
    fn leak_test_context(config: &SetupScriptConfig) -> UnitContext<'_> {
        UnitContext {
            packet: UnitPacket::SetupScript(SetupScriptPacket {
                stress_index: None,
                script_id: ScriptId::new("unused".into()).expect("valid script ID"),
                config,
                program: "unused".to_owned(),
            }),
            slow_after: None,
        }
    }

    /// Creates an OS pipe, and pretends that the read end is a child process's
    /// stdout.
    ///
    /// The write end is also returned so that the test can control when to
    /// close it.
    fn held_open_stdout() -> (ChildAccumulator, PipeWriter) {
        let (reader, writer) = io::pipe().expect("created a pipe");
        let stdout = pipe_reader_to_child_stdout(reader)
            .expect("converted the pipe to a tokio child stdout");
        let child_acc = ChildAccumulator::new(ChildFds::new_split(Some(stdout), None));
        (child_acc, writer)
    }

    /// Creates a context for leak detection.
    ///
    /// Returns:
    ///
    /// * The future that detects leaks.
    /// * The write end of the pipe so that the test can control when to close it.
    /// * The request sender so that the test can send requests to the executor.
    fn start_leak_detection<'a>(
        config: &'a SetupScriptConfig,
        leak_timeout: LeakTimeout,
    ) -> (
        impl Future<Output = LeakDetectInfo> + 'a,
        PipeWriter,
        UnboundedSender<RunUnitRequest<'a>>,
    ) {
        let (mut child_acc, writer) = held_open_stdout();
        let (req_tx, mut req_rx) = unbounded_channel();

        let detect = async move {
            let cx = leak_test_context(config);
            let mut stopwatch = crate::time::stopwatch();
            detect_fd_leaks(
                &cx,
                0,
                &mut child_acc,
                None,
                leak_timeout,
                &mut stopwatch,
                &mut req_rx,
            )
            .await
        };
        (detect, writer, req_tx)
    }

    fn exiting_wait_and_stdout_len(response: InfoResponse<'_>) -> (Duration, u64) {
        let InfoResponse::SetupScript(SetupScriptInfoResponse {
            state: UnitState::Exiting {
                waiting_duration, ..
            },
            output: ChildExecutionOutputDescription::Output { output, .. },
            ..
        }) = &response
        else {
            panic!("expected a setup script that is exiting, found {response:?}");
        };
        let (stdout_len, _stderr_len) = output.stdout_stderr_len();
        (*waiting_duration, stdout_len.expect("stdout is captured"))
    }

    /// Tests that receiving output doesn't reset the leak timeout, with a leak
    /// timeout set to a very _large_ value.
    #[tokio::test]
    async fn detect_fd_leaks_reports_whole_wait_despite_output_and_requests() {
        // Set a ~infinite leak timeout to ensure that leak detection never
        // returns.
        let leak_timeout = LeakTimeout {
            period: crate::time::far_future_duration(),
            result: LeakTimeoutResult::Pass,
        };
        let config = leak_test_config();
        let (detect, mut writer, req_tx) = start_leak_detection(&config, leak_timeout);
        let (info_tx, mut info_rx) = unbounded_channel();

        let mut detect = std::pin::pin!(detect);
        // Poll the future once. This runs `detect_fd_leaks` up to the select.
        assert!(
            futures::poll!(detect.as_mut()).is_pending(),
            "leak detection waits while the descriptor is open",
        );

        // This stopwatch starts after the wait clock in the leak detection
        // future.
        let test_stopwatch = crate::time::stopwatch();
        let mut written = 0;

        for round in 1..=3 {
            // The leak detection must return a value greater than this.
            let at_least = test_stopwatch.snapshot().active;

            // Write a byte and send a cancellation request to the unit.
            writer.write_all(b"x").expect("wrote to the pipe");
            written += 1;
            for request in [
                RunUnitRequest::OtherCancel,
                RunUnitRequest::Signal(SignalRequest::Shutdown(ShutdownRequest::Twice)),
            ] {
                req_tx.send(request).expect("the receiver is open");
            }

            // Wait until the byte is seen by the accumulator and grab the
            // current wait duration.
            let waiting_duration = loop {
                req_tx
                    .send(RunUnitRequest::Query(RunUnitQuery::GetInfo(
                        info_tx.clone(),
                    )))
                    .expect("the receiver is open");
                assert!(
                    futures::poll!(detect.as_mut()).is_pending(),
                    "leak detection waits while the descriptor is open, in round {round}",
                );
                let response = info_rx.try_recv().expect("the info query is answered");
                let (waiting_duration, stdout_len) = exiting_wait_and_stdout_len(response);
                if stdout_len == written {
                    break waiting_duration;
                }
                // The write has not reached the accumulator yet, so ask again
                // shortly in the future.
                tokio::task::yield_now().await;
            };
            // If we reset the wait clock in each loop iteration in the SUT,
            // then this check would fail.
            assert!(
                waiting_duration >= at_least,
                "the wait reported in round {round} ({waiting_duration:?}) is at least the \
                 {at_least:?} that leak detection is known to have waited",
            );
        }

        let at_least = test_stopwatch.snapshot().active;
        // Now drop the writer.
        drop(writer);
        match detect.await {
            // Since we set a far-future leak timeout, we expect no leak.
            LeakDetectInfo::NoLeak { time_to_close } => assert!(
                time_to_close >= at_least,
                "the time to close ({time_to_close:?}) is at least the {at_least:?} that leak \
                 detection is known to have waited",
            ),
            info @ (LeakDetectInfo::Leaked | LeakDetectInfo::SkippedForInterceptor) => {
                panic!("expected no leak once the descriptor closed, found {info:?}")
            }
        }
    }

    /// Tests that receiving output doesn't reset the leak timeout, with a leak
    /// timeout set to a very _small_ value.
    #[tokio::test]
    async fn detect_fd_leaks_reports_leak_despite_output_and_requests() {
        let leak_timeout = LeakTimeout {
            // We choose a value of 1ms here.
            //
            // Why not 100us? Because Tokio's timer resolution is 1ms, and the
            // overdue timeout below would be just 2ms which is not helpful.
            //
            // Why not something like 1 second? Because if the leak timeout is
            // reset on receiving events, we'll spin for 20 seconds.
            //
            // Something like 10ms might be defensible in case this test is
            // flaky in practice.
            period: Duration::from_millis(1),
            result: LeakTimeoutResult::Pass,
        };
        // This is well past the leak timeout, so a wait this long means the
        // leak timeout was (probably!) restarted.
        let overdue = 20 * leak_timeout.period;

        let config = leak_test_config();
        let (detect, mut writer, req_tx) = start_leak_detection(&config, leak_timeout);
        let (info_tx, mut info_rx) = unbounded_channel();

        let mut detect = std::pin::pin!(detect);
        assert!(
            futures::poll!(detect.as_mut()).is_pending(),
            "leak detection waits while the descriptor is open",
        );

        let began = Instant::now();
        loop {
            let waited = began.elapsed();
            // Spam both the writer and the request channels -- neither should
            // cause the leak timeout to be reset.
            writer.write_all(b"x").expect("wrote to the pipe");
            for request in [
                RunUnitRequest::OtherCancel,
                RunUnitRequest::Signal(SignalRequest::Shutdown(ShutdownRequest::Twice)),
                RunUnitRequest::Query(RunUnitQuery::GetInfo(info_tx.clone())),
            ] {
                req_tx.send(request).expect("the receiver is open");
            }
            // The leak timeout fires only when the runtime polls its drivers.
            tokio::task::yield_now().await;
            match futures::poll!(detect.as_mut()) {
                Poll::Ready(LeakDetectInfo::Leaked) => {
                    // The leak fired -- yay!
                    break;
                }
                Poll::Ready(
                    info @ (LeakDetectInfo::NoLeak { .. } | LeakDetectInfo::SkippedForInterceptor),
                ) => panic!("expected a leak while the descriptor stays open, found {info:?}"),
                Poll::Pending => {}
            }
            info_rx.try_recv().expect("the info query is answered");
            assert!(
                waited < overdue,
                "the leak is reported once the {:?} leak timeout has passed, even with output \
                 and requests still arriving, but there was no report after {waited:?}",
                leak_timeout.period,
            );
        }
    }

    #[tokio::test]
    async fn wait_for_admission_answers_queries_until_admitted() {
        let config = leak_test_config();
        let cx = leak_test_context(&config);
        let (req_tx, mut req_rx) = unbounded_channel();
        let (admit_tx, admit_rx) = oneshot::channel::<()>();
        let (info_tx, mut info_rx) = unbounded_channel();

        let mut wait = std::pin::pin!(wait_for_admission(admit_rx, &cx, &mut req_rx));
        assert!(
            futures::poll!(wait.as_mut()).is_pending(),
            "the test waits until it is admitted",
        );

        req_tx
            .send(RunUnitRequest::Query(RunUnitQuery::GetInfo(info_tx)))
            .expect("the receiver is open");
        assert!(
            futures::poll!(wait.as_mut()).is_pending(),
            "a query does not end the wait",
        );
        let response = info_rx.try_recv().expect("the info query is answered");
        assert!(
            matches!(
                response,
                InfoResponse::SetupScript(SetupScriptInfoResponse {
                    state: UnitState::Waiting { .. },
                    ..
                })
            ),
            "the unit answers that it is waiting, found {response:?}",
        );

        admit_tx.send(()).expect("the wait is in progress");
        assert_eq!(wait.await, Some(Ok(())), "the wait ends with the admission");
    }

    #[tokio::test]
    async fn wait_for_admission_ends_on_cancellation() {
        let config = leak_test_config();
        let cx = leak_test_context(&config);

        for (description, request) in [
            ("other cancel", Some(RunUnitRequest::OtherCancel)),
            (
                "shutdown",
                Some(RunUnitRequest::Signal(SignalRequest::Shutdown(
                    ShutdownRequest::Once(ShutdownEvent::TERMINATE),
                ))),
            ),
            ("dropped request channel", None),
        ] {
            let (req_tx, mut req_rx) = unbounded_channel();
            match request {
                Some(request) => req_tx.send(request).expect("the receiver is open"),
                None => drop(req_tx),
            }
            // The admission never comes, so the wait must end on its own.
            let admitted = wait_for_admission(future::pending::<()>(), &cx, &mut req_rx).await;
            assert_eq!(
                admitted, None,
                "the wait ends without admission on {description}"
            );
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn wait_for_admission_admits_no_stopped_test() {
        let config = leak_test_config();
        let cx = leak_test_context(&config);
        let (req_tx, mut req_rx) = unbounded_channel();
        let (stop_tx, mut stop_rx) = unbounded_channel();
        req_tx
            .send(RunUnitRequest::Signal(SignalRequest::Stop(stop_tx)))
            .expect("the receiver is open");

        // The admission is ready, but the stop arrived first.
        let mut wait = std::pin::pin!(wait_for_admission(future::ready(()), &cx, &mut req_rx));
        assert!(
            futures::poll!(wait.as_mut()).is_pending(),
            "a stopped test is not admitted",
        );
        stop_rx.try_recv().expect("the stop is acknowledged");

        req_tx
            .send(RunUnitRequest::Signal(SignalRequest::Continue))
            .expect("the receiver is open");
        assert_eq!(
            wait.await,
            Some(()),
            "the test is admitted once it continues"
        );
    }

    #[tokio::test]
    async fn a_released_test_lets_others_start_and_is_readmitted_first() {
        let dir = Utf8TempDir::new().expect("created a temporary directory");
        let config = LoadAwareSchedulingConfig {
            dir: dir.path().to_owned(),
        };
        // With one test thread, the run's share is a single thread.
        let scheduling =
            LoadAwareScheduling::start(&config, "run".to_owned(), 1).expect("the ledger is usable");
        // The waits below end as soon as the scheduling actor replies; the
        // timeout only turns a hang into a failure.
        let bound = Duration::from_secs(5);
        let mut admission = TestAdmission {
            scheduling: &scheduling,
            weight: 1,
            guard: Some(scheduling.admit(1, false).await),
        };

        // Released for a retry delay, the test's thread admits another test.
        admission.release();
        let other = timeout(bound, scheduling.admit(1, false))
            .await
            .expect("the released thread admits another test");

        // Queue a third test before the retry asks to be admitted again.
        let mut third = std::pin::pin!(scheduling.admit(1, false));
        _ = futures::poll!(third.as_mut());

        let script_config = leak_test_config();
        let cx = leak_test_context(&script_config);
        let (req_tx, mut req_rx) = unbounded_channel();
        let (info_tx, mut info_rx) = unbounded_channel();
        let (waiting_tx, waiting_rx) = oneshot::channel();
        {
            let report_waiting = move || {
                _ = waiting_tx.send(());
            };
            let mut readmit = std::pin::pin!(admission.readmit(&cx, &mut req_rx, report_waiting));
            req_tx
                .send(RunUnitRequest::Query(RunUnitQuery::GetInfo(info_tx)))
                .expect("the receiver is open");
            assert!(
                futures::poll!(readmit.as_mut()).is_pending(),
                "the retry waits while the thread is taken",
            );
            let response = info_rx.try_recv().expect("the info query is answered");
            assert!(
                matches!(
                    response,
                    InfoResponse::SetupScript(SetupScriptInfoResponse {
                        state: UnitState::Waiting { .. },
                        ..
                    })
                ),
                "the retry answers that it is waiting, found {response:?}",
            );
            tokio::select! {
                _ = readmit.as_mut() => {
                    panic!("the retry is not admitted while the thread is taken")
                }
                reported = timeout(bound, waiting_rx) => {
                    reported
                        .expect("the retry is reported as waiting after a while")
                        .expect("the report is sent");
                }
            }

            // If the third test went first, it would hold the thread, and
            // this would time out.
            drop(other);
            assert_eq!(
                timeout(bound, readmit).await,
                Ok(ControlFlow::Continue(())),
                "the retry is admitted ahead of the third test",
            );
        }

        // A cancellation ends the wait for readmission without admitting the
        // test.
        admission.release();
        let third = timeout(bound, third)
            .await
            .expect("the released thread admits the third test");
        req_tx
            .send(RunUnitRequest::OtherCancel)
            .expect("the receiver is open");
        let report_waiting = || panic!("a wait that ends right away is not reported");
        assert_eq!(
            admission.readmit(&cx, &mut req_rx, report_waiting).await,
            ControlFlow::Break(()),
            "a cancellation ends the wait",
        );
        assert!(
            admission.guard.is_none(),
            "the cancelled test holds no thread"
        );
        drop(third);
    }
}
