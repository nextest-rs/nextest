// Copyright (c) The nextest Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Integration tests for the record-replay feature.
//!
//! These tests verify that nextest can record test runs to disk and replay them later.

use crate::{
    fixtures::{
        check_rerun_expanded_output, check_rerun_output, check_run_output,
        check_run_output_for_test_names, save_binaries_metadata, save_cargo_metadata,
    },
    temp_project::TempProject,
};
use camino::{Utf8Path, Utf8PathBuf};
use camino_tempfile::Utf8TempDir;
use eazip::{Archive, ArchiveWriter, CompressionMethod, write::FileOptions};
use fixture_data::models::RunProperties;
use integration_tests::{
    env::{TestEnvInfo, set_env_vars_for_test},
    nextest_cli::CargoNextestCli,
};
use nextest_metadata::NextestExitCode;
use nextest_runner::record::{
    BUILD_SCOPE_JSON_PATH, CARGO_METADATA_JSON_PATH, PORTABLE_MANIFEST_FILE_NAME,
    RERUN_INFO_JSON_PATH, RUN_LOG_FILE_NAME, STORE_ZIP_FILE_NAME, TEST_LIST_JSON_PATH,
    encode_workspace_path,
};
use regex::Regex;
use std::{
    collections::BTreeSet,
    fs::{self, File},
    io::{BufReader, Read as _},
    sync::LazyLock,
};

/// Expected files in the store.zip archive.
const EXPECTED_ARCHIVE_FILES: &[&str] = &[
    "meta/cargo-metadata.json",
    "meta/test-list.json",
    "meta/record-opts.json",
    "meta/build-scope.json",
    "meta/stdout.dict",
    "meta/stderr.dict",
    // out/ directory contains content-addressed output files (variable names).
];

/// Environment variable to override the nextest state directory.
///
/// This is the same constant as `nextest_runner::record::NEXTEST_STATE_DIR_ENV`.
const NEXTEST_STATE_DIR_ENV: &str = "NEXTEST_STATE_DIR";

/// Environment variable to force a specific run ID (for testing).
///
/// This is the same constant as in `nextest_runner::runner::imp`.
const FORCE_RUN_ID_ENV: &str = "__NEXTEST_FORCE_RUN_ID";

/// Environment variable to force a specific store format version in the
/// per-run metadata written to `runs.json.zst` (for testing).
///
/// This is the same constant as `FORCE_STORE_FORMAT_VERSION_ENV` in
/// `nextest_runner::record::format`.
const FORCE_STORE_FORMAT_VERSION_ENV: &str = "__NEXTEST_FORCE_STORE_FORMAT_VERSION";

/// Environment variable to enable redaction of dynamic fields (timestamps, durations, sizes).
///
/// When set to "1", nextest produces fixed-width placeholders for these fields,
/// preserving column alignment in the output.
const NEXTEST_REDACT_ENV: &str = "__NEXTEST_REDACT";

/// Regex for matching timestamps in output (e.g., "2026-01-17 12:24:08").
static TIMESTAMP_REGEX: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\d{4}-\d{2}-\d{2} \d{2}:\d{2}:\d{2}").unwrap());

/// Regex for matching bracketed durations in output (e.g., "[   0.024s]").
static BRACKETED_DURATION_REGEX: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\[\s*\d+\.\d+s\]").unwrap());

/// Regex for matching Cargo build times (e.g., "target(s) in 0.01s").
static CARGO_BUILD_TIME_REGEX: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"target\(s\) in \d+\.\d+s").unwrap());

/// Regex for matching "profile [optimized] target(s)", "profile [unoptimized +
/// partial debuginfo] target(s)", etc.
static CARGO_PROFILE_DESCRIPTION_REGEX: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"profile \[[^\]]*\] target\(s\)").unwrap());

/// User config content that enables recording.
///
/// The `record` experimental feature must be enabled AND `[record] enabled = true`
/// must be set for recording to occur.
const RECORD_USER_CONFIG: &str = r#"
[experimental]
record = true

[record]
enabled = true
"#;

/// Creates a user config file that enables recording.
///
/// Returns the temp dir (which must be kept alive) and the path to the config file.
fn create_record_user_config() -> (Utf8TempDir, Utf8PathBuf) {
    let temp_dir = camino_tempfile::Builder::new()
        .prefix("nextest-record-config-")
        .tempdir()
        .expect("created temp dir for record user config");

    let config_path = temp_dir.path().join("config.toml");
    fs::write(&config_path, RECORD_USER_CONFIG).expect("wrote record user config file");

    (temp_dir, config_path)
}

/// Creates a base directory inside the temp project and returns its path.
///
/// Tests set `NEXTEST_STATE_DIR` to this path to override the default state directory and ensure
/// recordings are stored within the temp directory, making cleanup automatic and path redaction
/// simple.
fn create_cache_dir(p: &TempProject) -> Utf8PathBuf {
    let cache_dir = p.temp_root().join("cache");
    std::fs::create_dir_all(&cache_dir).expect("cache directory should be created");
    cache_dir
}

/// Returns a CLI builder with the manifest path set.
fn cli_for_project(env_info: &TestEnvInfo, p: &TempProject) -> CargoNextestCli {
    let mut cli = CargoNextestCli::for_test(env_info);
    cli.args(["--manifest-path", p.manifest_path().as_str()]);
    cli
}

/// Returns a CLI builder with recording enabled and the recordings directory configured.
///
/// This helper does the following.
/// 1. Sets the manifest path.
/// 2. Sets `--user-config-file` to the provided config path (which must have
///    `[experimental] record = true` and `[record] enabled = true`).
/// 3. Sets `NEXTEST_STATE_DIR` to a directory inside the temp project to override the default
///    state directory.
/// 4. Optionally sets `__NEXTEST_FORCE_RUN_ID` for deterministic run IDs.
/// 5. Sets `__NEXTEST_REDACT=1` to produce fixed-width placeholders for
///    timestamps, durations, and sizes, preserving column alignment.
fn cli_with_recording(
    env_info: &TestEnvInfo,
    p: &TempProject,
    state_dir: &Utf8Path,
    user_config_path: &Utf8Path,
    run_id: Option<&str>,
) -> CargoNextestCli {
    let mut cli = cli_for_project(env_info, p);
    cli.args(["--user-config-file", user_config_path.as_str()]);
    cli.env(NEXTEST_STATE_DIR_ENV, state_dir.as_str());
    cli.env(NEXTEST_REDACT_ENV, "1");
    if let Some(run_id) = run_id {
        cli.env(FORCE_RUN_ID_ENV, run_id);
    }
    cli
}

/// Returns the runs directory within the record store.
///
/// When using `NEXTEST_STATE_DIR`, recordings are stored at the following path.
/// `$NEXTEST_STATE_DIR/projects/<encoded-workspace>/records/runs/`
fn find_runs_dir(state_dir: &Utf8Path) -> Option<Utf8PathBuf> {
    // The runs directory is at: state_dir/projects/<encoded>/records/runs
    let projects_dir = state_dir.join("projects");
    if !projects_dir.exists() {
        return None;
    }

    // There should be exactly one encoded workspace directory.
    let entries: Vec<_> = std::fs::read_dir(&projects_dir)
        .ok()?
        .filter_map(|e| e.ok())
        .filter(|e| e.file_type().map(|t| t.is_dir()).unwrap_or(false))
        .collect();

    if entries.len() != 1 {
        return None;
    }

    let encoded_dir = Utf8PathBuf::try_from(entries[0].path()).ok()?;
    let runs_dir = encoded_dir.join("records").join("runs");
    if runs_dir.exists() {
        Some(runs_dir)
    } else {
        None
    }
}

/// Counts runs from store list output.
///
/// Counts lines that look like run entries (start with spaces followed by 8 hex chars).
fn count_runs(output: &str) -> usize {
    // The store list output has lines like:
    //   ed48d519  2026-01-16 11:20:29      0.011s      10 KB  1 passed
    // We look for lines that start with spaces followed by 8 hex characters.
    static SHORT_ID_REGEX: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"^\s+[0-9a-f]{8}\s").unwrap());
    output
        .lines()
        .filter(|line| SHORT_ID_REGEX.is_match(line))
        .count()
}

/// Redacts dynamic fields from output for snapshot comparison.
///
/// This function redacts:
/// - Temp root paths with `[TEMP_DIR]`
/// - Timestamps with `XXXX-XX-XX XX:XX:XX` (19 chars, preserving width)
/// - Bracketed durations like `[   0.024s]` with same-width placeholders
/// - Cargo build times like `target(s) in 0.01s` with `target(s) in [ELAPSED]`
///
/// Store list/info output (timestamps, durations, sizes, paths) is redacted by
/// the Redactor infrastructure when `__NEXTEST_REDACT=1` is set. This function
/// handles additional dynamic fields in replay output.
fn redact_dynamic_fields(output: &str, temp_root: &Utf8Path) -> String {
    let output: String = output
        .lines()
        .filter(|line| {
            if line.contains("Blocking waiting for file lock") {
                return false;
            }
            // Cargo warnings from the fixture Cargo.toml files appear in
            // non-deterministic order, and exactly which ones appear depends on
            // the Cargo version. The trailing "<pkg> (manifest) generated N
            // warning" summary lines (emitted by Cargo 1.98+ for manifest-level
            // warnings) are filtered for the same reason.
            if line.contains("only one of `license` or `license-file` is necessary")
                || line.contains("no edition set: defaulting to the 2015 edition")
                || line.contains("`package.edition` is unspecified")
                || line.contains("`license` should be used if the package license")
                || line.contains("`license-file` should be used if the package uses")
                || line.contains("See https://doc.rust-lang.org/cargo/reference/manifest.html")
                || line.contains("(manifest) generated")
            {
                return false;
            }
            true
        })
        .collect::<Vec<_>>()
        .join("\n");

    // Replace raw temp root paths, keeping suffixes with normalized slashes.
    let temp_root_escaped = regex::escape(temp_root.as_str());
    let temp_root_regex = Regex::new(&format!(r"{}(?<suffix>[^\s]*)", temp_root_escaped)).unwrap();
    let output = temp_root_regex.replace_all(&output, |caps: &regex::Captures| {
        let suffix = caps.name("suffix").map_or("", |m| m.as_str());
        let normalized_suffix = suffix.replace('\\', "/");
        format!("[TEMP_DIR]{normalized_suffix}")
    });

    // Also replace the encoded form of the temp root (used in recordings directory
    // names). Match an optional trailing `_s` (encoded `/`) or `_b` (encoded
    // `\`) as part of the temp root, since the encoded path typically includes
    // the trailing separator.
    //
    // Canonicalize first to match the behavior of nextest itself. (In
    // particular, Windows paths get the `\\?\` prefix when canonicalized.)
    let temp_root_canonical = temp_root.canonicalize_utf8().expect("temp_root is valid");
    let temp_root_encoded = encode_workspace_path(&temp_root_canonical);
    let temp_root_encoded_escaped = regex::escape(&temp_root_encoded);
    let temp_root_encoded_regex = Regex::new(&format!(
        r"{}(?<sep>_s|_b)?(?<suffix>[^\s]*)",
        temp_root_encoded_escaped
    ))
    .unwrap();
    let output = temp_root_encoded_regex.replace_all(&output, |caps: &regex::Captures| {
        let sep = if caps.name("sep").is_some() {
            "[SEP_ENCODED]"
        } else {
            ""
        };
        let suffix = caps.name("suffix").map_or("", |m| m.as_str());
        let normalized_suffix = suffix.replace('\\', "/");
        format!("[TEMP_DIR_ENCODED]{sep}{normalized_suffix}")
    });

    let output = TIMESTAMP_REGEX.replace_all(&output, "XXXX-XX-XX XX:XX:XX");

    let output = BRACKETED_DURATION_REGEX.replace_all(&output, |caps: &regex::Captures| {
        let matched = caps.get(0).unwrap().as_str();
        let width = matched.len();
        let inner_width = width - 2;
        let placeholder = "duration";
        let padding = inner_width.saturating_sub(placeholder.len());
        let left_pad = padding.div_ceil(2);
        let right_pad = padding.saturating_sub(left_pad);
        format!(
            "[{}{}{}]",
            " ".repeat(left_pad),
            placeholder,
            " ".repeat(right_pad)
        )
    });

    let output =
        CARGO_PROFILE_DESCRIPTION_REGEX.replace_all(&output, "profile [PROFILE_DESC] target(s)");
    let output = CARGO_BUILD_TIME_REGEX.replace_all(&output, "target(s) in [ELAPSED]");

    output.to_string()
}

// --- Tests ---

#[test]
fn test_redact_dynamic_fields_filters_manifest_warnings() {
    let temp_dir = camino_tempfile::Builder::new()
        .prefix("nextest-record-redact-")
        .tempdir()
        .expect("created temp dir for redaction test");

    let output = [
        "info: rerun: inheriting build scope from original run: (default scope)",
        "warning: [TEMP_DIR]/src/derive/Cargo.toml: no edition set: defaulting to the 2015 edition while the latest is 2024",
        "warning: [TEMP_DIR]/src/derive/Cargo.toml: `package.edition` is unspecified, defaulting to `2015` while the latest is `2024`",
        "warning: `nextest-derive` (manifest) generated 1 warning",
        "warning: `fixture-project` (manifest) generated 1 warning",
        "    Finished `test` profile [unoptimized + debuginfo] target(s) in 0.08s",
    ]
    .join("\n");

    assert_eq!(
        redact_dynamic_fields(&output, temp_dir.path()),
        "info: rerun: inheriting build scope from original run: (default scope)\n    Finished `test` profile [PROFILE_DESC] target(s) in [ELAPSED]"
    );
}

#[test]
fn test_redact_dynamic_fields_cargo_profile_description() {
    let temp_dir = camino_tempfile::Builder::new()
        .prefix("nextest-record-redact-")
        .tempdir()
        .expect("created temp dir for redaction test");

    let cases = [
        (
            "    Finished `test` profile [unoptimized + debuginfo] target(s) in 0.08s",
            "    Finished `test` profile [PROFILE_DESC] target(s) in [ELAPSED]",
        ),
        (
            "    Finished `test` profile [unoptimized + partial debuginfo] target(s) in 0.08s",
            "    Finished `test` profile [PROFILE_DESC] target(s) in [ELAPSED]",
        ),
        (
            "    Finished `test` profile [unoptimized] target(s) in 0.08s",
            "    Finished `test` profile [PROFILE_DESC] target(s) in [ELAPSED]",
        ),
        (
            "    Finished `release` profile [optimized] target(s) in 12.34s",
            "    Finished `release` profile [PROFILE_DESC] target(s) in [ELAPSED]",
        ),
    ];

    for (input, expected) in cases {
        assert_eq!(
            redact_dynamic_fields(input, temp_dir.path()),
            expected,
            "redacting {input:?}"
        );
    }
}

/// Full record-replay cycle.
///
/// Coverage: Basic recording, archive creation, store list/info, replay with default
/// and explicit run ID, run ID prefix resolution, fixture model verification of outputs.
#[test]
fn test_record_replay_cycle() {
    let env_info = set_env_vars_for_test();
    let p = TempProject::new(&env_info).unwrap();
    let cache_dir = create_cache_dir(&p);
    let temp_root = p.temp_root();
    let (_user_config_dir, user_config_path) = create_record_user_config();

    // Use deterministic run ID for reproducible tests.
    const RUN_ID: &str = "10000001-0000-0000-0000-000000000001";

    // Record a run with the full test suite (matching what the fixture model expects).
    let run_output = cli_with_recording(&env_info, &p, &cache_dir, &user_config_path, Some(RUN_ID))
        .args(["run", "--workspace", "--all-targets"])
        .unchecked(true)
        .output();
    assert_eq!(
        run_output.exit_status.code(),
        Some(NextestExitCode::TEST_RUN_FAILED),
        "run should fail due to failing tests: {run_output}"
    );

    // Verify store list shows one run.
    let list_output = cli_with_recording(&env_info, &p, &cache_dir, &user_config_path, None)
        .args(["store", "list"])
        .output();
    assert!(
        list_output.exit_status.success(),
        "store list should succeed"
    );
    insta::assert_snapshot!(
        "store_list_single_run",
        redact_dynamic_fields(&list_output.stdout_as_str(), temp_root)
    );

    // Verify store info shows detailed run info including CLI and env vars.
    let info_output = cli_with_recording(&env_info, &p, &cache_dir, &user_config_path, None)
        .args(["store", "info", "latest"])
        .output();
    assert!(
        info_output.exit_status.success(),
        "store info should succeed"
    );
    insta::assert_snapshot!(
        "store_info_single_run",
        redact_dynamic_fields(&info_output.stdout_as_str(), temp_root)
    );

    // Verify store list -v output.
    let list_verbose_output =
        cli_with_recording(&env_info, &p, &cache_dir, &user_config_path, None)
            .args(["store", "list", "-v"])
            .output();
    assert!(
        list_verbose_output.exit_status.success(),
        "store list -v should succeed"
    );
    insta::assert_snapshot!(
        "store_list_verbose_single_run",
        redact_dynamic_fields(&list_verbose_output.stdout_as_str(), temp_root)
    );

    // Replay with default (most recent) and verify against fixture model.
    // Note: Replay output goes to stdout, not stderr. Replay shows SKIP lines for
    // skipped tests, so we use ALLOW_SKIPPED_NAMES_IN_OUTPUT to permit that.
    let replay_output = cli_with_recording(&env_info, &p, &cache_dir, &user_config_path, None)
        .args(["replay", "--status-level", "all"])
        .output();
    assert!(
        replay_output.exit_status.success(),
        "replay should succeed: {replay_output}"
    );
    // Verify replay output matches expected test results from fixture data.
    check_run_output(
        &replay_output.stdout,
        RunProperties::ALLOW_SKIPPED_NAMES_IN_OUTPUT,
    );

    // Replay with explicit full run ID (should produce same output).
    let replay_explicit = cli_with_recording(&env_info, &p, &cache_dir, &user_config_path, None)
        .args(["replay", "--run-id", RUN_ID, "--status-level", "all"])
        .output();
    assert!(
        replay_explicit.exit_status.success(),
        "replay with explicit ID should succeed: {replay_explicit}"
    );
    check_run_output(
        &replay_explicit.stdout,
        RunProperties::ALLOW_SKIPPED_NAMES_IN_OUTPUT,
    );

    // Replay with run ID prefix (first 4 chars).
    let replay_prefix = cli_with_recording(&env_info, &p, &cache_dir, &user_config_path, None)
        .args(["replay", "--run-id", "1000", "--status-level", "all"])
        .output();
    assert!(
        replay_prefix.exit_status.success(),
        "replay with prefix should succeed: {replay_prefix}"
    );
    check_run_output(
        &replay_prefix.stdout,
        RunProperties::ALLOW_SKIPPED_NAMES_IN_OUTPUT,
    );

    // Replay with explicit "latest" (should produce same output as default).
    let replay_latest = cli_with_recording(&env_info, &p, &cache_dir, &user_config_path, None)
        .args(["replay", "-R", "latest", "--status-level", "all"])
        .output();
    assert!(
        replay_latest.exit_status.success(),
        "replay with -R latest should succeed: {replay_latest}"
    );
    check_run_output(
        &replay_latest.stdout,
        RunProperties::ALLOW_SKIPPED_NAMES_IN_OUTPUT,
    );

    // Verify archive structure.
    let runs_dir = find_runs_dir(&cache_dir).expect("runs directory should exist");
    let run_dirs: Vec<_> = std::fs::read_dir(&runs_dir)
        .unwrap()
        .filter_map(|e| e.ok())
        .filter(|e| e.file_type().map(|t| t.is_dir()).unwrap_or(false))
        .collect();
    assert_eq!(
        run_dirs.len(),
        1,
        "should have exactly one run directory: {:?}",
        run_dirs
    );

    let run_dir = Utf8PathBuf::try_from(run_dirs[0].path()).unwrap();
    assert!(
        run_dir.join("store.zip").exists(),
        "store.zip should exist in {run_dir}"
    );
    assert!(
        run_dir.join("run.log.zst").exists(),
        "run.log.zst should exist in {run_dir}"
    );

    // Verify archive contains all expected metadata files.
    let store_zip = run_dir.join("store.zip");
    let file = std::fs::File::open(&store_zip).unwrap();
    let archive = Archive::new(BufReader::new(file)).unwrap();
    let archive_files: Vec<_> = archive
        .entries()
        .iter()
        .map(|m| m.name().to_string())
        .collect();

    for expected in EXPECTED_ARCHIVE_FILES {
        assert!(
            archive_files.iter().any(|f| f == *expected),
            "archive should contain {expected}, found: {archive_files:?}"
        );
    }

    // Verify out/ directory exists and has content-addressed files.
    let out_files: Vec<_> = archive_files
        .iter()
        .filter(|f| f.starts_with("out/"))
        .collect();
    assert!(
        !out_files.is_empty(),
        "archive should contain output files in out/"
    );

    assert_eq!(
        read_build_scope(&runs_dir, RUN_ID),
        serde_json::json!({
            "build-kind": "cargo",
            "scope": {
                "packages": { "workspace": true },
                "targets": { "all-targets": true },
            },
        }),
        "store.zip should record the build scope"
    );

    // Create a portable recording with the default filename.
    // Use current_dir to write into temp_root rather than the repo root.
    let default_archive_filename = format!("nextest-run-{RUN_ID}.zip");
    let portable_recording_path = temp_root.join(&default_archive_filename);
    let mut cli = cli_with_recording(&env_info, &p, &cache_dir, &user_config_path, None);
    cli.args(["store", "export", RUN_ID]);
    cli.current_dir(temp_root);
    let portable_output = cli.output();
    assert!(
        portable_output.exit_status.success(),
        "store export should succeed: {portable_output}"
    );

    // Verify the portable recording was created with the expected name.
    assert!(
        portable_recording_path.exists(),
        "portable recording should exist at {portable_recording_path}"
    );

    // Verify stderr mentions the archive filename and size.
    let stderr = portable_output.stderr_as_str();
    assert!(
        stderr.contains(&default_archive_filename),
        "stderr should mention archive filename: {stderr}"
    );
    assert!(
        stderr.contains("bytes"),
        "stderr should mention size: {stderr}"
    );

    // Verify the portable recording contains exactly the expected files.
    let portable_file = File::open(&portable_recording_path).unwrap();
    let mut portable_recording = Archive::new(BufReader::new(portable_file)).unwrap();
    let portable_files: BTreeSet<_> = portable_recording
        .entries()
        .iter()
        .map(|m| m.name().to_string())
        .collect();

    let expected_portable_files: BTreeSet<_> = ["manifest.json", "store.zip", "run.log.zst"]
        .into_iter()
        .map(String::from)
        .collect();
    assert_eq!(
        portable_files, expected_portable_files,
        "portable recording should contain exactly the expected files"
    );

    // Verify manifest.json has the expected structure.
    let mut manifest_file = portable_recording.get_by_name("manifest.json").unwrap();
    let mut manifest_content = String::new();
    manifest_file
        .read()
        .unwrap()
        .read_to_string(&mut manifest_content)
        .unwrap();
    let manifest: serde_json::Value = serde_json::from_str(&manifest_content).unwrap();
    // format-version is now a struct with major and minor fields.
    assert_eq!(
        manifest["format-version"]["major"].as_u64(),
        Some(1),
        "manifest format-version major should be 1"
    );
    assert_eq!(
        manifest["format-version"]["minor"].as_u64(),
        Some(1),
        "manifest format-version minor should be 1"
    );
    assert_eq!(
        manifest["run"]["run-id"].as_str(),
        Some(RUN_ID),
        "manifest run-id should match"
    );
    assert_eq!(
        manifest["run"].get("build-scope-args"),
        None,
        "manifest run should not carry build scope args (the scope is in the inner store.zip)"
    );
    assert_eq!(
        manifest["run"].get("build-scope"),
        None,
        "manifest run should not carry a build scope (the scope is in the inner store.zip)"
    );

    // portable_recording_path does not need to be cleaned up, since
    // it is under temp_root which is automatically cleaned
    // up when TempProject is dropped.

    // Test storing the archive with the --archive-file option.
    let custom_archive_path = temp_root.join("custom-archive.zip");
    let custom_output = cli_with_recording(&env_info, &p, &cache_dir, &user_config_path, None)
        .args([
            "store",
            "export",
            RUN_ID,
            "--archive-file",
            custom_archive_path.as_str(),
        ])
        .output();
    assert!(
        custom_output.exit_status.success(),
        "store export with --archive-file should succeed: {custom_output}"
    );
    assert!(
        custom_archive_path.exists(),
        "custom archive should exist at {custom_archive_path}"
    );
}

/// Error handling.
///
/// Coverage: Empty store, invalid run ID, nonexistent run ID. Snapshots for error messages.
#[test]
fn test_error_handling() {
    let env_info = set_env_vars_for_test();
    let p = TempProject::new(&env_info).unwrap();
    let cache_dir = create_cache_dir(&p);
    let temp_root = p.temp_root();
    let (_user_config_dir, user_config_path) = create_record_user_config();

    // Use deterministic run ID for reproducible tests.
    const RUN_ID: &str = "20000001-0000-0000-0000-000000000001";

    // Replay on empty store should fail with helpful error.
    let replay_empty = cli_with_recording(&env_info, &p, &cache_dir, &user_config_path, None)
        .args(["replay"])
        .unchecked(true)
        .output();
    assert!(
        !replay_empty.exit_status.success(),
        "replay on empty store should fail"
    );
    insta::assert_snapshot!(
        "error_replay_empty_store",
        redact_dynamic_fields(&replay_empty.stderr_as_str(), temp_root)
    );

    // Store list on empty store should succeed with empty output.
    let list_empty = cli_with_recording(&env_info, &p, &cache_dir, &user_config_path, None)
        .args(["store", "list"])
        .output();
    assert!(
        list_empty.exit_status.success(),
        "store list on empty store should succeed"
    );
    insta::assert_snapshot!(
        "store_list_empty",
        redact_dynamic_fields(&list_empty.stdout_as_str(), temp_root)
    );

    // Store list -v on empty store should succeed.
    let list_verbose_empty = cli_with_recording(&env_info, &p, &cache_dir, &user_config_path, None)
        .args(["store", "list", "-v"])
        .output();
    assert!(
        list_verbose_empty.exit_status.success(),
        "store list -v on empty store should succeed"
    );
    insta::assert_snapshot!(
        "store_list_verbose_empty",
        redact_dynamic_fields(&list_verbose_empty.stdout_as_str(), temp_root)
    );

    // Create a recording for remaining error tests.
    let recording = cli_with_recording(&env_info, &p, &cache_dir, &user_config_path, Some(RUN_ID))
        .args(["run", "-E", "test(=test_success)"])
        .output();
    assert!(
        recording.exit_status.success(),
        "recording should succeed: {recording}"
    );

    // Invalid run ID format should fail with helpful error.
    let replay_invalid = cli_with_recording(&env_info, &p, &cache_dir, &user_config_path, None)
        .args(["replay", "--run-id", "not-a-uuid!!!"])
        .unchecked(true)
        .output();
    assert!(
        !replay_invalid.exit_status.success(),
        "replay with invalid run ID should fail"
    );
    insta::assert_snapshot!(
        "error_replay_invalid_run_id",
        redact_dynamic_fields(&replay_invalid.stderr_as_str(), temp_root)
    );

    // Valid UUID format but nonexistent should fail with helpful error.
    let replay_nonexistent = cli_with_recording(&env_info, &p, &cache_dir, &user_config_path, None)
        .args(["replay", "--run-id", "00000000-0000-0000-0000-000000000000"])
        .unchecked(true)
        .output();
    assert!(
        !replay_nonexistent.exit_status.success(),
        "replay with nonexistent run ID should fail"
    );
    insta::assert_snapshot!(
        "error_replay_nonexistent_run_id",
        redact_dynamic_fields(&replay_nonexistent.stderr_as_str(), temp_root)
    );
}

/// Replay options.
///
/// Coverage: `--status-level`, `--failure-output`, `--success-output`, `--no-capture`, `--exit-code`.
/// Uses fixture model for verification with the full test suite.
#[test]
fn test_replay_options() {
    let env_info = set_env_vars_for_test();
    let p = TempProject::new(&env_info).unwrap();
    let cache_dir = create_cache_dir(&p);
    let (_user_config_dir, user_config_path) = create_record_user_config();

    // Use deterministic run ID for reproducible tests.
    const RUN_ID: &str = "30000001-0000-0000-0000-000000000001";

    // Record a run with the full test suite (matching what the fixture model expects).
    let run_output = cli_with_recording(&env_info, &p, &cache_dir, &user_config_path, Some(RUN_ID))
        .args(["run", "--workspace", "--all-targets"])
        .unchecked(true)
        .output();
    assert_eq!(
        run_output.exit_status.code(),
        Some(NextestExitCode::TEST_RUN_FAILED),
        "run should fail due to failing tests: {run_output}"
    );

    // Test --status-level=fail (should show only failures in status lines).
    // Note: Replay output goes to stdout. With --status-level=fail, only failures
    // appear in status lines, so we can't use the full fixture model here.
    let replay_fail_only = cli_with_recording(&env_info, &p, &cache_dir, &user_config_path, None)
        .args(["replay", "--status-level", "fail"])
        .output();
    assert!(
        replay_fail_only.exit_status.success(),
        "replay itself should succeed: {replay_fail_only}"
    );

    // Test --status-level=pass (should show passes and failures).
    let replay_pass_level = cli_with_recording(&env_info, &p, &cache_dir, &user_config_path, None)
        .args(["replay", "--status-level", "pass"])
        .output();
    assert!(
        replay_pass_level.exit_status.success(),
        "replay with --status-level=pass should succeed: {replay_pass_level}"
    );

    // Test --status-level=all with --failure-output=final (failures grouped at end).
    // Note: Replay output goes to stdout, not stderr. Replay shows SKIP lines for
    // skipped tests, so we use ALLOW_SKIPPED_NAMES_IN_OUTPUT.
    let replay_failure_final =
        cli_with_recording(&env_info, &p, &cache_dir, &user_config_path, None)
            .args([
                "replay",
                "--failure-output",
                "final",
                "--status-level",
                "all",
            ])
            .output();
    assert!(
        replay_failure_final.exit_status.success(),
        "replay with --failure-output=final should succeed: {replay_failure_final}"
    );
    check_run_output(
        &replay_failure_final.stdout,
        RunProperties::ALLOW_SKIPPED_NAMES_IN_OUTPUT,
    );

    // Test --success-output=immediate (success output shown inline).
    let replay_success_immediate =
        cli_with_recording(&env_info, &p, &cache_dir, &user_config_path, None)
            .args([
                "replay",
                "--success-output",
                "immediate",
                "--status-level",
                "all",
            ])
            .output();
    assert!(
        replay_success_immediate.exit_status.success(),
        "replay with --success-output=immediate should succeed: {replay_success_immediate}"
    );
    check_run_output(
        &replay_success_immediate.stdout,
        RunProperties::ALLOW_SKIPPED_NAMES_IN_OUTPUT,
    );

    // Test --no-capture (simulated: immediate output, no indent).
    let replay_no_capture = cli_with_recording(&env_info, &p, &cache_dir, &user_config_path, None)
        .args(["replay", "--no-capture", "--status-level", "all"])
        .output();
    assert!(
        replay_no_capture.exit_status.success(),
        "replay with --no-capture should succeed: {replay_no_capture}"
    );
    check_run_output(
        &replay_no_capture.stdout,
        RunProperties::ALLOW_SKIPPED_NAMES_IN_OUTPUT,
    );

    // Test --exit-code returns the original run's exit code.
    // Without --exit-code, replay always returns 0.
    let replay_no_exit_flag =
        cli_with_recording(&env_info, &p, &cache_dir, &user_config_path, None)
            .args(["replay"])
            .output();
    assert!(
        replay_no_exit_flag.exit_status.success(),
        "replay without --exit-code should succeed"
    );

    // With --exit-code, replay returns the original run's exit code (non-zero due to failures).
    let replay_with_exit_flag =
        cli_with_recording(&env_info, &p, &cache_dir, &user_config_path, None)
            .args(["replay", "--exit-code"])
            .unchecked(true)
            .output();
    assert_eq!(
        replay_with_exit_flag.exit_status.code(),
        Some(NextestExitCode::TEST_RUN_FAILED),
        "--exit-code should return original run's non-zero exit: {replay_with_exit_flag}"
    );
}

/// Exit code edge cases.
///
/// Coverage: `--exit-code` with all tests passing, no tests run (both fail and pass behaviors).
#[test]
fn test_exit_code_edge_cases() {
    let env_info = set_env_vars_for_test();
    let p = TempProject::new(&env_info).unwrap();
    let cache_dir = create_cache_dir(&p);
    let (_user_config_dir, user_config_path) = create_record_user_config();

    // Use deterministic run IDs for reproducible tests.
    const RUN_ID_PASS: &str = "40000001-0000-0000-0000-000000000001";
    const RUN_ID_NO_TESTS_DEFAULT: &str = "40000002-0000-0000-0000-000000000002";
    const RUN_ID_NO_TESTS_FAIL: &str = "40000003-0000-0000-0000-000000000003";
    const RUN_ID_NO_TESTS_PASS: &str = "40000004-0000-0000-0000-000000000004";

    // Record a run where all tests pass.
    let pass_recording = cli_with_recording(
        &env_info,
        &p,
        &cache_dir,
        &user_config_path,
        Some(RUN_ID_PASS),
    )
    .args(["run", "-E", "test(=test_success)"])
    .output();
    assert!(
        pass_recording.exit_status.success(),
        "all-pass recording should succeed: {pass_recording}"
    );

    // Replay with --exit-code should return 0 for an all-pass run.
    let replay_all_pass = cli_with_recording(&env_info, &p, &cache_dir, &user_config_path, None)
        .args(["replay", "--run-id", RUN_ID_PASS, "--exit-code"])
        .output();
    assert!(
        replay_all_pass.exit_status.success(),
        "--exit-code should return 0 for all-pass run: {replay_all_pass}"
    );

    // Record a run with no tests matching and default --no-tests behavior (fail).
    // The default for --no-tests is "fail", so we should get exit code 4.
    let no_tests_default = cli_with_recording(
        &env_info,
        &p,
        &cache_dir,
        &user_config_path,
        Some(RUN_ID_NO_TESTS_DEFAULT),
    )
    .args(["run", "-E", "test(=nonexistent_test_that_does_not_exist)"])
    .unchecked(true)
    .output();
    assert_eq!(
        no_tests_default.exit_status.code(),
        Some(NextestExitCode::NO_TESTS_RUN),
        "no tests with default --no-tests should return exit code 4: {no_tests_default}"
    );

    // Replay with --exit-code should return exit code 4 (NO_TESTS_RUN).
    // This tests the default behavior without explicit --no-tests flag.
    let replay_no_tests_default =
        cli_with_recording(&env_info, &p, &cache_dir, &user_config_path, None)
            .args(["replay", "--run-id", RUN_ID_NO_TESTS_DEFAULT, "--exit-code"])
            .unchecked(true)
            .output();
    assert_eq!(
        replay_no_tests_default.exit_status.code(),
        Some(NextestExitCode::NO_TESTS_RUN),
        "--exit-code should return 4 for no-tests-run with default behavior: {replay_no_tests_default}"
    );

    // Record a run with no tests matching and explicit --no-tests=fail (exit code 4).
    let no_tests_fail = cli_with_recording(
        &env_info,
        &p,
        &cache_dir,
        &user_config_path,
        Some(RUN_ID_NO_TESTS_FAIL),
    )
    .args([
        "run",
        "-E",
        "test(=another_nonexistent_test)",
        "--no-tests=fail",
    ])
    .unchecked(true)
    .output();
    assert_eq!(
        no_tests_fail.exit_status.code(),
        Some(NextestExitCode::NO_TESTS_RUN),
        "no tests with --no-tests=fail should return exit code 4: {no_tests_fail}"
    );

    // Replay with --exit-code should return exit code 4 (NO_TESTS_RUN).
    let replay_no_tests_fail =
        cli_with_recording(&env_info, &p, &cache_dir, &user_config_path, None)
            .args(["replay", "--run-id", RUN_ID_NO_TESTS_FAIL, "--exit-code"])
            .unchecked(true)
            .output();
    assert_eq!(
        replay_no_tests_fail.exit_status.code(),
        Some(NextestExitCode::NO_TESTS_RUN),
        "--exit-code should return 4 for no-tests-run with explicit fail behavior: {replay_no_tests_fail}"
    );

    // Record a run with no tests matching and --no-tests=pass (exit code 0).
    let no_tests_pass = cli_with_recording(
        &env_info,
        &p,
        &cache_dir,
        &user_config_path,
        Some(RUN_ID_NO_TESTS_PASS),
    )
    .args([
        "run",
        "-E",
        "test(=another_nonexistent_test)",
        "--no-tests=pass",
    ])
    .output();
    assert!(
        no_tests_pass.exit_status.success(),
        "no tests with --no-tests=pass should return 0: {no_tests_pass}"
    );

    // Replay with --exit-code should return 0 for no-tests-run with pass behavior.
    let replay_no_tests_pass =
        cli_with_recording(&env_info, &p, &cache_dir, &user_config_path, None)
            .args(["replay", "--run-id", RUN_ID_NO_TESTS_PASS, "--exit-code"])
            .output();
    assert!(
        replay_no_tests_pass.exit_status.success(),
        "--exit-code should return 0 for no-tests-run with pass behavior: {replay_no_tests_pass}"
    );
}

/// Store management and pruning.
///
/// Coverage: Multiple recordings, store list with multiple runs, prune dry-run, prune execution.
#[test]
fn test_store_management() {
    let env_info = set_env_vars_for_test();
    let p = TempProject::new(&env_info).unwrap();
    let cache_dir = create_cache_dir(&p);
    let temp_root = p.temp_root();
    let (_user_config_dir, user_config_path) = create_record_user_config();

    // Use deterministic run IDs for reproducible tests.
    const RUN_IDS: [&str; 3] = [
        "50000001-0000-0000-0000-000000000001",
        "50000002-0000-0000-0000-000000000002",
        "50000003-0000-0000-0000-000000000003",
    ];

    // Create 3 recordings with slightly different test sets for variety.
    let filters = [
        "test(=test_success)",
        "test(=test_cwd)",
        "test(=test_success) | test(=test_cwd)",
    ];
    for (run_id, filter) in RUN_IDS.iter().zip(filters.iter()) {
        let output = cli_with_recording(&env_info, &p, &cache_dir, &user_config_path, Some(run_id))
            .args(["run", "-E", filter])
            .output();
        assert!(
            output.exit_status.success(),
            "recording with filter {filter} should succeed: {output}"
        );
    }

    // Verify store list shows 3 runs with snapshot.
    let list_output = cli_with_recording(&env_info, &p, &cache_dir, &user_config_path, None)
        .args(["store", "list"])
        .output();
    assert!(list_output.exit_status.success());
    insta::assert_snapshot!(
        "store_list_multiple_runs",
        redact_dynamic_fields(&list_output.stdout_as_str(), temp_root)
    );
    assert_eq!(
        count_runs(&list_output.stdout_as_str()),
        3,
        "should have 3 runs"
    );

    // Store list -v with multiple runs.
    let list_verbose_output =
        cli_with_recording(&env_info, &p, &cache_dir, &user_config_path, None)
            .args(["store", "list", "-v"])
            .output();
    assert!(list_verbose_output.exit_status.success());
    insta::assert_snapshot!(
        "store_list_verbose_multiple_runs",
        redact_dynamic_fields(&list_verbose_output.stdout_as_str(), temp_root)
    );

    // Prune dry-run should show what would be deleted but not delete.
    let prune_dry = cli_with_recording(&env_info, &p, &cache_dir, &user_config_path, None)
        .args(["store", "prune", "--dry-run"])
        .output();
    assert!(prune_dry.exit_status.success());
    insta::assert_snapshot!(
        "store_prune_dry_run",
        redact_dynamic_fields(&prune_dry.stdout_as_str(), temp_root)
    );

    // Verify still 3 runs after dry-run.
    let list_after_dry = cli_with_recording(&env_info, &p, &cache_dir, &user_config_path, None)
        .args(["store", "list"])
        .output();
    assert_eq!(
        count_runs(&list_after_dry.stdout_as_str()),
        3,
        "dry-run should not delete"
    );

    // Actual prune (default policy keeps all 3 since limits aren't exceeded).
    let prune_output = cli_with_recording(&env_info, &p, &cache_dir, &user_config_path, None)
        .args(["store", "prune"])
        .output();
    assert!(prune_output.exit_status.success());
    insta::assert_snapshot!(
        "store_prune_nothing_to_delete",
        redact_dynamic_fields(&prune_output.stderr_as_str(), temp_root)
    );
}

/// Stress runs.
///
/// Coverage: Stress run recording, replay with iteration metadata.
#[test]
fn test_stress_runs() {
    let env_info = set_env_vars_for_test();
    let p = TempProject::new(&env_info).unwrap();
    let cache_dir = create_cache_dir(&p);
    let temp_root = p.temp_root();
    let (_user_config_dir, user_config_path) = create_record_user_config();

    // Use deterministic run ID for reproducible tests.
    const RUN_ID: &str = "60000001-0000-0000-0000-000000000001";

    // Record a stress run with 5 iterations.
    let stress_output =
        cli_with_recording(&env_info, &p, &cache_dir, &user_config_path, Some(RUN_ID))
            .args(["run", "--stress-count", "5", "-E", "test(=test_success)"])
            .output();
    assert!(
        stress_output.exit_status.success(),
        "stress run should succeed: {stress_output}"
    );

    // Store list should show stress run metadata.
    let list_output = cli_with_recording(&env_info, &p, &cache_dir, &user_config_path, None)
        .args(["store", "list"])
        .output();
    assert!(list_output.exit_status.success());
    insta::assert_snapshot!(
        "store_list_stress_run",
        redact_dynamic_fields(&list_output.stdout_as_str(), temp_root)
    );

    // Replay stress run with snapshot.
    let replay_output = cli_with_recording(&env_info, &p, &cache_dir, &user_config_path, None)
        .args(["replay", "--status-level", "all"])
        .output();
    assert!(
        replay_output.exit_status.success(),
        "replay should succeed: {replay_output}"
    );
    // Check both stdout and stderr for stress run output.
    let output = format!(
        "{}{}",
        replay_output.stdout_as_str(),
        replay_output.stderr_as_str()
    );
    insta::assert_snapshot!(
        "replay_stress_run",
        redact_dynamic_fields(&output, temp_root)
    );

    // Verify all 5 iterations appear in either stdout or stderr.
    let count = output.matches("test_success").count();
    assert!(
        count >= 5,
        "should show all 5 iterations, found {count}: {output}"
    );
}

/// Concurrent access.
///
/// Coverage: Multiple simultaneous recordings, replay during recording.
#[test]
fn test_concurrent_access() {
    let env_info = set_env_vars_for_test();
    let p = TempProject::new(&env_info).unwrap();
    let cache_dir = create_cache_dir(&p);
    let (_user_config_dir, user_config_path) = create_record_user_config();

    // Use deterministic run ID for the initial recording.
    // Concurrent recordings use random IDs since they run in parallel.
    const INITIAL_RUN_ID: &str = "70000001-0000-0000-0000-000000000001";

    // First create a recording to replay later.
    let initial_recording = cli_with_recording(
        &env_info,
        &p,
        &cache_dir,
        &user_config_path,
        Some(INITIAL_RUN_ID),
    )
    .args(["run", "-E", "test(=test_success)"])
    .output();
    assert!(
        initial_recording.exit_status.success(),
        "initial recording should succeed: {initial_recording}"
    );

    // Start 3 concurrent recordings.
    let manifest = p.manifest_path().to_string();
    let cache_dir_str = cache_dir.to_string();
    let user_config_path_str = user_config_path.to_string();
    // Clone all paths needed for TestEnvInfo in threads.
    let workspace_root = env_info.workspace_root.clone();
    let cargo_nextest_dup_bin = env_info.cargo_nextest_dup_bin.clone();
    let fake_interceptor_bin = env_info.fake_interceptor_bin.clone();
    let rustc_shim_bin = env_info.rustc_shim_bin.clone();
    let cargo_shim_bin = env_info.cargo_shim_bin.clone();
    let passthrough_bin = env_info.passthrough_bin.clone();
    #[cfg(unix)]
    let grab_foreground_bin = env_info.grab_foreground_bin.clone();
    let handles: Vec<_> = (0..3)
        .map(|_| {
            let m = manifest.clone();
            let c = cache_dir_str.clone();
            let u = user_config_path_str.clone();
            let workspace_root = workspace_root.clone();
            let cargo_nextest_dup_bin = cargo_nextest_dup_bin.clone();
            let fake_interceptor_bin = fake_interceptor_bin.clone();
            let rustc_shim_bin = rustc_shim_bin.clone();
            let cargo_shim_bin = cargo_shim_bin.clone();
            let passthrough_bin = passthrough_bin.clone();
            #[cfg(unix)]
            let grab_foreground_bin = grab_foreground_bin.clone();
            std::thread::spawn(move || {
                let thread_env_info = TestEnvInfo {
                    workspace_root,
                    cargo_nextest_dup_bin,
                    fake_interceptor_bin,
                    rustc_shim_bin,
                    cargo_shim_bin,
                    passthrough_bin,
                    #[cfg(unix)]
                    grab_foreground_bin,
                };
                CargoNextestCli::for_test(&thread_env_info)
                    .args([
                        "--manifest-path",
                        &m,
                        "--user-config-file",
                        &u,
                        "run",
                        "-E",
                        "test(=test_success)",
                    ])
                    .env(NEXTEST_STATE_DIR_ENV, &c)
                    .output()
            })
        })
        .collect();

    // Wait for all to complete.
    for handle in handles {
        let output = handle.join().expect("thread should not panic");
        assert!(
            output.exit_status.success(),
            "concurrent recording should succeed: {output}"
        );
    }

    // Verify store is not corrupted - should have 4 runs total.
    let list_output = cli_with_recording(&env_info, &p, &cache_dir, &user_config_path, None)
        .args(["store", "list"])
        .output();
    assert!(list_output.exit_status.success());
    let runs = count_runs(&list_output.stdout_as_str());
    assert_eq!(
        runs, 4,
        "should have 4 recorded runs (1 initial + 3 concurrent)"
    );

    // Replay should still work.
    let replay_output = cli_with_recording(&env_info, &p, &cache_dir, &user_config_path, None)
        .args(["replay"])
        .output();
    assert!(
        replay_output.exit_status.success(),
        "replay after concurrent access should work: {replay_output}"
    );
}

/// Run ID prefix resolution.
///
/// Coverage: Ambiguous prefix (multiple matches), unique prefix, no match.
#[test]
fn test_run_id_prefix_resolution() {
    let env_info = set_env_vars_for_test();
    let p = TempProject::new(&env_info).unwrap();
    let cache_dir = create_cache_dir(&p);
    let temp_root = p.temp_root();
    let (_user_config_dir, user_config_path) = create_record_user_config();

    // Create recordings with UUIDs that share a common prefix.
    // These UUIDs are chosen so that:
    // - "a" matches both run 1 and run 2 (ambiguous)
    // - "aaaa0001" matches only run 1 (unique)
    // - "aaaa0002" matches only run 2 (unique)
    // - "b" matches only run 3 (unique)
    // - "c" matches nothing (not found)
    let run_ids = [
        "aaaa0001-0000-0000-0000-000000000001",
        "aaaa0002-0000-0000-0000-000000000002",
        "bbbb0001-0000-0000-0000-000000000001",
    ];

    for run_id in run_ids {
        let output = cli_with_recording(&env_info, &p, &cache_dir, &user_config_path, Some(run_id))
            .args(["run", "-E", "test(=test_success)"])
            .output();
        assert!(
            output.exit_status.success(),
            "recording with run_id {run_id} should succeed: {output}"
        );
    }

    // Verify store list shows 3 runs with the expected IDs.
    let list_output = cli_with_recording(&env_info, &p, &cache_dir, &user_config_path, None)
        .args(["store", "list"])
        .output();
    assert!(list_output.exit_status.success());
    assert_eq!(
        count_runs(&list_output.stdout_as_str()),
        3,
        "should have 3 runs"
    );
    // Verify the specific short IDs appear.
    let list_str = list_output.stdout_as_str();
    assert!(list_str.contains("aaaa0001"), "should show aaaa0001");
    assert!(list_str.contains("aaaa0002"), "should show aaaa0002");
    assert!(list_str.contains("bbbb0001"), "should show bbbb0001");

    // Test: Ambiguous prefix "a" matches 2 runs.
    let replay_ambiguous = cli_with_recording(&env_info, &p, &cache_dir, &user_config_path, None)
        .args(["replay", "--run-id", "a"])
        .unchecked(true)
        .output();
    assert!(
        !replay_ambiguous.exit_status.success(),
        "replay with ambiguous prefix should fail"
    );
    insta::assert_snapshot!(
        "error_replay_ambiguous_prefix",
        redact_dynamic_fields(&replay_ambiguous.stderr_as_str(), temp_root)
    );

    // Test: Unique prefix "aaaa0001" matches only 1 run.
    let replay_unique = cli_with_recording(&env_info, &p, &cache_dir, &user_config_path, None)
        .args(["replay", "--run-id", "aaaa0001"])
        .output();
    assert!(
        replay_unique.exit_status.success(),
        "replay with unique prefix should succeed: {replay_unique}"
    );

    // Test: Prefix "b" matches only 1 run.
    let replay_b = cli_with_recording(&env_info, &p, &cache_dir, &user_config_path, None)
        .args(["replay", "--run-id", "b"])
        .output();
    assert!(
        replay_b.exit_status.success(),
        "replay with prefix 'b' should succeed: {replay_b}"
    );

    // Test: Prefix "c" matches nothing.
    let replay_not_found = cli_with_recording(&env_info, &p, &cache_dir, &user_config_path, None)
        .args(["replay", "--run-id", "c"])
        .unchecked(true)
        .output();
    assert!(
        !replay_not_found.exit_status.success(),
        "replay with non-matching prefix should fail"
    );
    insta::assert_snapshot!(
        "error_replay_prefix_not_found",
        redact_dynamic_fields(&replay_not_found.stderr_as_str(), temp_root)
    );
}

#[test]
fn test_portable_recording_read() {
    let env_info = set_env_vars_for_test();
    let p = TempProject::new(&env_info).unwrap();
    let cache_dir = create_cache_dir(&p);
    let temp_root = p.temp_root();
    let (_user_config_dir, user_config_path) = create_record_user_config();

    const RUN_ID: &str = "79000001-0000-0000-0000-000000000001";

    // Create a recording with the full test suite.
    let run_output = cli_with_recording(&env_info, &p, &cache_dir, &user_config_path, Some(RUN_ID))
        .args(["run", "-E", "test(=test_success) | test(=test_cwd)"])
        .output();
    assert!(
        run_output.exit_status.success(),
        "recording should succeed: {run_output}"
    );

    // Export to a portable recording.
    let archive_filename = format!("nextest-run-{RUN_ID}.zip");
    let archive_path = temp_root.join(&archive_filename);
    let mut cli = cli_with_recording(&env_info, &p, &cache_dir, &user_config_path, None);
    cli.args([
        "store",
        "export",
        RUN_ID,
        "--archive-file",
        archive_path.as_str(),
    ]);
    let export_output = cli.output();
    assert!(
        export_output.exit_status.success(),
        "store export should succeed: {export_output}"
    );
    assert!(
        archive_path.exists(),
        "portable recording should exist at {archive_path}"
    );

    // Read archive info from within the workspace.
    let info_output = cli_with_recording(&env_info, &p, &cache_dir, &user_config_path, None)
        .args(["store", "info", archive_path.as_str()])
        .output();
    assert!(
        info_output.exit_status.success(),
        "store info on archive should succeed: {info_output}"
    );
    let info_str = info_output.stdout_as_str();
    assert!(
        info_str.contains(RUN_ID),
        "store info should show run ID: {info_str}"
    );
    insta::assert_snapshot!(
        "store_info_portable_recording",
        redact_dynamic_fields(&info_str, temp_root)
    );

    // Copy the archive to a temp directory outside the workspace and read it.
    // This verifies that reading portable recordings doesn't require a workspace.
    let external_temp = camino_tempfile::Builder::new()
        .prefix("nextest-archive-test-")
        .tempdir()
        .expect("created temp dir for archive test");
    let external_archive_path = external_temp.path().join(&archive_filename);
    fs::copy(&archive_path, &external_archive_path).expect("copied archive to external location");

    // Run `store info` from the external directory (no workspace).
    // We use CargoNextestCli directly to avoid passing a manifest path.
    let external_info_output = CargoNextestCli::for_test(&env_info)
        .args([
            "--user-config-file",
            user_config_path.as_str(),
            "store",
            "info",
            external_archive_path.as_str(),
        ])
        .env(NEXTEST_REDACT_ENV, "1")
        .current_dir(external_temp.path())
        .output();
    assert!(
        external_info_output.exit_status.success(),
        "store info on archive outside workspace should succeed: {external_info_output}"
    );
    let external_info_str = external_info_output.stdout_as_str();
    assert!(
        external_info_str.contains(RUN_ID),
        "store info should show run ID: {external_info_str}"
    );

    // Using -R flag instead of positional argument.
    let info_with_flag = cli_with_recording(&env_info, &p, &cache_dir, &user_config_path, None)
        .args(["store", "info", "-R", archive_path.as_str()])
        .output();
    assert!(
        info_with_flag.exit_status.success(),
        "store info -R archive.zip should succeed: {info_with_flag}"
    );
    assert!(
        info_with_flag.stdout_as_str().contains(RUN_ID),
        "store info -R should show run ID"
    );

    // Replay directly from the archive within the workspace.
    //
    // Replay output goes to stdout, not stderr. The `--status-level all` causes
    // SKIP lines to be shown for skipped tests, so we use
    // ALLOW_SKIPPED_NAMES_IN_OUTPUT.
    let replay_output = cli_with_recording(&env_info, &p, &cache_dir, &user_config_path, None)
        .args([
            "replay",
            "-R",
            archive_path.as_str(),
            "--status-level",
            "all",
        ])
        .output();
    assert!(
        replay_output.exit_status.success(),
        "replay from archive should succeed: {replay_output}"
    );
    // Pass in SKIP_SUMMARY_CHECK here because the recorded run lists only
    // default-scope binaries, so the fixture model's expected skip count
    // doesn't account for test suites that aren't listed.
    //
    // TODO: In the future, we should be able to teach the fixture model to do
    // this.
    check_run_output_for_test_names(
        &replay_output.stdout,
        &["test_success", "test_cwd"],
        RunProperties::ALLOW_SKIPPED_NAMES_IN_OUTPUT | RunProperties::SKIP_SUMMARY_CHECK,
    );

    // Replay from the archive outside the workspace (no manifest).
    let external_replay_output = CargoNextestCli::for_test(&env_info)
        .args([
            "--user-config-file",
            user_config_path.as_str(),
            "replay",
            "-R",
            external_archive_path.as_str(),
            "--status-level",
            "all",
        ])
        .env(NEXTEST_REDACT_ENV, "1")
        .current_dir(external_temp.path())
        .output();
    assert!(
        external_replay_output.exit_status.success(),
        "replay from archive outside workspace should succeed: {external_replay_output}"
    );
    // Pass in SKIP_SUMMARY_CHECK here -- see the similar comment above within
    // the function.
    check_run_output_for_test_names(
        &external_replay_output.stdout,
        &["test_success", "test_cwd"],
        RunProperties::ALLOW_SKIPPED_NAMES_IN_OUTPUT | RunProperties::SKIP_SUMMARY_CHECK,
    );

    // Test debug extract-portable-recording command.
    let extract_dir = temp_root.join("extracted");
    let extract_output = CargoNextestCli::for_test(&env_info)
        .args([
            "debug",
            "extract-portable-recording",
            archive_path.as_str(),
            extract_dir.as_str(),
        ])
        .env(NEXTEST_REDACT_ENV, "1")
        .output();
    assert!(
        extract_output.exit_status.success(),
        "debug extract-portable-recording should succeed: {extract_output}"
    );

    // Snapshot the output (stdout contains the "wrote" lines).
    insta::assert_snapshot!(
        "debug_extract_portable_recording",
        redact_dynamic_fields(&extract_output.stdout_as_str(), temp_root)
    );

    // Verify extracted files exist.
    assert!(
        extract_dir.join(PORTABLE_MANIFEST_FILE_NAME).exists(),
        "manifest.json should exist"
    );
    assert!(
        extract_dir.join(STORE_ZIP_FILE_NAME).exists(),
        "store.zip should exist"
    );
    assert!(
        extract_dir.join(RUN_LOG_FILE_NAME).exists(),
        "run.log.zst should exist"
    );
    assert!(
        extract_dir.join("meta").is_dir(),
        "meta directory should exist"
    );
    assert!(
        extract_dir.join(CARGO_METADATA_JSON_PATH).exists(),
        "cargo-metadata.json should exist"
    );
    assert!(
        extract_dir.join(TEST_LIST_JSON_PATH).exists(),
        "test-list.json should exist"
    );

    // Error case: nonexistent archive.
    let nonexistent_archive = temp_root.join("nonexistent.zip");
    let nonexistent_output = cli_with_recording(&env_info, &p, &cache_dir, &user_config_path, None)
        .args(["store", "info", nonexistent_archive.as_str()])
        .unchecked(true)
        .output();
    assert!(
        !nonexistent_output.exit_status.success(),
        "store info on nonexistent archive should fail"
    );
    let stderr = nonexistent_output.stderr_as_str();
    assert!(
        stderr.contains("error reading portable recording"),
        "error should mention reading archive: {stderr}"
    );
}

/// Coverage: Reading a portable recording from a named pipe (non-seekable
/// input), simulating the `<(curl url)` process substitution use case.
#[test]
fn test_portable_recording_from_named_pipe() {
    let env_info = set_env_vars_for_test();
    let p = TempProject::new(&env_info).unwrap();
    let cache_dir = create_cache_dir(&p);
    let temp_root = p.temp_root();
    let (_user_config_dir, user_config_path) = create_record_user_config();

    const RUN_ID: &str = "79000003-0000-0000-0000-000000000001";

    // 1. Create a recording.
    let run_output = cli_with_recording(&env_info, &p, &cache_dir, &user_config_path, Some(RUN_ID))
        .args(["run", "-E", "test(=test_success)"])
        .output();
    assert!(
        run_output.exit_status.success(),
        "recording should succeed: {run_output}"
    );

    // 2. Export to a portable recording zip.
    let archive_path = temp_root.join(format!("nextest-run-{RUN_ID}.zip"));
    let mut cli = cli_with_recording(&env_info, &p, &cache_dir, &user_config_path, None);
    cli.args([
        "store",
        "export",
        RUN_ID,
        "--archive-file",
        archive_path.as_str(),
    ]);
    let export_output = cli.output();
    assert!(
        export_output.exit_status.success(),
        "store export should succeed: {export_output}"
    );

    // 3. Read the archive bytes.
    let archive_bytes = fs::read(&archive_path).expect("read archive bytes");

    // 4. Create a named pipe and spawn a writer thread.
    let (pipe_path, writer_thread) = named_pipe::create_and_spawn_writer(temp_root, archive_bytes);

    // 5. Run `store info -R <pipe-path>`. The CLI opens the pipe for reading,
    // which unblocks the writer thread. The path contains path separators, so
    // `RunIdOrRecordingSelector` correctly treats it as a recording path.
    let info_output = CargoNextestCli::for_test(&env_info)
        .args([
            "--user-config-file",
            user_config_path.as_str(),
            "store",
            "info",
            "-R",
            pipe_path.as_str(),
        ])
        .env(NEXTEST_REDACT_ENV, "1")
        .output();

    // Join the writer thread before asserting on CLI output. If the writer
    // panicked (e.g. broken pipe from an early CLI crash), we want to see that
    // panic payload rather than a misleading "store info should succeed" message.
    let writer_result = writer_thread.join();

    // Check the writer first: if the CLI crashed early, the writer's broken-pipe
    // panic is the root cause, and the CLI exit status is just a symptom.
    writer_result.expect("writer thread completed without panic");
    assert!(
        info_output.exit_status.success(),
        "store info from named pipe should succeed: {info_output}"
    );
    let info_str = info_output.stdout_as_str();
    assert!(
        info_str.contains(RUN_ID),
        "store info from named pipe should show run ID: {info_str}"
    );
}

mod named_pipe {
    use camino::{Utf8Path, Utf8PathBuf};
    use std::{io::Write as _, thread::JoinHandle};

    /// Creates a named pipe and spawns a thread that writes `data` to it.
    ///
    /// Returns the pipe path (which the CLI can open) and the writer thread
    /// handle. The writer blocks until a reader opens the pipe, so no sleeps
    /// or polling are needed for synchronization.
    pub(super) fn create_and_spawn_writer(
        dir: &Utf8Path,
        data: Vec<u8>,
    ) -> (Utf8PathBuf, JoinHandle<()>) {
        cfg_if::cfg_if! {
            if #[cfg(unix)] {
                create_and_spawn_writer_unix(dir, data)
            } else if #[cfg(windows)] {
                create_and_spawn_writer_windows(dir, data)
            } else {
                compile_error!("named pipe test is not supported on this platform");
            }
        }
    }

    /// Unix: creates a FIFO with `mkfifo` and spawns a writer that opens it
    /// for writing (blocking until the reader connects).
    #[cfg(unix)]
    fn create_and_spawn_writer_unix(
        dir: &Utf8Path,
        data: Vec<u8>,
    ) -> (Utf8PathBuf, JoinHandle<()>) {
        let path = dir.join("recording.fifo");
        let cstr = std::ffi::CString::new(path.as_str()).expect("valid CString for FIFO path");
        let ret = unsafe { libc::mkfifo(cstr.as_ptr(), 0o644) };
        assert_eq!(ret, 0, "mkfifo failed: {}", std::io::Error::last_os_error());

        let write_path = path.clone();
        let handle = std::thread::spawn(move || {
            // Opening a FIFO for writing blocks until a reader opens the
            // other end.
            let mut file = std::fs::File::create(&write_path).expect("opened FIFO for writing");
            file.write_all(&data).expect("wrote data to FIFO");
        });

        (path, handle)
    }

    /// Windows: creates a named pipe with `CreateNamedPipeW` and spawns a
    /// writer that waits for a client connection then writes the data.
    #[cfg(windows)]
    fn create_and_spawn_writer_windows(
        _dir: &Utf8Path,
        data: Vec<u8>,
    ) -> (Utf8PathBuf, JoinHandle<()>) {
        use std::os::windows::io::{FromRawHandle, OwnedHandle};
        use windows_sys::Win32::{
            Foundation::INVALID_HANDLE_VALUE,
            Storage::FileSystem::PIPE_ACCESS_OUTBOUND,
            System::Pipes::{ConnectNamedPipe, CreateNamedPipeW, PIPE_TYPE_BYTE, PIPE_WAIT},
        };

        // The pipe name must be unique per process. Under nextest, each test
        // runs in its own process, so the PID suffices.
        let pipe_name = format!(r"\\.\pipe\nextest-test-{}", std::process::id());
        let wide: Vec<u16> = pipe_name.encode_utf16().chain(std::iter::once(0)).collect();

        let raw_handle = unsafe {
            CreateNamedPipeW(
                wide.as_ptr(),
                PIPE_ACCESS_OUTBOUND,
                PIPE_TYPE_BYTE | PIPE_WAIT,
                1,         // single instance
                64 * 1024, // output buffer
                64 * 1024, // input buffer
                0,         // default timeout
                std::ptr::null(),
            )
        };
        assert_ne!(
            raw_handle,
            INVALID_HANDLE_VALUE,
            "CreateNamedPipeW failed: {}",
            std::io::Error::last_os_error()
        );

        // Transfer ownership to OwnedHandle so it's cleaned up on panic.
        let server_handle =
            unsafe { OwnedHandle::from_raw_handle(raw_handle as std::os::windows::io::RawHandle) };
        let path = Utf8PathBuf::from(pipe_name);

        let handle = std::thread::spawn(move || {
            // ConnectNamedPipe blocks until a client connects. We consume
            // the OwnedHandle to get the raw handle for the FFI call and
            // then immediately wrap it in a File for safe I/O.
            use std::os::windows::io::IntoRawHandle;
            let raw = server_handle.into_raw_handle();
            let ret = unsafe { ConnectNamedPipe(raw, std::ptr::null_mut()) };
            if ret == 0 {
                let err = std::io::Error::last_os_error();
                // ERROR_PIPE_CONNECTED means the client connected before
                // ConnectNamedPipe was called, which is fine.
                use windows_sys::Win32::Foundation::ERROR_PIPE_CONNECTED;
                assert_eq!(
                    err.raw_os_error(),
                    Some(ERROR_PIPE_CONNECTED as i32),
                    "ConnectNamedPipe failed: {err}"
                );
            }
            let mut file = unsafe { std::fs::File::from_raw_handle(raw) };
            file.write_all(&data).expect("wrote data to named pipe");
        });

        (path, handle)
    }
}

/// Coverage: Reading portable recordings that are wrapped in an outer zip file,
/// as happens with GitHub Actions artifact downloads.
#[test]
fn test_wrapped_portable_recording_read() {
    let env_info = set_env_vars_for_test();
    let p = TempProject::new(&env_info).unwrap();
    let cache_dir = create_cache_dir(&p);
    let temp_root = p.temp_root();
    let (_user_config_dir, user_config_path) = create_record_user_config();

    const RUN_ID: &str = "79000002-0000-0000-0000-000000000002";

    let run_output = cli_with_recording(&env_info, &p, &cache_dir, &user_config_path, Some(RUN_ID))
        .args(["run", "-E", "test(=test_success)"])
        .output();
    assert!(
        run_output.exit_status.success(),
        "recording should succeed: {run_output}"
    );

    let archive_filename = format!("nextest-run-{RUN_ID}.zip");
    let archive_path = temp_root.join(&archive_filename);
    let mut cli = cli_with_recording(&env_info, &p, &cache_dir, &user_config_path, None);
    cli.args([
        "store",
        "export",
        RUN_ID,
        "--archive-file",
        archive_path.as_str(),
    ]);
    let export_output = cli.output();
    assert!(
        export_output.exit_status.success(),
        "store export should succeed: {export_output}"
    );

    // Wrapped archive with Stored compression.
    let wrapped_stored_path = temp_root.join("wrapped-stored.zip");
    wrap_archive_in_zip(
        &archive_path,
        &wrapped_stored_path,
        CompressionMethod::STORE,
    );

    // Verify store info works on the wrapped archive.
    let info_output = cli_with_recording(&env_info, &p, &cache_dir, &user_config_path, None)
        .args(["store", "info", wrapped_stored_path.as_str()])
        .output();
    assert!(
        info_output.exit_status.success(),
        "store info on wrapped archive (stored) should succeed: {info_output}"
    );
    let info_str = info_output.stdout_as_str();
    assert!(
        info_str.contains(RUN_ID),
        "store info should show run ID: {info_str}"
    );

    // Verify replay works on the wrapped archive.
    let replay_output = cli_with_recording(&env_info, &p, &cache_dir, &user_config_path, None)
        .args(["replay", "-R", wrapped_stored_path.as_str()])
        .output();
    assert!(
        replay_output.exit_status.success(),
        "replay from wrapped archive (stored) should succeed: {replay_output}"
    );

    // Wrapped archive with Deflate compression (used by GitHub Actions artifact
    // downloads).
    let wrapped_deflate_path = temp_root.join("wrapped-deflate.zip");
    wrap_archive_in_zip(
        &archive_path,
        &wrapped_deflate_path,
        CompressionMethod::DEFLATE,
    );

    // Verify store info works on the deflate-compressed wrapper.
    let info_output = cli_with_recording(&env_info, &p, &cache_dir, &user_config_path, None)
        .args(["store", "info", wrapped_deflate_path.as_str()])
        .output();
    assert!(
        info_output.exit_status.success(),
        "store info on wrapped archive (deflate) should succeed: {info_output}"
    );
    let info_str = info_output.stdout_as_str();
    assert!(
        info_str.contains(RUN_ID),
        "store info should show run ID: {info_str}"
    );

    // Verify replay works on the deflate-compressed wrapper.
    let replay_output = cli_with_recording(&env_info, &p, &cache_dir, &user_config_path, None)
        .args(["replay", "-R", wrapped_deflate_path.as_str()])
        .output();
    assert!(
        replay_output.exit_status.success(),
        "replay from wrapped archive (deflate) should succeed: {replay_output}"
    );

    // Wrapped archive with Zstd compression.
    let wrapped_zstd_path = temp_root.join("wrapped-zstd.zip");
    wrap_archive_in_zip(&archive_path, &wrapped_zstd_path, CompressionMethod::ZSTD);

    // Verify store info works on the zstd-compressed wrapper.
    let info_output = cli_with_recording(&env_info, &p, &cache_dir, &user_config_path, None)
        .args(["store", "info", wrapped_zstd_path.as_str()])
        .output();
    assert!(
        info_output.exit_status.success(),
        "store info on wrapped archive (zstd) should succeed: {info_output}"
    );

    // Wrapper with multiple files.
    let multi_file_wrapper_path = temp_root.join("multi-file-wrapper.zip");
    create_invalid_wrapper_multiple_files(&archive_path, &multi_file_wrapper_path);

    let multi_file_output = cli_with_recording(&env_info, &p, &cache_dir, &user_config_path, None)
        .args(["store", "info", multi_file_wrapper_path.as_str()])
        .unchecked(true)
        .output();
    assert!(
        !multi_file_output.exit_status.success(),
        "store info on multi-file wrapper should fail"
    );
    let stderr = multi_file_output.stderr_as_str();
    assert!(
        stderr.contains("is not a wrapper archive"),
        "error should mention not a wrapper archive: {stderr}"
    );

    // Wrapper with no .zip files.
    let no_zip_wrapper_path = temp_root.join("no-zip-wrapper.zip");
    create_invalid_wrapper_no_zip(&no_zip_wrapper_path);

    let no_zip_output = cli_with_recording(&env_info, &p, &cache_dir, &user_config_path, None)
        .args(["store", "info", no_zip_wrapper_path.as_str()])
        .unchecked(true)
        .output();
    assert!(
        !no_zip_output.exit_status.success(),
        "store info on no-zip wrapper should fail"
    );
    let stderr = no_zip_output.stderr_as_str();
    assert!(
        stderr.contains("is not a wrapper archive"),
        "error should mention not a wrapper archive: {stderr}"
    );
}

/// Wraps a portable recording inside an outer zip file.
fn wrap_archive_in_zip(
    inner_path: &Utf8Path,
    outer_path: &Utf8Path,
    compression: CompressionMethod,
) {
    let inner_bytes = fs::read(inner_path).expect("read inner archive");
    let outer_file = File::create(outer_path).expect("create outer archive");
    let mut zip = ArchiveWriter::new(outer_file);

    let mut options = FileOptions::default();
    options.compression_method = compression;
    let inner_name = inner_path.file_name().expect("inner archive has filename");
    zip.add_file(inner_name, &inner_bytes[..], &options)
        .expect("add inner archive");
    zip.finish().expect("finish zip");
}

/// Creates an invalid wrapper archive containing multiple files.
fn create_invalid_wrapper_multiple_files(inner_archive_path: &Utf8Path, outer_path: &Utf8Path) {
    let inner_bytes = fs::read(inner_archive_path).expect("read inner archive");
    let outer_file = File::create(outer_path).expect("create outer archive");
    let mut zip = ArchiveWriter::new(outer_file);

    let mut options = FileOptions::default();
    options.compression_method = CompressionMethod::STORE;

    // Add the real archive.
    let inner_name = inner_archive_path
        .file_name()
        .expect("inner archive has filename");
    zip.add_file(inner_name, &inner_bytes[..], &options)
        .expect("add inner archive");

    // Add an extra file to make this an invalid wrapper.
    zip.add_file("extra-file.txt", &b"extra content"[..], &options)
        .expect("add extra file");

    zip.finish().expect("finish zip");
}

/// Creates an invalid wrapper archive with one file that is not a .zip.
fn create_invalid_wrapper_no_zip(outer_path: &Utf8Path) {
    let outer_file = File::create(outer_path).expect("create outer archive");
    let mut zip = ArchiveWriter::new(outer_file);

    let mut options = FileOptions::default();
    options.compression_method = CompressionMethod::STORE;

    zip.add_file(
        "not-an-archive.txt",
        &b"this is not a zip file"[..],
        &options,
    )
    .expect("add file");

    zip.finish().expect("finish zip");
}

/// Replayability: missing store.zip.
///
/// Coverage: When store.zip is deleted, the run is not replayable. `store info`
/// shows the reason, `store list` does not mark it as `*latest`.
#[test]
fn test_replayability_missing_store_zip() {
    let env_info = set_env_vars_for_test();
    let p = TempProject::new(&env_info).unwrap();
    let cache_dir = create_cache_dir(&p);
    let temp_root = p.temp_root();
    let (_user_config_dir, user_config_path) = create_record_user_config();

    const RUN_ID: &str = "80000001-0000-0000-0000-000000000001";

    // Create a recording.
    let recording = cli_with_recording(&env_info, &p, &cache_dir, &user_config_path, Some(RUN_ID))
        .args(["run", "-E", "test(=test_success)"])
        .output();
    assert!(
        recording.exit_status.success(),
        "recording should succeed: {recording}"
    );

    // Find and delete store.zip.
    let runs_dir = find_runs_dir(&cache_dir).expect("runs directory should exist");
    let run_dir = runs_dir.join(RUN_ID);
    let store_zip = run_dir.join("store.zip");
    assert!(store_zip.exists(), "store.zip should exist before deletion");
    fs::remove_file(&store_zip).expect("deleted store.zip");

    // Verify store info shows the run is not replayable due to missing store.zip.
    let info_output = cli_with_recording(&env_info, &p, &cache_dir, &user_config_path, None)
        .args(["store", "info", "--run-id", RUN_ID])
        .output();
    assert!(
        info_output.exit_status.success(),
        "store info should succeed: {info_output}"
    );
    let info_str = info_output.stdout_as_str();
    assert!(
        info_str.contains("store.zip is missing"),
        "store info should mention missing store.zip: {info_str}"
    );
    insta::assert_snapshot!(
        "store_info_missing_store_zip",
        redact_dynamic_fields(&info_str, temp_root)
    );

    // Verify store list shows `*latest` marker (it's still the most recent by
    // time, even though it's not replayable).
    let list_output = cli_with_recording(&env_info, &p, &cache_dir, &user_config_path, None)
        .args(["store", "list"])
        .output();
    assert!(list_output.exit_status.success());
    let list_str = list_output.stdout_as_str();
    assert!(
        list_str.contains("*latest"),
        "store list should show *latest for most recent run: {list_str}"
    );
    insta::assert_snapshot!("store_list_no_replayable_runs_store_zip", list_str);

    // Verify replay fails because the run is not replayable (store.zip is
    // missing).
    let replay_output = cli_with_recording(&env_info, &p, &cache_dir, &user_config_path, None)
        .args(["replay"])
        .unchecked(true)
        .output();
    assert!(
        !replay_output.exit_status.success(),
        "replay should fail when run is not replayable"
    );
    let stderr = replay_output.stderr_as_str();
    assert!(
        stderr.contains("error opening archive at"),
        "replay error should mention opening archive: {stderr}"
    );

    // A rerun where the parent run's store.zip isn't available gets the generic read error.
    // (We check these by assertion since the message has OS-specific error text. It also
    // has native path separators, though those could potentially be normalized.)
    let rerun_output = cli_with_recording(&env_info, &p, &cache_dir, &user_config_path, None)
        .args(["run", "--rerun", RUN_ID])
        .unchecked(true)
        .output();
    assert_eq!(
        rerun_output.exit_status.code(),
        Some(NextestExitCode::SETUP_ERROR),
        "rerun of a run without store.zip should fail with SETUP_ERROR: {rerun_output}"
    );
    let rerun_stderr = rerun_output.stderr_as_str();
    assert!(
        rerun_stderr.contains(&format!(
            "error: cannot rerun: failed to read recorded run {RUN_ID}\n\
             (hint: run tests without `--rerun` to start a new rerun chain)\n"
        )) && rerun_stderr.contains("error opening archive at `"),
        "rerun of a run without store.zip should get the generic read error: {rerun_output}"
    );
}

/// Replayability: missing run.log.zst.
///
/// Coverage: When run.log.zst is deleted, the run is not replayable.
#[test]
fn test_replayability_missing_run_log() {
    let env_info = set_env_vars_for_test();
    let p = TempProject::new(&env_info).unwrap();
    let cache_dir = create_cache_dir(&p);
    let temp_root = p.temp_root();
    let (_user_config_dir, user_config_path) = create_record_user_config();

    const RUN_ID: &str = "81000001-0000-0000-0000-000000000001";

    // Create a recording.
    let recording = cli_with_recording(&env_info, &p, &cache_dir, &user_config_path, Some(RUN_ID))
        .args(["run", "-E", "test(=test_success)"])
        .output();
    assert!(
        recording.exit_status.success(),
        "recording should succeed: {recording}"
    );

    // Find and delete run.log.zst.
    let runs_dir = find_runs_dir(&cache_dir).expect("runs directory should exist");
    let run_dir = runs_dir.join(RUN_ID);
    let run_log = run_dir.join("run.log.zst");
    assert!(run_log.exists(), "run.log.zst should exist before deletion");
    fs::remove_file(&run_log).expect("deleted run.log.zst");

    // Verify store info shows the run is not replayable due to missing run.log.zst.
    let info_output = cli_with_recording(&env_info, &p, &cache_dir, &user_config_path, None)
        .args(["store", "info", "--run-id", RUN_ID])
        .output();
    assert!(
        info_output.exit_status.success(),
        "store info should succeed: {info_output}"
    );
    let info_str = info_output.stdout_as_str();
    assert!(
        info_str.contains("run.log.zst is missing"),
        "store info should mention missing run.log.zst: {info_str}"
    );
    insta::assert_snapshot!(
        "store_info_missing_run_log",
        redact_dynamic_fields(&info_str, temp_root)
    );
}

/// Replayability: `*latest` marker is based on time, not replayability.
///
/// Coverage: The `*latest` marker always appears on the most recent run by
/// start time, regardless of whether it is replayable.
#[test]
fn test_replayability_latest_marker_based_on_time() {
    let env_info = set_env_vars_for_test();
    let p = TempProject::new(&env_info).unwrap();
    let cache_dir = create_cache_dir(&p);
    let temp_root = p.temp_root();
    let (_user_config_dir, user_config_path) = create_record_user_config();

    // Create two runs. Run 1 is older, run 2 is newer.
    const RUN_ID_1: &str = "82000001-0000-0000-0000-000000000001";
    const RUN_ID_2: &str = "82000002-0000-0000-0000-000000000002";

    for run_id in [RUN_ID_1, RUN_ID_2] {
        let recording =
            cli_with_recording(&env_info, &p, &cache_dir, &user_config_path, Some(run_id))
                .args(["run", "-E", "test(=test_success)"])
                .output();
        assert!(
            recording.exit_status.success(),
            "recording {run_id} should succeed: {recording}"
        );
    }

    // Verify store list shows run 2 as `*latest` initially.
    let list_before = cli_with_recording(&env_info, &p, &cache_dir, &user_config_path, None)
        .args(["store", "list"])
        .output();
    assert!(list_before.exit_status.success());
    let list_str_before = list_before.stdout_as_str();
    // The `*latest` marker should appear on the same line as run 2's short ID.
    assert!(
        list_str_before.contains("82000002") && list_str_before.contains("*latest"),
        "initially run 2 should be marked as *latest: {list_str_before}"
    );

    // Delete store.zip from run 2 (the newer one).
    let runs_dir = find_runs_dir(&cache_dir).expect("runs directory should exist");
    let run_2_store_zip = runs_dir.join(RUN_ID_2).join("store.zip");
    fs::remove_file(&run_2_store_zip).expect("deleted store.zip from run 2");

    // Verify store list still shows run 2 as `*latest` (based on time, not
    // replayability).
    let list_after = cli_with_recording(&env_info, &p, &cache_dir, &user_config_path, None)
        .args(["store", "list"])
        .output();
    assert!(list_after.exit_status.success());
    let list_str_after = list_after.stdout_as_str();
    insta::assert_snapshot!(
        "store_list_latest_based_on_time",
        redact_dynamic_fields(&list_str_after, temp_root)
    );

    // Check that the line with `*latest` still contains run 2's ID (the most
    // recent by time).
    for line in list_str_after.lines() {
        if line.contains("*latest") {
            assert!(
                line.contains("82000002"),
                "*latest should be on run 2's line (most recent by time): {line}"
            );
        }
    }

    // Verify that replaying latest (run 2) fails because it's not replayable.
    let replay_latest = cli_with_recording(&env_info, &p, &cache_dir, &user_config_path, None)
        .args(["replay"])
        .unchecked(true)
        .output();
    assert!(
        !replay_latest.exit_status.success(),
        "replay of latest (non-replayable run 2) should fail"
    );

    // Verify that replaying run 1 explicitly still works.
    let replay_run_1 = cli_with_recording(&env_info, &p, &cache_dir, &user_config_path, None)
        .args(["replay", "--run-id", RUN_ID_1])
        .output();
    assert!(
        replay_run_1.exit_status.success(),
        "replay of run 1 (replayable) should succeed: {replay_run_1}"
    );
}

/// Replayability: all runs non-replayable.
///
/// Coverage: When all runs are non-replayable, `store list` still shows
/// `*latest` on the most recent run (by time), and `replay` (without explicit
/// run ID) fails because the latest run is not replayable.
#[test]
fn test_replayability_all_runs_non_replayable() {
    let env_info = set_env_vars_for_test();
    let p = TempProject::new(&env_info).unwrap();
    let cache_dir = create_cache_dir(&p);
    let temp_root = p.temp_root();
    let (_user_config_dir, user_config_path) = create_record_user_config();

    // Create two runs.
    const RUN_ID_1: &str = "83000001-0000-0000-0000-000000000001";
    const RUN_ID_2: &str = "83000002-0000-0000-0000-000000000002";

    for run_id in [RUN_ID_1, RUN_ID_2] {
        let recording =
            cli_with_recording(&env_info, &p, &cache_dir, &user_config_path, Some(run_id))
                .args(["run", "-E", "test(=test_success)"])
                .output();
        assert!(
            recording.exit_status.success(),
            "recording {run_id} should succeed: {recording}"
        );
    }

    // Delete store.zip from both runs.
    let runs_dir = find_runs_dir(&cache_dir).expect("runs directory should exist");
    for run_id in [RUN_ID_1, RUN_ID_2] {
        let store_zip = runs_dir.join(run_id).join("store.zip");
        fs::remove_file(&store_zip).expect("deleted store.zip");
    }

    // Verify store list shows `*latest` on run 2 (most recent by time).
    let list_output = cli_with_recording(&env_info, &p, &cache_dir, &user_config_path, None)
        .args(["store", "list"])
        .output();
    assert!(list_output.exit_status.success());
    let list_str = list_output.stdout_as_str();
    assert!(
        list_str.contains("*latest"),
        "store list should show *latest on most recent run: {list_str}"
    );
    // Verify the `*latest` marker is on run 2's line.
    for line in list_str.lines() {
        if line.contains("*latest") {
            assert!(
                line.contains("83000002"),
                "*latest should be on run 2's line: {line}"
            );
        }
    }
    insta::assert_snapshot!(
        "store_list_all_non_replayable",
        redact_dynamic_fields(&list_str, temp_root)
    );

    // Verify replay fails because the latest run is not replayable.
    let replay_output = cli_with_recording(&env_info, &p, &cache_dir, &user_config_path, None)
        .args(["replay"])
        .unchecked(true)
        .output();
    assert!(
        !replay_output.exit_status.success(),
        "replay should fail when latest run is not replayable"
    );
    let stderr = replay_output.stderr_as_str();
    assert!(
        stderr.contains("error opening archive at"),
        "replay error should mention opening archive: {stderr}"
    );
}

/// Replayability: store format version incompatible with current nextest.
///
/// Coverage: Verifies that replay, `run --rerun`, `store export`, and
/// `store export-chrome-trace` all reject a run whose per-run
/// `store_format_version` metadata is unreadable by the current nextest,
/// before attempting to open the archive or event log. Uses the testing-only
/// `__NEXTEST_FORCE_STORE_FORMAT_VERSION` knob to synthesize a run whose
/// metadata claims a future major version.
#[test]
fn test_replayability_store_version_too_new() {
    let env_info = set_env_vars_for_test();
    let p = TempProject::new(&env_info).unwrap();
    let cache_dir = create_cache_dir(&p);
    let temp_root = p.temp_root();
    let (_user_config_dir, user_config_path) = create_record_user_config();

    // Deterministic so the run ID appears stably in error snapshots.
    const RUN_ID: &str = "84000001-0000-0000-0000-000000000001";

    // Record a run with the per-run store format version forced to a future
    // major version. The store.zip and run.log.zst payloads still use the real
    // current format, which is fine: every dependent command checks the
    // metadata version before opening either one.
    let recording = cli_with_recording(&env_info, &p, &cache_dir, &user_config_path, Some(RUN_ID))
        .env(FORCE_STORE_FORMAT_VERSION_ENV, "9999.0")
        .args(["run", "-E", "test(=test_success)"])
        .output();
    assert!(
        recording.exit_status.success(),
        "recording with forced store format version should succeed: {recording}"
    );

    // Each dependent command should exit with SETUP_ERROR and surface the
    // StoreVersionIncompatible diagnostic.
    let cases: [(&str, &[&str]); 4] = [
        ("replay", &["replay", "--run-id", RUN_ID]),
        ("run_rerun", &["run", "--rerun", RUN_ID]),
        ("store_export", &["store", "export", RUN_ID]),
        (
            "store_export_chrome_trace",
            &["store", "export-chrome-trace", RUN_ID],
        ),
    ];
    for (command_label, args) in cases {
        let out = cli_with_recording(&env_info, &p, &cache_dir, &user_config_path, None)
            .args(args.iter().copied())
            .unchecked(true)
            .output();
        assert_eq!(
            out.exit_status.code(),
            Some(NextestExitCode::SETUP_ERROR),
            "{command_label} should fail with SETUP_ERROR: {out}"
        );
        insta::assert_snapshot!(
            format!("version_incompat_too_new_major__{command_label}"),
            redact_dynamic_fields(&out.stderr_as_str(), temp_root)
        );
    }
}

/// Test error messages for a store format 2.x run. (The errors recommend
/// discarding the recording rather than downgrading the run.)
///
/// Covers on-disk and portable 2.x runs and `store info`.
#[test]
fn test_replayability_store_version_too_old() {
    let env_info = set_env_vars_for_test();
    let p = TempProject::new(&env_info).unwrap();
    let cache_dir = create_cache_dir(&p);
    let temp_root = p.temp_root();
    let (_user_config_dir, user_config_path) = create_record_user_config();

    const RUN_ID: &str = "84000002-0000-0000-0000-000000000002";

    let recording = cli_with_recording(&env_info, &p, &cache_dir, &user_config_path, Some(RUN_ID))
        .args(["run", "-E", "test(=test_success)"])
        .output();
    assert!(
        recording.exit_status.success(),
        "recording should succeed: {recording}"
    );

    // Export the run in the newest format (export refuses 2.x runs), then
    // rewrite the manifest to match the 2.x format.
    let archive_path = temp_root.join(format!("nextest-run-{RUN_ID}.zip"));
    let export = cli_with_recording(&env_info, &p, &cache_dir, &user_config_path, None)
        .args([
            "store",
            "export",
            RUN_ID,
            "--archive-file",
            archive_path.as_str(),
        ])
        .output();
    assert!(
        export.exit_status.success(),
        "store export should succeed: {export}"
    );
    let mut manifest = read_zip_json(&archive_path, PORTABLE_MANIFEST_FILE_NAME)
        .unwrap_or_else(|| panic!("{archive_path} contains {PORTABLE_MANIFEST_FILE_NAME}"));
    manifest["format-version"] = serde_json::json!({ "major": 1, "minor": 0 });
    let manifest_run = manifest["run"]
        .as_object_mut()
        .expect("manifest has a run object");
    for (key, value) in [
        ("store-format-version", 2),
        ("store-format-minor-version", 1),
    ] {
        let previous = manifest_run.insert(key.to_owned(), serde_json::json!(value));
        assert!(
            previous.is_some(),
            "manifest run should already have {key}: {manifest_run:?}"
        );
    }
    manifest_run.insert(
        "build-scope-args".to_owned(),
        serde_json::json!(["--workspace"]),
    );
    let manifest_bytes = serde_json::to_vec_pretty(&manifest).expect("serialized manifest");
    rewrite_zip_entry(
        &archive_path,
        PORTABLE_MANIFEST_FILE_NAME,
        Some(&manifest_bytes),
    );

    let runs_dir = find_runs_dir(&cache_dir).expect("runs directory should exist");
    make_store_format_2_entry(&runs_dir, RUN_ID, &["--workspace"]);

    let info = cli_with_recording(&env_info, &p, &cache_dir, &user_config_path, None)
        .args(["store", "info", RUN_ID])
        .output();
    assert!(
        info.exit_status.success(),
        "store info should succeed for a 2.x run: {info}"
    );
    insta::assert_snapshot!(
        "version_incompat_too_old_major__store_info",
        redact_dynamic_fields(&info.stdout_as_str(), temp_root)
    );

    let portable_rerun_output =
        cli_with_recording(&env_info, &p, &cache_dir, &user_config_path, None)
            .args(["run", "--rerun", archive_path.as_str()])
            .unchecked(true)
            .output();
    assert_eq!(
        portable_rerun_output.exit_status.code(),
        Some(NextestExitCode::SETUP_ERROR),
        "run --rerun of a 2.x portable recording should fail with SETUP_ERROR: \
         {portable_rerun_output}"
    );
    insta::assert_snapshot!(
        "version_incompat_too_old_major__portable_run_rerun",
        redact_dynamic_fields(&portable_rerun_output.stderr_as_str(), temp_root)
    );

    // This integration test only checks `run --rerun`, because that's the case
    // we're concerned about with GHSA-vc25-qg58-w57c. Other error messages are
    // checked in unit tests.
    let rerun_output = cli_with_recording(&env_info, &p, &cache_dir, &user_config_path, None)
        .args(["run", "--rerun", RUN_ID])
        .unchecked(true)
        .output();
    assert_eq!(
        rerun_output.exit_status.code(),
        Some(NextestExitCode::SETUP_ERROR),
        "run --rerun should fail with SETUP_ERROR: {rerun_output}"
    );
    insta::assert_snapshot!(
        "version_incompat_too_old_major__run_rerun",
        redact_dynamic_fields(&rerun_output.stderr_as_str(), temp_root)
    );

    // Test upgrading a store written by cargo-nextest < 0.9.150.
    //
    // As part of the upgrade, we drop build scopes deliberately to mitigate
    // against nextest downgrades. See
    // https://github.com/nextest-rs/nextest/security/advisories/GHSA-vc25-qg58-w57c.
    const NEW_RUN_ID: &str = "84000003-0000-0000-0000-000000000003";
    let new_recording = cli_with_recording(
        &env_info,
        &p,
        &cache_dir,
        &user_config_path,
        Some(NEW_RUN_ID),
    )
    .args(["run", "-E", "test(=test_success)"])
    .output();
    assert!(
        new_recording.exit_status.success(),
        "new recording should succeed: {new_recording}"
    );

    let list = read_runs_json(&runs_dir);
    assert_eq!(
        list["format-version"],
        serde_json::json!(3),
        "the new recording should upgrade runs.json.zst"
    );
    assert_eq!(
        read_runs_json_entry(&runs_dir, RUN_ID)["store-format-version"],
        serde_json::json!(2)
    );

    let list_output = cli_with_recording(&env_info, &p, &cache_dir, &user_config_path, None)
        .args(["store", "list"])
        .output();
    assert!(
        list_output.exit_status.success(),
        "store list should succeed: {list_output}"
    );
    insta::assert_snapshot!(
        "store_list_upgraded_from_store_format_2",
        redact_dynamic_fields(&list_output.stdout_as_str(), temp_root)
    );
}

// A corrupted runs.json.zst must disable recording with a warning.
#[test]
fn test_record_setup_corrupt_index_is_nonfatal() {
    let env_info = set_env_vars_for_test();
    let p = TempProject::new(&env_info).unwrap();
    let cache_dir = create_cache_dir(&p);
    let (_user_config_dir, user_config_path) = create_record_user_config();

    const RUN_ID: &str = "97000001-0000-0000-0000-000000000001";

    let recording = cli_with_recording(&env_info, &p, &cache_dir, &user_config_path, Some(RUN_ID))
        .args([
            "run",
            "--workspace",
            "--all-targets",
            "-E",
            "test(=test_success)",
        ])
        .output();
    assert!(
        recording.exit_status.success(),
        "initial recorded run should succeed: {recording}"
    );
    check_run_output_for_test_names(&recording.stderr, &["test_success"], RunProperties::empty());

    let runs_dir = find_runs_dir(&cache_dir).expect("runs dir should exist after recording");
    let count_run_dirs = |runs_dir: &Utf8Path| {
        fs::read_dir(runs_dir)
            .expect("runs dir should be readable")
            .filter(|entry| {
                entry
                    .as_ref()
                    .expect("read runs dir entry")
                    .file_type()
                    .expect("read runs dir entry file type")
                    .is_dir()
            })
            .count()
    };
    assert_eq!(
        count_run_dirs(&runs_dir),
        1,
        "one run dir should exist after the initial recording"
    );

    fs::write(runs_dir.join("runs.json.zst"), b"not a zstd stream")
        .expect("corrupt data written to runs.json.zst");

    let output = cli_with_recording(&env_info, &p, &cache_dir, &user_config_path, None)
        .args([
            "run",
            "--workspace",
            "--all-targets",
            "-E",
            "test(=test_success)",
        ])
        .output();
    assert!(
        output.exit_status.success(),
        "run with a corrupt index should still succeed: {output}"
    );
    let stderr = output.stderr_as_str();
    assert!(
        stderr.contains("recording disabled"),
        "run with a corrupt index should warn that recording is disabled: {output}"
    );
    assert!(
        stderr.contains("run list"),
        "warning should mention the run list failure: {output}"
    );
    check_run_output_for_test_names(&output.stderr, &["test_success"], RunProperties::empty());
    assert_eq!(
        count_run_dirs(&runs_dir),
        1,
        "no new run dir should be created while recording is disabled"
    );
}

// An unwritable state dir must disable recording with a warning.
#[test]
fn test_record_setup_unwritable_state_dir_is_nonfatal() {
    let env_info = set_env_vars_for_test();
    let p = TempProject::new(&env_info).unwrap();
    let (_user_config_dir, user_config_path) = create_record_user_config();

    let state_dir = p.temp_root().join("unwritable-state");

    // Put a regular file where the state dir is -- this causes an error on all
    // platforms.
    fs::write(&state_dir, b"blocking file").expect("created blocking file at state dir path");

    let output = cli_with_recording(&env_info, &p, &state_dir, &user_config_path, None)
        .args([
            "run",
            "--workspace",
            "--all-targets",
            "-E",
            "test(=test_success)",
        ])
        .output();
    assert!(
        output.exit_status.success(),
        "run with an unwritable state dir should still succeed: {output}"
    );
    assert!(
        output.stderr_as_str().contains("recording disabled"),
        "run with an unwritable state dir should warn that recording is disabled: {output}"
    );
    check_run_output_for_test_names(&output.stderr, &["test_success"], RunProperties::empty());
}

// --- Rerun tests ---

/// Reads rerun-info.json from a recorded run's store.zip.
///
/// Returns None if the file doesn't exist (i.e., this is an original run, not a
/// rerun).
fn read_rerun_info(runs_dir: &Utf8Path, run_id: &str) -> Option<serde_json::Value> {
    read_store_zip_json(runs_dir, run_id, RERUN_INFO_JSON_PATH)
}

fn read_build_scope(runs_dir: &Utf8Path, run_id: &str) -> serde_json::Value {
    read_store_zip_json(runs_dir, run_id, BUILD_SCOPE_JSON_PATH)
        .unwrap_or_else(|| panic!("run {run_id}'s store.zip contains {BUILD_SCOPE_JSON_PATH}"))
}

/// Reads a JSON from `store.zip`, returning `None` if the entry is missing.
///
/// Panics on any other failure.
fn read_store_zip_json(
    runs_dir: &Utf8Path,
    run_id: &str,
    entry_name: &str,
) -> Option<serde_json::Value> {
    read_zip_json(&runs_dir.join(run_id).join(STORE_ZIP_FILE_NAME), entry_name)
}

/// Like `read_store_zip_json`, but for any entry in any zip file (e.g. a
/// portable recording's `manifest.json`).
fn read_zip_json(zip_path: &Utf8Path, entry_name: &str) -> Option<serde_json::Value> {
    let file = File::open(zip_path).unwrap_or_else(|error| panic!("opened {zip_path}: {error}"));
    let mut archive = Archive::new(BufReader::new(file))
        .unwrap_or_else(|error| panic!("parsed {zip_path}: {error}"));
    let mut entry = archive.get_by_name(entry_name)?;
    let mut contents = String::new();
    entry
        .read()
        .and_then(|mut reader| reader.read_to_string(&mut contents))
        .unwrap_or_else(|error| panic!("read {entry_name} from {zip_path}: {error}"));
    let value = serde_json::from_str(&contents)
        .unwrap_or_else(|error| panic!("parsed {entry_name} from {zip_path}: {error}"));
    Some(value)
}

/// Basic rerun flow.
///
/// Coverage: Record run with failures, rerun only failed tests, verify passing
/// tests are skipped. Uses the fixture model to verify that only tests that
/// failed in the initial run are executed in the rerun.
#[test]
fn test_rerun_basic_flow() {
    let env_info = set_env_vars_for_test();
    let p = TempProject::new(&env_info).unwrap();
    let cache_dir = create_cache_dir(&p);
    let (_user_config_dir, user_config_path) = create_record_user_config();

    const INITIAL_RUN_ID: &str = "90000001-0000-0000-0000-000000000001";
    const RERUN_ID: &str = "90000002-0000-0000-0000-000000000002";

    let initial_output = cli_with_recording(
        &env_info,
        &p,
        &cache_dir,
        &user_config_path,
        Some(INITIAL_RUN_ID),
    )
    .args(["run", "--workspace", "--all-targets"])
    .unchecked(true)
    .output();
    assert_eq!(
        initial_output.exit_status.code(),
        Some(NextestExitCode::TEST_RUN_FAILED),
        "initial run should fail due to failing tests: {initial_output}"
    );
    check_run_output(&initial_output.stderr, RunProperties::empty());

    let rerun_output =
        cli_with_recording(&env_info, &p, &cache_dir, &user_config_path, Some(RERUN_ID))
            .args(["run", "--rerun", INITIAL_RUN_ID])
            .unchecked(true)
            .output();
    assert_eq!(
        rerun_output.exit_status.code(),
        Some(NextestExitCode::TEST_RUN_FAILED),
        "rerun should fail because failing tests still fail: {rerun_output}"
    );
    check_rerun_output(
        &rerun_output.stderr,
        RunProperties::ALLOW_SKIPPED_NAMES_IN_OUTPUT,
    );

    let runs_dir = find_runs_dir(&cache_dir).expect("runs directory should exist");
    let rerun_info =
        read_rerun_info(&runs_dir, RERUN_ID).expect("rerun should have rerun-info.json");
    assert_eq!(
        rerun_info["parent-run-id"].as_str(),
        Some(INITIAL_RUN_ID),
        "rerun-info should reference parent run"
    );
    assert_eq!(
        rerun_info["root-info"]["run-id"].as_str(),
        Some(INITIAL_RUN_ID),
        "root-info should reference the original run"
    );
    assert!(
        read_rerun_info(&runs_dir, INITIAL_RUN_ID).is_none(),
        "initial run should not have rerun-info.json"
    );

    // Verify store list shows tree structure with parent-child relationship.
    let list_output = cli_with_recording(&env_info, &p, &cache_dir, &user_config_path, None)
        .args(["store", "list"])
        .output();
    assert!(
        list_output.exit_status.success(),
        "store list should succeed: {list_output}"
    );
    insta::assert_snapshot!("store_list_rerun_tree", list_output.stdout_as_str());
}

/// Perform a rerun where all tests in the original run passed.
///
/// Coverage: When the original run had only passing tests and the rerun uses
/// the same filter, there are no outstanding tests to run. The rerun should
/// complete with all tests skipped (already passed).
#[test]
fn test_rerun_all_pass() {
    let env_info = set_env_vars_for_test();
    let p = TempProject::new(&env_info).unwrap();
    let cache_dir = create_cache_dir(&p);
    let temp_root = p.temp_root();
    let (_user_config_dir, user_config_path) = create_record_user_config();

    const INITIAL_RUN_ID: &str = "91000001-0000-0000-0000-000000000001";
    const RERUN_ID: &str = "91000002-0000-0000-0000-000000000002";

    let initial_output = cli_with_recording(
        &env_info,
        &p,
        &cache_dir,
        &user_config_path,
        Some(INITIAL_RUN_ID),
    )
    .args(["run", "-E", "test(=test_success) | test(=test_cwd)"])
    .output();
    assert!(
        initial_output.exit_status.success(),
        "initial run should succeed: {initial_output}"
    );

    let rerun_output =
        cli_with_recording(&env_info, &p, &cache_dir, &user_config_path, Some(RERUN_ID))
            .args([
                "run",
                // This squelches Cargo warnings from stderr.
                "--cargo-message-format=json",
                "--rerun",
                INITIAL_RUN_ID,
                "-E",
                "test(=test_success) | test(=test_cwd)",
            ])
            .unchecked(true)
            .output();
    assert!(
        rerun_output.exit_status.success(),
        "rerun should succeed when no outstanding tests: {rerun_output}"
    );
    insta::assert_snapshot!(
        "rerun_all_pass",
        redact_dynamic_fields(&rerun_output.stderr_as_str(), temp_root)
    );
}

/// Rerun error handling.
///
/// Coverage: Invalid run ID, nonexistent run ID.
#[test]
fn test_rerun_errors() {
    let env_info = set_env_vars_for_test();
    let p = TempProject::new(&env_info).unwrap();
    let cache_dir = create_cache_dir(&p);
    let temp_root = p.temp_root();
    let (_user_config_dir, user_config_path) = create_record_user_config();

    const RUN_ID: &str = "92000001-0000-0000-0000-000000000001";

    let recording = cli_with_recording(&env_info, &p, &cache_dir, &user_config_path, Some(RUN_ID))
        .args(["run", "-E", "test(=test_success)"])
        .output();
    assert!(
        recording.exit_status.success(),
        "recording should succeed: {recording}"
    );

    let invalid_output = cli_with_recording(&env_info, &p, &cache_dir, &user_config_path, None)
        .args(["run", "--rerun", "not-a-uuid!!!"])
        .unchecked(true)
        .output();
    assert_eq!(
        invalid_output.exit_status.code(),
        Some(2),
        "rerun with invalid run ID should fail with clap error: {invalid_output}"
    );
    insta::assert_snapshot!(
        "rerun_error_invalid_run_id",
        redact_dynamic_fields(&invalid_output.stderr_as_str(), temp_root)
    );

    let nonexistent_output = cli_with_recording(&env_info, &p, &cache_dir, &user_config_path, None)
        .args(["run", "--rerun", "00000000-0000-0000-0000-000000000000"])
        .unchecked(true)
        .output();
    assert_eq!(
        nonexistent_output.exit_status.code(),
        Some(NextestExitCode::SETUP_ERROR),
        "rerun with nonexistent run ID should fail with setup error: {nonexistent_output}"
    );
    insta::assert_snapshot!(
        "rerun_error_nonexistent_run_id",
        redact_dynamic_fields(&nonexistent_output.stderr_as_str(), temp_root)
    );
}

/// Rerun ID selectors.
///
/// Coverage: Full UUID, short prefix, "latest" keyword.
#[test]
fn test_rerun_run_id_selectors() {
    let env_info = set_env_vars_for_test();
    let p = TempProject::new(&env_info).unwrap();
    let cache_dir = create_cache_dir(&p);
    let temp_root = p.temp_root();
    let (_user_config_dir, user_config_path) = create_record_user_config();

    const RUN_ID_1: &str = "93000001-0000-0000-0000-000000000001";
    const RUN_ID_2: &str = "93000002-0000-0000-0000-000000000002";
    // Pin rerun run IDs to UUIDs that don't start with "930", so that the
    // ambiguous prefix test below always matches exactly 2 runs.
    const RERUN_FULL_UUID_ID: &str = "93100001-0000-0000-0000-000000000001";
    const RERUN_SHORT_PREFIX_ID: &str = "93100002-0000-0000-0000-000000000002";
    const RERUN_LATEST_ID: &str = "93100003-0000-0000-0000-000000000003";
    const RERUN_AMBIGUOUS_ID: &str = "93100004-0000-0000-0000-000000000004";

    for run_id in [RUN_ID_1, RUN_ID_2] {
        let recording =
            cli_with_recording(&env_info, &p, &cache_dir, &user_config_path, Some(run_id))
                .args([
                    "run",
                    "-E",
                    "test(=test_success) | test(=test_failure_assert)",
                ])
                .unchecked(true)
                .output();
        assert_eq!(
            recording.exit_status.code(),
            Some(NextestExitCode::TEST_RUN_FAILED),
            "recording should fail due to test_failure_assert: {recording}"
        );
    }

    let full_uuid_output = cli_with_recording(
        &env_info,
        &p,
        &cache_dir,
        &user_config_path,
        Some(RERUN_FULL_UUID_ID),
    )
    .args(["run", "--rerun", RUN_ID_1])
    .unchecked(true)
    .output();
    assert_eq!(
        full_uuid_output.exit_status.code(),
        Some(NextestExitCode::TEST_RUN_FAILED),
        "rerun with full UUID should fail: {full_uuid_output}"
    );

    let short_prefix = &RUN_ID_2[..8];
    let prefix_output = cli_with_recording(
        &env_info,
        &p,
        &cache_dir,
        &user_config_path,
        Some(RERUN_SHORT_PREFIX_ID),
    )
    .args(["run", "--rerun", short_prefix])
    .unchecked(true)
    .output();
    assert_eq!(
        prefix_output.exit_status.code(),
        Some(NextestExitCode::TEST_RUN_FAILED),
        "rerun with short prefix should fail: {prefix_output}"
    );

    let latest_output = cli_with_recording(
        &env_info,
        &p,
        &cache_dir,
        &user_config_path,
        Some(RERUN_LATEST_ID),
    )
    .args(["run", "--rerun", "latest"])
    .unchecked(true)
    .output();
    assert_eq!(
        latest_output.exit_status.code(),
        Some(NextestExitCode::TEST_RUN_FAILED),
        "rerun with 'latest' should fail: {latest_output}"
    );

    // "930" matches both RUN_ID_1 and RUN_ID_2 but not the rerun IDs
    // (which start with "931").
    let ambiguous_output = cli_with_recording(
        &env_info,
        &p,
        &cache_dir,
        &user_config_path,
        Some(RERUN_AMBIGUOUS_ID),
    )
    .args(["run", "--rerun", "930"])
    .unchecked(true)
    .output();
    assert_eq!(
        ambiguous_output.exit_status.code(),
        Some(NextestExitCode::SETUP_ERROR),
        "rerun with ambiguous prefix should fail with setup error: {ambiguous_output}"
    );
    insta::assert_snapshot!(
        "rerun_error_ambiguous_prefix",
        redact_dynamic_fields(&ambiguous_output.stderr_as_str(), temp_root)
    );
}

/// Rerun chain: multiple reruns building on each other.
///
/// Coverage: Chain of reruns where outstanding tests are tracked across runs.
/// Uses the fixture model to verify each rerun only runs the expected tests.
#[test]
fn test_rerun_chain() {
    let env_info = set_env_vars_for_test();
    let p = TempProject::new(&env_info).unwrap();
    let cache_dir = create_cache_dir(&p);
    let (_user_config_dir, user_config_path) = create_record_user_config();

    const RUN_ID_1: &str = "94000001-0000-0000-0000-000000000001";
    const RUN_ID_2: &str = "94000002-0000-0000-0000-000000000002";
    const RUN_ID_3: &str = "94000003-0000-0000-0000-000000000003";

    let initial_output =
        cli_with_recording(&env_info, &p, &cache_dir, &user_config_path, Some(RUN_ID_1))
            .args(["run", "--workspace", "--all-targets"])
            .unchecked(true)
            .output();
    assert_eq!(
        initial_output.exit_status.code(),
        Some(NextestExitCode::TEST_RUN_FAILED),
        "initial run should fail: {initial_output}"
    );
    check_run_output(&initial_output.stderr, RunProperties::empty());

    let rerun1_output =
        cli_with_recording(&env_info, &p, &cache_dir, &user_config_path, Some(RUN_ID_2))
            .args(["run", "--rerun", RUN_ID_1])
            .unchecked(true)
            .output();
    assert_eq!(
        rerun1_output.exit_status.code(),
        Some(NextestExitCode::TEST_RUN_FAILED),
        "rerun 1 should fail (tests still failing): {rerun1_output}"
    );
    check_rerun_output(
        &rerun1_output.stderr,
        RunProperties::ALLOW_SKIPPED_NAMES_IN_OUTPUT,
    );

    let rerun2_output =
        cli_with_recording(&env_info, &p, &cache_dir, &user_config_path, Some(RUN_ID_3))
            .args(["run", "--rerun", RUN_ID_2])
            .unchecked(true)
            .output();
    assert_eq!(
        rerun2_output.exit_status.code(),
        Some(NextestExitCode::TEST_RUN_FAILED),
        "rerun 2 should fail (tests still failing): {rerun2_output}"
    );
    check_rerun_output(
        &rerun2_output.stderr,
        RunProperties::ALLOW_SKIPPED_NAMES_IN_OUTPUT,
    );

    let runs_dir = find_runs_dir(&cache_dir).expect("runs directory should exist");

    assert!(
        read_rerun_info(&runs_dir, RUN_ID_1).is_none(),
        "initial run should not have rerun-info.json"
    );

    let rerun1_info =
        read_rerun_info(&runs_dir, RUN_ID_2).expect("rerun 1 should have rerun-info.json");
    assert_eq!(
        rerun1_info["parent-run-id"].as_str(),
        Some(RUN_ID_1),
        "rerun 1 parent should be run 1"
    );
    assert_eq!(
        rerun1_info["root-info"]["run-id"].as_str(),
        Some(RUN_ID_1),
        "rerun 1 root should be run 1"
    );

    let rerun2_info =
        read_rerun_info(&runs_dir, RUN_ID_3).expect("rerun 2 should have rerun-info.json");
    assert_eq!(
        rerun2_info["parent-run-id"].as_str(),
        Some(RUN_ID_2),
        "rerun 2 parent should be run 2"
    );
    assert_eq!(
        rerun2_info["root-info"]["run-id"].as_str(),
        Some(RUN_ID_1),
        "rerun 2 root should still be run 1 (chain root)"
    );

    // Verify store list shows compressed chain tree (3 levels).
    let list_output = cli_with_recording(&env_info, &p, &cache_dir, &user_config_path, None)
        .args(["store", "list"])
        .output();
    assert!(
        list_output.exit_status.success(),
        "store list should succeed: {list_output}"
    );
    insta::assert_snapshot!("store_list_rerun_chain_tree", list_output.stdout_as_str());
}

/// Rerun with new tests added.
///
/// Coverage: Tests added after the initial run are included in the rerun by
/// default.
#[test]
fn test_rerun_expanded() {
    let env_info = set_env_vars_for_test();
    let p = TempProject::new(&env_info).unwrap();
    let cache_dir = create_cache_dir(&p);
    let (_user_config_dir, user_config_path) = create_record_user_config();

    const INITIAL_RUN_ID: &str = "95000001-0000-0000-0000-000000000001";
    const RERUN_ID: &str = "95000002-0000-0000-0000-000000000002";

    let initial_output = cli_with_recording(
        &env_info,
        &p,
        &cache_dir,
        &user_config_path,
        Some(INITIAL_RUN_ID),
    )
    .args([
        "run",
        "-E",
        "test(=test_success) | test(=test_failure_assert)",
    ])
    .unchecked(true)
    .output();
    assert_eq!(
        initial_output.exit_status.code(),
        Some(NextestExitCode::TEST_RUN_FAILED),
        "initial run should fail: {initial_output}"
    );

    let rerun_output =
        cli_with_recording(&env_info, &p, &cache_dir, &user_config_path, Some(RERUN_ID))
            .args([
                "run",
                "--rerun",
                INITIAL_RUN_ID,
                "-E",
                "test(=test_success) | test(=test_failure_assert) | test(=test_cwd)",
            ])
            .unchecked(true)
            .output();

    check_rerun_expanded_output(
        &rerun_output.stderr,
        &["test_success", "test_failure_assert"],
        &["test_cwd"],
        RunProperties::ALLOW_SKIPPED_NAMES_IN_OUTPUT,
    );
}

/// Rerun with outstanding tests not seen.
///
/// Coverage: When a rerun uses a filter that excludes some originally-failed
/// tests, those tests remain outstanding. If the tests that do run all pass,
/// the exit code is `RERUN_TESTS_OUTSTANDING`.
#[test]
fn test_rerun_tests_outstanding() {
    let env_info = set_env_vars_for_test();
    let p = TempProject::new(&env_info).unwrap();
    let cache_dir = create_cache_dir(&p);
    let temp_root = p.temp_root();
    let (_user_config_dir, user_config_path) = create_record_user_config();

    const INITIAL_RUN_ID: &str = "96000001-0000-0000-0000-000000000001";
    const RERUN_ID: &str = "96000002-0000-0000-0000-000000000002";
    const DENIED_RERUN_ID: &str = "96000003-0000-0000-0000-000000000003";

    let initial_output = cli_with_recording(
        &env_info,
        &p,
        &cache_dir,
        &user_config_path,
        Some(INITIAL_RUN_ID),
    )
    .args([
        "run",
        "-E",
        "test(=test_failure_assert) | test(=test_failure_error)",
    ])
    .unchecked(true)
    .output();
    assert_eq!(
        initial_output.exit_status.code(),
        Some(NextestExitCode::TEST_RUN_FAILED),
        "initial run should fail: {initial_output}"
    );

    // The rerun filter excludes the originally-failed tests, including only a
    // new passing test.
    let rerun_output =
        cli_with_recording(&env_info, &p, &cache_dir, &user_config_path, Some(RERUN_ID))
            .args([
                "run",
                // This squelches Cargo warnings from stderr.
                "--cargo-message-format=json",
                "--rerun",
                INITIAL_RUN_ID,
                "-E",
                "test(=test_success)",
            ])
            .unchecked(true)
            .output();
    assert_eq!(
        rerun_output.exit_status.code(),
        Some(NextestExitCode::RERUN_TESTS_OUTSTANDING),
        "rerun with outstanding tests not seen should return RERUN_TESTS_OUTSTANDING: {rerun_output}"
    );
    insta::assert_snapshot!(
        "rerun_tests_outstanding",
        redact_dynamic_fields(&rerun_output.stderr_as_str(), temp_root)
    );

    // A rerun that causes runs.json.zst writes (and thus recording) to be
    // disabled. We must not record this run or show the continue-rerunning
    // hint.
    let runs_dir = find_runs_dir(&cache_dir).expect("runs dir should exist after recording");
    deny_runs_json_writes(&runs_dir);

    let denied_rerun_output = cli_with_recording(
        &env_info,
        &p,
        &cache_dir,
        &user_config_path,
        Some(DENIED_RERUN_ID),
    )
    .args([
        "run",
        "--cargo-message-format=json",
        "--rerun",
        INITIAL_RUN_ID,
        "-E",
        "test(=test_success)",
    ])
    .unchecked(true)
    .output();
    assert_eq!(
        denied_rerun_output.exit_status.code(),
        Some(NextestExitCode::RERUN_TESTS_OUTSTANDING),
        "rerun with outstanding tests not seen should return RERUN_TESTS_OUTSTANDING: \
         {denied_rerun_output}"
    );
    assert!(
        !runs_dir.join(DENIED_RERUN_ID).exists(),
        "the rerun should not have been recorded: {denied_rerun_output}"
    );
    insta::assert_snapshot!(
        "rerun_tests_outstanding_recording_disabled",
        redact_dynamic_fields(&denied_rerun_output.stderr_as_str(), temp_root)
    );
}

// A little hack that alters runs.json.zst so that reads succeed but writes are
// denied.
fn deny_runs_json_writes(runs_dir: &Utf8Path) {
    let mut list = read_runs_json(runs_dir);
    let format_version = list
        .get_mut("format-version")
        .expect("runs.json.zst has a format-version field");
    *format_version = serde_json::Value::from(9999);
    write_runs_json(runs_dir, &list);
}

/// Reads runs.json.zst as untyped JSON, so tests can inspect or edit fields
/// this nextest wouldn't write.
fn read_runs_json(runs_dir: &Utf8Path) -> serde_json::Value {
    let runs_json_path = runs_dir.join("runs.json.zst");
    let compressed = fs::read(&runs_json_path).expect("read runs.json.zst");
    let decompressed =
        zstd::stream::decode_all(compressed.as_slice()).expect("decompressed runs.json.zst");
    serde_json::from_slice(&decompressed).expect("parsed runs.json.zst as JSON")
}

fn write_runs_json(runs_dir: &Utf8Path, list: &serde_json::Value) {
    let runs_json_path = runs_dir.join("runs.json.zst");
    let updated = serde_json::to_vec(list).expect("serialized runs.json.zst");
    let recompressed =
        zstd::stream::encode_all(updated.as_slice(), 3).expect("compressed runs.json.zst");
    fs::write(&runs_json_path, recompressed).expect("wrote runs.json.zst");
}

fn runs_json_entry_mut<'a>(
    list: &'a mut serde_json::Value,
    run_id: &str,
) -> &'a mut serde_json::Map<String, serde_json::Value> {
    list["runs"]
        .as_array_mut()
        .expect("runs.json.zst has a runs array")
        .iter_mut()
        .find(|run| run["run-id"].as_str() == Some(run_id))
        .unwrap_or_else(|| panic!("run {run_id} is in runs.json.zst"))
        .as_object_mut()
        .expect("run entry is an object")
}

/// Rewrites a run in the store format 2.1 style:
///
/// * `build-scope-args` in the `runs.json.zst` entry.
/// * No `meta/build-scope.json`.
fn make_store_format_2_entry(runs_dir: &Utf8Path, run_id: &str, build_scope_args: &[&str]) {
    let mut list = read_runs_json(runs_dir);
    list["format-version"] = serde_json::Value::from(2);
    let entry = runs_json_entry_mut(&mut list, run_id);
    entry.insert("store-format-version".to_owned(), serde_json::json!(2));
    entry.insert(
        "store-format-minor-version".to_owned(),
        serde_json::json!(1),
    );
    entry.insert(
        "build-scope-args".to_owned(),
        serde_json::json!(build_scope_args),
    );
    write_runs_json(runs_dir, &list);
    remove_store_zip_entry(runs_dir, run_id, BUILD_SCOPE_JSON_PATH);
}

fn remove_store_zip_entry(runs_dir: &Utf8Path, run_id: &str, entry_name: &str) {
    rewrite_store_zip_entry(runs_dir, run_id, entry_name, None);
}

fn replace_store_zip_entry(runs_dir: &Utf8Path, run_id: &str, entry_name: &str, contents: &[u8]) {
    rewrite_store_zip_entry(runs_dir, run_id, entry_name, Some(contents));
}

/// Rewrites a recorded run's `store.zip` with the given (existing) entry
/// replaced or removed.
fn rewrite_store_zip_entry(
    runs_dir: &Utf8Path,
    run_id: &str,
    entry_name: &str,
    replacement: Option<&[u8]>,
) {
    rewrite_zip_entry(
        &runs_dir.join(run_id).join(STORE_ZIP_FILE_NAME),
        entry_name,
        replacement,
    );
}

/// Like `rewrite_store_zip_entry`, but for any entry in any zip file (e.g. a
/// portable recording's `manifest.json`).
fn rewrite_zip_entry(zip_path: &Utf8Path, entry_name: &str, replacement: Option<&[u8]>) {
    let file = File::open(zip_path).unwrap_or_else(|error| panic!("opened {zip_path}: {error}"));
    let mut archive = Archive::new(BufReader::new(file))
        .unwrap_or_else(|error| panic!("parsed {zip_path}: {error}"));
    let names: Vec<String> = archive
        .entries()
        .iter()
        .map(|metadata| metadata.name().to_owned())
        .collect();
    assert!(
        names.iter().any(|name| name == entry_name),
        "{zip_path} should contain {entry_name}, found: {names:?}"
    );

    let mut kept_entries = Vec::new();
    for name in names.into_iter().filter(|name| name != entry_name) {
        let mut entry = archive
            .get_by_name(&name)
            .unwrap_or_else(|| panic!("{zip_path} contains {name}"));
        let mut contents = Vec::new();
        entry
            .read()
            .and_then(|mut reader| reader.read_to_end(&mut contents))
            .unwrap_or_else(|error| panic!("read {name} from {zip_path}: {error}"));
        kept_entries.push((name, contents));
    }
    drop(archive);
    if let Some(replacement) = replacement {
        kept_entries.push((entry_name.to_owned(), replacement.to_vec()));
    }

    let file = File::create(zip_path).unwrap_or_else(|error| panic!("created {zip_path}: {error}"));
    let mut writer = ArchiveWriter::new(file);
    let mut options = FileOptions::default();
    options.compression_method = CompressionMethod::STORE;
    for (name, contents) in &kept_entries {
        writer
            .add_file(name, &contents[..], &options)
            .unwrap_or_else(|error| panic!("wrote {name} to {zip_path}: {error}"));
    }
    writer
        .finish()
        .unwrap_or_else(|error| panic!("finished writing {zip_path}: {error}"));
}

/// Rerun from a portable recording.
///
/// Coverage: Using `--rerun archive.zip` to rerun failed tests from a portable
/// archive. Follows the same pattern as `test_rerun_basic_flow` but sources the
/// parent run from an archive instead of the local store.
///
/// Also covers the build scope (including `build-kind`) recorded by
/// reused-build, benchmark, and `--cargo-metadata` runs.
#[test]
fn test_rerun_from_archive() {
    let env_info = set_env_vars_for_test();
    let p = TempProject::new(&env_info).unwrap();
    let cache_dir = create_cache_dir(&p);
    let temp_root = p.temp_root();
    let (_user_config_dir, user_config_path) = create_record_user_config();

    const INITIAL_RUN_ID: &str = "97000001-0000-0000-0000-000000000001";
    const RERUN_FROM_ARCHIVE_ID: &str = "97000002-0000-0000-0000-000000000002";

    // Create an initial run with the full test suite.
    let initial_output = cli_with_recording(
        &env_info,
        &p,
        &cache_dir,
        &user_config_path,
        Some(INITIAL_RUN_ID),
    )
    .args(["run", "--workspace", "--all-targets"])
    .unchecked(true)
    .output();
    assert_eq!(
        initial_output.exit_status.code(),
        Some(NextestExitCode::TEST_RUN_FAILED),
        "initial run should fail due to failing tests: {initial_output}"
    );
    check_run_output(&initial_output.stderr, RunProperties::empty());

    // Export the initial run to a portable recording.
    let archive_path = temp_root.join("initial-run.zip");
    let export_output = cli_with_recording(&env_info, &p, &cache_dir, &user_config_path, None)
        .args([
            "store",
            "export",
            INITIAL_RUN_ID,
            "--archive-file",
            archive_path.as_str(),
        ])
        .output();
    assert!(
        export_output.exit_status.success(),
        "export should succeed: {export_output}"
    );

    // Rerun from the archive. Only failing tests should be run.
    let rerun_output = cli_with_recording(
        &env_info,
        &p,
        &cache_dir,
        &user_config_path,
        Some(RERUN_FROM_ARCHIVE_ID),
    )
    .args(["run", "--rerun", archive_path.as_str()])
    .unchecked(true)
    .output();
    assert_eq!(
        rerun_output.exit_status.code(),
        Some(NextestExitCode::TEST_RUN_FAILED),
        "rerun from archive should fail because failing tests still fail: {rerun_output}"
    );
    check_rerun_output(
        &rerun_output.stderr,
        RunProperties::ALLOW_SKIPPED_NAMES_IN_OUTPUT,
    );

    // Verify the rerun's `rerun-info.json` references the archive's run as its
    // parent.
    let runs_dir = find_runs_dir(&cache_dir).expect("runs directory should exist");
    let rerun_info = read_rerun_info(&runs_dir, RERUN_FROM_ARCHIVE_ID)
        .expect("rerun from archive should have rerun-info.json");
    assert_eq!(
        rerun_info["parent-run-id"].as_str(),
        Some(INITIAL_RUN_ID),
        "rerun-info should reference the archive's run as parent"
    );
    assert_eq!(
        rerun_info["root-info"]["run-id"].as_str(),
        Some(INITIAL_RUN_ID),
        "root-info should reference the original run"
    );

    let initial_scope = serde_json::json!({
        "packages": { "workspace": true },
        "targets": { "all-targets": true },
    });
    let initial_build_scope = serde_json::json!({
        "build-kind": "cargo",
        "scope": initial_scope,
    });
    assert_eq!(
        rerun_info["root-info"]["build-scope"], initial_build_scope,
        "root-info should carry the build scope recorded in the archive"
    );

    // Test rerunning from the archive at an external path.
    let external_temp = camino_tempfile::Builder::new()
        .prefix("nextest-rerun-archive-test-")
        .tempdir()
        .expect("created temp dir for archive test");
    let external_archive_path = external_temp.path().join("run.zip");
    fs::copy(&archive_path, &external_archive_path).expect("copied archive");

    let external_rerun_output = cli_with_recording(
        &env_info,
        &p,
        &cache_dir,
        &user_config_path,
        None, // No need to force a run ID here.
    )
    .args(["run", "--rerun", external_archive_path.as_str()])
    .unchecked(true)
    .output();
    assert_eq!(
        external_rerun_output.exit_status.code(),
        Some(NextestExitCode::TEST_RUN_FAILED),
        "rerun from external archive should fail: {external_rerun_output}"
    );
    check_rerun_output(
        &external_rerun_output.stderr,
        RunProperties::ALLOW_SKIPPED_NAMES_IN_OUTPUT,
    );

    // A rerun that reuses a build doesn't build anything, so it does not log an
    // inheritance decision. But it still records the scope inherited from the
    // root.
    const RERUN_REUSED_BUILD_ID: &str = "97000004-0000-0000-0000-000000000004";
    save_binaries_metadata(&env_info, &p);
    let reused_build_rerun_output = cli_with_recording(
        &env_info,
        &p,
        &cache_dir,
        &user_config_path,
        Some(RERUN_REUSED_BUILD_ID),
    )
    .args([
        "run",
        "--binaries-metadata",
        p.binaries_metadata_path().as_str(),
        "--rerun",
        archive_path.as_str(),
    ])
    .unchecked(true)
    .output();
    assert_eq!(
        reused_build_rerun_output.exit_status.code(),
        Some(NextestExitCode::TEST_RUN_FAILED),
        "rerun with a reused build should fail because failing tests still fail: \
         {reused_build_rerun_output}"
    );
    check_rerun_output(
        &reused_build_rerun_output.stderr,
        RunProperties::ALLOW_SKIPPED_NAMES_IN_OUTPUT,
    );
    let reused_build_stderr = reused_build_rerun_output.stderr_as_str();
    assert!(
        !reused_build_stderr.contains("rerun: inheriting build scope"),
        "rerun with a reused build should not log build scope inheritance: \
         {reused_build_rerun_output}"
    );
    assert!(
        !reused_build_stderr.contains("rerun: using provided build scope"),
        "rerun with a reused build should not log a provided build scope: \
         {reused_build_rerun_output}"
    );
    assert_eq!(
        read_build_scope(&runs_dir, RERUN_REUSED_BUILD_ID),
        serde_json::json!({
            "build-kind": "reused",
            "scope": initial_scope,
        }),
        "the rerun with a reused build should record the build scope inherited from the root, \
         marked as reused"
    );
    // The info is from the root of the rerun chain, so it has the root's
    // `cargo` build kind even though this particular rerun reused a build.
    let reused_build_rerun_info = read_rerun_info(&runs_dir, RERUN_REUSED_BUILD_ID)
        .expect("rerun with a reused build should have rerun-info.json");
    assert_eq!(
        reused_build_rerun_info["root-info"]["build-scope"], initial_build_scope,
        "root-info of the rerun with a reused build should carry the root's build kind and scope"
    );

    // A rerun chain where the root is a reused build -- the child rerun does
    // not reuse the build, so it builds with the root's scope, which for reused
    // builds is empty.
    //
    // * The run's own `build-scope.json` says `cargo`.
    // * But the root-info carries the root's `reused`.
    //
    // This shows that the kind comes from the root rather than the child.
    const REUSED_ROOT_ID: &str = "97000005-0000-0000-0000-000000000005";
    const REUSED_ROOT_CHILD_ID: &str = "97000006-0000-0000-0000-000000000006";
    let reused_root_output = cli_with_recording(
        &env_info,
        &p,
        &cache_dir,
        &user_config_path,
        Some(REUSED_ROOT_ID),
    )
    .args([
        "run",
        "--binaries-metadata",
        p.binaries_metadata_path().as_str(),
    ])
    .unchecked(true)
    .output();
    assert_eq!(
        reused_root_output.exit_status.code(),
        Some(NextestExitCode::TEST_RUN_FAILED),
        "root run with a reused build should fail due to failing tests: {reused_root_output}"
    );
    check_run_output(&reused_root_output.stderr, RunProperties::empty());
    // Build scope arguments can't be combined with `--binaries-metadata`, so a
    // reused-build root (currently) always records the empty scope.
    let reused_root_build_scope = serde_json::json!({ "build-kind": "reused", "scope": {} });
    assert_eq!(
        read_build_scope(&runs_dir, REUSED_ROOT_ID),
        reused_root_build_scope,
        "the root run with a reused build should record an empty scope, marked as reused"
    );

    let reused_root_child_output = cli_with_recording(
        &env_info,
        &p,
        &cache_dir,
        &user_config_path,
        Some(REUSED_ROOT_CHILD_ID),
    )
    .args(["run", "--rerun", REUSED_ROOT_ID])
    .unchecked(true)
    .output();
    assert_eq!(
        reused_root_child_output.exit_status.code(),
        Some(NextestExitCode::TEST_RUN_FAILED),
        "rerun of a reused-build root should fail because failing tests still fail: \
         {reused_root_child_output}"
    );
    assert!(
        reused_root_child_output
            .stderr_as_str()
            .contains("rerun: inheriting build scope from original run: (default scope)"),
        "rerun of a reused-build root should inherit the empty scope: {reused_root_child_output}"
    );
    let reused_root_child_info = read_rerun_info(&runs_dir, REUSED_ROOT_CHILD_ID)
        .expect("rerun of a reused-build root should have rerun-info.json");
    assert_eq!(
        reused_root_child_info["root-info"]["run-id"].as_str(),
        Some(REUSED_ROOT_ID),
        "root-info should reference the reused-build root"
    );
    assert_eq!(
        reused_root_child_info["root-info"]["build-scope"], reused_root_build_scope,
        "root-info should carry the root's `reused` build kind"
    );
    assert_eq!(
        read_build_scope(&runs_dir, REUSED_ROOT_CHILD_ID),
        serde_json::json!({ "build-kind": "cargo", "scope": {} }),
        "the rerun builds with the inherited empty scope, so it should record `cargo`"
    );

    // With `--cargo-metadata` but not `--binaries-metadata`, we still perform a
    // build, so the build-kind is still Cargo. Note that `--cargo-metadata`
    // conflicts with `--manifest-path`, so we can't use `cli_with_recording` --
    // we construct a `CargoNextestCli` with the right parameters manually.
    const CARGO_METADATA_RUN_ID: &str = "97000007-0000-0000-0000-000000000007";
    save_cargo_metadata(&p);
    let cargo_metadata_output = CargoNextestCli::for_test(&env_info)
        .args([
            "--user-config-file",
            user_config_path.as_str(),
            "run",
            "--cargo-metadata",
            p.cargo_metadata_path().as_str(),
            "-E",
            "test(=test_success)",
        ])
        .env(NEXTEST_STATE_DIR_ENV, cache_dir.as_str())
        .env(NEXTEST_REDACT_ENV, "1")
        .env(FORCE_RUN_ID_ENV, CARGO_METADATA_RUN_ID)
        .current_dir(p.workspace_root())
        .output();
    assert!(
        cargo_metadata_output.exit_status.success(),
        "run with `--cargo-metadata` should succeed: {cargo_metadata_output}"
    );
    assert_eq!(
        read_build_scope(&runs_dir, CARGO_METADATA_RUN_ID),
        serde_json::json!({ "build-kind": "cargo", "scope": {} }),
        "a run with only `--cargo-metadata` builds, so it should record `cargo`"
    );

    // Benchmarks also record the build scope.
    const BENCH_RUN_ID: &str = "97000008-0000-0000-0000-000000000008";
    let bench_output = cli_with_recording(
        &env_info,
        &p,
        &cache_dir,
        &user_config_path,
        Some(BENCH_RUN_ID),
    )
    .args([
        "bench",
        "--cargo-profile",
        "dev",
        "--bench",
        "my-bench",
        "-E",
        "test(=bench_add_two)",
    ])
    .output();
    assert!(
        bench_output.exit_status.success(),
        "bench run should succeed: {bench_output}"
    );
    assert_eq!(
        read_build_scope(&runs_dir, BENCH_RUN_ID),
        serde_json::json!({
            "build-kind": "cargo",
            "scope": { "targets": { "benches": { "names": ["my-bench"] } } },
        }),
        "a bench run should record `cargo` with its build scope"
    );

    // Test that we can export a rerun, then rerun from that export, preserving
    // the root info chain.
    const RERUN_CHAIN_ID: &str = "97000003-0000-0000-0000-000000000003";

    // Export the rerun (RERUN_FROM_ARCHIVE_ID) to a new archive.
    let rerun_archive_path = temp_root.join("rerun.zip");
    let export_rerun_output =
        cli_with_recording(&env_info, &p, &cache_dir, &user_config_path, None)
            .args([
                "store",
                "export",
                RERUN_FROM_ARCHIVE_ID,
                "--archive-file",
                rerun_archive_path.as_str(),
            ])
            .output();
    assert!(
        export_rerun_output.exit_status.success(),
        "export of rerun should succeed: {export_rerun_output}"
    );

    // Rerun from the rerun's archive. This tests that root_info is preserved
    // through the archive chain.
    let chain_rerun_output = cli_with_recording(
        &env_info,
        &p,
        &cache_dir,
        &user_config_path,
        Some(RERUN_CHAIN_ID),
    )
    .args(["run", "--rerun", rerun_archive_path.as_str()])
    .unchecked(true)
    .output();
    assert_eq!(
        chain_rerun_output.exit_status.code(),
        Some(NextestExitCode::TEST_RUN_FAILED),
        "rerun from rerun archive should fail: {chain_rerun_output}"
    );
    check_rerun_output(
        &chain_rerun_output.stderr,
        RunProperties::ALLOW_SKIPPED_NAMES_IN_OUTPUT,
    );

    // Verify the chain rerun's rerun-info.json.
    let chain_rerun_info = read_rerun_info(&runs_dir, RERUN_CHAIN_ID)
        .expect("chain rerun should have rerun-info.json");
    assert_eq!(
        chain_rerun_info["parent-run-id"].as_str(),
        Some(RERUN_FROM_ARCHIVE_ID),
        "chain rerun parent should be the rerun (from the archive)"
    );
    assert_eq!(
        chain_rerun_info["root-info"]["run-id"].as_str(),
        Some(INITIAL_RUN_ID),
        "chain rerun root should still be the original run (chain preserved through archives)"
    );
    assert_eq!(
        chain_rerun_info["root-info"]["build-scope"], initial_build_scope,
        "chain rerun root-info should still carry the original run's build scope"
    );
}

fn read_runs_json_entry(runs_dir: &Utf8Path, run_id: &str) -> serde_json::Value {
    let mut list = read_runs_json(runs_dir);
    serde_json::Value::Object(runs_json_entry_mut(&mut list, run_id).clone())
}

// A rerun with no build scope arguments inherits the root run's `-p` scope; the
// fixture model checks that only that package's tests are considered.
#[test]
fn test_rerun_inherits_package_build_scope() {
    let env_info = set_env_vars_for_test();
    let p = TempProject::new(&env_info).unwrap();
    let cache_dir = create_cache_dir(&p);
    let (_user_config_dir, user_config_path) = create_record_user_config();

    const INITIAL_RUN_ID: &str = "98000001-0000-0000-0000-000000000001";
    const RERUN_ID: &str = "98000002-0000-0000-0000-000000000002";
    const RERUN2_ID: &str = "98000003-0000-0000-0000-000000000003";
    const PROVIDED_SCOPE_RERUN_ID: &str = "98000004-0000-0000-0000-000000000004";

    let initial_output = cli_with_recording(
        &env_info,
        &p,
        &cache_dir,
        &user_config_path,
        Some(INITIAL_RUN_ID),
    )
    .args(["run", "-p", "cdylib-example"])
    .output();
    check_run_output(
        &initial_output.stderr,
        RunProperties::CDYLIB_EXAMPLE_PACKAGE_FILTER,
    );

    // In this rerun chain, every run is built with Cargo, so build-scope.json
    // and the root info both say `cargo`.
    let package_scope = serde_json::json!({
        "build-kind": "cargo",
        "scope": { "packages": { "specs": ["cdylib-example"] } },
    });
    let runs_dir = find_runs_dir(&cache_dir).expect("runs directory should exist");

    // With the default scope, the rerun would also build other packages. Those
    // packages' tests will then be run (and some of them fail).
    let rerun_output =
        cli_with_recording(&env_info, &p, &cache_dir, &user_config_path, Some(RERUN_ID))
            .args(["run", "--rerun", INITIAL_RUN_ID])
            .output();
    assert!(
        rerun_output
            .stderr_as_str()
            .contains("rerun: inheriting build scope from original run: --package=cdylib-example"),
        "rerun should log the inherited build scope: {rerun_output}"
    );
    check_rerun_output(
        &rerun_output.stderr,
        RunProperties::CDYLIB_EXAMPLE_PACKAGE_FILTER | RunProperties::ALLOW_SKIPPED_NAMES_IN_OUTPUT,
    );

    let rerun_info =
        read_rerun_info(&runs_dir, RERUN_ID).expect("rerun should have rerun-info.json");
    assert_eq!(
        rerun_info["root-info"]["build-scope"], package_scope,
        "root-info should carry the root run's build scope"
    );
    assert_eq!(
        read_build_scope(&runs_dir, RERUN_ID),
        package_scope,
        "the rerun's own build-scope.json should record the scope it was built with, inherited from the root"
    );
    // Removing the middle rerun's build-scope.json shows that a rerun of a
    // rerun never reads it. The root scope comes from the parent's
    // rerun-info.json.
    remove_store_zip_entry(&runs_dir, RERUN_ID, BUILD_SCOPE_JSON_PATH);

    // A rerun of the rerun takes the scope from the parent's root-info.
    let rerun2_output = cli_with_recording(
        &env_info,
        &p,
        &cache_dir,
        &user_config_path,
        Some(RERUN2_ID),
    )
    .args(["run", "--rerun", RERUN_ID])
    .output();
    assert!(
        rerun2_output
            .stderr_as_str()
            .contains("rerun: inheriting build scope from original run: --package=cdylib-example"),
        "second rerun should log the inherited build scope: {rerun2_output}"
    );
    check_rerun_output(
        &rerun2_output.stderr,
        RunProperties::CDYLIB_EXAMPLE_PACKAGE_FILTER | RunProperties::ALLOW_SKIPPED_NAMES_IN_OUTPUT,
    );

    let rerun2_info =
        read_rerun_info(&runs_dir, RERUN2_ID).expect("second rerun should have rerun-info.json");
    assert_eq!(
        rerun2_info["root-info"]["run-id"].as_str(),
        Some(INITIAL_RUN_ID),
        "second rerun's root should still be the initial run"
    );
    assert_eq!(
        rerun2_info["root-info"]["build-scope"], package_scope,
        "second rerun's root-info should still carry the root run's build scope"
    );

    // A sibling rerun of the root given explicit build scope arguments uses
    // them instead of the root run's scope, but the root build scope stays the
    // same. In this example, cdylib-link's test wasn't seen in the initial run,
    // so it is treated as outstanding and is run.
    let provided_scope_output = cli_with_recording(
        &env_info,
        &p,
        &cache_dir,
        &user_config_path,
        Some(PROVIDED_SCOPE_RERUN_ID),
    )
    .args(["run", "--rerun", INITIAL_RUN_ID, "-p", "cdylib-link"])
    .output();
    assert!(
        provided_scope_output
            .stderr_as_str()
            .contains("rerun: using provided build scope, not inheriting from original run"),
        "rerun should log that it uses the provided build scope: {provided_scope_output}"
    );
    check_rerun_expanded_output(
        &provided_scope_output.stderr,
        &["tests::test_multiply_two_cdylib"],
        &["test_multiply_two"],
        RunProperties::ALLOW_SKIPPED_NAMES_IN_OUTPUT,
    );

    let provided_scope_info = read_rerun_info(&runs_dir, PROVIDED_SCOPE_RERUN_ID)
        .expect("rerun with a provided scope should have rerun-info.json");
    assert_eq!(
        provided_scope_info["root-info"]["build-scope"], package_scope,
        "root-info should keep the root run's build scope"
    );
    assert_eq!(
        read_build_scope(&runs_dir, PROVIDED_SCOPE_RERUN_ID),
        serde_json::json!({
            "build-kind": "cargo",
            "scope": { "packages": { "specs": ["cdylib-link"] } },
        }),
        "the rerun's own build-scope.json should record the provided build scope"
    );
}

/// Test that a 3.x root run whose `meta/build-scope.json` is missing or
/// malformed causes the rerun to fail -- but that other things like listing and
/// replay still work for that run.
#[test]
fn test_rerun_missing_build_scope() {
    let env_info = set_env_vars_for_test();
    let p = TempProject::new(&env_info).unwrap();
    let cache_dir = create_cache_dir(&p);
    let temp_root = p.temp_root();
    let (_user_config_dir, user_config_path) = create_record_user_config();

    const RUN_ID: &str = "98300001-0000-0000-0000-000000000001";
    const MALFORMED_RUN_ID: &str = "98300002-0000-0000-0000-000000000002";

    for run_id in [RUN_ID, MALFORMED_RUN_ID] {
        let recording =
            cli_with_recording(&env_info, &p, &cache_dir, &user_config_path, Some(run_id))
                .args(["run", "-E", "test(=test_success)"])
                .output();
        assert!(
            recording.exit_status.success(),
            "recording {run_id} should succeed: {recording}"
        );
    }

    let runs_dir = find_runs_dir(&cache_dir).expect("runs directory should exist");
    remove_store_zip_entry(&runs_dir, RUN_ID, BUILD_SCOPE_JSON_PATH);
    replace_store_zip_entry(
        &runs_dir,
        MALFORMED_RUN_ID,
        BUILD_SCOPE_JSON_PATH,
        br#"{"build-kind": "cargo", "scope": {"packages": 1}}"#,
    );

    // None of these read build-scope.json, so they still work.
    let unaffected_commands: [&[&str]; 4] = [
        &["store", "list"],
        &["store", "prune", "--dry-run"],
        &["store", "info", RUN_ID],
        &["replay", "-R", RUN_ID],
    ];
    for args in unaffected_commands {
        let output = cli_with_recording(&env_info, &p, &cache_dir, &user_config_path, None)
            .args(args.iter().copied())
            .output();
        assert!(
            output.exit_status.success(),
            "{args:?} should succeed despite the missing build scope: {output}"
        );
    }

    let archive_path = temp_root.join("missing-build-scope.zip");
    let export_output = cli_with_recording(&env_info, &p, &cache_dir, &user_config_path, None)
        .args([
            "store",
            "export",
            RUN_ID,
            "--archive-file",
            archive_path.as_str(),
        ])
        .output();
    assert!(
        export_output.exit_status.success(),
        "export of a run without build-scope.json should succeed: {export_output}"
    );

    let rerun = |label: &str, args: &[&str]| {
        let rerun_output = cli_with_recording(&env_info, &p, &cache_dir, &user_config_path, None)
            .args(args.iter().copied())
            .unchecked(true)
            .output();
        assert_eq!(
            rerun_output.exit_status.code(),
            Some(NextestExitCode::SETUP_ERROR),
            "{label}: rerun of a run without a readable build scope should fail with \
             SETUP_ERROR: {rerun_output}"
        );
        rerun_output
    };

    let inherited_output = rerun("inherited", &["run", "--rerun", RUN_ID]);
    insta::assert_snapshot!(
        "rerun_error_missing_build_scope__inherited",
        redact_dynamic_fields(&inherited_output.stderr_as_str(), temp_root)
    );

    // Even if an explicit build scope is passed in, the rerun is rejected,
    // since the rerun records the chain's root scope for later reruns.
    let explicit_scope_output = rerun(
        "explicit_scope",
        &["run", "--rerun", RUN_ID, "-p", "cdylib-example"],
    );
    assert_eq!(
        redact_dynamic_fields(&explicit_scope_output.stderr_as_str(), temp_root),
        redact_dynamic_fields(&inherited_output.stderr_as_str(), temp_root),
        "a rerun with an explicit scope should fail the same way as one that inherits"
    );

    let cases: [(&str, &[&str]); 2] = [
        ("portable", &["run", "--rerun", archive_path.as_str()]),
        ("malformed", &["run", "--rerun", MALFORMED_RUN_ID]),
    ];
    for (label, args) in cases {
        let rerun_output = rerun(label, args);
        insta::assert_snapshot!(
            format!("rerun_error_missing_build_scope__{label}"),
            redact_dynamic_fields(&rerun_output.stderr_as_str(), temp_root)
        );
    }
}

// --- Experimental feature gating tests ---

/// Rerun requires experimental feature.
///
/// Coverage: Using -R/--rerun without the record experimental feature enabled
/// should produce an error.
#[test]
fn test_rerun_requires_experimental_feature() {
    let env_info = set_env_vars_for_test();
    let p = TempProject::new(&env_info).unwrap();
    let temp_root = p.temp_root();

    // Run with --rerun without enabling the experimental feature.
    // Note: We don't pass --user-config-file, so the default config is used
    // which does not have the experimental feature enabled.
    let output = cli_for_project(&env_info, &p)
        .args(["run", "--rerun", "latest"])
        .unchecked(true)
        .output();

    assert_eq!(
        output.exit_status.code(),
        Some(NextestExitCode::EXPERIMENTAL_FEATURE_NOT_ENABLED),
        "--rerun without experimental feature should fail: {output}"
    );

    // Verify the error message mentions the experimental feature.
    let stderr = output.stderr_as_str();
    assert!(
        stderr.contains("experimental feature"),
        "error should mention experimental feature: {stderr}"
    );
    assert!(
        stderr.contains("NEXTEST_EXPERIMENTAL_RECORD"),
        "error should mention the environment variable: {stderr}"
    );
    insta::assert_snapshot!(
        "error_rerun_experimental_not_enabled",
        redact_dynamic_fields(&stderr, temp_root)
    );
}

/// Replay requires experimental feature.
///
/// Coverage: Using `cargo nextest replay` without the record experimental
/// feature enabled should produce an error.
#[test]
fn test_replay_requires_experimental_feature() {
    let env_info = set_env_vars_for_test();
    let p = TempProject::new(&env_info).unwrap();
    let temp_root = p.temp_root();

    // Run replay without enabling the experimental feature.
    // Note: We don't pass --user-config-file, so the default config is used
    // which does not have the experimental feature enabled.
    let output = cli_for_project(&env_info, &p)
        .args(["replay"])
        .unchecked(true)
        .output();

    assert_eq!(
        output.exit_status.code(),
        Some(NextestExitCode::EXPERIMENTAL_FEATURE_NOT_ENABLED),
        "replay without experimental feature should fail: {output}"
    );

    // Verify the error message mentions the experimental feature.
    let stderr = output.stderr_as_str();
    assert!(
        stderr.contains("experimental feature"),
        "error should mention experimental feature: {stderr}"
    );
    assert!(
        stderr.contains("NEXTEST_EXPERIMENTAL_RECORD"),
        "error should mention the environment variable: {stderr}"
    );
    insta::assert_snapshot!(
        "error_replay_experimental_not_enabled",
        redact_dynamic_fields(&stderr, temp_root)
    );
}

/// Replay of a run recorded with `--no-capture` shows "(output not captured)".
///
/// Coverage: When output was not captured during recording, replay shows a
/// helpful message rather than blank lines.
#[test]
fn test_replay_output_not_captured() {
    let env_info = set_env_vars_for_test();
    let p = TempProject::new(&env_info).unwrap();
    let temp_root = p.temp_root();
    let cache_dir = create_cache_dir(&p);
    let (_user_config_dir, user_config_path) = create_record_user_config();

    const RUN_ID: &str = "50000001-0000-0000-0000-000000000001";

    // Record a run with --no-capture, so output is not captured.
    // Use a failing test so we have output to display.
    let recording = cli_with_recording(&env_info, &p, &cache_dir, &user_config_path, Some(RUN_ID))
        .args(["run", "--no-capture", "-E", "test(=test_failure_assert)"])
        .unchecked(true)
        .output();
    assert_eq!(
        recording.exit_status.code(),
        Some(NextestExitCode::TEST_RUN_FAILED),
        "recording with failing test should fail: {recording}"
    );

    // Replay the run with failure output displayed.
    let replay_output = cli_with_recording(&env_info, &p, &cache_dir, &user_config_path, None)
        .args([
            "replay",
            "--run-id",
            RUN_ID,
            "--failure-output",
            "immediate",
        ])
        .output();
    assert!(
        replay_output.exit_status.success(),
        "replay should succeed: {replay_output}"
    );

    // Snapshot the replay output to verify the "not captured" message.
    let stdout = replay_output.stdout_as_str();
    insta::assert_snapshot!(
        "replay_output_not_captured",
        redact_dynamic_fields(&stdout, temp_root)
    );
}
