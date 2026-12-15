// Copyright (c) The nextest Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! [USDT](usdt) probes for nextest.
//!
//! This module acts as documentation for USDT (Userland Statically Defined
//! Tracing) probes defined by nextest.
//!
//! USDT probes are supported:
//!
//! * On x86_64: Linux, via [bpftrace](https://bpftrace.org/)
//! * On aarch64: macOS, via [DTrace](https://dtrace.org/)
//! * On x86_64 and aarch64: illumos and other Solaris derivatives, and FreeBSD, via [DTrace](https://dtrace.org/)
//!
//! The probes and their contents are not part of nextest's stability guarantees.
//!
//! For more information and examples, see the [nextest documentation](https://nexte.st/docs/integrations/usdt).

use nextest_metadata::{RustBinaryId, TestCaseName};
use quick_junit::ReportUuid;
use serde::{Serialize, Serializer};

/// `cfg` expression for `usdt`.
///
/// This must match the target-specific usdt dependency in
/// `nextest-runner/Cargo.toml`.
///
/// The `usdt` crate crashes on aarch64 Linux and fails to compile on x86_64
/// macOS, so those are left out.
macro_rules! cfg_usdt {
    (enabled { $($enabled:tt)* } disabled { $($disabled:tt)* }) => {
        cfg_if::cfg_if! {
            if #[cfg(all(
                feature = "usdt",
                any(
                    all(
                        target_arch = "x86_64",
                        any(target_os = "linux", target_os = "freebsd", target_os = "illumos")
                    ),
                    all(
                        target_arch = "aarch64",
                        any(target_os = "macos", target_os = "freebsd", target_os = "illumos")
                    )
                )
            ))] {
                $($enabled)*
            } else {
                $($disabled)*
            }
        }
    };
}

/// Definition macro for USDT probes.
///
/// Due to a defect in the `usdt` crate, for now we capture argument types as
/// `ident` rather than `ty`. As a result, argument types must be single names
/// such as `String` or `u32`, and `&str` can't be used.
///
/// TODO: Submit a patch to `usdt` to fix this.
macro_rules! define_usdt_probes {
    (
        provider: $provider:tt;
        $(
            $probe:ident($data:ident) {
                description: $description:literal,
                args: { $($arg:ident: $arg_ty:ident),* $(,)? } $(,)?
            }
        )*
    ) => {
        cfg_usdt! {
            enabled {
                #[usdt::provider(provider = $provider)]
                mod usdt_probes {
                    use crate::usdt::*;

                    $(
                        pub fn $probe(data: &$data, $($arg: $arg_ty),*) {}
                    )*
                }

                $(
                    impl $data {
                        pub(crate) fn fire<F: FnOnce() -> Self>(make: F) {
                            usdt_probes::$probe!(|| {
                                let data = make();
                                $(
                                    let $arg = ToProbeArg::to_probe_arg(&data.$arg);
                                )*
                                (data, $($arg),*)
                            })
                        }
                    }
                )*
            }
            disabled {
                $(
                    impl $data {
                        pub(crate) fn fire<F: FnOnce() -> Self>(_make: F) {}
                    }
                )*
            }
        }

        // This checks each arg name against its data struct on every build,
        // including builds where the provider above isn't compiled.
        $(
            const _: fn(&$data) = |data| {
                $(
                    let _ = ToProbeArg::to_probe_arg(&data.$arg);
                )*
            };
        )*

        /// The name of nextest's USDT provider.
        pub const PROVIDER: &str = $provider;

        /// The list of USDT probes defined by this version of nextest.
        pub static PROBES: &[UsdtProbeInfo] = &[
            $(
                UsdtProbeInfo {
                    rust_name: stringify!($probe),
                    description: $description,
                    data_type: stringify!($data),
                    args: &[
                        UsdtProbeArg {
                            name: "data",
                            kind: UsdtArgKind::Json,
                        },
                        $(
                            UsdtProbeArg {
                                name: stringify!($arg),
                                kind: <$arg_ty as UsdtArgType>::KIND,
                            },
                        )*
                    ],
                },
            )*
        ];
    };
}

define_usdt_probes! {
    provider: "nextest";

    test__attempt__start(UsdtTestAttemptStart) {
        description: "Fires when a test attempt starts, after its process has been spawned.",
        args: {
            attempt_id: String,
            binary_id: String,
            test_name: String,
            pid: u32,
        },
    }

    test__attempt__done(UsdtTestAttemptDone) {
        description: "Fires when a test attempt finishes.",
        args: {
            attempt_id: String,
            binary_id: String,
            test_name: String,
            result: String,
            duration_nanos: u64,
        },
    }

    test__attempt__slow(UsdtTestAttemptSlow) {
        description: "Fires each time a running test attempt passes another slow-timeout period.",
        args: {
            attempt_id: String,
            binary_id: String,
            test_name: String,
            elapsed_nanos: u64,
        },
    }

    setup__script__start(UsdtSetupScriptStart) {
        description: "Fires when a setup script starts, after its process has been spawned.",
        args: {
            id: String,
            script_id: String,
            pid: u32,
        },
    }

    setup__script__slow(UsdtSetupScriptSlow) {
        description: "Fires each time a running setup script passes another slow-timeout period.",
        args: {
            id: String,
            script_id: String,
            elapsed_nanos: u64,
        },
    }

    setup__script__done(UsdtSetupScriptDone) {
        description: "Fires when a setup script finishes.",
        args: {
            id: String,
            script_id: String,
            result: String,
            duration_nanos: u64,
        },
    }

    run__start(UsdtRunStart) {
        description: "Fires when a test run starts.",
        args: {
            run_id: String,
        },
    }

    run__done(UsdtRunDone) {
        description: "Fires when a test run finishes.",
        args: {
            run_id: String,
        },
    }

    stress__sub__run__start(UsdtStressSubRunStart) {
        description: "Fires when one sub-run of a stress test run starts.",
        args: {
            stress_sub_run_id: String,
            stress_current: u32,
        },
    }

    stress__sub__run__done(UsdtStressSubRunDone) {
        description: "Fires when one sub-run of a stress test run finishes.",
        args: {
            stress_sub_run_id: String,
            stress_current: u32,
        },
    }
}

cfg_usdt! {
    enabled {
        /// Registers USDT probes on supported platforms.
        pub fn register_probes() -> UsdtStatus {
            use crate::errors::DisplayErrorChain;

            match usdt::register_probes() {
                Ok(()) => UsdtStatus::Enabled,
                Err(error) => UsdtStatus::RegistrationFailed {
                    error: DisplayErrorChain::new(error).to_string(),
                },
            }
        }
    }
    disabled {
        /// No-op for unsupported platforms or when usdt feature is disabled.
        pub fn register_probes() -> UsdtStatus {
            if cfg!(feature = "usdt") {
                UsdtStatus::PlatformUnsupported
            } else {
                UsdtStatus::FeatureDisabled
            }
        }
    }
}

/// Fires a USDT probe on supported platforms.
macro_rules! fire_usdt {
    ($data:ident { $($fields:tt)* }) => {
        $crate::usdt::$data::fire(|| $crate::usdt::$data { $($fields)* })
    };
}
pub(crate) use fire_usdt;

/// The return value of [`register_probes`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum UsdtStatus {
    /// The USDT probes are compiled in and registered.
    Enabled,

    /// The probes are compiled in, but registering them with the system failed.
    RegistrationFailed {
        /// The registration error and its causes, formatted for display.
        error: String,
    },

    /// This build was compiled without the `usdt` feature.
    FeatureDisabled,

    /// The `usdt` feature is on, but the `usdt` crate doesn't support this
    /// platform.
    PlatformUnsupported,
}

/// Describes one of nextest's USDT probes.
#[derive(Clone, Copy, Debug)]
pub struct UsdtProbeInfo {
    rust_name: &'static str,
    description: &'static str,
    data_type: &'static str,
    args: &'static [UsdtProbeArg],
}

impl UsdtProbeInfo {
    /// Returns the name of the probe.
    pub fn name(&self) -> String {
        // The `usdt` crate turns each double underscore in the Rust name into a
        // hyphen, so `test__attempt__start` becomes `test-attempt-start`.
        self.rust_name.replace("__", "-")
    }

    /// Returns a one-sentence description of when the probe fires.
    pub fn description(&self) -> &'static str {
        self.description
    }

    /// Returns the name of the struct that is JSON-encoded into `arg0`.
    pub fn data_type(&self) -> &'static str {
        self.data_type
    }

    /// Returns the probe's arguments in order.
    ///
    /// The first entry is `arg0`, the JSON-encoded data struct.
    pub fn args(&self) -> &'static [UsdtProbeArg] {
        self.args
    }
}

/// Describes one argument of a USDT probe.
#[derive(Clone, Copy, Debug)]
pub struct UsdtProbeArg {
    name: &'static str,
    kind: UsdtArgKind,
}

impl UsdtProbeArg {
    /// The name of the argument.
    ///
    /// This is also the name of the field it's copied from in the `arg0`
    /// struct.
    pub fn name(&self) -> &'static str {
        self.name
    }

    /// Returns the kind of argument this is.
    pub fn kind(&self) -> UsdtArgKind {
        self.kind
    }
}

/// How a USDT probe argument is passed to the tracer.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum UsdtArgKind {
    /// As a NUL-terminated string.
    String,

    /// As an unsigned 32-bit integer.
    U32,

    /// As an unsigned 64-bit integer.
    U64,

    /// As a NUL-terminated string holding a JSON object of the form `{"ok":
    /// <value>}` (or `{"err": "..."}` for a serialization error).
    Json,
}

impl UsdtArgKind {
    /// Returns the name shown in `cargo nextest self usdt-probes` output.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::String => "string",
            Self::U32 => "u32",
            Self::U64 => "u64",
            Self::Json => "json",
        }
    }
}

impl Serialize for UsdtArgKind {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(self.as_str())
    }
}

/// Maps each type used in a probe signature to how usdt passes it to the tracer.
trait UsdtArgType {
    const KIND: UsdtArgKind;
}

impl UsdtArgType for String {
    const KIND: UsdtArgKind = UsdtArgKind::String;
}

impl UsdtArgType for u32 {
    const KIND: UsdtArgKind = UsdtArgKind::U32;
}

impl UsdtArgType for u64 {
    const KIND: UsdtArgKind = UsdtArgKind::U64;
}

/// Copies a field out of the arg0 struct so it can also be passed in as its own
/// argument.
///
/// The probe closure has to return owned values, since it also returns the
/// struct itself.
trait ToProbeArg {
    type Arg;

    fn to_probe_arg(&self) -> Self::Arg;
}

impl ToProbeArg for String {
    type Arg = String;

    fn to_probe_arg(&self) -> String {
        self.clone()
    }
}

impl ToProbeArg for RustBinaryId {
    type Arg = String;

    fn to_probe_arg(&self) -> String {
        self.as_str().to_owned()
    }
}

impl ToProbeArg for TestCaseName {
    type Arg = TestCaseName;

    fn to_probe_arg(&self) -> TestCaseName {
        self.clone()
    }
}

impl ToProbeArg for &'static str {
    type Arg = &'static str;

    fn to_probe_arg(&self) -> &'static str {
        self
    }
}

impl ToProbeArg for u32 {
    type Arg = u32;

    fn to_probe_arg(&self) -> u32 {
        *self
    }
}

impl ToProbeArg for u64 {
    type Arg = u64;

    fn to_probe_arg(&self) -> u64 {
        *self
    }
}

impl ToProbeArg for ReportUuid {
    type Arg = String;

    fn to_probe_arg(&self) -> String {
        self.to_string()
    }
}

/// Data associated with the `test-attempt-start` probe.
///
/// This data is JSON-encoded as `arg0`.
#[derive(Clone, Debug, Serialize)]
pub struct UsdtTestAttemptStart {
    /// A unique identifier for this test attempt, comprised of the run ID, the
    /// binary ID, the test name, the attempt number, and the stress index.
    ///
    /// Also available as `arg1`.
    pub attempt_id: String,

    /// The nextest run ID, unique for each run.
    pub run_id: ReportUuid,

    /// The binary ID.
    ///
    /// Also available as `arg2`.
    pub binary_id: RustBinaryId,

    /// The name of the test.
    ///
    /// Also available as `arg3`.
    pub test_name: TestCaseName,

    /// The process ID of the test.
    ///
    /// Also available as `arg4`.
    pub pid: u32,

    /// The program to run.
    pub program: String,

    /// The arguments to pass to the program.
    pub args: Vec<String>,

    /// The attempt number, starting at 1 and <= `total_attempts`.
    pub attempt: u32,

    /// The total number of attempts.
    pub total_attempts: u32,

    /// The 0-indexed stress run index, if running stress tests.
    pub stress_current: Option<u32>,

    /// The total number of stress runs, if available.
    pub stress_total: Option<u32>,

    /// The global slot number (0-indexed).
    pub global_slot: u64,

    /// The group slot number (0-indexed), if the test is in a custom test group.
    pub group_slot: Option<u64>,

    /// The test group name, if the test is in a custom test group.
    pub test_group: Option<String>,
}

/// Data associated with the `test-attempt-done` probe.
///
/// This data is JSON-encoded as `arg0`.
#[derive(Clone, Debug, Serialize)]
pub struct UsdtTestAttemptDone {
    /// A unique identifier for this test attempt, comprised of the run ID, the
    /// binary ID, the test name, the attempt number, and the stress index.
    ///
    /// Also available as `arg1`.
    pub attempt_id: String,

    /// The nextest run ID, unique for each run.
    pub run_id: ReportUuid,

    /// The binary ID.
    ///
    /// Also available as `arg2`.
    pub binary_id: RustBinaryId,

    /// The name of the test.
    ///
    /// Also available as `arg3`.
    pub test_name: TestCaseName,

    /// The attempt number, starting at 1 and <= `total_attempts`.
    pub attempt: u32,

    /// The total number of attempts.
    pub total_attempts: u32,

    /// The test result as a string (e.g., "pass", "fail", "timeout", "exec-fail").
    ///
    /// Also available as `arg4`.
    pub result: &'static str,

    /// The exit code of the test process, if available.
    pub exit_code: Option<i32>,

    /// The duration of the test in nanoseconds.
    ///
    /// Also available as `arg5`.
    pub duration_nanos: u64,

    /// Whether file descriptors were leaked.
    pub leaked: bool,

    /// Time taken for the standard output and standard error file descriptors
    /// to close, in nanoseconds. None if they didn't close (timed out).
    pub time_to_close_fds_nanos: Option<u64>,

    /// The 0-indexed stress run index, if running stress tests.
    pub stress_current: Option<u32>,

    /// The total number of stress runs, if available.
    pub stress_total: Option<u32>,

    /// The length of stdout in bytes, if captured.
    pub stdout_len: Option<u64>,

    /// The length of stderr in bytes, if captured.
    pub stderr_len: Option<u64>,
}

/// Data associated with the `test-attempt-slow` probe.
///
/// This data is JSON-encoded as `arg0`.
#[derive(Clone, Debug, Serialize)]
pub struct UsdtTestAttemptSlow {
    /// A unique identifier for this test attempt, comprised of the run ID, the
    /// binary ID, the test name, the attempt number, and the stress index.
    ///
    /// Also available as `arg1`.
    pub attempt_id: String,

    /// The nextest run ID, unique for each run.
    pub run_id: ReportUuid,

    /// The binary ID.
    ///
    /// Also available as `arg2`.
    pub binary_id: RustBinaryId,

    /// The name of the test.
    ///
    /// Also available as `arg3`.
    pub test_name: TestCaseName,

    /// The attempt number, starting at 1 and <= `total_attempts`.
    pub attempt: u32,

    /// The total number of attempts.
    pub total_attempts: u32,

    /// The time elapsed since the test started, in nanoseconds.
    ///
    /// Also available as `arg4`.
    pub elapsed_nanos: u64,

    /// Whether the test is about to be terminated due to timeout.
    pub will_terminate: bool,

    /// The 0-indexed stress run index, if running stress tests.
    pub stress_current: Option<u32>,

    /// The total number of stress runs, if available.
    pub stress_total: Option<u32>,
}

/// Data associated with the `setup-script-start` probe.
///
/// This data is JSON-encoded as `arg0`.
#[derive(Clone, Debug, Serialize)]
pub struct UsdtSetupScriptStart {
    /// A unique identifier for this script run, comprised of the run ID, the
    /// script ID, and the stress index if relevant.
    ///
    /// Also available as `arg1`.
    pub id: String,

    /// The nextest run ID, unique for each run.
    pub run_id: ReportUuid,

    /// The script ID.
    ///
    /// Also available as `arg2`.
    pub script_id: String,

    /// The process ID of the script.
    ///
    /// Also available as `arg3`.
    pub pid: u32,

    /// The program to run.
    pub program: String,

    /// The arguments to pass to the program.
    pub args: Vec<String>,

    /// The 0-indexed stress run index, if running stress tests.
    pub stress_current: Option<u32>,

    /// The total number of stress runs, if available.
    pub stress_total: Option<u32>,
}

/// Data associated with the `setup-script-slow` probe.
///
/// This data is JSON-encoded as `arg0`.
#[derive(Clone, Debug, Serialize)]
pub struct UsdtSetupScriptSlow {
    /// A unique identifier for this script run, comprised of the run ID, the
    /// script ID, and the stress index if relevant.
    ///
    /// Also available as `arg1`.
    pub id: String,

    /// The nextest run ID, unique for each run.
    pub run_id: ReportUuid,

    /// The script ID.
    ///
    /// Also available as `arg2`.
    pub script_id: String,

    /// The program to run.
    pub program: String,

    /// The arguments to pass to the program.
    pub args: Vec<String>,

    /// The time elapsed since the script started, in nanoseconds.
    ///
    /// Also available as `arg3`.
    pub elapsed_nanos: u64,

    /// Whether the script is about to be terminated due to timeout.
    pub will_terminate: bool,

    /// The 0-indexed stress run index, if running stress tests.
    pub stress_current: Option<u32>,

    /// The total number of stress runs, if available.
    pub stress_total: Option<u32>,
}

/// Data associated with the `setup-script-done` probe.
///
/// This data is JSON-encoded as `arg0`.
#[derive(Clone, Debug, Serialize)]
pub struct UsdtSetupScriptDone {
    /// A unique identifier for this script run, comprised of the run ID, the
    /// script ID, and the stress index if relevant.
    ///
    /// Also available as `arg1`.
    pub id: String,

    /// The nextest run ID, unique for each run.
    pub run_id: ReportUuid,

    /// The script ID.
    ///
    /// Also available as `arg2`.
    pub script_id: String,

    /// The program to run.
    pub program: String,

    /// The arguments to pass to the program.
    pub args: Vec<String>,

    /// The script result as a string (e.g., "pass", "fail", "timeout",
    /// "exec-fail").
    ///
    /// Also available as `arg3`.
    pub result: &'static str,

    /// The exit code of the script process, if available.
    pub exit_code: Option<i32>,

    /// The duration of the script execution in nanoseconds.
    ///
    /// Also available as `arg4`.
    pub duration_nanos: u64,

    /// The 0-indexed stress run index, if running stress tests.
    pub stress_current: Option<u32>,

    /// The total number of stress runs, if available.
    pub stress_total: Option<u32>,

    /// The length of stdout in bytes, if captured.
    pub stdout_len: Option<u64>,

    /// The length of stderr in bytes, if captured.
    pub stderr_len: Option<u64>,
}

/// Data associated with the `run-start` probe.
///
/// This data is JSON-encoded as `arg0`.
#[derive(Clone, Debug, Serialize)]
pub struct UsdtRunStart {
    /// The nextest run ID, unique for each run.
    ///
    /// Also available as `arg1`.
    pub run_id: ReportUuid,

    /// The profile name (e.g., "default", "ci").
    pub profile_name: String,

    /// Total number of tests in the test list.
    pub total_tests: usize,

    /// Number of tests after filtering.
    pub filter_count: usize,

    /// Number of test threads.
    pub test_threads: usize,

    /// If this is a count-based stress run with a finite number of runs, the
    /// number of stress runs.
    pub stress_count: Option<u32>,

    /// True if this is a count-based stress run with an infinite number of
    /// runs.
    pub stress_infinite: bool,

    /// If this is a duration-based stress run, how long we're going to run for.
    pub stress_duration_nanos: Option<u64>,
}

/// Data associated with the `run-done` probe.
///
/// This data is JSON-encoded as `arg0`.
#[derive(Clone, Debug, Serialize)]
pub struct UsdtRunDone {
    /// The nextest run ID, unique for each run.
    ///
    /// Also available as `arg1`.
    pub run_id: ReportUuid,

    /// The profile name (e.g., "default", "ci").
    pub profile_name: String,

    /// Total number of tests that were run.
    ///
    /// For stress runs, this consists of the last run's total test count.
    pub total_tests: usize,

    /// Number of tests that passed.
    ///
    /// For stress runs, this consists of the last run's passed test count.
    pub passed: usize,

    /// Number of tests that failed.
    ///
    /// For stress runs, this consists of the last run's failed test count.
    pub failed: usize,

    /// Number of tests that were skipped.
    ///
    /// For stress runs, this consists of the last run's skipped test count.
    pub skipped: usize,

    /// Total active duration of the run in nanoseconds, not including paused
    /// time.
    ///
    /// For stress runs, this adds up the duration across all sub-runs.
    pub duration_nanos: u64,

    /// The number of nanoseconds the run was paused.
    ///
    /// For stress runs, this adds up the paused duration across all sub-runs.
    pub paused_nanos: u64,

    /// The number of stress runs completed, if this is a stress run.
    pub stress_completed: Option<u32>,

    /// The number of stress runs that succeeded, if this is a stress run.
    pub stress_success: Option<u32>,

    /// The number of stress runs that failed, if this is a stress run.
    pub stress_failed: Option<u32>,
}

/// Data associated with the `stress-sub-run-start` probe.
///
/// This data is JSON-encoded as `arg0`.
#[derive(Clone, Debug, Serialize)]
pub struct UsdtStressSubRunStart {
    /// A unique identifier for this stress sub-run, of the form
    /// `{run_id}:@stress-{stress_current}`.
    ///
    /// Also available as `arg1`.
    pub stress_sub_run_id: String,

    /// The nextest run ID, unique for each run.
    pub run_id: ReportUuid,

    /// The profile name (e.g., "default", "ci").
    pub profile_name: String,

    /// The 0-indexed current stress run number.
    ///
    /// Also available as `arg2`.
    pub stress_current: u32,

    /// The total number of stress runs, if available (None for infinite or
    /// duration-based runs).
    pub stress_total: Option<u32>,

    /// The total elapsed time since the overall stress run started, in
    /// nanoseconds.
    pub elapsed_nanos: u64,
}

/// Data associated with the `stress-sub-run-done` probe.
///
/// This data is JSON-encoded as `arg0`.
#[derive(Clone, Debug, Serialize)]
pub struct UsdtStressSubRunDone {
    /// A unique identifier for this stress sub-run, of the form
    /// `{run_id}:@stress-{stress_current}`.
    ///
    /// Also available as `arg1`.
    pub stress_sub_run_id: String,

    /// The nextest run ID, unique for each run.
    pub run_id: ReportUuid,

    /// The profile name (e.g., "default", "ci").
    pub profile_name: String,

    /// The 0-indexed current stress run number.
    ///
    /// Also available as `arg2`.
    pub stress_current: u32,

    /// The total number of stress runs, if available (None for infinite or
    /// duration-based runs).
    pub stress_total: Option<u32>,

    /// The total elapsed time since the overall stress run started, in
    /// nanoseconds.
    pub elapsed_nanos: u64,

    /// The duration of this sub-run in nanoseconds.
    pub sub_run_duration_nanos: u64,

    /// Total number of tests that were run in this sub-run.
    pub total_tests: usize,

    /// Number of tests that passed in this sub-run.
    pub passed: usize,

    /// Number of tests that failed in this sub-run.
    pub failed: usize,

    /// Number of tests that were skipped in this sub-run.
    pub skipped: usize,
}
