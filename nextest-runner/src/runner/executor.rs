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

use super::{ChildPid, HandleSignalResult, Interceptor, VersionEnvVars};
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
};
use future_queue::FutureQueueContext;
use nextest_metadata::FilterMatch;
use quick_junit::ReportUuid;
use rand::{RngExt, distr::OpenClosed01};
use std::{
    fmt,
    num::NonZeroUsize,
    pin::Pin,
    process::{ExitStatus, Stdio},
    sync::Arc,
    time::Duration,
};
use tokio::{
    process::Child,
    sync::{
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

        // Wait for the Started event to be processed by the
        // execution future.
        _ = resp_tx.send(ExecutorEvent::Started {
            stress_index,
            test_instance: test.instance,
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

            // Some of this information is only useful for event reporting, but
            // it's a lot easier to pass it in than to try and hook on
            // additional information later.
            let packet = TestPacket {
                stress_index,
                test_instance: test.instance,
                cx: cx.clone(),
                retry_data,
                settings: settings.clone(),
                setup_script_data: setup_script_data.clone(),
                delay_before_start: delay,
            };

            let run_status = self.run_test(packet.clone(), &resp_tx, &mut req_rx).await;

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

                handle_delay_between_attempts(
                    &packet,
                    previous_result,
                    previous_slow,
                    delay,
                    &mut req_rx,
                )
                .await;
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
        crate::fire_usdt!(UsdtSetupScriptStart {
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
    #[instrument(level = "debug", skip(self, resp_tx, req_rx))]
    async fn run_test(
        &self,
        test: TestPacket<'a>,
        resp_tx: &UnboundedSender<ExecutorEvent<'a>>,
        req_rx: &mut UnboundedReceiver<RunUnitRequest<'a>>,
    ) -> InternalExecuteStatus<'a> {
        let mut stopwatch = crate::time::stopwatch();

        match self
            .run_test_inner(test.clone(), &mut stopwatch, resp_tx, req_rx)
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

        let crate::test_command::Child {
            mut child,
            child_fds,
        } = cmd
            .spawn(
                self.capture_strategy,
                self.interceptor.should_passthrough_stdin(),
            )
            .map_err(|error| ChildStartError::Spawn(Arc::new(error)))?;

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

        crate::fire_usdt!(UsdtTestAttemptStart {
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
        crate::fire_usdt!(UsdtTestAttemptDone {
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

async fn handle_delay_between_attempts<'a>(
    packet: &TestPacket<'a>,
    previous_result: ExecutionResultDescription,
    previous_slow: bool,
    delay: Duration,
    req_rx: &mut UnboundedReceiver<RunUnitRequest<'a>>,
) {
    let mut sleep = std::pin::pin!(crate::time::pausable_sleep(delay));
    #[cfg_attr(not(unix), expect(unused_mut))]
    let mut waiting_stopwatch = crate::time::stopwatch();

    loop {
        tokio::select! {
            _ = &mut sleep => {
                // The timer has expired.
                break;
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
                        break;
                    }
                    RunUnitRequest::OtherCancel => {
                        // If a cancellation was requested, break out of the
                        // loop.
                        break;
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
                                // This field is ignored but our data model
                                // requires it.
                                ChildExecutionOutput::Output {
                                    result: None,
                                    output: ChildOutput::Split(ChildSplitOutput {
                                        stdout: None,
                                        stderr: None,
                                    }),
                                    errors: None,
                                },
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
        runner::ShutdownRequest,
        test_command::pipe_reader_to_child_stdout,
    };
    use std::{
        io::{self, PipeWriter, Write},
        task::Poll,
        time::Instant,
    };
    use tokio::sync::mpsc::unbounded_channel;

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

    /// Regression tests for termination of a stopped child.
    ///
    /// A background process that touches the terminal is stopped by `SIGTTOU` or
    /// `SIGTTIN`. `SIGTSTP` and `SIGSTOP` leave the process in that same stopped
    /// state. A catchable signal stays pending until the process is continued, so
    /// the grace period used to elapse and only `SIGKILL` would land.
    ///
    /// The cases below spawn this test binary again. `sh` is not used: non-interactive
    /// shells ignore the terminal stop signals, and an orphaned process group (a new
    /// session) has those signals discarded by the kernel. `process_group(0)` keeps
    /// the child in this process's session, which is what nextest does for a test.
    ///
    /// See <https://github.com/nextest-rs/nextest/issues/945>.
    #[cfg(unix)]
    mod stopped_child {
        use super::{
            ChildAccumulator, ChildFds, ChildPid, InternalTerminateReason, ShutdownRequest,
            leak_test_config, leak_test_context,
        };
        use crate::{
            runner::TerminateChildResult,
            signal::{ShutdownEvent, ShutdownSignalEvent},
        };
        use std::{
            fs::{self, OpenOptions},
            io::Write,
            os::{fd::IntoRawFd, unix::process::CommandExt},
            process::Stdio,
            sync::atomic::{AtomicI32, Ordering},
            time::{Duration, Instant},
        };
        use tokio::{io::AsyncReadExt, process::Child, sync::mpsc::unbounded_channel};

        static MARKER_FD: AtomicI32 = AtomicI32::new(-1);

        extern "C" fn on_catchable_signal(_: libc::c_int) {
            let fd = MARKER_FD.load(Ordering::SeqCst);
            if fd >= 0 {
                // `write` and `_exit` are async-signal-safe. The marker is how the
                // parent tells a delivered signal apart from `SIGKILL`.
                unsafe {
                    let _ = libc::write(fd, b"TERMED".as_ptr().cast(), 6);
                    libc::_exit(0);
                }
            }
        }

        /// Entry point for the re-executed test process. A normal run of this test
        /// returns immediately so it passes on its own.
        #[test]
        fn stopped_child_signal_helper() {
            let Ok(signal_name) = std::env::var("NEXTEST_STOPPED_CHILD_SIGNAL") else {
                return;
            };
            let marker_path = std::env::var("NEXTEST_STOPPED_CHILD_MARKER")
                .expect("marker path is set when the signal name is set");
            let mut marker = OpenOptions::new()
                .write(true)
                .open(&marker_path)
                .expect("open marker");
            marker.write_all(b"READY").expect("write READY");
            drop(marker);

            let fd = OpenOptions::new()
                .append(true)
                .open(&marker_path)
                .expect("reopen marker")
                .into_raw_fd();
            MARKER_FD.store(fd, Ordering::SeqCst);
            unsafe {
                // The test harness may run this function on a worker thread. Unblock
                // the signals here so this thread can take the handler, and install
                // it with `sigaction` rather than `signal`.
                let mut set = std::mem::zeroed::<libc::sigset_t>();
                libc::sigemptyset(&mut set);
                libc::sigaddset(&mut set, libc::SIGTERM);
                libc::sigaddset(&mut set, libc::SIGINT);
                libc::pthread_sigmask(libc::SIG_UNBLOCK, &set, std::ptr::null_mut());

                let mut action = std::mem::zeroed::<libc::sigaction>();
                action.sa_sigaction = on_catchable_signal as *const () as libc::sighandler_t;
                libc::sigemptyset(&mut action.sa_mask);
                for signal in [libc::SIGTERM, libc::SIGINT] {
                    if libc::sigaction(signal, &action, std::ptr::null_mut()) != 0 {
                        let _ = libc::write(fd, b"SIGERR".as_ptr().cast(), 6);
                    }
                }
            }

            let Some(signal) = stop_signal(&signal_name) else {
                // Still running: block until the terminating signal's handler exits.
                loop {
                    std::thread::sleep(Duration::from_secs(30));
                }
            };
            unsafe {
                // `SIGSTOP` cannot be caught or ignored. The others may have been
                // inherited as `SIG_IGN` (nextest itself ignores the terminal stop
                // signals while reading input), which would make `raise` a no-op.
                if signal != libc::SIGSTOP {
                    libc::signal(signal, libc::SIG_DFL);
                }
                libc::raise(signal);
                // `raise` returns once the process is continued. A pending SIGTERM
                // may be delivered to another thread of the test harness; give that
                // handler time to `_exit` before recording that we kept running.
                std::thread::sleep(Duration::from_millis(200));
                let _ = libc::write(fd, b"CONTINUED".as_ptr().cast(), 9);
                libc::_exit(42);
            }
        }

        fn stop_signal(name: &str) -> Option<libc::c_int> {
            match name {
                "NONE" => None,
                "TTOU" => Some(libc::SIGTTOU),
                "TTIN" => Some(libc::SIGTTIN),
                "TSTP" => Some(libc::SIGTSTP),
                "STOP" => Some(libc::SIGSTOP),
                other => panic!("unknown stop signal {other}"),
            }
        }

        fn helper_test_name() -> String {
            let module_path = module_path!();
            let (_, rest) = module_path
                .split_once("::")
                .expect("module path includes the crate name");
            format!("{rest}::stopped_child_signal_helper")
        }

        /// Kills the child's process group if a case fails while it is still stopped.
        struct KillGroup(Option<i32>);

        impl Drop for KillGroup {
            fn drop(&mut self) {
                if let Some(pid) = self.0.take() {
                    unsafe {
                        libc::kill(-pid, libc::SIGKILL);
                    }
                }
            }
        }

        async fn wait_until_stopped(pid: u32) -> Result<(), String> {
            let deadline = Instant::now() + Duration::from_secs(5);
            loop {
                let mut status: libc::c_int = 0;
                let rc = unsafe {
                    libc::waitpid(
                        pid as libc::pid_t,
                        &mut status,
                        libc::WNOHANG | libc::WUNTRACED,
                    )
                };
                if rc == pid as libc::pid_t {
                    if libc::WIFSTOPPED(status) {
                        return Ok(());
                    }
                    return Err(format!(
                        "child changed state before stopping (status {status})"
                    ));
                }
                if rc == -1 {
                    let err = std::io::Error::last_os_error();
                    if err.kind() != std::io::ErrorKind::Interrupted {
                        return Err(format!("waitpid: {err}"));
                    }
                }
                if Instant::now() >= deadline {
                    return Err("timed out waiting for the child to stop".to_owned());
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        }

        fn marker_contains(path: &std::path::Path, needle: &[u8]) -> bool {
            let Ok(bytes) = fs::read(path) else {
                return false;
            };
            bytes.windows(needle.len()).any(|window| window == needle)
        }

        async fn stderr_text(child: &mut Child) -> String {
            let Some(stderr) = child.stderr.as_mut() else {
                return String::new();
            };
            let mut buf = Vec::new();
            let _ = tokio::time::timeout(Duration::from_millis(200), stderr.read_to_end(&mut buf))
                .await;
            String::from_utf8_lossy(&buf).into_owned()
        }

        #[derive(Clone, Copy)]
        enum Term {
            /// `slow-timeout`: `SIGTERM`, then `SIGKILL` after the grace period.
            Timeout,
            /// First Ctrl-C: `SIGINT`, then `SIGKILL` after the grace period.
            Interrupt,
            /// `SIGKILL` immediately.
            Kill,
        }

        impl Term {
            fn reason(self) -> InternalTerminateReason {
                match self {
                    Self::Timeout => InternalTerminateReason::Timeout,
                    Self::Interrupt => InternalTerminateReason::Signal(ShutdownRequest::Once(
                        ShutdownEvent::Signal(ShutdownSignalEvent::Interrupt),
                    )),
                    Self::Kill => InternalTerminateReason::Timeout,
                }
            }

            fn grace(self) -> Duration {
                match self {
                    Self::Kill => Duration::ZERO,
                    Self::Timeout | Self::Interrupt => Duration::from_secs(3),
                }
            }

            fn handler_runs(self) -> bool {
                !matches!(self, Self::Kill)
            }
        }

        async fn run_case(signal_name: &str, term: Term, process_group: bool) {
            let marker_path = std::env::temp_dir().join(format!(
                "nextest-stopped-{}-{}-{}-{}",
                std::process::id(),
                signal_name,
                process_group,
                match term {
                    Term::Timeout => "term",
                    Term::Interrupt => "int",
                    Term::Kill => "kill",
                }
            ));
            fs::File::create(&marker_path).expect("create marker");
            let _remove = RemoveFile(&marker_path);

            let mut command =
                std::process::Command::new(std::env::current_exe().expect("current exe"));
            command
                .arg("--exact")
                .arg(helper_test_name())
                .env("NEXTEST_STOPPED_CHILD_SIGNAL", signal_name)
                .env("NEXTEST_STOPPED_CHILD_MARKER", &marker_path)
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::piped())
                // Same session as this process, new process group. A new session
                // would orphan the group, and the kernel would then discard
                // SIGTTOU, SIGTTIN, and SIGTSTP instead of stopping the child.
                .process_group(0);
            let mut child = tokio::process::Command::from(command)
                .kill_on_drop(true)
                .spawn()
                .expect("spawn helper");
            let pid = child.id().expect("helper pid");
            let mut kill_group = KillGroup(Some(pid as i32));

            let ready_deadline = Instant::now() + Duration::from_secs(15);
            while !marker_contains(&marker_path, b"READY") {
                if Instant::now() >= ready_deadline {
                    let stderr = stderr_text(&mut child).await;
                    panic!(
                        "{signal_name}: helper never wrote READY (test name {})\nstderr:\n{stderr}",
                        helper_test_name()
                    );
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            if signal_name != "NONE"
                && let Err(error) = wait_until_stopped(pid).await
            {
                let stderr = stderr_text(&mut child).await;
                panic!("{signal_name}: {error}\nstderr:\n{stderr}");
            }

            let config = leak_test_config();
            let cx = leak_test_context(&config);
            let mut stopwatch = crate::time::stopwatch();
            let (req_tx, mut req_rx) = unbounded_channel();
            let mut child_acc = ChildAccumulator::new(ChildFds::new_split(None, None));
            let target = if process_group {
                ChildPid::ProcessGroup(pid)
            } else {
                ChildPid::Process(pid)
            };
            let started = Instant::now();
            let result = super::super::super::os::terminate_child(
                &cx,
                &mut child,
                &mut child_acc,
                target,
                term.reason(),
                &mut stopwatch,
                &mut req_rx,
                None,
                term.grace(),
            )
            .await;
            drop(req_tx);
            let elapsed = started.elapsed();

            if matches!(term, Term::Kill) {
                assert!(
                    matches!(result, TerminateChildResult::Killed),
                    "{signal_name}: SIGKILL should report Killed, got {result:?}"
                );
                let waited = tokio::time::timeout(Duration::from_secs(2), child.wait()).await;
                assert!(
                    waited.is_ok(),
                    "{signal_name}: SIGKILL did not finish a stopped child within 2s"
                );
            } else {
                assert!(
                    matches!(result, TerminateChildResult::Exited),
                    "{signal_name}: terminating signal should be delivered, but the child was \
                 {result:?} after {elapsed:?} (grace {:?}). A stopped child ignores SIGTERM and \
                 SIGINT until it is continued.",
                    term.grace(),
                );
                assert!(
                    elapsed < Duration::from_secs(1),
                    "{signal_name}: signal delivery took {elapsed:?}, which means the grace period \
                 was waited out"
                );
            }

            let marker = fs::read(&marker_path).unwrap_or_default();
            let termed = marker
                .windows(b"TERMED".len())
                .any(|window| window == b"TERMED");
            let continued = marker
                .windows(b"CONTINUED".len())
                .any(|window| window == b"CONTINUED");
            assert_eq!(
                termed,
                term.handler_runs(),
                "{signal_name}: marker {marker:?}, handler ran = {termed}, expected {}",
                term.handler_runs()
            );
            assert!(
                !continued,
                "{signal_name}: child resumed and kept running instead of handling the signal"
            );
            kill_group.0.take();
        }

        struct RemoveFile<'a>(&'a std::path::Path);

        impl Drop for RemoveFile<'_> {
            fn drop(&mut self) {
                let _ = fs::remove_file(self.0);
            }
        }

        #[tokio::test]
        async fn terminate_child_delivers_catchable_signals_to_stopped_processes() {
            // The reported hang: a test stopped by SIGTTOU, then a slow-timeout
            // SIGTERM. Both process-group and single-process kills are used in
            // production (tests, and debuggers).
            for process_group in [true, false] {
                run_case("TTOU", Term::Timeout, process_group).await;
            }
            run_case("TTIN", Term::Timeout, true).await;
            run_case("TSTP", Term::Timeout, true).await;
            run_case("STOP", Term::Timeout, true).await;
            // First Ctrl-C.
            run_case("TTOU", Term::Interrupt, true).await;
            // A running child must still die from SIGTERM. SIGCONT is a no-op then.
            run_case("NONE", Term::Timeout, true).await;
            // SIGKILL already terminates a stopped process, and must not run handlers.
            run_case("TTOU", Term::Kill, true).await;
        }
    }
}
