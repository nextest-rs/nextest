// Copyright (c) The nextest Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! A shim for Cargo used to simulate metadata failures in integration tests.

use std::{
    env, fs,
    process::{Command, ExitCode},
};

const METADATA_MODE_ENV: &str = "__NEXTEST_CARGO_SHIM_METADATA_MODE";
const REAL_CARGO_ENV: &str = "__NEXTEST_CARGO_SHIM_CARGO";
const REMOVE_MANIFEST_ENV: &str = "__NEXTEST_CARGO_SHIM_REMOVE_MANIFEST";

fn main() -> ExitCode {
    let args = env::args().skip(1).collect::<Vec<_>>();
    let mode = env::var(METADATA_MODE_ENV).expect("metadata mode should be set");
    let real_cargo = env::var(REAL_CARGO_ENV).expect("real Cargo path should be set");

    let status = Command::new(real_cargo)
        .args(&args)
        .status()
        .expect("real Cargo should execute");
    assert!(status.success(), "real Cargo failed: {status}");

    if mode == "invalid-json" {
        println!("this is not valid Cargo metadata JSON");
    } else {
        assert_eq!(mode, "remove-manifest-after-metadata");
        let manifest = env::var(REMOVE_MANIFEST_ENV).expect("manifest path should be set");
        fs::remove_file(manifest).expect("manifest should be removed");
    }

    ExitCode::SUCCESS
}
