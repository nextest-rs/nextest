// Copyright (c) The nextest Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

use crate::{
    helpers::{
        DisplayTestInstance, plural,
        progress::{PROGRESS_REFRESH_RATE_HZ, progress_bar_style, term_progress_percent},
    },
    list::TestInstanceId,
    reporter::{
        displayer::formatters::DisplayBracketedHhMmSs,
        events::*,
        helpers::{Styles, print_lines_in_chunks},
    },
    run_mode::NextestRunMode,
    runner::{HoldBack, SchedulingSnapshot},
};
use anstyle_progress::TermProgress;
use indicatif::{ProgressBar, ProgressDrawTarget};
use nextest_metadata::{RustBinaryId, TestCaseName};
use owo_colors::OwoColorize;
use std::{
    cmp::{max, min},
    env, fmt,
    str::FromStr,
    time::{Duration, Instant},
};
use swrite::{SWrite, swrite};

/// The maximum number of running tests to display with
/// `--show-progress=running` or `only`.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum MaxProgressRunning {
    /// Show a specific maximum number of running tests.
    /// If 0, running tests (including the overflow summary) aren't displayed.
    Count(usize),

    /// Show all running tests (no limit).
    Infinite,
}

#[cfg(feature = "json-schema")]
impl schemars::JsonSchema for MaxProgressRunning {
    fn schema_name() -> std::borrow::Cow<'static, str> {
        "MaxProgressRunning".into()
    }

    fn json_schema(_generator: &mut schemars::SchemaGenerator) -> schemars::Schema {
        schemars::json_schema!({
            "title": "MaxProgressRunning",
            "description":
                "Maximum number of running tests to display: a non-negative integer, \
                 or \"infinite\" for no limit.",
            "oneOf": [
                { "type": "integer", "minimum": 0 },
                { "type": "string", "enum": ["infinite"] }
            ]
        })
    }
}

impl MaxProgressRunning {
    /// The default value (8 tests).
    pub const DEFAULT_VALUE: Self = Self::Count(8);
}

impl Default for MaxProgressRunning {
    fn default() -> Self {
        Self::DEFAULT_VALUE
    }
}

impl FromStr for MaxProgressRunning {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        if s.eq_ignore_ascii_case("infinite") {
            return Ok(Self::Infinite);
        }

        match s.parse::<usize>() {
            Err(e) => Err(format!("Error: {e} parsing {s}")),
            Ok(n) => Ok(Self::Count(n)),
        }
    }
}

impl fmt::Display for MaxProgressRunning {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Infinite => write!(f, "infinite"),
            Self::Count(n) => write!(f, "{n}"),
        }
    }
}

/// How to show progress.
///
/// In the `Auto` variant, the progress display is chosen based on the
/// environment: a progress bar in interactive terminals, a counter otherwise.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ShowProgress {
    /// Automatically decide based on environment.
    ///
    /// When `suppress_success` is true and a progress bar is shown,
    /// successful test output is suppressed (status level defaults to
    /// `Slow`, final status level defaults to `None`). In non-interactive
    /// contexts, output behaves identically to `suppress_success: false`:
    /// all test results are displayed normally.
    Auto {
        /// Whether to hide successful test output when a progress bar is
        /// shown.
        suppress_success: bool,
    },

    /// No progress display.
    None,

    /// Show a counter on each line.
    Counter,

    /// Show a progress bar and the running tests.
    Running,
}

impl Default for ShowProgress {
    fn default() -> Self {
        ShowProgress::Auto {
            suppress_success: false,
        }
    }
}

#[derive(Debug)]
pub(super) enum RunningTestStatus {
    Waiting,
    Running,
    Slow,
    Delay(Duration),
    Retry,
}

#[derive(Debug)]
pub(super) struct RunningTest {
    binary_id: RustBinaryId,
    test_name: TestCaseName,
    status: RunningTestStatus,
    start_time: Instant,
    paused_for: Duration,
}

impl RunningTest {
    fn is(&self, test_instance: &TestInstanceId<'_>) -> bool {
        &self.binary_id == test_instance.binary_id && &self.test_name == test_instance.test_name
    }

    fn message(&self, now: Instant, width: usize, styles: &Styles) -> String {
        let mut elapsed = (now - self.start_time).saturating_sub(self.paused_for);
        let status = match self.status {
            RunningTestStatus::Waiting => " WAIT".style(styles.count).to_string(),
            RunningTestStatus::Running => "     ".to_owned(),
            RunningTestStatus::Slow => " SLOW".style(styles.skip).to_string(),
            RunningTestStatus::Delay(d) => {
                // The elapsed might be greater than the delay duration in case
                // we ticked past the delay duration without receiving a
                // notification that the test retry started.
                elapsed = d.saturating_sub(elapsed);
                "DELAY".style(styles.retry).to_string()
            }
            RunningTestStatus::Retry => "RETRY".style(styles.retry).to_string(),
        };
        let max_width = width.saturating_sub(25);
        let test = DisplayTestInstance::new(
            None,
            None,
            TestInstanceId {
                binary_id: &self.binary_id,

                test_name: &self.test_name,
            },
            &styles.list_styles,
        )
        .with_max_width(max_width);
        format!(
            "       {} {}{}",
            status,
            DisplayBracketedHhMmSs(elapsed),
            test
        )
    }
}

#[derive(Debug)]
pub(super) struct ProgressBarState {
    bar: ProgressBar,
    mode: NextestRunMode,
    stats: RunStats,
    running: usize,
    // Some if load-aware scheduling is enabled.
    scheduling: Option<SchedulingProgress>,
    max_progress_running: MaxProgressRunning,
    // Keep track of the maximum number of lines used. This allows to adapt the
    // size of the 'viewport' to what we are using, and not just to the maximum
    // number of tests that can be run in parallel
    max_running_displayed: usize,
    // None when the running tests are not displayed
    running_tests: Option<Vec<RunningTest>>,
    buffer: String,
    // Size in bytes for chunking println calls. Configurable via the
    // undocumented __NEXTEST_PROGRESS_PRINTLN_CHUNK_SIZE env var.
    println_chunk_size: usize,
    // Reasons for hiding the progress bar. We show the progress bar if none of
    // these are set and hide it if any of them are set.
    //
    // indicatif cannot handle this kind of "stacked" state management, so it
    // falls on us to do so.
    //
    // The current draw target is a pure function of these three booleans: if
    // any of them are set, the draw target is hidden, otherwise it's stderr. If
    // this changes, we'll need to track those other inputs.
    hidden_no_capture: bool,
    hidden_run_paused: bool,
    hidden_info_response: bool,
}

impl ProgressBarState {
    pub(super) fn new(
        mode: NextestRunMode,
        run_count: usize,
        progress_chars: &str,
        max_progress_running: MaxProgressRunning,
    ) -> Self {
        let bar = ProgressBar::new(run_count as u64);
        let run_count_width = format!("{run_count}").len();
        let suffix = format!("{{pos:>{run_count_width}}}/{{len:{run_count_width}}}: {{msg}}");
        bar.set_style(progress_bar_style(progress_chars, &suffix));

        let running_tests =
            (!matches!(max_progress_running, MaxProgressRunning::Count(0))).then(Vec::new);

        // The println chunk size defaults to a value chosen by experimentation,
        // locally and over SSH. This controls how often the progress bar
        // refreshes during large output bursts.
        let println_chunk_size = env::var("__NEXTEST_PROGRESS_PRINTLN_CHUNK_SIZE")
            .ok()
            .and_then(|s| s.parse::<usize>().ok())
            .unwrap_or(4096);

        Self {
            bar,
            mode,
            stats: RunStats::default(),
            running: 0,
            scheduling: None,
            max_progress_running,
            max_running_displayed: 0,
            running_tests,
            buffer: String::new(),
            println_chunk_size,
            hidden_no_capture: false,
            hidden_run_paused: false,
            hidden_info_response: false,
        }
    }

    pub(super) fn tick(&mut self, styles: &Styles) {
        self.update_message(styles);
        self.print_and_clear_buffer();
    }

    fn print_and_clear_buffer(&mut self) {
        self.print_and_force_redraw();
        self.buffer.clear();
    }

    /// Prints the contents of the buffer, and always forces a redraw.
    fn print_and_force_redraw(&self) {
        if self.buffer.is_empty() {
            // Force a redraw as part of our contract. See the documentation for
            // `PROGRESS_REFRESH_RATE_HZ`.
            self.bar.force_draw();
            return;
        }

        // println below also forces a redraw, so we don't need to call
        // force_draw in this case.

        // ProgressBar::println is only called if there's something in the
        // buffer, for two reasons:
        //
        // 1. If passed in nothing at all, it prints an empty line.
        // 2. It forces a full redraw.
        //
        // But if self.buffer is too large, we can overwhelm the terminal with
        // large amounts of non-progress-bar output, causing the progress bar to
        // flicker in and out. To avoid those issues, we chunk the output to
        // maintain progress bar visibility by redrawing it regularly.
        print_lines_in_chunks(&self.buffer, self.println_chunk_size, |chunk| {
            self.bar.println(chunk);
        });
    }

    fn update_message(&mut self, styles: &Styles) {
        let mut msg = self.progress_bar_msg(styles);
        msg += "     ";

        if let Some(running_tests) = &self.running_tests {
            let (_, width) = console::Term::stderr().size();
            let width = max(width as usize, 40);
            let now = Instant::now();
            let mut count = match self.max_progress_running {
                MaxProgressRunning::Count(count) => min(running_tests.len(), count),
                MaxProgressRunning::Infinite => running_tests.len(),
            };
            for running_test in &running_tests[..count] {
                msg.push('\n');
                msg.push_str(&running_test.message(now, width, styles));
            }
            if count < running_tests.len() {
                let overflow = &running_tests[count..];
                let waiting_count = overflow
                    .iter()
                    .filter(|rt| matches!(rt.status, RunningTestStatus::Waiting))
                    .count();
                let running_count = overflow.len() - waiting_count;
                swrite!(msg, "\n             ... and ");
                if running_count > 0 {
                    swrite!(
                        msg,
                        "{} more {} running",
                        running_count.style(styles.count),
                        plural::tests_str(self.mode, running_count),
                    );
                    if waiting_count > 0 {
                        swrite!(msg, ", {} waiting", waiting_count.style(styles.count));
                    }
                } else {
                    swrite!(
                        msg,
                        "{} more {} waiting",
                        waiting_count.style(styles.count),
                        plural::tests_str(self.mode, waiting_count),
                    );
                }
                count += 1;
            }
            self.max_running_displayed = max(self.max_running_displayed, count);
            msg.push_str(&"\n".to_string().repeat(self.max_running_displayed - count));
        }
        self.bar.set_message(msg);
    }

    fn progress_bar_msg(&self, styles: &Styles) -> String {
        progress_bar_msg(&self.stats, self.running, self.scheduling.as_ref(), styles)
    }

    pub(super) fn update_progress_bar(&mut self, event: &TestEvent<'_>, styles: &Styles) {
        let before_should_hide = self.should_hide();

        match &event.kind {
            TestEventKind::StressSubRunStarted { .. } => {
                self.bar.reset();
            }
            TestEventKind::StressSubRunFinished { .. } => {
                // Clear all test bars to remove empty lines of output between
                // sub-runs.
                self.bar.finish_and_clear();
            }
            // Hide the progress bar if either stderr or stdout are being passed through.
            TestEventKind::SetupScriptStarted { no_capture, .. } if *no_capture => {
                self.hidden_no_capture = true;
            }
            // Restore the progress bar if it was hidden.
            TestEventKind::SetupScriptFinished { no_capture, .. } if *no_capture => {
                self.hidden_no_capture = false;
            }
            TestEventKind::TestWaiting {
                test_instance,
                running,
                ..
            } => {
                self.running = *running;
                if let Some(running_tests) = &mut self.running_tests {
                    // A retry that waits to be admitted again has a row
                    // already.
                    running_tests.retain(|rt| !rt.is(test_instance));
                    add_row(
                        running_tests,
                        RunningTest {
                            binary_id: test_instance.binary_id.clone(),
                            test_name: test_instance.test_name.to_owned(),
                            status: RunningTestStatus::Waiting,
                            start_time: Instant::now(),
                            paused_for: Duration::ZERO,
                        },
                    );
                }
            }
            TestEventKind::SchedulingUpdated { progress } => {
                self.scheduling = Some(progress.clone());
            }
            TestEventKind::TestStarted {
                current_stats,
                running,
                test_instance,
                ..
            } => {
                self.running = *running;
                self.stats = *current_stats;
                // A test that waited to start has a row already.
                if let Some(running_tests) = &mut self.running_tests
                    && let Some(index) = running_tests.iter().position(|rt| {
                        matches!(rt.status, RunningTestStatus::Waiting) && rt.is(test_instance)
                    })
                {
                    running_tests.remove(index);
                }

                self.bar.set_prefix(progress_bar_prefix(
                    current_stats,
                    current_stats.cancel_reason,
                    styles,
                ));
                self.bar.set_length(current_stats.initial_run_count as u64);
                self.bar.set_position(current_stats.finished_count as u64);

                if let Some(running_tests) = &mut self.running_tests {
                    add_row(
                        running_tests,
                        RunningTest {
                            binary_id: test_instance.binary_id.clone(),
                            test_name: test_instance.test_name.to_owned(),
                            status: RunningTestStatus::Running,
                            start_time: Instant::now(),
                            paused_for: Duration::ZERO,
                        },
                    );
                }
            }
            TestEventKind::TestFinished {
                current_stats,
                running,
                test_instance,
                ..
            } => {
                self.running = *running;
                self.stats = *current_stats;
                self.remove_test(test_instance);

                self.bar.set_prefix(progress_bar_prefix(
                    current_stats,
                    current_stats.cancel_reason,
                    styles,
                ));
                self.bar.set_length(current_stats.initial_run_count as u64);
                self.bar.set_position(current_stats.finished_count as u64);
            }
            TestEventKind::TestAttemptFailedWillRetry {
                test_instance,
                delay_before_next_attempt,
                ..
            } => {
                self.remove_test(test_instance);
                // If the run is already cancelled, the unit exits after the
                // delay without sending a TestFinished event, so there is
                // nothing to wait for.
                if self.stats.cancel_reason.is_none()
                    && let Some(running_tests) = &mut self.running_tests
                {
                    add_row(
                        running_tests,
                        RunningTest {
                            binary_id: test_instance.binary_id.clone(),
                            test_name: test_instance.test_name.to_owned(),
                            status: RunningTestStatus::Delay(*delay_before_next_attempt),
                            start_time: Instant::now(),
                            paused_for: Duration::ZERO,
                        },
                    );
                }
            }
            TestEventKind::TestRetryStarted {
                test_instance,
                running,
                ..
            } => {
                self.running = *running;
                self.remove_test(test_instance);
                if let Some(running_tests) = &mut self.running_tests {
                    add_row(
                        running_tests,
                        RunningTest {
                            binary_id: test_instance.binary_id.clone(),
                            test_name: test_instance.test_name.to_owned(),
                            status: RunningTestStatus::Retry,
                            start_time: Instant::now(),
                            paused_for: Duration::ZERO,
                        },
                    );
                }
            }
            TestEventKind::TestSlow { test_instance, .. } => {
                if let Some(running_tests) = &mut self.running_tests {
                    running_tests
                        .iter_mut()
                        .find(|rt| rt.is(test_instance))
                        .expect("a slow test to be already running")
                        .status = RunningTestStatus::Slow;
                }
            }
            TestEventKind::InfoStarted { .. } => {
                // While info is being displayed, hide the progress bar to avoid
                // it interrupting the info display.
                self.hidden_info_response = true;
            }
            TestEventKind::InfoFinished { .. } => {
                // Restore the progress bar if it was hidden.
                self.hidden_info_response = false;
            }
            TestEventKind::RunPaused { .. } => {
                // Pausing the run should hide the progress bar since we'll exit
                // to the terminal immediately after.
                self.hidden_run_paused = true;
            }
            TestEventKind::RunContinued { .. } => {
                // Continuing the run should show the progress bar since we'll
                // continue to output to it.
                self.hidden_run_paused = false;
                let current_global_elapsed = self.bar.elapsed();
                self.bar.set_elapsed(event.elapsed);

                if let Some(running_tests) = &mut self.running_tests {
                    let delta = current_global_elapsed.saturating_sub(event.elapsed);
                    for running_test in running_tests {
                        running_test.paused_for += delta;
                    }
                }
            }
            TestEventKind::RunBeginCancel {
                current_stats,
                running,
                ..
            }
            | TestEventKind::RunBeginKill {
                current_stats,
                running,
                ..
            } => {
                self.running = *running;
                self.stats = *current_stats;
                self.bar.set_prefix(progress_bar_cancel_prefix(
                    current_stats.cancel_reason,
                    styles,
                ));

                // Once the run is cancelled, units waiting out a retry delay
                // exit without sending a TestFinished event, and waiting tests
                // never start. Drop their rows now, since nothing else will.
                if let Some(running_tests) = &mut self.running_tests {
                    running_tests.retain(|rt| {
                        !matches!(
                            rt.status,
                            RunningTestStatus::Delay(_) | RunningTestStatus::Waiting
                        )
                    });
                }
            }
            _ => {}
        }

        let after_should_hide = self.should_hide();

        match (before_should_hide, after_should_hide) {
            (false, true) => self.bar.set_draw_target(Self::hidden_target()),
            (true, false) => self.bar.set_draw_target(Self::stderr_target()),
            _ => {}
        }
    }

    fn remove_test(&mut self, test_instance: &TestInstanceId) {
        if let Some(running_tests) = &mut self.running_tests {
            running_tests.remove(
                running_tests
                    .iter()
                    .position(|rt| rt.is(test_instance))
                    .expect("finished test to have started"),
            );
        }
    }

    pub(super) fn write_buf(&mut self, buf: &str) {
        self.buffer.push_str(buf);
    }

    #[inline]
    pub(super) fn finish_and_clear(&self) {
        self.print_and_force_redraw();
        self.bar.finish_and_clear();
    }

    fn stderr_target() -> ProgressDrawTarget {
        ProgressDrawTarget::stderr_with_hz(PROGRESS_REFRESH_RATE_HZ)
    }

    fn hidden_target() -> ProgressDrawTarget {
        ProgressDrawTarget::hidden()
    }

    fn should_hide(&self) -> bool {
        self.hidden_no_capture || self.hidden_run_paused || self.hidden_info_response
    }
}

/// Adds a row for a test. Rows of tests that wait to start go after the
/// others, so that the tests that run are shown first.
fn add_row(rows: &mut Vec<RunningTest>, row: RunningTest) {
    let index = match row.status {
        RunningTestStatus::Waiting => rows.len(),
        RunningTestStatus::Running
        | RunningTestStatus::Slow
        | RunningTestStatus::Delay(_)
        | RunningTestStatus::Retry => rows
            .iter()
            .position(|rt| matches!(rt.status, RunningTestStatus::Waiting))
            .unwrap_or(rows.len()),
    };
    rows.insert(index, row);
}

pub(super) fn terminal_progress_value(event: &TestEvent<'_>) -> TermProgress {
    match &event.kind {
        TestEventKind::RunStarted { .. }
        | TestEventKind::StressSubRunStarted { .. }
        | TestEventKind::StressSubRunFinished { .. }
        | TestEventKind::SetupScriptStarted { .. }
        | TestEventKind::SetupScriptSlow { .. }
        | TestEventKind::SetupScriptFinished { .. } => TermProgress::none(),
        TestEventKind::TestStarted { current_stats, .. }
        | TestEventKind::TestFinished { current_stats, .. } => {
            if current_stats.has_failures() || current_stats.cancel_reason.is_some() {
                term_progress_errored(current_stats)
            } else {
                term_progress_running(current_stats)
            }
        }
        TestEventKind::TestSlow { .. }
        | TestEventKind::TestAttemptFailedWillRetry { .. }
        | TestEventKind::TestRetryStarted { .. }
        | TestEventKind::TestSkipped { .. }
        | TestEventKind::InfoStarted { .. }
        | TestEventKind::InfoResponse { .. }
        | TestEventKind::InfoFinished { .. }
        | TestEventKind::InputEnter { .. }
        | TestEventKind::TestWaiting { .. }
        | TestEventKind::SchedulingUpdated { .. }
        | TestEventKind::SchedulingFinished { .. } => TermProgress::none(),
        TestEventKind::RunBeginCancel { current_stats, .. }
        | TestEventKind::RunBeginKill { current_stats, .. } => term_progress_errored(current_stats),
        TestEventKind::RunPaused { .. }
        | TestEventKind::RunContinued { .. }
        | TestEventKind::RunFinished { .. } => {
            // Reset the terminal state to nothing, since nextest is giving up
            // control of the terminal at this point. (We don't use the paused
            // terminal state here because the user might run other programs
            // with their own progress bars while nextest is paused.)
            TermProgress::remove()
        }
    }
}

fn term_progress_running(current_stats: &RunStats) -> TermProgress {
    let percent = term_progress_percent(
        current_stats.finished_count,
        current_stats.initial_run_count,
    );
    TermProgress::start().percent(percent)
}

fn term_progress_errored(current_stats: &RunStats) -> TermProgress {
    let percent = term_progress_percent(
        current_stats.finished_count,
        current_stats.initial_run_count,
    );
    TermProgress::error().percent(percent)
}

/// Returns a summary of current progress.
pub(super) fn progress_str(
    elapsed: Duration,
    current_stats: &RunStats,
    running: usize,
    scheduling: Option<&SchedulingProgress>,
    styles: &Styles,
) -> String {
    // First, show the prefix.
    let mut s = progress_bar_prefix(current_stats, current_stats.cancel_reason, styles);

    // Then, the time elapsed, test counts, and message.
    swrite!(
        s,
        " {}{}/{}: {}",
        DisplayBracketedHhMmSs(elapsed),
        current_stats.finished_count,
        current_stats.initial_run_count,
        progress_bar_msg(current_stats, running, scheduling, styles)
    );

    s
}

pub(super) fn write_summary_str(run_stats: &RunStats, styles: &Styles, out: &mut String) {
    // Written in this style to ensure new fields are accounted for.
    let &RunStats {
        initial_run_count: _,
        finished_count: _,
        setup_scripts_initial_count: _,
        setup_scripts_finished_count: _,
        setup_scripts_passed: _,
        setup_scripts_failed: _,
        setup_scripts_exec_failed: _,
        setup_scripts_timed_out: _,
        passed,
        passed_slow,
        passed_timed_out: _,
        flaky,
        failed,
        failed_slow: _,
        failed_timed_out,
        leaky,
        leaky_failed,
        exec_failed,
        skipped,
        cancel_reason: _,
    } = run_stats;

    swrite!(
        out,
        "{} {}",
        passed.style(styles.count),
        "passed".style(styles.pass)
    );

    if passed_slow > 0 || flaky > 0 || leaky > 0 {
        let mut text = Vec::with_capacity(3);
        if passed_slow > 0 {
            text.push(format!(
                "{} {}",
                passed_slow.style(styles.count),
                "slow".style(styles.skip),
            ));
        }
        if flaky > 0 {
            text.push(format!(
                "{} {}",
                flaky.style(styles.count),
                "flaky".style(styles.skip),
            ));
        }
        if leaky > 0 {
            text.push(format!(
                "{} {}",
                leaky.style(styles.count),
                "leaky".style(styles.skip),
            ));
        }
        swrite!(out, " ({})", text.join(", "));
    }
    swrite!(out, ", ");

    if failed > 0 {
        swrite!(
            out,
            "{} {}",
            failed.style(styles.count),
            "failed".style(styles.fail),
        );
        if leaky_failed > 0 {
            swrite!(
                out,
                " ({} due to being {})",
                leaky_failed.style(styles.count),
                "leaky".style(styles.fail),
            );
        }
        swrite!(out, ", ");
    }

    if exec_failed > 0 {
        swrite!(
            out,
            "{} {}, ",
            exec_failed.style(styles.count),
            "exec failed".style(styles.fail),
        );
    }

    if failed_timed_out > 0 {
        swrite!(
            out,
            "{} {}, ",
            failed_timed_out.style(styles.count),
            "timed out".style(styles.fail),
        );
    }

    swrite!(
        out,
        "{} {}",
        skipped.style(styles.count),
        "skipped".style(styles.skip),
    );
}

fn progress_bar_cancel_prefix(reason: Option<CancelReason>, styles: &Styles) -> String {
    let status = match reason {
        Some(CancelReason::SetupScriptFailure)
        | Some(CancelReason::TestFailure)
        | Some(CancelReason::ReportError)
        | Some(CancelReason::LoadAwareSchedulingFailure)
        | Some(CancelReason::GlobalTimeout)
        | Some(CancelReason::TestFailureImmediate)
        | Some(CancelReason::Signal)
        | Some(CancelReason::Interrupt)
        | None => "Cancelling",
        Some(CancelReason::SecondSignal) => "Killing",
    };
    format!("{:>12}", status.style(styles.fail))
}

fn progress_bar_prefix(
    run_stats: &RunStats,
    cancel_reason: Option<CancelReason>,
    styles: &Styles,
) -> String {
    if let Some(reason) = cancel_reason {
        return progress_bar_cancel_prefix(Some(reason), styles);
    }

    let style = if run_stats.has_failures() {
        styles.fail
    } else {
        styles.pass
    };

    format!("{:>12}", "Running".style(style))
}

/// Returns the message shown next to the progress bar.
pub(super) fn progress_bar_msg(
    current_stats: &RunStats,
    running: usize,
    scheduling: Option<&SchedulingProgress>,
    styles: &Styles,
) -> String {
    let mut s = format!("{} running, ", running.style(styles.count));
    if let Some(scheduling) = scheduling {
        swrite!(s, "{} waiting, ", scheduling.waiting.style(styles.count));
    }
    write_summary_str(current_stats, styles, &mut s);
    if let Some(scheduling) = scheduling {
        write_scheduling_str(&scheduling.snapshot, styles, &mut s);
    }
    s
}

/// Writes the run's share of the machine, and why the capacity is held back
/// if it is.
fn write_scheduling_str(snapshot: &SchedulingSnapshot, styles: &Styles, out: &mut String) {
    if snapshot.runs > 0 {
        swrite!(
            out,
            "; share {}/{} across {} {}",
            snapshot.share.style(styles.count),
            snapshot.capacity.style(styles.count),
            snapshot.runs.style(styles.count),
            plural::runs_str(snapshot.runs),
        );
        if let Some(hold_back) = snapshot.hold_back {
            swrite!(out, " [{}]", hold_back_str(hold_back).style(styles.skip));
        }
    }
}

/// Describes why the capacity of load-aware scheduling is held back.
fn hold_back_str(hold_back: HoldBack) -> &'static str {
    match hold_back {
        HoldBack::CpuSaturated => "cpu saturated",
        HoldBack::MemoryPressure => "memory pressure",
        HoldBack::Other => "unknown reason",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        config::elements::{FlakyResult, JunitFlakyFailStatus},
        output_spec::LiveSpec,
        reporter::{TestOutputDisplay, test_helpers::global_slot_assignment},
        runner::HoldBack,
        test_output::{ChildExecutionOutput, ChildOutput, ChildSplitOutput},
        time::local_now,
    };
    use bytes::Bytes;

    #[test]
    fn terminal_progress_value_escape_codes() {
        let binary_id = RustBinaryId::new("test-binary");
        let test_name = TestCaseName::new("test_name");

        let normal = TestEvent {
            timestamp: local_now(),
            elapsed: Duration::ZERO,
            kind: TestEventKind::TestStarted {
                stress_index: None,
                test_instance: TestInstanceId {
                    binary_id: &binary_id,
                    test_name: &test_name,
                },
                slot_assignment: global_slot_assignment(0),
                current_stats: RunStats {
                    initial_run_count: 10,
                    finished_count: 3,
                    ..RunStats::default()
                },
                running: 1,
                command_line: vec![],
            },
        };
        assert_eq!(
            terminal_progress_value(&normal).to_string(),
            "\x1b]9;4;1;30\x1b\\"
        );

        let failing = TestEvent {
            timestamp: local_now(),
            elapsed: Duration::ZERO,
            kind: TestEventKind::TestStarted {
                stress_index: None,
                test_instance: TestInstanceId {
                    binary_id: &binary_id,
                    test_name: &test_name,
                },
                slot_assignment: global_slot_assignment(0),
                current_stats: RunStats {
                    initial_run_count: 10,
                    finished_count: 3,
                    failed: 1,
                    ..RunStats::default()
                },
                running: 1,
                command_line: vec![],
            },
        };
        assert_eq!(
            terminal_progress_value(&failing).to_string(),
            "\x1b]9;4;2;30\x1b\\"
        );

        let cancelling = TestEvent {
            timestamp: local_now(),
            elapsed: Duration::ZERO,
            kind: TestEventKind::RunBeginCancel {
                setup_scripts_running: 0,
                current_stats: RunStats {
                    initial_run_count: 4,
                    finished_count: 1,
                    cancel_reason: Some(CancelReason::Signal),
                    ..RunStats::default()
                },
                running: 3,
            },
        };
        assert_eq!(
            terminal_progress_value(&cancelling).to_string(),
            "\x1b]9;4;2;25\x1b\\"
        );

        let paused = TestEvent {
            timestamp: local_now(),
            elapsed: Duration::ZERO,
            kind: TestEventKind::RunPaused {
                setup_scripts_running: 0,
                running: 2,
            },
        };
        assert_eq!(
            terminal_progress_value(&paused).to_string(),
            "\x1b]9;4;0;\x1b\\"
        );
    }

    #[test]
    fn test_progress_bar_prefix() {
        let mut styles = Styles::default();
        styles.colorize();

        for (name, stats) in run_stats_test_failure_examples() {
            let prefix = progress_bar_prefix(&stats, Some(CancelReason::TestFailure), &styles);
            assert_eq!(
                prefix,
                "  Cancelling".style(styles.fail).to_string(),
                "{name} matches"
            );
        }
        for (name, stats) in run_stats_setup_script_failure_examples() {
            let prefix =
                progress_bar_prefix(&stats, Some(CancelReason::SetupScriptFailure), &styles);
            assert_eq!(
                prefix,
                "  Cancelling".style(styles.fail).to_string(),
                "{name} matches"
            );
        }

        let prefix = progress_bar_prefix(&RunStats::default(), Some(CancelReason::Signal), &styles);
        assert_eq!(prefix, "  Cancelling".style(styles.fail).to_string());

        let prefix = progress_bar_prefix(&RunStats::default(), None, &styles);
        assert_eq!(prefix, "     Running".style(styles.pass).to_string());

        for (name, stats) in run_stats_test_failure_examples() {
            let prefix = progress_bar_prefix(&stats, None, &styles);
            assert_eq!(
                prefix,
                "     Running".style(styles.fail).to_string(),
                "{name} matches"
            );
        }
        for (name, stats) in run_stats_setup_script_failure_examples() {
            let prefix = progress_bar_prefix(&stats, None, &styles);
            assert_eq!(
                prefix,
                "     Running".style(styles.fail).to_string(),
                "{name} matches"
            );
        }
    }

    #[test]
    fn progress_str_snapshots() {
        let mut styles = Styles::default();
        styles.colorize();

        // This elapsed time is arbitrary but reasonably large.
        let elapsed = Duration::from_secs(123456);
        let running = 10;

        for (name, stats) in run_stats_test_failure_examples() {
            let s = progress_str(elapsed, &stats, running, None, &styles);
            insta::assert_snapshot!(format!("{name}_with_cancel_reason"), s);

            let mut stats = stats;
            stats.cancel_reason = None;
            let s = progress_str(elapsed, &stats, running, None, &styles);
            insta::assert_snapshot!(format!("{name}_without_cancel_reason"), s);
        }

        for (name, stats) in run_stats_setup_script_failure_examples() {
            let s = progress_str(elapsed, &stats, running, None, &styles);
            insta::assert_snapshot!(format!("{name}_with_cancel_reason"), s);

            let mut stats = stats;
            stats.cancel_reason = None;
            let s = progress_str(elapsed, &stats, running, None, &styles);
            insta::assert_snapshot!(format!("{name}_without_cancel_reason"), s);
        }
    }

    #[test]
    fn running_test_snapshots() {
        let styles = Styles::default();
        let now = Instant::now();

        for (name, running_test) in running_test_examples(now) {
            let msg = running_test.message(now, 80, &styles);
            insta::assert_snapshot!(name, msg);
        }
    }

    #[test]
    fn running_test_message_multi_hour() {
        let styles = Styles::default();
        let start_time = Instant::now();
        let now = start_time + Duration::from_secs(5 * 3600 + 13 * 60 + 30);

        let running_test = RunningTest {
            binary_id: RustBinaryId::new("my-binary"),
            test_name: TestCaseName::new("test::my_test"),
            status: RunningTestStatus::Running,
            start_time,
            paused_for: Duration::ZERO,
        };
        let msg = running_test.message(now, 80, &styles);
        insta::assert_snapshot!(msg, @"             [ 05:13:30] my-binary test::my_test");
    }

    fn running_test_examples(now: Instant) -> Vec<(&'static str, RunningTest)> {
        let binary_id = RustBinaryId::new("my-binary");
        let test_name = TestCaseName::new("test::my_test");
        let start_time = now - Duration::from_secs(125); // 2 minutes 5 seconds ago

        vec![
            (
                "running_status",
                RunningTest {
                    binary_id: binary_id.clone(),
                    test_name: test_name.clone(),
                    status: RunningTestStatus::Running,
                    start_time,
                    paused_for: Duration::ZERO,
                },
            ),
            (
                "slow_status",
                RunningTest {
                    binary_id: binary_id.clone(),
                    test_name: test_name.clone(),
                    status: RunningTestStatus::Slow,
                    start_time,
                    paused_for: Duration::ZERO,
                },
            ),
            (
                "delay_status",
                RunningTest {
                    binary_id: binary_id.clone(),
                    test_name: test_name.clone(),
                    status: RunningTestStatus::Delay(Duration::from_secs(130)),
                    start_time,
                    paused_for: Duration::ZERO,
                },
            ),
            (
                "delay_status_underflow",
                RunningTest {
                    binary_id: binary_id.clone(),
                    test_name: test_name.clone(),
                    status: RunningTestStatus::Delay(Duration::from_secs(124)),
                    start_time,
                    paused_for: Duration::ZERO,
                },
            ),
            (
                "waiting_status",
                RunningTest {
                    binary_id: binary_id.clone(),
                    test_name: test_name.clone(),
                    status: RunningTestStatus::Waiting,
                    start_time,
                    paused_for: Duration::ZERO,
                },
            ),
            (
                "retry_status",
                RunningTest {
                    binary_id: binary_id.clone(),
                    test_name: test_name.clone(),
                    status: RunningTestStatus::Retry,
                    start_time,
                    paused_for: Duration::ZERO,
                },
            ),
            (
                "with_paused_duration",
                RunningTest {
                    binary_id: binary_id.clone(),
                    test_name: test_name.clone(),
                    status: RunningTestStatus::Running,
                    start_time,
                    paused_for: Duration::from_secs(30),
                },
            ),
        ]
    }

    #[test]
    fn scheduling_progress_bar_msg_snapshots() {
        let mut styles = Styles::default();
        styles.colorize();
        let stats = RunStats {
            initial_run_count: 20,
            finished_count: 5,
            passed: 5,
            ..RunStats::default()
        };
        let synced = SchedulingSnapshot {
            share: 4,
            capacity: 14,
            runs: 3,
            ..SchedulingSnapshot::default()
        };

        for (name, snapshot) in [
            ("not_synced", SchedulingSnapshot::default()),
            ("synced", synced.clone()),
            (
                "cpu_saturated",
                SchedulingSnapshot {
                    hold_back: Some(HoldBack::CpuSaturated),
                    ..synced.clone()
                },
            ),
        ] {
            let progress = SchedulingProgress {
                timeout_excluded: Default::default(),
                timeout_stalled: false,
                waiting: 2,
                snapshot,
            };
            let msg = progress_bar_msg(&stats, 3, Some(&progress), &styles);
            insta::assert_snapshot!(format!("scheduling_{name}"), msg);
        }
    }

    #[test]
    fn update_progress_bar_tracks_waiting_tests() {
        let styles = Styles::default();
        let binary_id = RustBinaryId::new("test-binary");
        let names = [TestCaseName::new("first"), TestCaseName::new("second")];
        let [first, second] = names.each_ref().map(|test_name| TestInstanceId {
            binary_id: &binary_id,
            test_name,
        });
        // Show one row, so that the others are summarized.
        let mut state = ProgressBarState::new(
            NextestRunMode::Test,
            10,
            "=> ",
            MaxProgressRunning::Count(1),
        );
        let event = |kind| TestEvent {
            timestamp: local_now(),
            elapsed: Duration::ZERO,
            kind,
        };
        let rows = |state: &ProgressBarState| -> Vec<String> {
            state
                .running_tests
                .as_ref()
                .expect("running tests are displayed")
                .iter()
                .map(|rt| format!("{} {:?}", rt.test_name, rt.status))
                .collect()
        };

        for test_instance in [first, second] {
            state.update_progress_bar(
                &event(TestEventKind::TestWaiting {
                    stress_index: None,
                    test_instance,
                    running: 0,
                }),
                &styles,
            );
        }
        state.update_progress_bar(
            &event(TestEventKind::SchedulingUpdated {
                progress: SchedulingProgress {
                    timeout_excluded: Default::default(),
                    timeout_stalled: false,
                    waiting: 2,
                    snapshot: SchedulingSnapshot::default(),
                },
            }),
            &styles,
        );
        assert_eq!(rows(&state), ["first Waiting", "second Waiting"]);
        insta::assert_snapshot!(
            state.progress_bar_msg(&styles),
            @"0 running, 2 waiting, 0 passed, 0 skipped"
        );

        state.update_progress_bar(
            &event(TestEventKind::TestStarted {
                stress_index: None,
                test_instance: first,
                slot_assignment: global_slot_assignment(0),
                current_stats: RunStats::default(),
                running: 1,
                command_line: vec![],
            }),
            &styles,
        );
        assert_eq!(
            rows(&state),
            ["first Running", "second Waiting"],
            "a test that starts replaces its waiting row, and is shown first"
        );
        state.update_message(&styles);
        let message = state.bar.message();
        assert!(
            message.contains("... and 1 more test waiting"),
            "waiting tests beyond the shown rows are not counted as running: {message:?}",
        );

        state.update_progress_bar(
            &event(TestEventKind::RunBeginCancel {
                setup_scripts_running: 0,
                current_stats: RunStats {
                    cancel_reason: Some(CancelReason::Signal),
                    ..RunStats::default()
                },
                running: 1,
            }),
            &styles,
        );
        assert_eq!(
            rows(&state),
            ["first Running"],
            "a cancelled run starts no waiting test"
        );
    }

    #[test]
    fn update_progress_bar_shows_retries_that_wait() {
        let styles = Styles::default();
        let binary_id = RustBinaryId::new("test-binary");
        let test_name = TestCaseName::new("flaky");
        let test_instance = TestInstanceId {
            binary_id: &binary_id,
            test_name: &test_name,
        };
        let mut state = ProgressBarState::new(
            NextestRunMode::Test,
            10,
            "=> ",
            MaxProgressRunning::Infinite,
        );
        let mut update = |kind| {
            state.update_progress_bar(
                &TestEvent {
                    timestamp: local_now(),
                    elapsed: Duration::ZERO,
                    kind,
                },
                &styles,
            );
            let rows: Vec<String> = state
                .running_tests
                .as_ref()
                .expect("running tests are displayed")
                .iter()
                .map(|rt| format!("{} {:?}", rt.test_name, rt.status))
                .collect();
            (rows, state.progress_bar_msg(&styles))
        };
        let scheduling_updated = |waiting| TestEventKind::SchedulingUpdated {
            progress: SchedulingProgress {
                timeout_excluded: Default::default(),
                timeout_stalled: false,
                waiting,
                snapshot: SchedulingSnapshot::default(),
            },
        };

        update(scheduling_updated(0));
        update(TestEventKind::TestStarted {
            stress_index: None,
            test_instance,
            slot_assignment: global_slot_assignment(0),
            current_stats: RunStats::default(),
            running: 1,
            command_line: vec![],
        });
        let (rows, _) = update(TestEventKind::TestAttemptFailedWillRetry {
            stress_index: None,
            test_instance,
            failure_output: TestOutputDisplay::Never,
            run_status: ExecuteStatus {
                retry_data: RetryData {
                    attempt: 1,
                    total_attempts: 2,
                },
                output: make_test_output(),
                result: ExecutionResultDescription::Fail {
                    failure: FailureDescription::ExitCode { code: 1 },
                    leaked: false,
                },
                start_time: local_now(),
                time_taken: Duration::from_secs(1),
                is_slow: false,
                delay_before_start: Duration::ZERO,
                error_summary: None,
                output_error_slice: None,
            },
            delay_before_next_attempt: Duration::from_secs(1),
            running: 1,
        });
        assert_eq!(rows, ["flaky Delay(1s)"]);

        update(TestEventKind::TestWaiting {
            stress_index: None,
            test_instance,
            running: 0,
        });
        assert_eq!(
            update(scheduling_updated(1)),
            (
                vec!["flaky Waiting".to_owned()],
                "0 running, 1 waiting, 0 passed, 0 skipped".to_owned()
            ),
            "a retry that waits to be admitted again replaces its delay row, \
             and counts as waiting",
        );

        update(TestEventKind::TestRetryStarted {
            stress_index: None,
            test_instance,
            slot_assignment: global_slot_assignment(0),
            retry_data: RetryData {
                attempt: 2,
                total_attempts: 2,
            },
            running: 1,
            command_line: vec![],
        });
        assert_eq!(
            update(scheduling_updated(0)),
            (
                vec!["flaky Retry".to_owned()],
                "1 running, 0 waiting, 0 passed, 0 skipped".to_owned()
            ),
            "the retry runs once it is admitted",
        );
    }

    fn run_stats_test_failure_examples() -> Vec<(&'static str, RunStats)> {
        vec![
            (
                "one_failed",
                RunStats {
                    initial_run_count: 20,
                    finished_count: 1,
                    failed: 1,
                    cancel_reason: Some(CancelReason::TestFailure),
                    ..RunStats::default()
                },
            ),
            (
                "one_failed_one_passed",
                RunStats {
                    initial_run_count: 20,
                    finished_count: 2,
                    failed: 1,
                    passed: 1,
                    cancel_reason: Some(CancelReason::TestFailure),
                    ..RunStats::default()
                },
            ),
            (
                "one_exec_failed",
                RunStats {
                    initial_run_count: 20,
                    finished_count: 10,
                    exec_failed: 1,
                    cancel_reason: Some(CancelReason::TestFailure),
                    ..RunStats::default()
                },
            ),
            (
                "one_timed_out",
                RunStats {
                    initial_run_count: 20,
                    finished_count: 10,
                    failed_timed_out: 1,
                    cancel_reason: Some(CancelReason::TestFailure),
                    ..RunStats::default()
                },
            ),
        ]
    }

    fn run_stats_setup_script_failure_examples() -> Vec<(&'static str, RunStats)> {
        vec![
            (
                "one_setup_script_failed",
                RunStats {
                    initial_run_count: 30,
                    setup_scripts_failed: 1,
                    cancel_reason: Some(CancelReason::SetupScriptFailure),
                    ..RunStats::default()
                },
            ),
            (
                "one_setup_script_exec_failed",
                RunStats {
                    initial_run_count: 35,
                    setup_scripts_exec_failed: 1,
                    cancel_reason: Some(CancelReason::SetupScriptFailure),
                    ..RunStats::default()
                },
            ),
            (
                "one_setup_script_timed_out",
                RunStats {
                    initial_run_count: 40,
                    setup_scripts_timed_out: 1,
                    cancel_reason: Some(CancelReason::SetupScriptFailure),
                    ..RunStats::default()
                },
            ),
        ]
    }

    /// Test that `update_progress_bar` correctly updates `self.stats` when
    /// processing `TestStarted` and `TestFinished` events.
    ///
    /// This test verifies both:
    ///
    /// 1. State: `self.stats` equals the event's `current_stats` after processing.
    /// 2. Output: `state.progress_bar_msg()` reflects the updated stats.
    #[test]
    fn update_progress_bar_updates_stats() {
        let styles = Styles::default();
        let binary_id = RustBinaryId::new("test-binary");
        let test_name = TestCaseName::new("test_name");

        // Create ProgressBarState with initial (default) stats.
        let mut state = ProgressBarState::new(
            NextestRunMode::Test,
            10,
            "=> ",
            MaxProgressRunning::default(),
        );

        // Verify the initial state.
        assert_eq!(state.stats, RunStats::default());
        assert_eq!(state.running, 0);

        // Create a TestStarted event.
        let started_stats = RunStats {
            initial_run_count: 10,
            passed: 5,
            ..RunStats::default()
        };
        let started_event = TestEvent {
            timestamp: local_now(),
            elapsed: Duration::ZERO,
            kind: TestEventKind::TestStarted {
                stress_index: None,
                test_instance: TestInstanceId {
                    binary_id: &binary_id,
                    test_name: &test_name,
                },
                slot_assignment: global_slot_assignment(0),
                current_stats: started_stats,
                running: 3,
                command_line: vec![],
            },
        };

        state.update_progress_bar(&started_event, &styles);

        // Verify the state was updated.
        assert_eq!(
            state.stats, started_stats,
            "stats should be updated on TestStarted"
        );
        assert_eq!(state.running, 3, "running should be updated on TestStarted");

        // Verify that the output reflects the updated stats.
        let msg = state.progress_bar_msg(&styles);
        insta::assert_snapshot!(msg, @"3 running, 5 passed, 0 skipped");

        // Create a TestFinished event with different stats.
        let finished_stats = RunStats {
            initial_run_count: 10,
            finished_count: 1,
            passed: 8,
            ..RunStats::default()
        };
        let finished_event = TestEvent {
            timestamp: local_now(),
            elapsed: Duration::ZERO,
            kind: TestEventKind::TestFinished {
                stress_index: None,
                test_instance: TestInstanceId {
                    binary_id: &binary_id,
                    test_name: &test_name,
                },
                success_output: TestOutputDisplay::Never,
                failure_output: TestOutputDisplay::Never,
                junit_store_success_output: false,
                junit_store_failure_output: false,
                junit_flaky_fail_status: JunitFlakyFailStatus::default(),
                run_statuses: ExecutionStatuses::new(
                    vec![ExecuteStatus {
                        retry_data: RetryData {
                            attempt: 1,
                            total_attempts: 1,
                        },
                        output: make_test_output(),
                        result: ExecutionResultDescription::Pass,
                        start_time: local_now(),
                        time_taken: Duration::from_secs(1),
                        is_slow: false,
                        delay_before_start: Duration::ZERO,
                        error_summary: None,
                        output_error_slice: None,
                    }],
                    FlakyResult::default(),
                ),
                current_stats: finished_stats,
                running: 2,
            },
        };

        state.update_progress_bar(&finished_event, &styles);

        // Verify the state was updated.
        assert_eq!(
            state.stats, finished_stats,
            "stats should be updated on TestFinished"
        );
        assert_eq!(
            state.running, 2,
            "running should be updated on TestFinished"
        );

        // Verify that the output reflects the updated stats.
        let msg = state.progress_bar_msg(&styles);
        insta::assert_snapshot!(msg, @"2 running, 8 passed, 0 skipped");

        // Create a RunBeginCancel event.
        let cancel_stats = RunStats {
            initial_run_count: 10,
            finished_count: 3,
            passed: 2,
            failed: 1,
            cancel_reason: Some(CancelReason::TestFailure),
            ..RunStats::default()
        };
        let cancel_event = TestEvent {
            timestamp: local_now(),
            elapsed: Duration::ZERO,
            kind: TestEventKind::RunBeginCancel {
                setup_scripts_running: 0,
                current_stats: cancel_stats,
                running: 4,
            },
        };

        state.update_progress_bar(&cancel_event, &styles);

        // Verify the state was updated.
        assert_eq!(
            state.stats, cancel_stats,
            "stats should be updated on RunBeginCancel"
        );
        assert_eq!(
            state.running, 4,
            "running should be updated on RunBeginCancel"
        );

        // Verify that the output reflects the updated stats.
        let msg = state.progress_bar_msg(&styles);
        insta::assert_snapshot!(msg, @"4 running, 2 passed, 1 failed, 0 skipped");

        // Create a RunBeginKill event with different stats.
        let kill_stats = RunStats {
            initial_run_count: 10,
            finished_count: 5,
            passed: 3,
            failed: 2,
            cancel_reason: Some(CancelReason::Signal),
            ..RunStats::default()
        };
        let kill_event = TestEvent {
            timestamp: local_now(),
            elapsed: Duration::ZERO,
            kind: TestEventKind::RunBeginKill {
                setup_scripts_running: 0,
                current_stats: kill_stats,
                running: 2,
            },
        };

        state.update_progress_bar(&kill_event, &styles);

        // Verify the state was updated.
        assert_eq!(
            state.stats, kill_stats,
            "stats should be updated on RunBeginKill"
        );
        assert_eq!(
            state.running, 2,
            "running should be updated on RunBeginKill"
        );

        // Verify that the output reflects the updated stats.
        let msg = state.progress_bar_msg(&styles);
        insta::assert_snapshot!(msg, @"2 running, 3 passed, 2 failed, 0 skipped");
    }

    fn attempt_failed_will_retry_event<'a>(test_instance: TestInstanceId<'a>) -> TestEvent<'a> {
        TestEvent {
            timestamp: local_now(),
            elapsed: Duration::ZERO,
            kind: TestEventKind::TestAttemptFailedWillRetry {
                stress_index: None,
                test_instance,
                run_status: ExecuteStatus {
                    retry_data: RetryData {
                        attempt: 1,
                        total_attempts: 2,
                    },
                    output: make_test_output(),
                    result: ExecutionResultDescription::Fail {
                        failure: FailureDescription::ExitCode { code: 1 },
                        leaked: false,
                    },
                    start_time: local_now(),
                    time_taken: Duration::from_secs(1),
                    is_slow: false,
                    delay_before_start: Duration::ZERO,
                    error_summary: None,
                    output_error_slice: None,
                },
                delay_before_next_attempt: Duration::from_secs(30),
                failure_output: TestOutputDisplay::Never,
                running: 1,
            },
        }
    }

    fn run_begin_cancel_event<'a>(reason: CancelReason) -> TestEvent<'a> {
        TestEvent {
            timestamp: local_now(),
            elapsed: Duration::ZERO,
            kind: TestEventKind::RunBeginCancel {
                setup_scripts_running: 0,
                current_stats: RunStats {
                    initial_run_count: 1,
                    cancel_reason: Some(reason),
                    ..RunStats::default()
                },
                running: 1,
            },
        }
    }

    fn started_event<'a>(test_instance: TestInstanceId<'a>) -> TestEvent<'a> {
        TestEvent {
            timestamp: local_now(),
            elapsed: Duration::ZERO,
            kind: TestEventKind::TestStarted {
                stress_index: None,
                test_instance,
                slot_assignment: global_slot_assignment(0),
                current_stats: RunStats {
                    initial_run_count: 1,
                    ..RunStats::default()
                },
                running: 1,
                command_line: vec![],
            },
        }
    }

    /// A unit that is cancelled during a retry delay exits without a
    /// TestFinished event, so its DELAY row must be dropped on cancellation.
    #[test]
    fn cancel_during_retry_delay_removes_delay_row() {
        let styles = Styles::default();
        let binary_id = RustBinaryId::new("test-binary");
        let test_name = TestCaseName::new("test_name");
        let id = TestInstanceId {
            binary_id: &binary_id,
            test_name: &test_name,
        };

        let mut state = ProgressBarState::new(
            NextestRunMode::Test,
            1,
            "=> ",
            MaxProgressRunning::default(),
        );

        state.update_progress_bar(&started_event(id), &styles);
        state.update_progress_bar(&attempt_failed_will_retry_event(id), &styles);
        let rows = state.running_tests.as_ref().unwrap();
        assert!(
            matches!(rows.as_slice(), [rt] if matches!(rt.status, RunningTestStatus::Delay(_))),
            "a delay row is shown before cancellation: {rows:?}"
        );

        state.update_progress_bar(&run_begin_cancel_event(CancelReason::Signal), &styles);
        assert!(
            state.running_tests.as_ref().unwrap().is_empty(),
            "the delay row is removed on cancellation"
        );
    }

    /// An attempt that fails after the run was cancelled must not leave a
    /// DELAY row behind either.
    #[test]
    fn retry_after_cancel_does_not_add_delay_row() {
        let styles = Styles::default();
        let binary_id = RustBinaryId::new("test-binary");
        let test_name = TestCaseName::new("test_name");
        let id = TestInstanceId {
            binary_id: &binary_id,
            test_name: &test_name,
        };

        let mut state = ProgressBarState::new(
            NextestRunMode::Test,
            1,
            "=> ",
            MaxProgressRunning::default(),
        );

        state.update_progress_bar(&started_event(id), &styles);
        state.update_progress_bar(&run_begin_cancel_event(CancelReason::Signal), &styles);
        state.update_progress_bar(&attempt_failed_will_retry_event(id), &styles);
        assert!(
            state.running_tests.as_ref().unwrap().is_empty(),
            "no delay row is added once the run is cancelled"
        );
    }

    // Helper to create minimal output for ExecuteStatus.
    fn make_test_output() -> ChildExecutionOutputDescription<LiveSpec> {
        ChildExecutionOutput::Output {
            result: Some(ExecutionResult::Pass),
            output: ChildOutput::Split(ChildSplitOutput {
                stdout: Some(Bytes::new().into()),
                stderr: Some(Bytes::new().into()),
            }),
            errors: None,
        }
        .into()
    }
}
