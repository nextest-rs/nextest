// Copyright (c) The nextest Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Integration tests for load-aware scheduling.

use super::{
    TempProject,
    fixtures::{save_binaries_metadata, save_cargo_metadata},
};
use camino::Utf8Path;
use camino_tempfile::Utf8TempDir;
use integration_tests::{
    env::{TestEnvInfo, set_env_vars_for_test},
    nextest_cli::{CargoNextestCli, CargoNextestOutput},
};
use nextest_metadata::NextestExitCode;
use nextest_runner::{
    runner::NEXTEST_LOAD_AWARE_SCHEDULING_DIR_ENV, user_config::UserConfigExperimental,
};
use regex::Regex;
use std::{
    fs, thread,
    time::{Duration, Instant},
};

/// A `threads-required` far above what the capacity can reach during a run,
/// regardless of the machine and its load: the capacity starts at half the
/// CPUs, and grows by at most half the CPUs every quarter second. A run's first
/// test is always admitted, so tests this heavy run one at a time, and the
/// others wait.
const HEAVY: usize = 1 << 20;

/// Returns a command that runs tests in `project` with load-aware scheduling,
/// and its ledger in `dir`.
fn scheduling_cli(
    env_info: &TestEnvInfo,
    project: &TempProject,
    dir: &Utf8Path,
) -> CargoNextestCli {
    let mut cli = CargoNextestCli::for_test(env_info);
    cli.args(["--manifest-path", project.manifest_path().as_str(), "run"])
        .env(UserConfigExperimental::LoadAwareScheduling.env_var(), "1")
        .env(NEXTEST_LOAD_AWARE_SCHEDULING_DIR_ENV, dir.as_str());
    cli
}

/// Writes a tool config for `project` that marks every test as heavy, along
/// with `extra`, and returns its argument for `--tool-config-file`.
fn heavy_tool_config(project: &TempProject, extra: &str) -> String {
    let path = project
        .workspace_root()
        .join(".config/load-aware-scheduling.toml");
    let contents = format!(
        "[[profile.default.overrides]]\n\
         filter = 'all()'\n\
         threads-required = {HEAVY}\n\
         {extra}"
    );
    fs::write(&path, contents).expect("wrote the tool config");
    format!("load-aware-scheduling:{path}")
}

/// Returns the number of tests that the final scheduling line says waited.
fn tests_waited(output: &CargoNextestOutput) -> usize {
    let re = Regex::new(r"(?m)^\s*Scheduling (\d+) tests? waited").expect("valid regex");
    let stderr = output.stderr_as_str();
    let captures = re
        .captures(&stderr)
        .unwrap_or_else(|| panic!("the run prints a scheduling summary\n{output}"));
    captures[1].parse().expect("the count is a number")
}

#[test]
fn concurrent_runs_share_the_ledger() {
    let env_info = set_env_vars_for_test();
    let dir = Utf8TempDir::new().expect("created the ledger directory");
    let project = TempProject::new(&env_info).expect("created the project");
    // Both runs reuse the build and list a single binary, so that they start
    // quickly.
    save_cargo_metadata(&project);
    save_binaries_metadata(&env_info, &project);
    let run_cli = |test: &str| {
        let mut cli = scheduling_cli(&env_info, &project, dir.path());
        cli.args([
            "--binaries-metadata",
            project.binaries_metadata_path().as_str(),
            "--cargo-metadata",
            project.cargo_metadata_path().as_str(),
            "--run-ignored",
            "all",
            "-E",
            &format!("binary(=basic) & test(={test})"),
        ]);
        cli
    };
    let ledger_dir_is_empty = || {
        dir.path()
            .read_dir_utf8()
            .expect("read the ledger directory")
            .next()
            .is_none()
    };

    let (first, second) = thread::scope(|scope| {
        // The first run runs a 4-second test, long enough for the second run
        // to start and end while the first run is in the ledger.
        let cli = run_cli("test_slow_timeout");
        let first = scope.spawn(move || cli.output());

        let deadline = Instant::now() + Duration::from_secs(60);
        while ledger_dir_is_empty() {
            assert!(Instant::now() < deadline, "the first run joins the ledger");
            thread::sleep(Duration::from_millis(50));
        }
        let second = run_cli("test_success").output();
        (first.join().expect("the run did not panic"), second)
    });

    for output in [&first, &second] {
        assert!(output.exit_status.success(), "the run passes\n{output}");
    }
    assert!(
        second.stderr_as_str().contains("; up to 2 runs"),
        "the second run shares the machine with the first\n{second}"
    );

    // Every run leaves the ledger when it ends. Leaving is best effort: the
    // second run may not get the lock while the first syncs, and its entry
    // then expires on its own. The first run, which ends last, has the ledger
    // to itself.
    let ledger = dir
        .path()
        .read_dir_utf8()
        .expect("read the ledger directory")
        .next()
        .expect("the ledger exists")
        .expect("read a directory entry");
    let ledger: serde_json::Value =
        serde_json::from_slice(&fs::read(ledger.path()).expect("read the ledger"))
            .expect("the ledger is valid JSON");
    let runs = ledger["runs"].as_object().expect("the ledger has runs");
    assert!(
        !runs.contains_key(&run_id(&first)),
        "the first run left the ledger: {runs:?}"
    );
}

/// Returns the ID of the run that produced `output`.
fn run_id(output: &CargoNextestOutput) -> String {
    let re = Regex::new(r"Nextest run ID ([0-9a-f-]+)").expect("valid regex");
    let stderr = output.stderr_as_str();
    let captures = re
        .captures(&stderr)
        .unwrap_or_else(|| panic!("the run prints its ID\n{output}"));
    captures[1].to_owned()
}

#[test]
fn cancellation_ends_waiting_tests() {
    let env_info = set_env_vars_for_test();
    let dir = Utf8TempDir::new().expect("created the ledger directory");
    let project = TempProject::new(&env_info).expect("created the project");
    // The global timeout cancels the run while one of the tests runs and the
    // others wait. It ends waiting tests the same way as Ctrl-C or fail-fast.
    let tool_config = heavy_tool_config(&project, "[profile.default]\nglobal-timeout = '1s'\n");

    let output = scheduling_cli(&env_info, &project, dir.path())
        .args([
            "--tool-config-file",
            &tool_config,
            &format!("--test-threads={}", 3 * HEAVY),
            "--run-ignored",
            "only",
            "-E",
            "test(/^test_slow_timeout/)",
        ])
        .unchecked(true)
        .output();

    assert_eq!(
        output.exit_status.code(),
        Some(NextestExitCode::TEST_RUN_FAILED),
        "the cancelled run fails\n{output}"
    );
    let stderr = output.stderr_as_str();
    let summary = Regex::new(r"Summary \[[^\]]*\] (\d+)/3 tests? run")
        .expect("valid regex")
        .captures(&stderr)
        .unwrap_or_else(|| panic!("the run prints a summary\n{output}"));
    let run: usize = summary[1].parse().expect("the count is a number");
    assert!(run <= 1, "only the admitted test ran\n{output}");
    assert!(
        tests_waited(&output) >= 2,
        "the run was cancelled while tests waited\n{output}"
    );
}

#[test]
fn waiting_counts_toward_neither_timeouts_nor_duration() {
    let env_info = set_env_vars_for_test();
    let dir = Utf8TempDir::new().expect("created the ledger directory");
    let project = TempProject::new(&env_info).expect("created the project");
    // The four tests are in flight at once, and run one at a time.
    //
    // The slow tests sleep for 4 and 1.5 seconds. Each one is terminated a
    // second after its sleep. Whichever of them runs second waits at least 1.5
    // seconds first, so it would be terminated if its wait counted.
    //
    // During each retry delay, a flaky test gives up its threads, which lets
    // the next waiting test run. The flaky test that runs first has at least
    // three delays before its last attempt, and at most the two slow tests are
    // ahead of the other flaky test.
    let tool_config = heavy_tool_config(
        &project,
        "[[profile.default.overrides]]\n\
         filter = 'test(=test_slow_timeout)'\n\
         slow-timeout = { period = '5s', terminate-after = 1 }\n\
         [[profile.default.overrides]]\n\
         filter = 'test(=test_slow_timeout_2)'\n\
         slow-timeout = { period = '2500ms', terminate-after = 1 }\n\
         [[profile.default.overrides]]\n\
         filter = 'test(/^test_flaky_mod_[46]$/)'\n\
         retries = { backoff = 'fixed', count = 5, delay = '100ms' }\n",
    );

    let output = scheduling_cli(&env_info, &project, dir.path())
        .args([
            "--tool-config-file",
            &tool_config,
            &format!("--test-threads={}", 4 * HEAVY),
            "--run-ignored",
            "all",
            "-E",
            "test(=test_slow_timeout) | test(=test_slow_timeout_2) | \
             test(=test_flaky_mod_4) | test(=test_flaky_mod_6)",
        ])
        .output();

    assert!(output.exit_status.success(), "the run passes\n{output}");
    assert!(
        tests_waited(&output) >= 1,
        "a test waited for the others\n{output}"
    );
    let stderr = output.stderr_as_str();
    assert!(
        !stderr.contains("SLOW"),
        "the wait does not count toward the slow timeout\n{output}"
    );
    for (test, sleep) in [("test_slow_timeout", 4.0), ("test_slow_timeout_2", 1.5)] {
        let re = Regex::new(&format!(r"PASS \[\s*([0-9.]+)s\] .* {test}\b")).expect("valid regex");
        let captures = re
            .captures(&stderr)
            .unwrap_or_else(|| panic!("{test} passes\n{output}"));
        let duration: f64 = captures[1].parse().expect("the duration is a number");
        assert!(
            duration < sleep + 1.0,
            "the duration of {test} does not include its wait\n{output}"
        );
    }

    let position = |pattern: &str| {
        Regex::new(pattern)
            .expect("valid regex")
            .find(&stderr)
            .unwrap_or_else(|| panic!("the output matches `{pattern}`\n{output}"))
            .start()
    };
    let first_pass = position(r"TRY 4 PASS .* test_flaky_mod_4\b")
        .min(position(r"TRY 6 PASS .* test_flaky_mod_6\b"));
    for test in ["test_flaky_mod_4", "test_flaky_mod_6"] {
        assert!(
            position(&format!(r"TRY 1 FAIL .* {test}\b")) < first_pass,
            "{test} runs before the other flaky test is done retrying\n{output}"
        );
    }
}

#[test]
fn unusable_ledger_directory_warns_once() {
    let env_info = set_env_vars_for_test();
    let temp = Utf8TempDir::new().expect("created a temporary directory");
    let project = TempProject::new(&env_info).expect("created the project");
    // A file where the ledger directory should be.
    let dir = temp.path().join("not-a-directory");
    fs::write(&dir, "").expect("wrote the file");

    let output = scheduling_cli(&env_info, &project, &dir)
        .args(["-E", "test(=test_success)"])
        .output();

    assert!(
        output.exit_status.success(),
        "the run proceeds without load-aware scheduling\n{output}"
    );
    let stderr = output.stderr_as_str();
    assert_eq!(
        stderr.matches("load-aware scheduling").count(),
        1,
        "the run warns once\n{output}"
    );
    assert!(
        !stderr.contains("Scheduling "),
        "the run has no scheduling summary\n{output}"
    );
    assert!(
        stderr
            .contains("warning: load-aware scheduling is disabled for this run: failed to access"),
        "the run warns that it cannot use the directory\n{output}"
    );
}
