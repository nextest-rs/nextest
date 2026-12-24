// Copyright (c) The nextest Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

use super::temp_project::TempProject;
use camino::{Utf8Path, Utf8PathBuf};
use fixture_data::{
    fixture_project::EXPECTED_TEST_SUITES,
    models::{
        CheckResult, ExpectedReruns, ExpectedTestResult, RunProperties, SkipReason,
        TerminalCheckResult, TestCaseFixture, TestSuiteFixture, expected_skip_reason,
    },
};
use iddqd::{IdOrdItem, IdOrdMap, id_upcast};
use integration_tests::{
    env::TestEnvInfo,
    nextest_cli::{CargoNextestCli, CargoNextestOutput, cargo_bin},
};
use nextest_metadata::{
    BinaryListSummary, BuildPlatform, RustBinaryId, RustTestSuiteStatusSummary, TestCaseName,
    TestListSummary,
};
use nextest_runner::list::{BinaryList, TestList};
use quick_junit::{FlakyOrRerun, Report};
use regex::Regex;
use std::{collections::BTreeSet, fs::File, num::NonZero, process::Command, sync::LazyLock};
use swrite::{SWrite, swriteln};

static ANSI_ESCAPE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\x1b\[[0-9;]*m").expect("compiled the ANSI escape regex"));

static UPDATE_HINT: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"update nextest with (?:\x1b\[[0-9;]*m)*cargo nextest self update(?:\x1b\[[0-9;]*m)*",
    )
    .expect("compiled the update hint regex")
});

#[track_caller]
pub fn save_cargo_metadata(p: &TempProject) {
    save_cargo_metadata_for(p, &p.manifest_path());
}

#[track_caller]
pub fn save_cargo_metadata_for(p: &TempProject, manifest_path: &Utf8Path) {
    let mut cmd = Command::new(cargo_bin());
    cmd.args([
        "metadata",
        "--format-version=1",
        "--all-features",
        "--no-deps",
        "--manifest-path",
    ]);
    cmd.arg(manifest_path);
    let output = cmd.output().expect("cargo metadata could run");

    assert_eq!(Some(0), output.status.code());
    std::fs::write(p.cargo_metadata_path(), &output.stdout).unwrap();
}

#[track_caller]
pub fn save_binaries_metadata(env_info: &TestEnvInfo, p: &TempProject) {
    let output = CargoNextestCli::for_test(env_info)
        .args([
            "--manifest-path",
            p.manifest_path().as_str(),
            "list",
            "--workspace",
            "--all-targets",
            "--message-format",
            "json",
            "--list-type",
            "binaries-only",
            "--target-dir",
            p.target_dir().as_str(),
        ])
        .output();

    std::fs::write(p.binaries_metadata_path(), output.stdout).unwrap();
}

#[track_caller]
pub fn archive_entry_paths(archive_file: &Utf8Path) -> Vec<Utf8PathBuf> {
    let file = File::open(archive_file).unwrap();
    let decoder = zstd::stream::read::Decoder::new(file).unwrap();
    let mut archive = tar::Archive::new(decoder);
    archive
        .entries()
        .unwrap()
        .map(|entry| {
            let path = entry.unwrap().path().unwrap().into_owned();
            Utf8PathBuf::try_from(path).unwrap()
        })
        .collect()
}

/// Redacts the temporary root since it is random.
///
/// Also converts `\` to `/` for Windows.
pub fn redact_temp_root(text: &str, temp_root: &Utf8Path) -> String {
    let redacted = text.replace(temp_root.as_str(), "[TEMP_DIR]");
    if cfg!(windows) {
        redacted.replace('\\', "/")
    } else {
        redacted
    }
}

/// Filters cargo and nextest noise from stderr, then calls
/// [`redact_temp_root`].
///
/// This is somewhat heuristic and might need to be tweaked as Cargo changes.
pub fn normalize_nextest_stderr(stderr: &str, temp_root: &Utf8Path) -> String {
    let filtered = stderr
        .lines()
        .filter(|line| {
            let plain = ANSI_ESCAPE.replace_all(line, "");
            !plain.contains("Blocking waiting for file lock")
                && !plain.starts_with("info: experimental features enabled")
        })
        .collect::<Vec<_>>()
        .join("\n");
    // The update hint depends on whether cargo-nextest was built with the
    // self-update feature, which differs between `-p integration-tests` and
    // whole-workspace runs.
    let normalized = UPDATE_HINT
        .replace_all(&filtered, "update nextest [UPDATE INSTRUCTIONS]")
        .replace(
            "update nextest via your package manager",
            "update nextest [UPDATE INSTRUCTIONS]",
        );
    redact_temp_root(normalized.trim_end(), temp_root)
}

/// Records a single scenario block (exit code plus normalized stderr) for a
/// snapshot.
#[track_caller]
pub fn push_scenario(
    blocks: &mut Vec<String>,
    scenario: &str,
    output: &CargoNextestOutput,
    temp_root: &Utf8Path,
) {
    let exit_code = output
        .exit_status
        .code()
        .unwrap_or_else(|| panic!("nextest exited with a code: {output}"));
    blocks.push(format!(
        "scenario: {scenario}\nexit code: {exit_code}\n{}",
        normalize_nextest_stderr(&output.stderr_as_str(), temp_root),
    ));
}

/// Checks list output against the checked-in JSON schema.
#[track_caller]
fn assert_matches_schema(schema: &str, label: &str, stdout: &[u8]) {
    let schema: serde_json::Value = serde_json::from_str(schema)
        .unwrap_or_else(|err| panic!("the {label} schema is valid JSON: {err}"));
    let validator = jsonschema::validator_for(&schema)
        .unwrap_or_else(|err| panic!("the {label} schema is a valid JSON schema: {err}"));
    let output: serde_json::Value = serde_json::from_slice(stdout)
        .unwrap_or_else(|err| panic!("the {label} output is valid JSON: {err}"));
    let mut errors = String::new();
    for error in validator.iter_errors(&output) {
        swriteln!(errors, "  - at {}: {error}", error.instance_path());
    }
    assert!(
        errors.is_empty(),
        "the {label} output should match its schema, but has these errors:\n\
         {errors}\n\
         If the list types in nextest-metadata changed, regenerate the schemas with \
         `just generate-schemas`. If the schemas are already up to date, the `JsonSchema` \
         derive on those types doesn't match how serde serializes them. Fix the derive's \
         attributes in nextest-metadata (they're behind the `schemars1` feature), then \
         regenerate.",
    );
}

#[track_caller]
pub fn check_list_full_output(stdout: &[u8], platform: Option<BuildPlatform>) {
    assert_matches_schema(TestList::SCHEMA, "test list", stdout);
    let result: TestListSummary = serde_json::from_slice(stdout).unwrap();

    let test_suites = &*EXPECTED_TEST_SUITES;
    assert_eq!(
        test_suites.len(),
        result.rust_suites.len(),
        "test suite counts match"
    );

    for test_suite in test_suites {
        match platform {
            Some(p) if test_suite.build_platform != p => continue,
            _ => {}
        }

        let entry = result.rust_suites.get(&test_suite.binary_id);
        let entry = match entry {
            Some(e) => e,
            _ => panic!("Missing binary: {}", test_suite.binary_id),
        };

        if let Some(platform) = platform {
            if entry.binary.build_platform != platform {
                // The binary should be marked as skipped.
                assert_eq!(
                    entry.status,
                    RustTestSuiteStatusSummary::SKIPPED,
                    "for {}, test suite expected to be skipped because of platform mismatch",
                    test_suite.binary_id
                );
                assert!(
                    entry.test_cases.is_empty(),
                    "skipped test binaries should have no test cases"
                );
                continue;
            }
        }

        assert_eq!(
            entry.status,
            RustTestSuiteStatusSummary::LISTED,
            "for {}, test suite expected to be listed",
            test_suite.binary_id
        );
        assert_eq!(
            test_suite.test_cases.len(),
            entry.test_cases.len(),
            "testcase lengths match for {}",
            test_suite.binary_id
        );
        for case in &test_suite.test_cases {
            let e = entry.test_cases.get(&case.name);
            let e = match e {
                Some(e) => e,
                _ => panic!(
                    "Missing test case '{}' in '{}'",
                    case.name, test_suite.binary_id
                ),
            };
            assert_eq!(case.status.is_ignored(), e.ignored);
        }
    }
}

#[track_caller]
pub fn check_list_binaries_output(stdout: &[u8]) {
    assert_matches_schema(BinaryList::SCHEMA, "binary list", stdout);
    let result: BinaryListSummary = serde_json::from_slice(stdout).unwrap();

    let test_suite = &*EXPECTED_TEST_SUITES;
    let mut expected_binary_ids = test_suite
        .iter()
        .map(|fixture| (fixture.binary_id.clone(), fixture.build_platform))
        .collect::<Vec<_>>();
    expected_binary_ids.sort_by(|(a, _), (b, _)| a.cmp(b));
    let mut actual_binary_ids = result
        .rust_binaries
        .iter()
        .map(|(binary_id, info)| (binary_id.clone(), info.build_platform))
        .collect::<Vec<_>>();
    actual_binary_ids.sort_by(|(a, _), (b, _)| a.cmp(b));

    assert_eq!(
        expected_binary_ids, actual_binary_ids,
        "expected binaries:\n{expected_binary_ids:?}\nactual binaries\n{actual_binary_ids:?}"
    );
}

/// Checks the output of `cargo nextest list --message-format oneline`.
///
/// The format is `binary_id test_name` per line.
#[track_caller]
pub fn check_list_oneline_output(stdout: &str) {
    let test_suites = &*EXPECTED_TEST_SUITES;

    // Build the set of expected test instances (binary_id, test_name).
    let mut expected_tests: BTreeSet<(RustBinaryId, TestCaseName)> = BTreeSet::new();
    for fixture in test_suites {
        for test_case in &fixture.test_cases {
            // Only include non-ignored tests (oneline without --verbose skips ignored tests).
            if !test_case.status.is_ignored() {
                expected_tests.insert((fixture.binary_id.clone(), test_case.name.clone()));
            }
        }
    }

    // Parse the actual output.
    let mut actual_tests: BTreeSet<(RustBinaryId, TestCaseName)> = BTreeSet::new();
    for line in stdout.lines() {
        let parts: Vec<_> = line.splitn(2, ' ').collect();
        assert_eq!(
            parts.len(),
            2,
            "each line should be 'binary_id test_name', got: {line:?}"
        );
        let binary_id = parts[0];
        let test_name = parts[1];
        assert!(
            !binary_id.is_empty(),
            "binary_id should not be empty in line: {line:?}"
        );
        assert!(
            !test_name.is_empty(),
            "test_name should not be empty in line: {line:?}"
        );
        actual_tests.insert((RustBinaryId::new(binary_id), TestCaseName::new(test_name)));
    }

    // Compare expected vs actual.
    let missing: Vec<_> = expected_tests.difference(&actual_tests).collect();
    let extra: Vec<_> = actual_tests.difference(&expected_tests).collect();

    assert!(
        missing.is_empty() && extra.is_empty(),
        "test list mismatch:\n  missing: {missing:?}\n  extra: {extra:?}"
    );
}

/// Checks the output of `cargo nextest list --message-format oneline --list-type binaries-only`.
///
/// The format is `binary_id` per line.
#[track_caller]
pub fn check_list_oneline_binaries_output(stdout: &str) {
    let test_suites = &*EXPECTED_TEST_SUITES;

    // Build set of expected binary IDs.
    let expected_binaries: BTreeSet<RustBinaryId> = test_suites
        .iter()
        .map(|fixture| fixture.binary_id.clone())
        .collect();

    // Parse the actual output.
    let actual_binaries: BTreeSet<RustBinaryId> = stdout
        .lines()
        .map(|line| {
            assert!(!line.is_empty(), "binary_id should not be empty");
            assert!(
                !line.contains(' '),
                "binary_id should not contain spaces: {line:?}"
            );
            RustBinaryId::new(line)
        })
        .collect();

    // Compare expected vs actual.
    let missing: Vec<_> = expected_binaries.difference(&actual_binaries).collect();
    let extra: Vec<_> = actual_binaries.difference(&expected_binaries).collect();

    assert!(
        missing.is_empty() && extra.is_empty(),
        "binary list mismatch:\n  missing: {missing:?}\n  extra: {extra:?}"
    );
}

/// Uniquely identifies a test case within the fixture data.
#[derive(Clone, Debug, Eq, PartialEq, Hash, Ord, PartialOrd)]
struct TestInstanceId {
    binary_id: String,
    test_name: TestCaseName,
}

impl TestInstanceId {
    fn new(binary_id: &str, test_name: &TestCaseName) -> Self {
        Self {
            binary_id: binary_id.to_owned(),
            test_name: test_name.clone(),
        }
    }

    fn full_name(&self) -> String {
        format!("{} {}", self.binary_id, self.test_name)
    }
}

/// The expected test execution results for a particular nextest invocation.
#[derive(Clone, Debug)]
struct ExpectedTestResults {
    tests: IdOrdMap<ExpectedTest>,
    /// Tests that should appear as `<skipped>` testcases in the JUnit report
    /// (for example, under a `report-skipped` policy). Every id here has a
    /// `Skipped` disposition in `tests`.
    junit_skipped: BTreeSet<TestInstanceId>,
    /// The stress index expected on every test result line, or `None` outside
    /// of stress runs.
    stress_index: Option<StressIndex>,
}

impl ExpectedTestResults {
    fn new(properties: RunProperties) -> Self {
        let mut tests = IdOrdMap::new();

        for fixture in &*EXPECTED_TEST_SUITES {
            let binary_id = &fixture.binary_id;

            for test in &fixture.test_cases {
                let id = TestInstanceId::new(binary_id.as_str(), &test.name);
                let disposition = Self::ran_or_skipped(fixture, test, properties, None);

                tests
                    .insert_unique(ExpectedTest { id, disposition })
                    .expect("duplicate ids should not be seen");
            }
        }

        Self {
            tests,
            junit_skipped: BTreeSet::new(),
            stress_index: None,
        }
    }

    fn for_test_names(test_names: &[&str], properties: RunProperties) -> Self {
        Self::for_test_names_impl(test_names, properties, None)
    }

    /// Returns the expected results for the given (1-indexed) iteration of a
    /// stress run of the given test names, with `stress_count` iterations in
    /// total.
    fn for_stress_iteration(
        test_names: &[&str],
        properties: RunProperties,
        iteration: NonZero<u32>,
        stress_total: Option<NonZero<u32>>,
    ) -> Self {
        let stress_index = StressIndex {
            current: iteration,
            total: stress_total,
        };
        Self::for_test_names_impl(test_names, properties, Some(stress_index))
    }

    fn for_test_names_impl(
        test_names: &[&str],
        properties: RunProperties,
        stress_index: Option<StressIndex>,
    ) -> Self {
        let stress_iteration = stress_index.map(|index| index.current);
        let mut tests = IdOrdMap::new();

        // Guard against typos: every requested name must exist in the fixture model.
        let mut unmatched: BTreeSet<&str> = test_names.iter().copied().collect();

        for fixture in &*EXPECTED_TEST_SUITES {
            let binary_id = &fixture.binary_id;

            for test in &fixture.test_cases {
                let id = TestInstanceId::new(binary_id.as_str(), &test.name);

                let disposition = if test_names.contains(&test.name.as_str()) {
                    unmatched.remove(test.name.as_str());
                    Self::ran_or_skipped(fixture, test, properties, stress_iteration)
                } else {
                    ExpectedDisposition::Skipped(SkipReason::Filtered)
                };

                tests
                    .insert_unique(ExpectedTest { id, disposition })
                    .expect("duplicate ids should not be seen");
            }
        }

        assert!(
            unmatched.is_empty(),
            "test names not found in fixture data: {unmatched:?}"
        );

        Self {
            tests,
            junit_skipped: BTreeSet::new(),
            stress_index,
        }
    }

    fn ran_or_skipped(
        fixture: &TestSuiteFixture,
        test: &TestCaseFixture,
        properties: RunProperties,
        stress_iteration: Option<NonZero<u32>>,
    ) -> ExpectedDisposition {
        match expected_skip_reason(fixture, test, properties) {
            Some(reason) => ExpectedDisposition::Skipped(reason),
            None => ExpectedDisposition::Ran(test.expected_result(properties, stress_iteration)),
        }
    }

    fn summary(&self) -> ExpectedSummary {
        let mut summary = ExpectedSummary::default();
        for test in &self.tests {
            match &test.disposition {
                ExpectedDisposition::Ran(result) => summary.update(result.result),
                ExpectedDisposition::Skipped(reason) => {
                    if reason.counted_in_skip_summary() {
                        summary.skip_count += 1;
                    }
                }
            }
        }
        summary
    }

    /// Marks the skipped tests among the given names as expected to appear as
    /// `<skipped>` testcases in the JUnit report.
    ///
    /// Used to validate a `report-skipped` policy: those tests are still absent
    /// from the human-readable output but must appear as skipped testcases in
    /// the JUnit XML.
    fn with_junit_skipped(mut self, test_names: &[&str]) -> Self {
        let mut ids = Vec::new();
        for test in &self.tests {
            let ExpectedDisposition::Skipped(_) = test.disposition else {
                continue;
            };
            if test_names.contains(&test.id.test_name.as_str()) {
                ids.push(test.id.clone());
            }
        }
        for id in ids {
            self.junit_skipped.insert(id);
        }
        self
    }

    fn expect_junit_skipped(
        mut self,
        properties: RunProperties,
        expectation: JunitSkippedExpectation,
    ) -> Self {
        self.junit_skipped = BTreeSet::new();
        for fixture in &*EXPECTED_TEST_SUITES {
            for test in &fixture.test_cases {
                let reason = expected_skip_reason(fixture, test, properties);
                let include = match expectation {
                    JunitSkippedExpectation::NoneReported => false,
                    JunitSkippedExpectation::AllCounted => {
                        reason.is_some_and(|reason| reason.counted_in_skip_summary())
                    }
                    JunitSkippedExpectation::IgnoredOnly => match reason {
                        Some(SkipReason::Ignored) => true,
                        Some(
                            SkipReason::Filtered
                            | SkipReason::SuiteNotInRun
                            | SkipReason::NotBenchmark
                            | SkipReason::RerunAlreadyPassed,
                        ) => false,
                        None => false,
                    },
                };
                if include {
                    self.junit_skipped
                        .insert(TestInstanceId::new(fixture.binary_id.as_str(), &test.name));
                }
            }
        }
        self
    }
}

#[derive(Clone, Debug)]
struct ExpectedTest {
    id: TestInstanceId,
    disposition: ExpectedDisposition,
}

#[derive(Clone, Copy, Debug)]
enum ExpectedDisposition {
    Ran(ExpectedTestResult),
    Skipped(SkipReason),
}

impl IdOrdItem for ExpectedTest {
    type Key<'a> = &'a TestInstanceId;
    fn key(&self) -> Self::Key<'_> {
        &self.id
    }
    id_upcast!();
}

/// Summary counts for expected test execution.
#[derive(Clone, Debug, Default)]
struct ExpectedSummary {
    run_count: usize,
    pass_count: usize,
    fail_count: usize,
    leak_count: usize,
    leak_fail_count: usize,
    skip_count: usize,
}

impl ExpectedSummary {
    fn update(&mut self, result: CheckResult) {
        self.run_count += 1;

        match result {
            CheckResult::Pass => {
                self.pass_count += 1;
            }
            CheckResult::Leak => {
                self.pass_count += 1;
                self.leak_count += 1;
            }
            CheckResult::LeakFail => {
                self.fail_count += 1;
                self.leak_fail_count += 1;
            }
            CheckResult::Fail | CheckResult::FlakyFail | CheckResult::FlakyFailJunitSuccess => {
                self.fail_count += 1;
            }
            CheckResult::FailLeak => {
                self.fail_count += 1;
                // Note: Currently fail + leak tests are not added to leak_count,
                // just fail_count. This matches the existing behavior.
            }
            CheckResult::Abort | CheckResult::AbortLeak => {
                self.fail_count += 1;
            }
            CheckResult::Timeout => {
                self.fail_count += 1;
            }
        }
    }
}

/// Test results parsed from actual test runner output.
#[derive(Clone, Debug)]
struct ActualTestResults {
    /// Tests that appeared in output with all their attempts.
    /// Each test may have multiple attempts if retries are enabled.
    tests: IdOrdMap<ActualOutcome>,
    /// The parsed summary line.
    summary: Option<ActualSummary>,
}

/// A single test attempt with its result.
#[derive(Clone, Debug)]
struct TestAttempt {
    /// The attempt number (1-based). This is not currently used, but is tracked
    /// internally.
    #[expect(dead_code)]
    attempt: u32,
    result: TerminalCheckResult,
    /// The stress index shown on the result line, or `None` if there wasn't
    /// one.
    stress_index: Option<StressIndex>,
}

/// A stress index, as shown on a test result line in a stress run.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct StressIndex {
    /// The 1-indexed iteration.
    current: NonZero<u32>,
    /// The total number of iterations, if known.
    total: Option<NonZero<u32>>,
}

impl StressIndex {
    /// Parses the stress index from the captures of a test result line.
    fn from_captures(caps: &regex::Captures) -> Option<Self> {
        let current = caps.name("stress_current")?;
        Some(Self {
            current: current.as_str().parse().expect("parsed stress index"),
            total: caps
                .name("stress_total")
                .map(|m| m.as_str().parse().expect("parsed stress total")),
        })
    }
}

/// The actual outcome parsed from test output.
#[derive(Clone, Debug)]
struct ActualOutcome {
    id: TestInstanceId,
    /// All attempts for this test, in order of appearance.
    attempts: Vec<TestAttempt>,
}

impl ActualOutcome {
    /// Returns the final result (last attempt).
    fn final_result(&self) -> TerminalCheckResult {
        self.attempts
            .last()
            .expect("at least one attempt should exist")
            .result
    }
}

impl IdOrdItem for ActualOutcome {
    type Key<'a> = &'a TestInstanceId;
    fn key(&self) -> Self::Key<'_> {
        &self.id
    }
    id_upcast!();
}

/// Summary counts parsed from actual test output.
#[derive(Clone, Debug)]
struct ActualSummary {
    run_count: usize,
    pass_count: usize,
    fail_count: usize,
    leak_count: usize,
    leak_fail_count: usize,
    skip_count: usize,
}

fn debug_run_properties(properties: RunProperties) -> String {
    format!("{properties:?}")
}

// Regex patterns for parsing test result lines from nextest output.
// Format: (TRY N )?(STATUS) [duration] (count/total or progress) binary_id test_name
// Example: "        PASS [   0.004s] (  1/249) nextest-runner cargo_config::test_..."
// For flaky tests that eventually pass, the format includes "TRY N " prefix:
// Example: "  TRY 3 PASS [   1.003s] (1/1) fixture-project::basic test_flaky..."
//
// We capture ALL result lines (including intermediate TRY N lines with progress like "(─────)")
// to track all attempts. The attempt number is captured in the `attempt` group (if present).
// Named groups: attempt (optional), binary, test
//
// NOTE: We use \s* (zero or more whitespace) instead of \s+ because some lines may have
// varying amounts of leading whitespace depending on the test status and retry attempt.

/// The part of a test result line after the status: the duration, the
/// progress, the binary ID, and the test name.
///
/// In stress runs, the stress index follows the duration, as `[current/total]`
/// or `[current]`. It is captured in the `stress_current` and `stress_total`
/// groups.
const STATUS_LINE_TAIL: &str = r" \[[^\]]+\] (?:\[(?<stress_current>\d+)(?:/(?<stress_total>\d+))?\] )?\([^\)]+\) +(?<binary>.+?) +(?<test>.+)";

/// Builds a regex for a test result line, where `status` matches everything
/// before the duration (for example, `(?:TRY (?<attempt>\d+) )?PASS`).
fn status_re(status: &str) -> Regex {
    Regex::new(&format!(r"^\s*{status}{STATUS_LINE_TAIL}")).unwrap()
}

static PASS_RE: LazyLock<Regex> = LazyLock::new(|| status_re(r"(?:TRY (?<attempt>\d+) )?PASS"));
static LEAK_RE: LazyLock<Regex> = LazyLock::new(|| status_re(r"(?:TRY (?<attempt>\d+) )?LEAK"));
static LEAK_FAIL_RE: LazyLock<Regex> =
    LazyLock::new(|| status_re(r"(?:TRY (?<attempt>\d+) )?(?:LEAK-FAIL|LKFAIL)"));
static FAIL_RE: LazyLock<Regex> = LazyLock::new(|| status_re(r"(?:TRY (?<attempt>\d+) )?FAIL"));
static FAIL_LEAK_RE: LazyLock<Regex> = LazyLock::new(|| {
    // Match both "FAIL + LEAK" (first attempt) and "FL+LK" (retry attempts).
    status_re(r"(?:TRY (?<attempt>\d+) )?(?:FAIL \+ LEAK|FL\+LK)")
});
static ABORT_RE: LazyLock<Regex> =
    LazyLock::new(|| status_re(r"(?:TRY (?<attempt>\d+) )?(?:ABORT|ABRT|SIGSEGV|SIGABRT)"));
static TIMEOUT_RE: LazyLock<Regex> =
    LazyLock::new(|| status_re(r"(?:TRY (?<attempt>\d+) )?TIMEOUT"));
// TIMEOUT-PASS (and short forms TMPASS, SLOW+TMPASS) is shown when on-timeout = pass
// is configured and the test timed out but is considered passing.
static TIMEOUT_PASS_RE: LazyLock<Regex> =
    LazyLock::new(|| status_re(r"(?:TRY (?<attempt>\d+) )?(?:TIMEOUT-PASS|TMPASS|SLOW\+TMPASS)"));
// FLKY-FL is shown for tests that eventually passed but have flaky-result = "fail".
// Format: "FLKY-FL 4/5 [duration] (count/total) binary_id test_name"
// Must be checked before FLAKY_RE since both start with "FL".
static FLAKY_FAIL_RE: LazyLock<Regex> = LazyLock::new(|| status_re(r"FLKY-FL (?<attempt>\d+)/\d+"));
// FLAKY is shown in the summary section for tests that eventually passed.
// Format: "FLAKY 4/5 [duration] (count/total) binary_id test_name"
static FLAKY_RE: LazyLock<Regex> = LazyLock::new(|| status_re(r"FLAKY (?<attempt>\d+)/\d+"));
static SUMMARY_RE: LazyLock<Regex> = LazyLock::new(|| {
    // Note: "failed" can also be "timed out" for timeout failures.
    // The "passed" parenthetical may contain "N flaky" and/or "N leaky"
    // (e.g., "22 passed (1 flaky, 1 leaky)"). We capture only the leaky
    // count; flaky count is not tracked in ExpectedSummary.
    //
    // In stress runs, each iteration ends with a summary line of the form
    // "Stress test [duration] iteration N/M: <counts>", which is matched here
    // as well.
    Regex::new(r"(?:Summary \[.*\]|Stress test \[.*\] iteration \d+(?:/\d+)?:) +(?<run>\d+) (?:tests?|benchmarks?) run: (?<passed>\d+) passed(?: \((?:\d+ flaky(?:, )?)?(?:(?<leaky>\d+) leaky)?\))?,?(?: (?<failed>\d+) (?:failed|timed out)(?: \((?<leak_failed>\d+) due to being leaky\))?,?)? (?<skipped>\d+) skipped").unwrap()
});
// The start of a stress run iteration with a fixed count.
// Format: "Stress test iteration N/M (<elapsed> elapsed so far, ...)"
// The "/M" total is absent for duration-based stress runs.
static STRESS_ITERATION_START_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^\s*Stress test iteration (?<current>\d+)(?:/\d+)? \(").unwrap());
// The summary line at the end of a stress run with a fixed count.
// Format: "Summary [duration] N/M stress run iterations: P passed(, F failed)?"
//
// This is anchored at the end so that cancelled stress runs, which have a
// "; cancelled due to ..." suffix, aren't matched.
static STRESS_SUMMARY_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"Summary \[.*\] +(?<completed>\d+)(?:/(?<total>\d+))? stress run iterations?: (?<passed>\d+) passed(?:, (?<failed>\d+) failed)?$",
    )
    .unwrap()
});

impl ActualTestResults {
    /// Parses test results from nextest output.
    ///
    /// This function tracks ALL attempts for each test, not just the final result.
    /// With retries enabled, a test may appear multiple times in the output with
    /// different results (e.g., TRY 1 FAIL, TRY 2 FAIL, TRY 3 PASS).
    fn parse(output: &str) -> Self {
        Self::parse_lines(output.lines())
    }

    /// Parses test results from the lines of nextest output.
    fn parse_lines<'a>(lines: impl IntoIterator<Item = &'a str>) -> Self {
        let mut tests = IdOrdMap::new();
        let mut summary = None;

        /// Helper to add an attempt to the test results.
        fn add_attempt(
            tests: &mut IdOrdMap<ActualOutcome>,
            caps: &regex::Captures,
            result: TerminalCheckResult,
        ) {
            let attempt = match caps.name("attempt") {
                Some(m) => m.as_str().parse::<u32>().expect("parsed attempt number"),
                None => 1,
            };
            let test_name = TestCaseName::new(&caps["test"]);
            let id = TestInstanceId::new(&caps["binary"], &test_name);
            let attempt_record = TestAttempt {
                attempt,
                result,
                stress_index: StressIndex::from_captures(caps),
            };

            match tests.entry(&id) {
                iddqd::id_ord_map::Entry::Occupied(mut entry) => {
                    entry.get_mut().attempts.push(attempt_record);
                }
                iddqd::id_ord_map::Entry::Vacant(entry) => {
                    entry.insert(ActualOutcome {
                        id,
                        attempts: vec![attempt_record],
                    });
                }
            }
        }

        /// Handle a FLKY-FL line. These appear both during the run and in the
        /// post-summary footer. They override the final PASS attempt with
        /// FlakyFail.
        fn handle_flaky_fail(tests: &mut IdOrdMap<ActualOutcome>, caps: &regex::Captures) {
            let test_name = TestCaseName::new(&caps["test"]);
            let id = TestInstanceId::new(&caps["binary"], &test_name);
            let attempt_record = TestAttempt {
                attempt: caps["attempt"].parse().expect("parsed attempt number"),
                result: TerminalCheckResult::FlakyFail,
                stress_index: StressIndex::from_captures(caps),
            };

            match tests.entry(&id) {
                iddqd::id_ord_map::Entry::Occupied(mut entry) => {
                    // FLKY-FL appears after the individual attempts,
                    // including a TRY N PASS for the passing attempt.
                    // Replace that final PASS with FlakyFail to reflect
                    // the overall result.
                    let attempts = &mut entry.get_mut().attempts;
                    if let Some(last) = attempts.last_mut() {
                        last.result = TerminalCheckResult::FlakyFail;
                    } else {
                        attempts.push(attempt_record);
                    }
                }
                iddqd::id_ord_map::Entry::Vacant(entry) => {
                    entry.insert(ActualOutcome {
                        id,
                        attempts: vec![attempt_record],
                    });
                }
            }
        }

        /// Handle a FLAKY line. These appear in the post-summary footer for
        /// tests that eventually passed. They confirm the final PASS result
        /// (no-op if already recorded).
        fn handle_flaky_pass(tests: &mut IdOrdMap<ActualOutcome>, caps: &regex::Captures) {
            let test_name = TestCaseName::new(&caps["test"]);
            let id = TestInstanceId::new(&caps["binary"], &test_name);
            let attempt_record = TestAttempt {
                attempt: caps["attempt"].parse().expect("parsed attempt number"),
                result: TerminalCheckResult::Pass,
                stress_index: StressIndex::from_captures(caps),
            };

            match tests.entry(&id) {
                iddqd::id_ord_map::Entry::Occupied(mut entry) => {
                    // FLAKY line appears after individual attempts, so it may
                    // duplicate the final PASS. Only add if not already a PASS.
                    let attempts = &mut entry.get_mut().attempts;
                    if attempts.last().map(|a| a.result) != Some(TerminalCheckResult::Pass) {
                        attempts.push(attempt_record);
                    }
                }
                iddqd::id_ord_map::Entry::Vacant(entry) => {
                    entry.insert(ActualOutcome {
                        id,
                        attempts: vec![attempt_record],
                    });
                }
            }
        }

        // Parse each line for test results. Check more specific patterns first
        // (e.g., "FAIL + LEAK" before "FAIL" or "LEAK").
        //
        // After the summary line, nextest repeats failure and flaky status
        // lines. We must continue parsing past the summary to pick up FLKY-FL
        // and FLAKY lines (which update the final result for flaky tests), but
        // we skip the duplicate TRY/status lines that would inflate attempt
        // counts.
        let mut past_summary = false;
        for line in lines {
            if past_summary {
                // After the summary, only parse FLKY-FL and FLAKY lines.
                // Other status lines are duplicates of earlier output.
                if let Some(caps) = FLAKY_FAIL_RE.captures(line) {
                    handle_flaky_fail(&mut tests, &caps);
                } else if let Some(caps) = FLAKY_RE.captures(line) {
                    handle_flaky_pass(&mut tests, &caps);
                }
                continue;
            }

            // Track all attempts for each test to analyze retry behavior.
            if let Some(caps) = FAIL_LEAK_RE.captures(line) {
                add_attempt(&mut tests, &caps, TerminalCheckResult::FailLeak);
            } else if let Some(caps) = LEAK_FAIL_RE.captures(line) {
                add_attempt(&mut tests, &caps, TerminalCheckResult::LeakFail);
            } else if let Some(caps) = ABORT_RE.captures(line) {
                add_attempt(&mut tests, &caps, TerminalCheckResult::Abort);
            } else if let Some(caps) = TIMEOUT_PASS_RE.captures(line) {
                // TIMEOUT-PASS is shown when on-timeout = pass and the test timed out.
                // We record this as a Pass since the test is configured to pass on timeout.
                add_attempt(&mut tests, &caps, TerminalCheckResult::Pass);
            } else if let Some(caps) = TIMEOUT_RE.captures(line) {
                add_attempt(&mut tests, &caps, TerminalCheckResult::Timeout);
            } else if let Some(caps) = LEAK_RE.captures(line) {
                add_attempt(&mut tests, &caps, TerminalCheckResult::Leak);
            } else if let Some(caps) = FAIL_RE.captures(line) {
                add_attempt(&mut tests, &caps, TerminalCheckResult::Fail);
            } else if let Some(caps) = PASS_RE.captures(line) {
                add_attempt(&mut tests, &caps, TerminalCheckResult::Pass);
            } else if let Some(caps) = SUMMARY_RE.captures(line) {
                let run_count = caps["run"].parse().unwrap();
                let pass_count = caps["passed"].parse().unwrap();
                let leak_count = caps
                    .name("leaky")
                    .map(|m| m.as_str().parse().unwrap())
                    .unwrap_or(0);
                let fail_count = caps
                    .name("failed")
                    .map(|m| m.as_str().parse().unwrap())
                    .unwrap_or(0);
                let leak_fail_count = caps
                    .name("leak_failed")
                    .map(|m| m.as_str().parse().unwrap())
                    .unwrap_or(0);
                let skip_count = caps["skipped"].parse().unwrap();

                summary = Some(ActualSummary {
                    run_count,
                    pass_count,
                    fail_count,
                    leak_count,
                    leak_fail_count,
                    skip_count,
                });

                past_summary = true;
            }
        }

        Self { tests, summary }
    }
}

/// Stress run results parsed from actual test runner output.
#[derive(Clone, Debug)]
struct ActualStressResults {
    /// The results of each iteration, in order.
    iterations: Vec<ActualTestResults>,
    /// The parsed stress run summary line.
    summary: Option<StressSummary>,
}

/// Stress run summary counts, either expected or parsed from actual test
/// output.
#[derive(Clone, Debug, PartialEq, Eq)]
struct StressSummary {
    completed: u32,
    total: Option<NonZero<u32>>,
    passed: u32,
    failed: u32,
}

impl ActualStressResults {
    /// Parses stress run results from nextest output.
    fn parse(output: &str) -> Self {
        let mut iteration_lines: Vec<Vec<&str>> = Vec::new();
        let mut summary = None;

        for line in output.lines() {
            if let Some(caps) = STRESS_ITERATION_START_RE.captures(line) {
                let current: usize = caps["current"].parse().expect("parsed stress iteration");
                assert_eq!(
                    current,
                    iteration_lines.len() + 1,
                    "stress iterations should be seen in order\n\n\
                     --- output ---\n{output}\n--- end output ---"
                );
                iteration_lines.push(Vec::new());
            } else if let Some(caps) = STRESS_SUMMARY_RE.captures(line) {
                summary = Some(StressSummary {
                    completed: caps["completed"].parse().unwrap(),
                    total: caps.name("total").map(|m| m.as_str().parse().unwrap()),
                    passed: caps["passed"].parse().unwrap(),
                    failed: caps
                        .name("failed")
                        .map(|m| m.as_str().parse().unwrap())
                        .unwrap_or(0),
                });
                // Stop parsing here -- the remaining lines are nextest
                // repeating failure lines.
                break;
            } else if let Some(lines) = iteration_lines.last_mut() {
                lines.push(line);
            }
        }

        let iterations = iteration_lines
            .into_iter()
            .map(ActualTestResults::parse_lines)
            .collect();
        Self {
            iterations,
            summary,
        }
    }
}

/// Verifies that all expected tests appear (or don't appear) in actual output as required.
#[track_caller]
fn verify_expected_in_actual(
    expected: &ExpectedTestResults,
    actual: &ActualTestResults,
    output: &str,
    properties: RunProperties,
) {
    for expected_test in &expected.tests {
        match &expected_test.disposition {
            ExpectedDisposition::Ran(result) => {
                let actual_outcome = actual.tests.get(&expected_test.id);

                match actual_outcome {
                    Some(actual) => {
                        let actual_result = actual.final_result();
                        let expected_terminal = result.result.to_terminal();
                        // Tolerate a stray leak here (see
                        // CheckResult::leaky_variant).
                        let leaky_terminal =
                            result.result.leaky_variant().map(CheckResult::to_terminal);
                        assert!(
                            actual_result == expected_terminal
                                || leaky_terminal == Some(actual_result),
                            "{}: expected result {:?}{} but got {:?} (attempts: {:?})\n\n\
                             --- output ---\n{}\n--- end output ---",
                            expected_test.id.full_name(),
                            expected_terminal,
                            match leaky_terminal {
                                Some(leaky) => format!(" (or {leaky:?})"),
                                None => String::new(),
                            },
                            actual_result,
                            actual.attempts,
                            output
                        );

                        // The rerun count excludes the final attempt.
                        let actual_rerun_count = actual.attempts.len() - 1;
                        match result.expected_reruns {
                            ExpectedReruns::None => {
                                assert_eq!(
                                    actual_rerun_count,
                                    0,
                                    "{}: expected no reruns but found {} (properties: {})\n\n\
                                     --- output ---\n{}\n--- end output ---",
                                    expected_test.id.full_name(),
                                    actual_rerun_count,
                                    debug_run_properties(properties),
                                    output
                                );
                            }
                            ExpectedReruns::FlakyRunCount(expected_count) => {
                                assert_eq!(
                                    actual_rerun_count,
                                    expected_count,
                                    "{}: expected {} reruns but found {} (properties: {})\n\n\
                                     --- output ---\n{}\n--- end output ---",
                                    expected_test.id.full_name(),
                                    expected_count,
                                    actual_rerun_count,
                                    debug_run_properties(properties),
                                    output
                                );
                            }
                            ExpectedReruns::SomeReruns => {
                                assert!(
                                    actual_rerun_count > 0,
                                    "{}: expected reruns but found none (properties: {})\n\n\
                                     --- output ---\n{}\n--- end output ---",
                                    expected_test.id.full_name(),
                                    debug_run_properties(properties),
                                    output
                                );
                            }
                        }

                        for attempt in &actual.attempts {
                            assert_eq!(
                                attempt.stress_index,
                                expected.stress_index,
                                "{}: stress index mismatch (attempts: {:?})\n\n\
                                 --- output ---\n{}\n--- end output ---",
                                expected_test.id.full_name(),
                                actual.attempts,
                                output
                            );
                        }
                    }
                    None => {
                        panic!(
                            "{}: expected to run with result {:?} but was not found in output\n\n\
                             --- output ---\n{}\n--- end output ---",
                            expected_test.id.full_name(),
                            result.result,
                            output
                        );
                    }
                }
            }
            ExpectedDisposition::Skipped(_) => {
                if actual.tests.contains_key(&expected_test.id) {
                    panic!(
                        "{}: should not be run but appeared in output\n\n\
                         --- output ---\n{}\n--- end output ---",
                        expected_test.id.full_name(),
                        output
                    );
                }

                if !properties.contains(RunProperties::ALLOW_SKIPPED_NAMES_IN_OUTPUT) {
                    let full_name = expected_test.id.full_name();
                    assert!(
                        !output.contains(&full_name),
                        "{}: should not be run but name appears in output\n\n\
                         --- output ---\n{}\n--- end output ---",
                        full_name,
                        output
                    );
                }
            }
        }
    }
}

/// Verifies that all tests in actual output were expected (no unexpected tests).
#[track_caller]
fn verify_actual_in_expected(
    actual: &ActualTestResults,
    expected: &ExpectedTestResults,
    output: &str,
) {
    for outcome in &actual.tests {
        match expected
            .tests
            .get(&outcome.id)
            .map(|test| &test.disposition)
        {
            Some(ExpectedDisposition::Ran(_)) => {}
            Some(ExpectedDisposition::Skipped(_)) => {
                panic!(
                    "{}: appeared in output but should not have been run\n\n\
                     --- output ---\n{}\n--- end output ---",
                    outcome.id.full_name(),
                    output
                );
            }
            None => {
                panic!(
                    "{}: appeared in output but was not in expected test set \
                     (not in fixture data)\n\n\
                     --- output ---\n{}\n--- end output ---",
                    outcome.id.full_name(),
                    output
                );
            }
        }
    }
}

/// Verifies that the summary line matches expected counts.
#[track_caller]
fn verify_summary(
    expected: &ExpectedTestResults,
    actual_summary: Option<&ActualSummary>,
    output: &str,
    properties: RunProperties,
) {
    // Skip the summary check if requested.
    if properties.contains(RunProperties::SKIP_SUMMARY_CHECK) {
        return;
    }

    let expected_summary = expected.summary();

    let actual = match actual_summary {
        Some(s) => s,
        None => {
            panic!(
                "Summary line not found in output (properties: {})\n\n\
                 --- output ---\n{}\n--- end output ---",
                debug_run_properties(properties),
                output
            );
        }
    };

    // Compare all counts.
    assert_eq!(
        expected_summary.run_count,
        actual.run_count,
        "run_count mismatch (properties: {})\n\n--- output ---\n{}\n--- end output ---",
        debug_run_properties(properties),
        output
    );
    assert_eq!(
        expected_summary.pass_count,
        actual.pass_count,
        "pass_count mismatch (properties: {})\n\n--- output ---\n{}\n--- end output ---",
        debug_run_properties(properties),
        output
    );
    assert_eq!(
        expected_summary.fail_count,
        actual.fail_count,
        "fail_count mismatch (properties: {})\n\n--- output ---\n{}\n--- end output ---",
        debug_run_properties(properties),
        output
    );
    assert!(
        actual.leak_count >= expected_summary.leak_count,
        "leak_count {} is below the expected {} (properties: {})\n\n\
         --- output ---\n{}\n--- end output ---",
        actual.leak_count,
        expected_summary.leak_count,
        debug_run_properties(properties),
        output
    );
    assert_eq!(
        expected_summary.leak_fail_count,
        actual.leak_fail_count,
        "leak_fail_count mismatch (properties: {})\n\n--- output ---\n{}\n--- end output ---",
        debug_run_properties(properties),
        output
    );
    assert_eq!(
        expected_summary.skip_count,
        actual.skip_count,
        "skip_count mismatch (properties: {})\n\n--- output ---\n{}\n--- end output ---",
        debug_run_properties(properties),
        output
    );
}

/// Verifies that the actual output of a run matches the expected results:
/// the tests that ran, their results, and the summary line.
#[track_caller]
fn verify_run(
    expected: &ExpectedTestResults,
    actual: &ActualTestResults,
    output: &str,
    properties: RunProperties,
) {
    verify_expected_in_actual(expected, actual, output, properties);
    verify_actual_in_expected(actual, expected, output);
    verify_summary(expected, actual.summary.as_ref(), output, properties);
}

#[track_caller]
pub fn check_run_output_with_junit(
    stderr: &[u8],
    junit_path: &Utf8Path,
    properties: RunProperties,
) {
    check_run_output_impl(
        stderr,
        Some(junit_path),
        properties,
        JunitSkippedExpectation::NoneReported,
    );
}

/// Verifies a JUnit report contains information about the provided run and
/// skipped tests.
///
/// This is intended for scenarios like per-test overrides which the fixture
/// model can't necessarily express at the moment. If the fixture model can
/// express it, use `check_run_output_with_junit_skipped` instead.
#[track_caller]
pub fn check_junit_skipped_by_name(
    junit_path: &Utf8Path,
    run_test_names: &[&str],
    skipped_test_names: &[&str],
) {
    let expected = ExpectedTestResults::for_test_names(run_test_names, RunProperties::empty())
        .with_junit_skipped(skipped_test_names);
    verify_junit(&expected, junit_path, RunProperties::empty());
}

/// Which `<skipped>` testcases `check_run_output_with_junit_skipped` expects to be present.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum JunitSkippedExpectation {
    /// No `<skipped>` testcases are expected. This corresponds to
    /// `report-skipped = none`.
    NoneReported,
    /// All counted skip testcases are expected to be `<skipped>`. This
    /// corresponds to `report-skipped = all`.
    AllCounted,
    /// Only ignored tests are expected to be `<skipped>`. This corresponds to
    /// `report-skipped = ignored`.
    IgnoredOnly,
}

/// Verifies the output of a test run against fixture data, including
/// `<skipped>` testcases.
#[track_caller]
pub fn check_run_output_with_junit_skipped(
    stderr: &[u8],
    junit_path: &Utf8Path,
    properties: RunProperties,
    junit_skipped: JunitSkippedExpectation,
) {
    check_run_output_impl(stderr, Some(junit_path), properties, junit_skipped);
}

/// Checks the output of a test run against fixture data.
///
/// This function uses the fixture data model to verify that:
/// - All expected tests are present with the correct result.
/// - No unexpected tests appear in the output.
/// - Summary counts match expectations.
///
/// Use this for verifying replay output where JUnit files aren't available.
#[track_caller]
pub fn check_run_output(stderr: &[u8], properties: RunProperties) {
    check_run_output_impl(
        stderr,
        None,
        properties,
        JunitSkippedExpectation::NoneReported,
    );
}

/// Checks the output of a test run that used a filter expression.
///
/// This function verifies output for runs that only executed specific tests
/// (e.g., using `-E 'test(=test_name)'`). It:
/// - Verifies the specified tests are present with correct results.
/// - Does NOT check for the full test suite.
/// - Verifies that summary counts match expectations (to skip it, pass in
///   `RunProperties::SKIP_SUMMARY_CHECK`).
///
/// This is useful for replay tests and other scenarios where only a subset
/// of tests were executed.
#[track_caller]
pub fn check_run_output_for_test_names(
    output: &[u8],
    test_names: &[&str],
    properties: RunProperties,
) {
    let output_str = String::from_utf8(output.to_vec()).unwrap();

    println!("{output_str}");

    let expected = ExpectedTestResults::for_test_names(test_names, properties);
    let actual = ActualTestResults::parse(&output_str);

    eprintln!("expected: {expected:?}");
    eprintln!("actual: {actual:?}");

    verify_run(&expected, &actual, &output_str, properties);
}

/// Checks the output of a stress run with a fixed iteration count against
/// fixture data.
#[track_caller]
pub fn check_stress_run_output(
    output: &[u8],
    test_names: &[&str],
    stress_count: NonZero<u32>,
    properties: RunProperties,
) {
    check_stress_run_output_impl(
        output,
        test_names,
        stress_count,
        Some(stress_count),
        properties,
    );
}

/// Checks the output of a duration-based stress run against fixture data.
#[track_caller]
pub fn check_stress_duration_run_output(
    output: &[u8],
    test_names: &[&str],
    iterations: NonZero<u32>,
    properties: RunProperties,
) {
    check_stress_run_output_impl(output, test_names, iterations, None, properties);
}

/// Checks the output of a count-based stress run that stopped after `completed`
/// of `stress_count` iterations.
#[track_caller]
pub fn check_partial_stress_run_output(
    output: &[u8],
    test_names: &[&str],
    completed: NonZero<u32>,
    stress_count: NonZero<u32>,
    properties: RunProperties,
) {
    check_stress_run_output_impl(
        output,
        test_names,
        completed,
        Some(stress_count),
        properties,
    );
}

#[track_caller]
fn check_stress_run_output_impl(
    output: &[u8],
    test_names: &[&str],
    completed: NonZero<u32>,
    total: Option<NonZero<u32>>,
    properties: RunProperties,
) {
    let output_str = String::from_utf8(output.to_vec()).unwrap();

    println!("{output_str}");

    let actual = ActualStressResults::parse(&output_str);
    eprintln!("actual: {actual:?}");

    assert_eq!(
        actual.iterations.len(),
        completed.get() as usize,
        "stress iteration count mismatch\n\n--- output ---\n{output_str}\n--- end output ---"
    );

    let mut failed = 0;
    let iterations = (1..=completed.get()).map(|i| NonZero::new(i).expect("the range starts at 1"));
    for (iteration, actual_iteration) in iterations.zip(&actual.iterations) {
        let expected =
            ExpectedTestResults::for_stress_iteration(test_names, properties, iteration, total);
        eprintln!("expected (iteration {iteration}): {expected:?}");

        verify_run(&expected, actual_iteration, &output_str, properties);
        if expected.summary().fail_count > 0 {
            failed += 1;
        }
    }

    let expected_summary = StressSummary {
        completed: completed.get(),
        total,
        passed: completed.get() - failed,
        failed,
    };
    assert_eq!(
        actual.summary.as_ref(),
        Some(&expected_summary),
        "stress run summary mismatch\n\n--- output ---\n{output_str}\n--- end output ---"
    );
}

/// Checks the output of a rerun against fixture data.
///
/// This function verifies that a rerun only executes tests that failed in the
/// initial run. Tests that passed in the initial run should be skipped.
///
/// The function:
/// 1. Builds expected results from fixture data for `properties`.
/// 2. Re-marks tests that passed in the initial run as expected to be skipped
///    (`SkipReason::RerunAlreadyPassed`).
/// 3. Verifies the rerun output against those expectations.
///
/// Use `RunProperties::SKIP_SUMMARY_CHECK` if the summary counts don't match
/// exactly due to additional skipped tests.
#[track_caller]
pub fn check_rerun_output(rerun_stderr: &[u8], properties: RunProperties) {
    let rerun_output = String::from_utf8(rerun_stderr.to_vec()).unwrap();

    println!("{rerun_output}");

    let initial_expected = ExpectedTestResults::new(properties);
    let rerun_expected = expected_for_rerun(&initial_expected);
    let actual = ActualTestResults::parse(&rerun_output);

    eprintln!("rerun_expected: {rerun_expected:?}");
    eprintln!("actual: {actual:?}");

    verify_run(&rerun_expected, &actual, &rerun_output, properties);
}

/// Checks the output of a rerun with scope expansion.
///
/// In a rerun with scope expansion, the rerun filter includes tests that were
/// not in the initial run. These "expanded" tests should run in the rerun
/// along with any outstanding (failed) tests from the initial run.
#[track_caller]
pub fn check_rerun_expanded_output(
    rerun_stderr: &[u8],
    initial_test_names: &[&str],
    expanded_test_names: &[&str],
    properties: RunProperties,
) {
    let rerun_output = String::from_utf8(rerun_stderr.to_vec()).unwrap();

    println!("{rerun_output}");

    let initial_expected = ExpectedTestResults::for_test_names(initial_test_names, properties);
    let mut rerun_expected = expected_for_rerun(&initial_expected);

    let expanded_expected = ExpectedTestResults::for_test_names(expanded_test_names, properties);

    // Guard against typos and unrunnable requests: every expanded name must
    // resolve to at least one test that is expected to run.
    let mut names_without_runnable: BTreeSet<&str> = expanded_test_names.iter().copied().collect();

    for expanded in &expanded_expected.tests {
        let ExpectedDisposition::Ran(_) = expanded.disposition else {
            continue;
        };
        names_without_runnable.remove(expanded.id.test_name.as_str());
        let previous = rerun_expected.tests.insert_overwrite(ExpectedTest {
            id: expanded.id.clone(),
            disposition: expanded.disposition,
        });
        match previous {
            Some(ExpectedTest {
                disposition: ExpectedDisposition::Ran(_),
                ..
            }) => {
                panic!(
                    "expanded tests should not overlap with initial run tests: {}",
                    expanded.id.full_name()
                );
            }
            Some(ExpectedTest {
                disposition: ExpectedDisposition::Skipped(_),
                ..
            }) => {}
            None => {
                panic!(
                    "expanded test {} not present in rerun expectations \
                     (for_test_names should cover the full fixture model)",
                    expanded.id.full_name()
                );
            }
        }
    }

    assert!(
        names_without_runnable.is_empty(),
        "expanded test names with no runnable fixture test: {names_without_runnable:?}"
    );

    // The fixture model includes tests (like benchmarks) that the actual run
    // may not see, so skip summary verification for expanded reruns.
    let properties = properties | RunProperties::SKIP_SUMMARY_CHECK;

    let actual = ActualTestResults::parse(&rerun_output);

    eprintln!("rerun_expected: {rerun_expected:?}");
    eprintln!("actual: {actual:?}");

    verify_run(&rerun_expected, &actual, &rerun_output, properties);
}

/// Derives the expected results for a rerun from the expected results of the
/// initial run.
///
/// Tests that failed in the initial run are still expected to run. Tests that
/// passed become skipped with `SkipReason::RerunAlreadyPassed`, and tests that
/// were already skipped keep their original reason.
fn expected_for_rerun(expected: &ExpectedTestResults) -> ExpectedTestResults {
    let mut tests = IdOrdMap::new();

    for test in &expected.tests {
        let disposition = match test.disposition {
            ExpectedDisposition::Skipped(_) => test.disposition,
            ExpectedDisposition::Ran(result) => {
                if result.result.is_failure() {
                    test.disposition
                } else {
                    ExpectedDisposition::Skipped(SkipReason::RerunAlreadyPassed)
                }
            }
        };

        tests
            .insert_unique(ExpectedTest {
                id: test.id.clone(),
                disposition,
            })
            .expect("ids copied from a unique map are unique");
    }

    ExpectedTestResults {
        tests,
        junit_skipped: BTreeSet::new(),
        stress_index: None,
    }
}

#[track_caller]
fn check_run_output_impl(
    stderr: &[u8],
    junit_path: Option<&Utf8Path>,
    properties: RunProperties,
    junit_skipped: JunitSkippedExpectation,
) {
    let output = String::from_utf8(stderr.to_vec()).unwrap();

    println!("{output}");

    let expected =
        ExpectedTestResults::new(properties).expect_junit_skipped(properties, junit_skipped);
    let actual = ActualTestResults::parse(&output);

    eprintln!("expected: {expected:?}");
    eprintln!("actual: {actual:?}");

    verify_run(&expected, &actual, &output, properties);

    if let Some(path) = junit_path {
        verify_junit(&expected, path, properties);
    }
}

/// Test results parsed from JUnit XML output.
#[derive(Clone, Debug)]
struct ActualJunitResults {
    /// Tests that appeared in JUnit output with their results.
    tests: IdOrdMap<JunitOutcome>,
    /// Tests that appeared in JUnit output as `<skipped>` testcases.
    skipped: BTreeSet<TestInstanceId>,
}

/// The actual outcome parsed from JUnit XML.
#[derive(Clone, Debug)]
struct JunitOutcome {
    id: TestInstanceId,
    /// Non-success information, or None for success.
    non_success: Option<JunitNonSuccess>,
    rerun_info: JunitRerunInfo,
}

/// Non-success information extracted from JUnit XML.
#[derive(Clone, Debug)]
struct JunitNonSuccess {
    kind: quick_junit::NonSuccessKind,
    ty: String,
    message: Option<String>,
}

/// Rerun information extracted from JUnit XML.
#[derive(Clone, Debug)]
enum JunitRerunInfo {
    /// The test passed.
    Success { rerun_count: usize },
    /// The test failed.
    NonSuccess {
        rerun_kind: FlakyOrRerun,
        rerun_count: usize,
    },
}

impl IdOrdItem for JunitOutcome {
    type Key<'a> = &'a TestInstanceId;
    fn key(&self) -> Self::Key<'_> {
        &self.id
    }
    id_upcast!();
}

impl ActualJunitResults {
    /// Parses test results from JUnit XML file.
    fn parse(junit_path: &Utf8Path) -> Self {
        let junit_xml = std::fs::read_to_string(junit_path)
            .unwrap_or_else(|e| panic!("failed to read JUnit XML from {junit_path}: {e}"));

        let report = Report::deserialize_from_str(&junit_xml)
            .unwrap_or_else(|e| panic!("failed to parse JUnit XML from {junit_path}: {e}"));

        let mut tests = IdOrdMap::new();
        let mut skipped = BTreeSet::new();

        for test_suite in &report.test_suites {
            let binary_id = test_suite.name.as_str();

            // Skip setup scripts - they're not in fixture data.
            if binary_id.starts_with("@setup-script:") {
                continue;
            }

            for test_case in &test_suite.test_cases {
                let test_name = TestCaseName::new(test_case.name.as_str());
                let id = TestInstanceId::new(binary_id, &test_name);

                let (non_success, rerun_info) = match &test_case.status {
                    quick_junit::TestCaseStatus::Success { flaky_runs } => (
                        None,
                        JunitRerunInfo::Success {
                            rerun_count: flaky_runs.len(),
                        },
                    ),
                    quick_junit::TestCaseStatus::NonSuccess {
                        kind,
                        ty,
                        message,
                        reruns,
                        ..
                    } => (
                        Some(JunitNonSuccess {
                            kind: *kind,
                            ty: ty.as_ref().map(|s| s.to_string()).unwrap_or_default(),
                            message: message.as_ref().map(|s| s.to_string()),
                        }),
                        JunitRerunInfo::NonSuccess {
                            rerun_kind: reruns.kind,
                            rerun_count: reruns.runs.len(),
                        },
                    ),
                    quick_junit::TestCaseStatus::Skipped { .. } => {
                        // Skipped tests appear in the JUnit report only under a
                        // `report-skipped` policy. Record them separately so
                        // that tests can assert on exactly which tests were
                        // reported as skipped.
                        skipped.insert(id.clone());
                        continue;
                    }
                };

                let outcome = JunitOutcome {
                    id: id.clone(),
                    non_success,
                    rerun_info,
                };
                tests
                    .insert_unique(outcome)
                    .expect("duplicate test case should not be seen in JUnit output");
            }
        }

        Self { tests, skipped }
    }
}

/// Verifies that JUnit output matches expected test results.
#[track_caller]
fn verify_junit(expected: &ExpectedTestResults, junit_path: &Utf8Path, properties: RunProperties) {
    let actual = ActualJunitResults::parse(junit_path);

    verify_expected_in_junit(expected, &actual, junit_path, properties);

    verify_junit_in_expected(&actual, expected, junit_path, properties);

    verify_junit_skipped(expected, &actual, junit_path, properties);
}

/// Verifies that exactly the expected set of tests appears as `<skipped>`
/// testcases in the JUnit report.
#[track_caller]
fn verify_junit_skipped(
    expected: &ExpectedTestResults,
    actual: &ActualJunitResults,
    junit_path: &Utf8Path,
    properties: RunProperties,
) {
    for id in &expected.junit_skipped {
        assert!(
            actual.skipped.contains(id),
            "{}: expected to appear as a skipped testcase in JUnit output but did not \
             (properties: {})\n\
             JUnit path: {}",
            id.full_name(),
            debug_run_properties(properties),
            junit_path,
        );
    }

    for id in &actual.skipped {
        assert!(
            expected.junit_skipped.contains(id),
            "{}: appeared as a skipped testcase in JUnit output but was not expected \
             to be skipped (properties: {})\n\
             JUnit path: {}",
            id.full_name(),
            debug_run_properties(properties),
            junit_path,
        );
    }
}

// Expected JUnit type strings. These match the strings produced by nextest in
// junit.rs. The Rust test harness always uses exit code 101 for test failures.
const JUNIT_FAIL: &str = "test failure with exit code 101";
const JUNIT_FAIL_LEAK: &str = "test failure with exit code 101 (leaked handles)";
const JUNIT_FLAKY_FAIL: &str = "flaky failure";
const JUNIT_ABORT: &str = "test abort";
const JUNIT_ABORT_LEAK: &str = "test abort (leaked handles)";

/// Expected JUnit properties for a non-success test case.
#[derive(Clone, Debug)]
struct ExpectedJunit<'a> {
    kind: quick_junit::NonSuccessKind,
    ty: &'a str,
    message: JunitExpectedMessage<'a>,
}

// Known JUnit message prefixes for failure types. These correspond to the
// heuristic error extraction in error_description.rs:
//
// - "thread '" — panic messages (thread 'name' panicked at ...)
// - "Error:" — Result-based errors since Rust 1.66 (Error: message)
// - "note: test did not panic as expected" — should_panic mismatches
const FAIL_MESSAGE_PREFIXES: &[&str] =
    &["thread '", "Error:", "note: test did not panic as expected"];

// Abort messages from UnitAbortDescription display.
const ABORT_MESSAGE_PREFIXES: &[&str] = &["process was terminated"];

/// How to verify the JUnit message field for a non-success test case.
#[derive(Clone, Debug)]
enum JunitExpectedMessage<'a> {
    /// The message must equal the given string.
    Exact(&'a str),
    /// The message must be present and start with one of the given prefixes.
    /// This is used for failure types where the message format is known but
    /// the exact content is test-specific.
    StartsWithOneOf(&'a [&'a str]),
    /// The message must start with the given prefix and end with the given
    /// suffix. Useful for messages with variable content in the middle (e.g.
    /// attempt numbers).
    StartsAndEndsWith(&'a str, &'a str),
}

impl JunitExpectedMessage<'_> {
    /// Verifies the actual message against this check. Panics with a
    /// diagnostic error on mismatch.
    #[track_caller]
    fn verify(
        &self,
        actual_message: Option<&str>,
        test_name: &str,
        junit_path: &Utf8Path,
        properties: RunProperties,
    ) {
        match self {
            JunitExpectedMessage::Exact(expected) => {
                assert_eq!(
                    actual_message,
                    Some(*expected),
                    "{test_name}: JUnit message mismatch (properties: {})\n\
                     JUnit path: {junit_path}",
                    debug_run_properties(properties),
                );
            }
            JunitExpectedMessage::StartsWithOneOf(prefixes) => {
                let message = actual_message.unwrap_or_else(|| {
                    panic!(
                        "{test_name}: expected a JUnit message starting with one of \
                         {prefixes:?}, but no message was present \
                         (properties: {})\n\
                         JUnit path: {junit_path}",
                        debug_run_properties(properties),
                    );
                });
                // When multiple errors are present, ErrorList formats as
                // "N errors occurred executing test:" and short_message()
                // strips the trailing colon. Accept this as a valid format
                // alongside type-specific prefixes.
                let matches_prefix = prefixes.iter().any(|p| message.starts_with(p));
                let matches_multi_error = message.ends_with("errors occurred executing test");
                assert!(
                    matches_prefix || matches_multi_error,
                    "{test_name}: expected JUnit message starting with one of \
                     {prefixes:?} (or multi-error summary), but got {message:?} \
                     (properties: {})\n\
                     JUnit path: {junit_path}",
                    debug_run_properties(properties),
                );
            }
            JunitExpectedMessage::StartsAndEndsWith(prefix, suffix) => {
                let message = actual_message.unwrap_or_else(|| {
                    panic!(
                        "{test_name}: expected a JUnit message starting with {prefix:?} \
                         and ending with {suffix:?}, but no message was present \
                         (properties: {})\n\
                         JUnit path: {junit_path}",
                        debug_run_properties(properties),
                    );
                });
                assert!(
                    message.starts_with(prefix) && message.ends_with(suffix),
                    "{test_name}: expected JUnit message starting with {prefix:?} \
                     and ending with {suffix:?}, but got {message:?} \
                     (properties: {})\n\
                     JUnit path: {junit_path}",
                    debug_run_properties(properties),
                );
            }
        }
    }
}

/// Returns the expected JUnit properties for a `CheckResult`, or `None` for
/// success cases (Pass, Leak).
///
/// Expected formats from nextest-runner/src/reporter/aggregator/junit.rs:
/// - Fail (exit code, no leak): "test failure with exit code 101"
/// - Fail (exit code, leaked):  "test failure with exit code 101 (leaked handles)"
/// - Abort (no leak):           "test abort"
/// - LeakFail:                  "test exited with code 0, but leaked handles so was marked failed"
/// - Timeout:                   "test timeout" or "benchmark timeout"
fn expected_junit_for_result(
    result: CheckResult,
    properties: RunProperties,
) -> Option<ExpectedJunit<'static>> {
    match result {
        // FlakyFailJunitSuccess appears as a success in JUnit (the test
        // is configured with junit.flaky-fail-status = "success").
        CheckResult::Pass | CheckResult::Leak | CheckResult::FlakyFailJunitSuccess => None,
        CheckResult::LeakFail => Some(ExpectedJunit {
            kind: quick_junit::NonSuccessKind::Error,
            ty: "test exited with code 0, but leaked handles so was marked failed",
            message: JunitExpectedMessage::Exact("failed: exited with code 0, but leaked handles"),
        }),
        CheckResult::Fail => Some(ExpectedJunit {
            kind: quick_junit::NonSuccessKind::Failure,
            ty: JUNIT_FAIL,
            message: JunitExpectedMessage::StartsWithOneOf(FAIL_MESSAGE_PREFIXES),
        }),
        CheckResult::FlakyFail => Some(ExpectedJunit {
            kind: quick_junit::NonSuccessKind::Failure,
            ty: JUNIT_FLAKY_FAIL,
            message: JunitExpectedMessage::StartsAndEndsWith(
                "test passed on attempt ",
                " but is configured to fail when flaky",
            ),
        }),
        CheckResult::FailLeak => Some(ExpectedJunit {
            kind: quick_junit::NonSuccessKind::Failure,
            ty: JUNIT_FAIL_LEAK,
            message: JunitExpectedMessage::StartsWithOneOf(FAIL_MESSAGE_PREFIXES),
        }),
        CheckResult::Abort => Some(ExpectedJunit {
            kind: quick_junit::NonSuccessKind::Failure,
            ty: JUNIT_ABORT,
            message: JunitExpectedMessage::StartsWithOneOf(ABORT_MESSAGE_PREFIXES),
        }),
        CheckResult::AbortLeak => Some(ExpectedJunit {
            kind: quick_junit::NonSuccessKind::Failure,
            ty: JUNIT_ABORT_LEAK,
            message: JunitExpectedMessage::StartsWithOneOf(ABORT_MESSAGE_PREFIXES),
        }),
        CheckResult::Timeout => {
            let timeout_kind = if properties.contains(RunProperties::BENCHMARKS) {
                "benchmark timeout"
            } else {
                "test timeout"
            };
            Some(ExpectedJunit {
                kind: quick_junit::NonSuccessKind::Failure,
                ty: timeout_kind,
                message: JunitExpectedMessage::Exact("timed out"),
            })
        }
    }
}

fn junit_shape_matches(
    expected: Option<&ExpectedJunit<'_>>,
    actual_non_success: Option<&JunitNonSuccess>,
) -> bool {
    match (expected, actual_non_success) {
        (None, None) => true,
        (Some(expected), Some(actual)) => expected.kind == actual.kind && expected.ty == actual.ty,
        (None, Some(_)) | (Some(_), None) => false,
    }
}

/// Returns the expected rerun kind for a `CheckResult`, or `None` for success
/// cases. `FlakyFail` expects `Flaky` (reruns serialize as `<flakyFailure>`);
/// other failures expect `Rerun` (reruns serialize as `<rerunFailure>`).
fn expected_rerun_kind_for_result(result: CheckResult) -> Option<FlakyOrRerun> {
    match result {
        // FlakyFailJunitSuccess is reported as success in JUnit, so reruns
        // are flaky_runs on a success status (no rerun kind to check).
        CheckResult::Pass | CheckResult::Leak | CheckResult::FlakyFailJunitSuccess => None,
        CheckResult::FlakyFail => Some(FlakyOrRerun::Flaky),
        CheckResult::LeakFail
        | CheckResult::Fail
        | CheckResult::FailLeak
        | CheckResult::Abort
        | CheckResult::AbortLeak
        | CheckResult::Timeout => Some(FlakyOrRerun::Rerun),
    }
}

/// Verifies that all expected tests appear in the JUnit output with the correct
/// status.
#[track_caller]
fn verify_expected_in_junit(
    expected: &ExpectedTestResults,
    actual: &ActualJunitResults,
    junit_path: &Utf8Path,
    properties: RunProperties,
) {
    for expected_test in &expected.tests {
        match &expected_test.disposition {
            ExpectedDisposition::Ran(result) => {
                let actual_outcome = actual.tests.get(&expected_test.id);

                match actual_outcome {
                    Some(actual) => {
                        // Verify the JUnit status matches our expected CheckResult.
                        let mut expected_junit =
                            expected_junit_for_result(result.result, properties);
                        if let Some(leaky) = result.result.leaky_variant() {
                            let leaky_junit = expected_junit_for_result(leaky, properties);
                            if junit_shape_matches(
                                leaky_junit.as_ref(),
                                actual.non_success.as_ref(),
                            ) {
                                expected_junit = leaky_junit;
                            }
                        }

                        match (&expected_junit, &actual.non_success) {
                            (None, None) => {
                                // Both expected and actual were successful.
                            }
                            (Some(expected), Some(actual_ns)) => {
                                if expected.kind != actual_ns.kind {
                                    panic!(
                                        "{}: expected JUnit kind {:?} but got {:?} (properties: {})\n\
                                 JUnit path: {}\n\
                                 Expected result: {:?}, actual type: {:?}",
                                        expected_test.id.full_name(),
                                        expected.kind,
                                        actual_ns.kind,
                                        debug_run_properties(properties),
                                        junit_path,
                                        result.result,
                                        actual_ns.ty,
                                    );
                                }

                                if expected.ty != actual_ns.ty {
                                    panic!(
                                        "{}: expected JUnit type {:?} but got {:?} \
                                 (properties: {})\n\
                                 JUnit path: {}\n\
                                 Expected result: {:?}",
                                        expected_test.id.full_name(),
                                        expected.ty,
                                        actual_ns.ty,
                                        debug_run_properties(properties),
                                        junit_path,
                                        result.result,
                                    );
                                }

                                expected.message.verify(
                                    actual_ns.message.as_deref(),
                                    &expected_test.id.full_name(),
                                    junit_path,
                                    properties,
                                );
                            }
                            (None, Some(actual_ns)) => {
                                panic!(
                                    "{}: expected success, but JUnit shows {:?} with type {:?} \
                             (properties: {})\n\
                             JUnit path: {}\n\
                             Expected result: {:?}",
                                    expected_test.id.full_name(),
                                    actual_ns.kind,
                                    actual_ns.ty,
                                    debug_run_properties(properties),
                                    junit_path,
                                    result.result,
                                );
                            }
                            (Some(expected), None) => {
                                panic!(
                                    "{}: expected JUnit {:?} but got success (properties: {})\n\
                             JUnit path: {}\n\
                             Expected result: {:?}",
                                    expected_test.id.full_name(),
                                    expected.kind,
                                    debug_run_properties(properties),
                                    junit_path,
                                    result.result,
                                );
                            }
                        }

                        // Verify rerun information: count and kind.
                        let actual_rerun_count = match &actual.rerun_info {
                            JunitRerunInfo::Success { rerun_count }
                            | JunitRerunInfo::NonSuccess { rerun_count, .. } => *rerun_count,
                        };
                        match result.expected_reruns {
                            ExpectedReruns::None => {
                                assert_eq!(
                                    actual_rerun_count,
                                    0,
                                    "{}: expected no reruns but found {} (properties: {})\n\
                             JUnit path: {}",
                                    expected_test.id.full_name(),
                                    actual_rerun_count,
                                    debug_run_properties(properties),
                                    junit_path,
                                );
                            }
                            ExpectedReruns::FlakyRunCount(expected_count) => {
                                assert_eq!(
                                    actual_rerun_count,
                                    expected_count,
                                    "{}: expected {} flaky runs but found {} (properties: {})\n\
                             JUnit path: {}",
                                    expected_test.id.full_name(),
                                    expected_count,
                                    actual_rerun_count,
                                    debug_run_properties(properties),
                                    junit_path,
                                );
                            }
                            ExpectedReruns::SomeReruns => {
                                assert!(
                                    actual_rerun_count > 0,
                                    "{}: expected reruns but found none (properties: {})\n\
                             JUnit path: {}",
                                    expected_test.id.full_name(),
                                    debug_run_properties(properties),
                                    junit_path,
                                );
                            }
                        }

                        // Verify rerun kind matches expectations derived from the
                        // check result.
                        match (
                            expected_rerun_kind_for_result(result.result),
                            &actual.rerun_info,
                        ) {
                            (
                                Some(expected_rerun_kind),
                                JunitRerunInfo::NonSuccess {
                                    rerun_kind,
                                    rerun_count,
                                },
                            ) => {
                                assert_eq!(
                                    *rerun_kind,
                                    expected_rerun_kind,
                                    "{}: expected rerun kind {:?} but got {:?} \
                             (rerun_count: {}, properties: {})\n\
                             JUnit path: {}",
                                    expected_test.id.full_name(),
                                    expected_rerun_kind,
                                    rerun_kind,
                                    rerun_count,
                                    debug_run_properties(properties),
                                    junit_path,
                                );
                            }
                            (Some(expected_rerun_kind), JunitRerunInfo::Success { .. }) => {
                                panic!(
                                    "{}: expected NonSuccess rerun info (rerun kind {:?}) \
                             but got Success (properties: {})\n\
                             JUnit path: {}",
                                    expected_test.id.full_name(),
                                    expected_rerun_kind,
                                    debug_run_properties(properties),
                                    junit_path,
                                );
                            }
                            (None, JunitRerunInfo::Success { .. }) => {
                                // Success result with Success rerun info — expected.
                            }
                            (None, JunitRerunInfo::NonSuccess { rerun_kind, .. }) => {
                                panic!(
                                    "{}: expected Success rerun info but got NonSuccess \
                             (rerun kind {:?}, properties: {})\n\
                             JUnit path: {}",
                                    expected_test.id.full_name(),
                                    rerun_kind,
                                    debug_run_properties(properties),
                                    junit_path,
                                );
                            }
                        }
                    }
                    None => {
                        panic!(
                            "{}: expected to run with result {:?} but was not found in JUnit output \
                     (properties: {})\n\
                     JUnit path: {}",
                            expected_test.id.full_name(),
                            result.result,
                            debug_run_properties(properties),
                            junit_path,
                        );
                    }
                }
            }
            ExpectedDisposition::Skipped(_) => {
                // Check that all tests that should not run are absent from JUnit.
                if actual.tests.contains_key(&expected_test.id) {
                    panic!(
                        "{}: should not be run but appeared in JUnit output (properties: {})\n\
                         JUnit path: {}",
                        expected_test.id.full_name(),
                        debug_run_properties(properties),
                        junit_path,
                    );
                }
            }
        }
    }
}

/// Verifies that all tests in JUnit output were expected (no unexpected tests).
#[track_caller]
fn verify_junit_in_expected(
    actual: &ActualJunitResults,
    expected: &ExpectedTestResults,
    junit_path: &Utf8Path,
    properties: RunProperties,
) {
    for outcome in &actual.tests {
        match expected
            .tests
            .get(&outcome.id)
            .map(|test| &test.disposition)
        {
            Some(ExpectedDisposition::Ran(_)) => {}
            Some(ExpectedDisposition::Skipped(_)) => {
                panic!(
                    "{}: appeared in JUnit output but should not have been run (properties: {})\n\
                     JUnit path: {}",
                    outcome.id.full_name(),
                    debug_run_properties(properties),
                    junit_path,
                );
            }
            None => {
                panic!(
                    "{}: appeared in JUnit output but was not in expected test set \
                     (not in fixture data) (properties: {})\n\
                     JUnit path: {}",
                    outcome.id.full_name(),
                    debug_run_properties(properties),
                    junit_path,
                );
            }
        }
    }
}
