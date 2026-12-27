// Copyright (c) The nextest Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Property-based tests for the `binaries-only` list fast path.

use super::{
    TempProject,
    fixtures::{normalize_nextest_stderr, save_binaries_metadata, save_cargo_metadata},
};
use camino::Utf8Path;
use camino_tempfile::Utf8TempDir;
use integration_tests::{
    env::{TestEnvInfo, set_env_vars_for_test},
    nextest_cli::{CargoNextestCli, CargoNextestOutput},
};
use nextest_metadata::{BinaryListSummary, NextestExitCode};
use proptest::{
    collection::vec,
    prelude::*,
    test_runner::{Config as ProptestConfig, TestCaseError, TestRunner},
};
use std::fs;

const FAST_PATH_CASES: u32 = 24;
const GATING_CASES: u32 = 64;

fn proptest_config(cases: u32) -> ProptestConfig {
    let mut config = ProptestConfig::with_cases(cases);
    config.failure_persistence = None;
    config
}

fn assert_same_output(
    label: &str,
    fast: &CargoNextestOutput,
    full: &CargoNextestOutput,
    project: &TempProject,
) -> Result<(), TestCaseError> {
    proptest::prop_assert!(
        fast.exit_status.code() == full.exit_status.code(),
        "exit code mismatch for {label}\nfast:\n{fast}\nfull:\n{full}"
    );
    proptest::prop_assert!(
        fast.stdout.as_slice() == full.stdout.as_slice(),
        "stdout mismatch for {label}\nfast:\n{fast}\nfull:\n{full}"
    );
    let fast_stderr = normalize_nextest_stderr(&fast.stderr_as_str(), project.temp_root());
    let full_stderr = normalize_nextest_stderr(&full.stderr_as_str(), project.temp_root());
    proptest::prop_assert!(
        fast_stderr == full_stderr,
        "stderr mismatch for {label}\nfast:\n{fast}\nfull:\n{full}"
    );
    Ok(())
}

#[derive(Clone, Copy, Debug)]
enum MetadataMode {
    CwdDiscovery,
    ManifestDiscovery,
    ReusedCargoMetadata,
}

fn make_binaries_list_cli(
    env_info: &TestEnvInfo,
    project: &TempProject,
    mode: MetadataMode,
    message_format: &str,
    force_full_path: bool,
) -> CargoNextestCli {
    let mut cli = CargoNextestCli::for_test(env_info);
    if matches!(mode, MetadataMode::ManifestDiscovery) {
        cli.args(["--manifest-path", project.manifest_path().as_str()]);
    }
    cli.args([
        "list",
        "--binaries-metadata",
        project.binaries_metadata_path().as_str(),
        "--list-type",
        "binaries-only",
        "--message-format",
        message_format,
    ]);
    if matches!(mode, MetadataMode::ReusedCargoMetadata) {
        cli.args(["--cargo-metadata", project.cargo_metadata_path().as_str()]);
    }
    if force_full_path {
        cli.args(["--profile", "default"]);
    }
    cli.unchecked(true);
    cli
}

#[derive(Clone, Copy, Debug)]
enum CwdChoice {
    WorkspaceRoot,
    WorkspaceMember,
    OutsideWorkspace,
}

#[derive(Debug)]
struct FastPathCase {
    message_format: &'static str,
    verbose: bool,
    color: Option<&'static str>,
    mode: MetadataMode,
    cwd: CwdChoice,
    workspace_remap: bool,
}

fn arb_message_format() -> impl Strategy<Value = &'static str> {
    prop_oneof![
        Just("auto"),
        Just("human"),
        Just("oneline"),
        Just("json"),
        Just("json-pretty"),
    ]
}

fn arb_color() -> impl Strategy<Value = Option<&'static str>> {
    prop_oneof![
        Just(None),
        Just(Some("auto")),
        Just(Some("always")),
        Just(Some("never")),
    ]
}

fn arb_metadata_mode() -> impl Strategy<Value = MetadataMode> {
    prop_oneof![
        Just(MetadataMode::CwdDiscovery),
        Just(MetadataMode::ManifestDiscovery),
        Just(MetadataMode::ReusedCargoMetadata),
    ]
}

fn arb_cwd() -> impl Strategy<Value = CwdChoice> {
    prop_oneof![
        Just(CwdChoice::WorkspaceRoot),
        Just(CwdChoice::WorkspaceMember),
        Just(CwdChoice::OutsideWorkspace),
    ]
}

/// The fast path must produce the same output as the full path for every
/// combination of format, metadata-reuse mode, working directory, and output
/// options that leaves the fast path eligible.
#[test]
fn proptest_binaries_only_fast_path_matches_full_path() {
    let env_info = set_env_vars_for_test();
    let project = TempProject::new(&env_info).expect("created temp project");
    save_binaries_metadata(&env_info, &project);
    save_cargo_metadata(&project);
    let outside = Utf8TempDir::new().expect("created temp dir outside workspace");
    let member_path = project.workspace_root().join("dylib-test");

    // Use TestRunner directly so the temp project and metadata are created
    // once per test rather than once per generated case.
    let strategy = (
        arb_message_format(),
        any::<bool>(),
        arb_color(),
        arb_metadata_mode(),
        arb_cwd(),
        any::<bool>(),
    )
        .prop_map(
            |(message_format, verbose, color, mode, cwd, workspace_remap)| FastPathCase {
                message_format,
                verbose,
                color,
                mode,
                cwd,
                workspace_remap: workspace_remap
                    && matches!(mode, MetadataMode::ReusedCargoMetadata),
            },
        );

    let mut runner = TestRunner::new(proptest_config(FAST_PATH_CASES));
    runner
        .run(&strategy, |case| {
            let cwd: &Utf8Path = match case.cwd {
                CwdChoice::WorkspaceRoot => project.workspace_root(),
                CwdChoice::WorkspaceMember => member_path.as_path(),
                CwdChoice::OutsideWorkspace => outside.path(),
            };
            let mut fast =
                make_binaries_list_cli(&env_info, &project, case.mode, case.message_format, false);
            let mut full =
                make_binaries_list_cli(&env_info, &project, case.mode, case.message_format, true);
            if case.workspace_remap {
                fast.args(["--workspace-remap", project.workspace_root().as_str()]);
                full.args(["--workspace-remap", project.workspace_root().as_str()]);
            }
            if let Some(color) = case.color {
                fast.args(["--color", color]);
                full.args(["--color", color]);
            }
            if case.verbose {
                fast.arg("--verbose");
                full.arg("--verbose");
            }
            fast.current_dir(cwd);
            full.current_dir(cwd);

            let fast_output = fast.output();
            let full_output = full.output();

            let expect_success = !matches!(
                (case.mode, case.cwd),
                (MetadataMode::CwdDiscovery, CwdChoice::OutsideWorkspace)
            );
            if expect_success {
                proptest::prop_assert!(
                    fast_output.exit_status.code() == Some(NextestExitCode::OK),
                    "fast path should succeed for {case:?}\n{fast_output}"
                );
                proptest::prop_assert!(
                    full_output.exit_status.code() == Some(NextestExitCode::OK),
                    "full path should succeed for {case:?}\n{full_output}"
                );
                assert_same_output(&format!("{case:?}"), &fast_output, &full_output, &project)?;
            } else {
                proptest::prop_assert!(
                    fast_output.exit_status.code() == Some(NextestExitCode::CARGO_METADATA_FAILED),
                    "fast path should fail to locate the workspace for {case:?}\n{fast_output}"
                );
                proptest::prop_assert!(
                    full_output.exit_status.code() == Some(NextestExitCode::CARGO_METADATA_FAILED),
                    "full path should fail to acquire metadata for {case:?}\n{full_output}"
                );
                proptest::prop_assert!(
                    fast_output.stdout.is_empty(),
                    "fast path should write no list for {case:?}\n{fast_output}"
                );
                proptest::prop_assert!(
                    full_output.stdout.is_empty(),
                    "full path should write no list for {case:?}\n{full_output}"
                );
            }
            Ok(())
        })
        .unwrap();
}

#[derive(Debug)]
struct GatingCase {
    explicit_profile: bool,
    config_file: bool,
    tool_config_file: bool,
    filterset: bool,
    env_profile: bool,
    override_version_check: bool,
}

impl GatingCase {
    fn should_use_full_path(&self) -> bool {
        self.explicit_profile
            || self.config_file
            || self.tool_config_file
            || self.filterset
            || self.env_profile
    }
}

/// Any explicit profile/config/tool-config/filterset must take the full path,
/// while no gate must take the fast path.
///
/// An invalid full-config value makes the difference observable: the fast path
/// only parses the version-only config and succeeds, while the full path fails.
#[test]
fn proptest_binaries_only_fast_path_gating() {
    let env_info = set_env_vars_for_test();
    let project = TempProject::new(&env_info).expect("created temp project");
    save_binaries_metadata(&env_info, &project);
    save_cargo_metadata(&project);

    let invalid_config = "[profile.default]\nretries = 'bogus'\n";
    fs::write(
        project.workspace_root().join(".config/nextest.toml"),
        invalid_config,
    )
    .expect("wrote invalid shared config");
    let explicit_config = project.temp_root().join("explicit-nextest.toml");
    fs::write(&explicit_config, invalid_config).expect("wrote invalid explicit config");
    let tool_config = project.temp_root().join("tool-nextest.toml");
    fs::write(&tool_config, invalid_config).expect("wrote invalid tool config");
    let tool_config_arg = format!("my-tool:{tool_config}");

    let strategy = (
        any::<bool>(),
        any::<bool>(),
        any::<bool>(),
        any::<bool>(),
        any::<bool>(),
        any::<bool>(),
    )
        .prop_map(
            |(
                explicit_profile,
                config_file,
                tool_config_file,
                filterset,
                env_profile,
                override_version_check,
            )| GatingCase {
                explicit_profile,
                config_file,
                tool_config_file,
                filterset,
                env_profile,
                override_version_check,
            },
        );

    let mut runner = TestRunner::new(proptest_config(GATING_CASES));
    runner
        .run(&strategy, |case| {
            let mut cli = make_binaries_list_cli(
                &env_info,
                &project,
                MetadataMode::ReusedCargoMetadata,
                "json",
                false,
            );
            if case.explicit_profile {
                cli.args(["--profile", "default"]);
            }
            if case.config_file {
                cli.args(["--config-file", explicit_config.as_str()]);
            }
            if case.tool_config_file {
                cli.args(["--tool-config-file", tool_config_arg.as_str()]);
            }
            if case.filterset {
                cli.args(["-E", "binary(fixture-project)"]);
            }
            if case.override_version_check {
                cli.arg("--override-version-check");
            }
            if case.env_profile {
                cli.env("NEXTEST_PROFILE", "default");
            } else {
                cli.env_remove("NEXTEST_PROFILE");
            }

            let output = cli.output();
            if case.should_use_full_path() {
                proptest::prop_assert!(
                    output.exit_status.code() == Some(NextestExitCode::SETUP_ERROR),
                    "full path should report the invalid config for {case:?}\n{output}"
                );
                proptest::prop_assert!(
                    output.stdout.is_empty(),
                    "full path should not write a list for {case:?}\n{output}"
                );
            } else {
                proptest::prop_assert!(
                    output.exit_status.code() == Some(NextestExitCode::OK),
                    "fast path should skip full config validation for {case:?}\n{output}"
                );
                let list: BinaryListSummary = match serde_json::from_slice(&output.stdout) {
                    Ok(list) => list,
                    Err(error) => {
                        return Err(TestCaseError::fail(format!(
                            "fast path output was not a valid binary list: {error}\n{output}"
                        )));
                    }
                };
                proptest::prop_assert!(
                    !list.rust_binaries.is_empty(),
                    "fast path should emit at least one binary for {case:?}\n{output}"
                );
            }
            Ok(())
        })
        .unwrap();
}

fn arb_trailing_arg() -> impl Strategy<Value = &'static str> {
    prop_oneof![
        Just("--exact"),
        Just("--ignored"),
        Just("--include-ignored"),
        Just("--skip"),
        Just("--nocapture"),
        Just("--no-capture"),
        Just("--bogus-flag"),
        Just("--"),
        Just("foo"),
        Just("test_name"),
        Just("123"),
        Just("-"),
    ]
}

/// Arguments after `--` are still validated on the fast path, with the same
/// stdout, stderr, and exit code as the full path.
#[test]
fn proptest_binaries_only_test_binary_args_match_full_path() {
    let env_info = set_env_vars_for_test();
    let project = TempProject::new(&env_info).expect("created temp project");
    save_binaries_metadata(&env_info, &project);
    save_cargo_metadata(&project);

    let strategy = vec(arb_trailing_arg(), 0..=5);
    let mut runner = TestRunner::new(proptest_config(FAST_PATH_CASES));
    runner
        .run(&strategy, |args| {
            let make_cli = |force_full_path: bool| {
                let mut cli = make_binaries_list_cli(
                    &env_info,
                    &project,
                    MetadataMode::ReusedCargoMetadata,
                    "json",
                    force_full_path,
                );
                if !args.is_empty() {
                    cli.arg("--");
                    cli.args(args.iter().copied());
                }
                cli
            };

            let fast_output = make_cli(false).output();
            let full_output = make_cli(true).output();
            assert_same_output(
                &format!("trailing args {args:?}"),
                &fast_output,
                &full_output,
                &project,
            )?;
            Ok(())
        })
        .unwrap();
}

#[derive(Debug)]
struct VersionCase {
    required: &'static str,
    recommended: &'static str,
    current: &'static str,
    unknown_experimental: bool,
    override_version_check: bool,
}

fn arb_version_req() -> impl Strategy<Value = &'static str> {
    prop_oneof![
        Just("0.9.0"),
        Just("0.9.54"),
        Just("0.9.190"),
        Just("0.9.54-rc.1"),
        Just("not-a-version"),
    ]
}

fn arb_current_version() -> impl Strategy<Value = &'static str> {
    prop_oneof![
        Just("0.9.53"),
        Just("0.9.55"),
        Just("0.9.154"),
        Just("0.9.200"),
    ]
}

/// Version-only config validation (required/recommended versions and
/// experimental features) must match the full path across generated values.
#[test]
fn proptest_binaries_only_version_and_experimental_validation() {
    let env_info = set_env_vars_for_test();
    let project = TempProject::new(&env_info).expect("created temp project");
    save_binaries_metadata(&env_info, &project);
    save_cargo_metadata(&project);
    let config_path = project.workspace_root().join(".config/nextest.toml");

    let strategy = (
        arb_version_req(),
        arb_version_req(),
        arb_current_version(),
        any::<bool>(),
        any::<bool>(),
    )
        .prop_map(
            |(required, recommended, current, unknown_experimental, override_version_check)| {
                VersionCase {
                    required,
                    recommended,
                    current,
                    unknown_experimental,
                    override_version_check,
                }
            },
        );

    let mut runner = TestRunner::new(proptest_config(FAST_PATH_CASES));
    runner
        .run(&strategy, |case| {
            let experimental = if case.unknown_experimental {
                r#"["setup-scripts", "proptest-unknown-feature"]"#
            } else {
                r#"["setup-scripts"]"#
            };
            let config = format!(
                "nextest-version = {{ required = {:?}, recommended = {:?} }}\n\
                 experimental = {experimental}\n\
                 [profile.default]\n\
                 fail-fast = false\n",
                case.required, case.recommended,
            );
            fs::write(&config_path, config).expect("wrote generated nextest config");

            let make_cli = |force_full_path: bool| {
                let mut cli = make_binaries_list_cli(
                    &env_info,
                    &project,
                    MetadataMode::ReusedCargoMetadata,
                    "json",
                    force_full_path,
                );
                if case.override_version_check {
                    cli.arg("--override-version-check");
                }
                cli.env("__NEXTEST_TEST_VERSION", case.current);
                cli
            };

            let fast_output = make_cli(false).output();
            let full_output = make_cli(true).output();
            assert_same_output(
                &format!("version case {case:?}"),
                &fast_output,
                &full_output,
                &project,
            )?;
            Ok(())
        })
        .unwrap();
}
