// Copyright (c) The nextest Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Integration tests for lazy Cargo metadata and workspace resolution.

use camino::Utf8PathBuf;
use camino_tempfile::Utf8TempDir;
use integration_tests::{
    env::{TestEnvInfo, set_env_vars_for_test},
    nextest_cli::{CargoNextestCli, CargoNextestOutput, cargo_bin},
};
use nextest_metadata::{BinaryListSummary, NextestExitCode};
use std::{collections::BTreeSet, fs, process::Command};

struct MinimalWorkspace {
    temp_dir: Utf8TempDir,
    root: Utf8PathBuf,
    manifest_path: Utf8PathBuf,
}

impl MinimalWorkspace {
    fn new() -> Self {
        let temp_dir = Utf8TempDir::new().expect("temporary directory should be created");
        let root = temp_dir.path().join("workspace");
        let manifest_path = root.join("Cargo.toml");
        fs::create_dir_all(&root).expect("workspace directory should be created");
        fs::write(
            &manifest_path,
            "[workspace]\n\
             members = [\"alpha\", \"beta\", \"gamma\"]\n\
             default-members = [\"alpha\", \"beta\"]\n\
             resolver = \"2\"\n",
        )
        .expect("workspace manifest should be written");

        for name in ["alpha", "beta", "gamma"] {
            let package_root = root.join(name);
            fs::create_dir_all(package_root.join("src"))
                .expect("package source directory should be created");
            fs::write(
                package_root.join("Cargo.toml"),
                format!(
                    "[package]\n\
                     name = \"{name}\"\n\
                     version = \"0.1.0\"\n\
                     edition = \"2021\"\n"
                ),
            )
            .expect("package manifest should be written");
            fs::write(
                package_root.join("src/lib.rs"),
                format!("#[test]\nfn {name}_test() {{\n    assert_eq!(2 + 2, 4);\n}}\n"),
            )
            .expect("package source should be written");
        }

        Self {
            temp_dir,
            root,
            manifest_path,
        }
    }

    fn cargo_metadata_path(&self) -> Utf8PathBuf {
        self.temp_dir.path().join("cargo-metadata.json")
    }

    fn binaries_metadata_path(&self) -> Utf8PathBuf {
        self.temp_dir.path().join("binaries-metadata.json")
    }
}

fn save_cargo_metadata(workspace: &MinimalWorkspace) -> Utf8PathBuf {
    let output = Command::new(cargo_bin())
        .args(["metadata", "--format-version=1", "--no-deps"])
        .arg(format!(
            "--manifest-path={}",
            workspace.manifest_path.as_str()
        ))
        .output()
        .expect("cargo metadata should run");
    assert!(
        output.status.success(),
        "cargo metadata failed\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr),
    );

    let path = workspace.cargo_metadata_path();
    fs::write(&path, &output.stdout).expect("cargo metadata should be written");
    path
}

fn save_binaries_metadata(env_info: &TestEnvInfo, workspace: &MinimalWorkspace) -> Utf8PathBuf {
    let output = CargoNextestCli::for_test(env_info)
        .args([
            "--manifest-path",
            workspace.manifest_path.as_str(),
            "list",
            "--workspace",
            "--all-targets",
            "--message-format",
            "json",
            "--list-type",
            "binaries-only",
        ])
        .current_dir(&workspace.root)
        .output();
    assert_eq!(
        output.exit_status.code(),
        Some(NextestExitCode::OK),
        "{output}"
    );

    let path = workspace.binaries_metadata_path();
    fs::write(&path, &output.stdout).expect("binaries metadata should be written");
    path
}

fn assert_root_manifest_error(output: &CargoNextestOutput) {
    assert_eq!(
        output.exit_status.code(),
        Some(NextestExitCode::SETUP_ERROR),
        "{output}"
    );
    assert!(
        output.stdout.is_empty(),
        "no list should be written: {output}"
    );
    assert!(
        output
            .stderr_as_str()
            .contains("workspace root manifest at"),
        "{output}"
    );
}

/// Cargo metadata with multiple default members anchors a fresh build at the
/// workspace root instead of at a single package.
#[test]
fn test_cargo_metadata_multiple_default_members() {
    let env_info = set_env_vars_for_test();
    let workspace = MinimalWorkspace::new();
    let metadata_path = save_cargo_metadata(&workspace);

    // Run from a non-default member so that the build scope must come from the
    // metadata's default members, not from the current directory.
    let output = CargoNextestCli::for_test(&env_info)
        .current_dir(workspace.root.join("gamma"))
        .args([
            "list",
            "--cargo-metadata",
            metadata_path.as_str(),
            "--list-type",
            "binaries-only",
            "--message-format",
            "json",
        ])
        .output();

    assert_eq!(
        output.exit_status.code(),
        Some(NextestExitCode::OK),
        "{output}"
    );
    let list: BinaryListSummary =
        serde_json::from_slice(&output.stdout).expect("binaries-only output should be JSON");
    let packages = list
        .rust_binaries
        .values()
        .map(|binary| binary.binary_id.components().package_name.to_owned())
        .collect::<BTreeSet<_>>();
    assert_eq!(
        packages,
        BTreeSet::from(["alpha".to_owned(), "beta".to_owned()]),
        "default members should define the build scope"
    );
}

/// Invalid JSON from `cargo metadata` is reported as a metadata parse error.
#[test]
fn test_cargo_metadata_parse_error() {
    let env_info = set_env_vars_for_test();
    let workspace = MinimalWorkspace::new();
    let real_cargo = cargo_bin();

    let output = CargoNextestCli::for_test(&env_info)
        .args([
            "--manifest-path",
            workspace.manifest_path.as_str(),
            "list",
            "--list-type",
            "binaries-only",
            "--message-format",
            "json",
        ])
        .env("CARGO", &env_info.cargo_shim_bin)
        .env("__NEXTEST_CARGO_SHIM_CARGO", real_cargo.as_str())
        .env("__NEXTEST_CARGO_SHIM_METADATA_MODE", "invalid-json")
        .unchecked(true)
        .output();

    assert_eq!(
        output.exit_status.code(),
        Some(NextestExitCode::SETUP_ERROR),
        "{output}"
    );
    assert!(
        output.stdout.is_empty(),
        "no list should be written: {output}"
    );
    assert!(
        output
            .stderr_as_str()
            .contains("error parsing Cargo metadata"),
        "{output}"
    );
}

/// A missing root manifest on a fresh build reports the normal-build error
/// without a build-reuse hint.
#[test]
fn test_root_manifest_not_found_normal() {
    let env_info = set_env_vars_for_test();
    let workspace = MinimalWorkspace::new();
    let real_cargo = cargo_bin();

    let output = CargoNextestCli::for_test(&env_info)
        .args([
            "--manifest-path",
            workspace.manifest_path.as_str(),
            "list",
            "--list-type",
            "binaries-only",
            "--message-format",
            "json",
        ])
        .env("CARGO", &env_info.cargo_shim_bin)
        .env("__NEXTEST_CARGO_SHIM_CARGO", real_cargo.as_str())
        .env(
            "__NEXTEST_CARGO_SHIM_METADATA_MODE",
            "remove-manifest-after-metadata",
        )
        .env(
            "__NEXTEST_CARGO_SHIM_REMOVE_MANIFEST",
            workspace.manifest_path.as_str(),
        )
        .unchecked(true)
        .output();

    assert_root_manifest_error(&output);
    let stderr = output.stderr_as_str();
    assert!(
        stderr.contains(workspace.manifest_path.as_str()),
        "{output}"
    );
    assert!(
        !stderr.contains("(hint:"),
        "normal builds should not include a reuse hint: {output}"
    );
}

/// A missing root manifest with reused cargo metadata reports the reuse hint.
#[test]
fn test_root_manifest_not_found_reuse() {
    let env_info = set_env_vars_for_test();
    let workspace = MinimalWorkspace::new();
    let metadata_path = save_cargo_metadata(&workspace);
    fs::remove_file(&workspace.manifest_path).expect("manifest should be removed");

    let output = CargoNextestCli::for_test(&env_info)
        .args([
            "list",
            "--cargo-metadata",
            metadata_path.as_str(),
            "--list-type",
            "binaries-only",
            "--message-format",
            "json",
        ])
        .unchecked(true)
        .output();

    assert_root_manifest_error(&output);
    assert!(
        output.stderr_as_str().contains(
            "ensure that project source is available for reused build, using --workspace-remap if necessary"
        ),
        "{output}"
    );
}

/// A missing root manifest with an explicit workspace remap reports that remap
/// path in the error hint.
#[test]
fn test_root_manifest_not_found_workspace_remap() {
    let env_info = set_env_vars_for_test();
    let workspace = MinimalWorkspace::new();
    let metadata_path = save_cargo_metadata(&workspace);
    let binaries_metadata_path = save_binaries_metadata(&env_info, &workspace);
    let remap_dir = Utf8TempDir::new().expect("remap directory should be created");

    let output = CargoNextestCli::for_test(&env_info)
        .args([
            "list",
            "--cargo-metadata",
            metadata_path.as_str(),
            "--binaries-metadata",
            binaries_metadata_path.as_str(),
            "--workspace-remap",
            remap_dir.path().as_str(),
            "--list-type",
            "binaries-only",
            "--message-format",
            "json",
        ])
        .unchecked(true)
        .output();

    assert_root_manifest_error(&output);
    assert!(
        output.stderr_as_str().contains(&format!(
            "ensure that project source is available at {}",
            remap_dir.path()
        )),
        "{output}"
    );
}
