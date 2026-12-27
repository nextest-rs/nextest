// Copyright (c) The nextest Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Base application infrastructure shared by core commands.

use crate::{
    ExpectedError, Result, ReuseBuildKind,
    cargo_cli::CargoBuildSettings,
    dispatch::{
        EarlyArgs,
        common::ConfigOpts,
        helpers::{
            acquire_graph_data, detect_build_platforms, locate_workspace_root, runner_for_target,
        },
    },
    helpers::{VersionReqKind, log_version_source},
    output::{OutputContext, OutputWriter},
};
use camino::{Utf8Path, Utf8PathBuf};
use guppy::graph::PackageGraph;
use nextest_filtering::ParseContext;
use nextest_runner::{
    build_scope::BuildScope,
    cargo_config::CargoConfigs,
    config::core::{
        ConfigExperimental, ConfigPaths, EarlyProfile, ExperimentalConfig, NextestConfig,
        NextestVersionConfig, NextestVersionEval, VersionOnlyConfig,
    },
    double_spawn::DoubleSpawnInfo,
    errors::ConfigParseError,
    list::BinaryList,
    platform::BuildPlatforms,
    record::BuildKind,
    reuse_build::ReuseBuildInfo,
    target_runner::TargetRunner,
};
use owo_colors::OwoColorize;
use semver::Version;
use std::{
    collections::BTreeSet,
    env::VarError,
    sync::{Arc, OnceLock},
};
use tracing::{Level, info, warn};

/// Base application state shared by core commands (run, list, bench, archive).
pub(crate) struct BaseApp {
    pub(crate) output: OutputContext,
    pub(crate) early_args: EarlyArgs,
    // TODO: support multiple --target options.
    pub(crate) build_platforms: BuildPlatforms,
    graph_data: OnceLock<GraphData>,
    // Potentially remapped workspace root (might not be the same as the graph).
    workspace_info: OnceLock<WorkspaceInfo>,
    manifest_path: Option<Utf8PathBuf>,
    pub(crate) reuse_build: ReuseBuildInfo,
    build_scope: BuildScope,
    cargo_settings: CargoBuildSettings,
    pub(crate) config_opts: ConfigOpts,
    pub(crate) current_version: Version,

    pub(crate) cargo_configs: CargoConfigs,
    double_spawn: OnceLock<DoubleSpawnInfo>,
    target_runner: OnceLock<TargetRunner>,
}

/// Cargo metadata and the package graph built from it, loaded on demand.
#[derive(Debug)]
struct GraphData {
    cargo_metadata_json: Arc<String>,
    package_graph: Arc<PackageGraph>,
}

/// The workspace root and the configuration paths for it, loaded on demand.
#[derive(Debug)]
struct WorkspaceInfo {
    workspace_root: Utf8PathBuf,
    config_paths: ConfigPaths,
}

impl BaseApp {
    pub(crate) fn new(
        output: OutputContext,
        early_args: EarlyArgs,
        reuse_build: crate::reuse_build::ReuseBuildOpts,
        cargo_opts: crate::cargo_cli::CargoOptions,
        config_opts: ConfigOpts,
        manifest_path: Option<Utf8PathBuf>,
        writer: &mut OutputWriter,
    ) -> Result<Self> {
        reuse_build.check_experimental(output);

        let reuse_build = reuse_build.process(output, writer)?;
        let (build_scope, cargo_settings) = cargo_opts.into_parts();

        let cargo_configs = CargoConfigs::new(&cargo_settings.config).map_err(Box::new)?;

        let build_platforms = match reuse_build.binaries_metadata() {
            Some(kind) => kind.binary_list.rust_build_meta.build_platforms.clone(),
            None => detect_build_platforms(&cargo_configs, cargo_settings.target.as_deref())?,
        };

        // Reused Cargo metadata already contains a parsed package graph, so use it right away.
        // Otherwise, acquire metadata (and build the graph) lazily, only if a command needs it.
        let graph_data = OnceLock::new();
        if let Some(m) = reuse_build.cargo_metadata() {
            graph_data
                .set(GraphData {
                    cargo_metadata_json: m.json.clone(),
                    package_graph: m.graph.clone(),
                })
                .expect("graph data should only be initialized once");
        }

        // How `--cargo-metadata` interacts with the build scope. The package graph is already
        // available from the reused metadata, so this doesn't require any new work.
        let manifest_path = match reuse_build.cargo_metadata() {
            Some(m) if reuse_build.binaries_metadata.is_some() => {
                // No fresh build (binaries reused): anchor to the workspace root.
                Some(m.graph.workspace().root().join("Cargo.toml"))
            }
            Some(m) => {
                // Anchor the build at the metadata's default members.
                //
                // This sets only the *package* scope; target (`--lib`/`--test`)
                // and feature selection still compose with it, and an explicit
                // `-p` / `--workspace` overrides the package at the manifest
                // path the usual way.
                let mut members = m.graph.workspace().default_members();
                match (members.next(), members.next()) {
                    // Exactly one default member: build just that one.
                    (Some(only), None) => Some(only.manifest_path().to_owned()),
                    // Zero or many. This indicates that this is the default
                    // member set for the workspace (which could be the whole
                    // workspace, if workspace.default-members isn't defined in
                    // Cargo.toml). Anchor the build at the root.
                    _ => Some(m.graph.workspace().root().join("Cargo.toml")),
                }
            }
            None => manifest_path,
        };

        let current_version = current_version();

        let app = Self {
            output,
            early_args,
            build_platforms,
            graph_data,
            workspace_info: OnceLock::new(),
            reuse_build,
            manifest_path,
            build_scope,
            cargo_settings,
            config_opts,
            cargo_configs,
            current_version,

            double_spawn: OnceLock::new(),
            target_runner: OnceLock::new(),
        };

        if app.reuse_build.cargo_metadata.is_some() {
            // Cargo metadata is already available from the reused build, so resolve and validate
            // the workspace root right away (this is cheap and matches earlier behavior).
            app.workspace_info()?;
        }

        Ok(app)
    }

    pub(crate) fn load_config(
        &self,
        pcx: &ParseContext<'_>,
        required_experimental: &BTreeSet<ConfigExperimental>,
    ) -> Result<(VersionOnlyConfig, NextestConfig)> {
        let version_only_config = self.load_version_only_config(required_experimental)?;
        let config = self.config_opts.make_config(
            self.config_paths()?,
            pcx,
            version_only_config.experimental().known(),
            self.output,
        )?;

        Ok((version_only_config, config))
    }

    /// Loads the version-related configuration and validates experimental features.
    ///
    /// This is the subset of configuration that is needed before the full config can be parsed.
    /// Commands that don't depend on profiles or other compiled configuration only need this
    /// much.
    pub(crate) fn load_version_only_config(
        &self,
        required_experimental: &BTreeSet<ConfigExperimental>,
    ) -> Result<VersionOnlyConfig> {
        // Load the version-only config first to avoid incompatibilities with parsing the rest of
        // the config.
        let config_paths = self.config_paths()?;
        let version_only_config = self.config_opts.make_version_only_config(config_paths)?;
        self.check_version_config_initial(version_only_config.nextest_version())?;

        // Check for unknown experimental features after the version check. This ensures that if
        // the required nextest version is higher than the current version, the version error takes
        // precedence (a future version may have new experimental features).
        self.check_experimental_config_initial(version_only_config.experimental())?;

        let mut experimental = ConfigExperimental::from_env();
        experimental.extend(version_only_config.experimental().known());

        // Check that all required experimental features are enabled.
        let missing = required_experimental
            .difference(&experimental)
            .copied()
            .collect::<Vec<_>>();

        if !missing.is_empty() {
            let config_file = match &self.config_opts.config_file {
                Some(path) => config_paths
                    .resolve_input(path)
                    .map_err(ConfigParseError::from)?,
                None => config_paths.shared_config(),
            };
            return Err(ExpectedError::ConfigExperimentalFeaturesNotEnabled {
                config_file,
                missing,
            });
        }

        if !experimental.is_empty() {
            info!(
                "experimental features enabled: {}",
                experimental
                    .iter()
                    .map(|x| x.to_string())
                    .collect::<Vec<_>>()
                    .join(", ")
            );
        }

        Ok(version_only_config)
    }

    fn check_version_config_initial(&self, version_cfg: &NextestVersionConfig) -> Result<()> {
        let styles = self.output.stderr_styles();

        match version_cfg.eval(
            &self.current_version,
            self.config_opts.override_version_check,
        ) {
            NextestVersionEval::Satisfied => Ok(()),
            NextestVersionEval::Error {
                required,
                current,
                source,
            } => Err(ExpectedError::RequiredVersionNotMet {
                required,
                current,
                config_source: source,
            }),
            NextestVersionEval::Warn {
                recommended: required,
                current,
                source,
            } => {
                warn!(
                    "this repository recommends nextest version {}, but the current version is {}",
                    required.style(styles.bold),
                    current.style(styles.bold),
                );
                log_version_source(VersionReqKind::Recommended, &source, styles.config_styles);

                Ok(())
            }
            NextestVersionEval::ErrorOverride {
                required,
                current,
                source,
            } => {
                info!(
                    "overriding version check (required: {}, current: {})",
                    required, current
                );
                log_version_source(VersionReqKind::Required, &source, styles.config_styles);

                Ok(())
            }
            NextestVersionEval::WarnOverride {
                recommended,
                current,
                source,
            } => {
                info!(
                    "overriding version check (recommended: {}, current: {})",
                    recommended, current,
                );
                log_version_source(VersionReqKind::Recommended, &source, styles.config_styles);

                Ok(())
            }
        }
    }

    fn check_experimental_config_initial(
        &self,
        experimental_cfg: &ExperimentalConfig,
    ) -> Result<()> {
        // Only the first file's error is surfaced -- this is fine for now since
        // exactly one config file can carry experimental features. If/when a
        // second repository file adds support for experimental features, we'll
        // want to revisit this.
        if let Some(err) = experimental_cfg.source_errors().next() {
            Err(err.into())
        } else {
            Ok(())
        }
    }

    pub(crate) fn check_version_config_final(
        &self,
        version_cfg: &NextestVersionConfig,
    ) -> Result<()> {
        let styles = self.output.stderr_styles();

        match version_cfg.eval(
            &self.current_version,
            self.config_opts.override_version_check,
        ) {
            NextestVersionEval::Satisfied => Ok(()),
            NextestVersionEval::Error {
                required,
                current,
                source,
            } => Err(ExpectedError::RequiredVersionNotMet {
                required,
                current,
                config_source: source,
            }),
            NextestVersionEval::Warn {
                recommended: required,
                current,
                source,
            } => {
                warn!(
                    "this repository recommends nextest version {}, but the current version is {}",
                    required.style(styles.bold),
                    current.style(styles.bold),
                );
                log_version_source(VersionReqKind::Recommended, &source, styles.config_styles);

                // Don't need to print extra text here -- this is a warning, not an error.
                crate::helpers::log_needs_update(
                    Level::INFO,
                    crate::helpers::BYPASS_VERSION_TEXT,
                    &styles,
                );

                Ok(())
            }
            NextestVersionEval::ErrorOverride { .. } | NextestVersionEval::WarnOverride { .. } => {
                // Don't print overrides at the end since users have already opted into overrides --
                // just be ok with the one at the beginning.
                Ok(())
            }
        }
    }

    pub(crate) fn load_double_spawn(&self) -> &DoubleSpawnInfo {
        self.double_spawn.get_or_init(|| {
            if std::env::var("NEXTEST_EXPERIMENTAL_DOUBLE_SPAWN").is_ok() {
                warn!(
                    "double-spawn is no longer experimental: \
                     NEXTEST_EXPERIMENTAL_DOUBLE_SPAWN does not need to be set"
                );
            }
            if std::env::var("NEXTEST_DOUBLE_SPAWN").as_deref() == Ok("0") {
                info!("NEXTEST_DOUBLE_SPAWN=0 set, disabling double-spawn for test processes");
                DoubleSpawnInfo::disabled()
            } else {
                DoubleSpawnInfo::try_enable()
            }
        })
    }

    pub(crate) fn load_runner(&self, build_platforms: &BuildPlatforms) -> &TargetRunner {
        self.target_runner.get_or_init(|| {
            runner_for_target(
                &self.cargo_configs,
                build_platforms,
                &self.output.stderr_styles(),
            )
        })
    }

    /// Returns the effective build scope for this command.
    ///
    /// * If the CLI build scope is non-empty, use that.
    /// * Otherwise, if this is a rerun, use the chain root's scope
    ///   (`rerun_build_scope`).
    /// * Otherwise, use the default build scope.
    pub(crate) fn resolve_build_scope<'a>(
        &'a self,
        rerun_build_scope: Option<&'a BuildScope>,
    ) -> ResolvedBuildScope<'a> {
        let cli_has_scope = !self.build_scope.is_empty();

        match (rerun_build_scope, cli_has_scope) {
            // Inherit from the original run.
            (Some(scope), false) => ResolvedBuildScope::InheritedFromRoot(scope),
            // User provided build scope args, not inheriting.
            (Some(_), true) => ResolvedBuildScope::CommandLineOverridesRoot(&self.build_scope),
            (None, _) => ResolvedBuildScope::CommandLine(&self.build_scope),
        }
    }

    pub(crate) fn build_binary_list(&self, cargo_command: &str) -> Result<Arc<BinaryList>> {
        let (binary_list, _build_kind) =
            self.build_binary_list_with_scope(cargo_command, self.resolve_build_scope(None))?;
        Ok(binary_list)
    }

    /// Builds the binary list with the given build scope.
    ///
    /// Returns the binary list and the build kind (Cargo or reused).
    pub(crate) fn build_binary_list_with_scope(
        &self,
        cargo_command: &str,
        build_scope: ResolvedBuildScope<'_>,
    ) -> Result<(Arc<BinaryList>, BuildKind)> {
        // If reusing a build, just return that.
        if let Some(m) = self.reuse_build.binaries_metadata() {
            return Ok((m.binary_list.clone(), BuildKind::Reused));
        }

        match build_scope {
            ResolvedBuildScope::InheritedFromRoot(scope) => {
                if scope.is_empty() {
                    info!("rerun: inheriting build scope from original run: (default scope)");
                } else {
                    info!("rerun: inheriting build scope from original run: {scope}");
                }
            }
            ResolvedBuildScope::CommandLineOverridesRoot(_) => {
                info!("rerun: using provided build scope, not inheriting from original run");
            }
            ResolvedBuildScope::CommandLine(_) => {}
        }

        let binary_list = self.cargo_settings.compute_binary_list(
            cargo_command,
            build_scope.scope(),
            self.graph()?,
            self.manifest_path.as_deref(),
            self.output,
            self.build_platforms.clone(),
        )?;

        Ok((Arc::new(binary_list), BuildKind::Cargo))
    }

    /// Returns the package graph, acquiring Cargo metadata if it hasn't been loaded yet.
    pub(crate) fn graph(&self) -> Result<&PackageGraph> {
        Ok(&self.graph_data()?.package_graph)
    }

    /// Returns the raw Cargo metadata JSON.
    pub(crate) fn cargo_metadata_json(&self) -> Result<&Arc<String>> {
        Ok(&self.graph_data()?.cargo_metadata_json)
    }

    /// Returns the workspace root, locating it if it hasn't been resolved yet.
    pub(crate) fn workspace_root(&self) -> Result<&Utf8PathBuf> {
        Ok(&self.workspace_info()?.workspace_root)
    }

    /// Returns the configuration paths for the workspace, capturing them if they haven't been
    /// captured yet.
    pub(crate) fn config_paths(&self) -> Result<&ConfigPaths> {
        Ok(&self.workspace_info()?.config_paths)
    }

    fn graph_data(&self) -> Result<&GraphData> {
        if let Some(graph_data) = self.graph_data.get() {
            return Ok(graph_data);
        }

        let json = acquire_graph_data(
            self.manifest_path.as_deref(),
            self.cargo_settings.target_dir.as_deref(),
            &self.cargo_settings,
            &self.build_platforms,
            self.output,
        )?;
        let graph = PackageGraph::from_json(&json)
            .map_err(|err| ExpectedError::cargo_metadata_parse_error(None, err))?;
        let _ = self.graph_data.set(GraphData {
            cargo_metadata_json: Arc::new(json),
            package_graph: Arc::new(graph),
        });
        Ok(self
            .graph_data
            .get()
            .expect("graph data should be initialized"))
    }

    fn workspace_info(&self) -> Result<&WorkspaceInfo> {
        if let Some(workspace_info) = self.workspace_info.get() {
            return Ok(workspace_info);
        }

        let workspace_root = match self.reuse_build.workspace_remap() {
            Some(path) => path.to_owned(),
            None => match self.graph_data.get() {
                Some(graph_data) => graph_data.package_graph.workspace().root().to_owned(),
                None if self.reuse_build.binaries_metadata().is_some() => {
                    // The binary list is being reused and no package graph is needed, so don't
                    // run `cargo metadata` just to find the workspace root.
                    locate_workspace_root(self.manifest_path.as_deref(), self.output)?
                }
                None => self.graph()?.workspace().root().to_owned(),
            },
        };
        self.check_root_manifest_path(&workspace_root)?;
        let config_paths = ConfigPaths::capture(&workspace_root)?;
        let _ = self.workspace_info.set(WorkspaceInfo {
            workspace_root,
            config_paths,
        });
        Ok(self
            .workspace_info
            .get()
            .expect("workspace info should be initialized"))
    }

    fn check_root_manifest_path(&self, workspace_root: &Utf8Path) -> Result<()> {
        let root_manifest_path = workspace_root.join("Cargo.toml");
        if !root_manifest_path.exists() {
            // This doesn't happen in normal use, but is a common situation if the build is being
            // reused.
            let reuse_build_kind = if self.reuse_build.workspace_remap().is_some() {
                ReuseBuildKind::ReuseWithWorkspaceRemap {
                    workspace_root: workspace_root.to_owned(),
                }
            } else if self.reuse_build.is_active() {
                ReuseBuildKind::Reuse
            } else {
                ReuseBuildKind::Normal
            };

            return Err(ExpectedError::RootManifestNotFound {
                path: root_manifest_path,
                reuse_build_kind,
            });
        }

        Ok(())
    }

    pub(crate) fn load_profile<'cfg>(
        &self,
        config: &'cfg NextestConfig,
    ) -> Result<EarlyProfile<'cfg>> {
        let profile_name = self.config_opts.profile.as_deref().unwrap_or_else(|| {
            // The "official" way to detect a miri environment is with MIRI_SYSROOT.
            // https://github.com/rust-lang/miri/pull/2398#issuecomment-1190747685
            if std::env::var_os("MIRI_SYSROOT").is_some() {
                NextestConfig::DEFAULT_MIRI_PROFILE
            } else {
                NextestConfig::DEFAULT_PROFILE
            }
        });
        let profile = config
            .profile(profile_name)
            .map_err(ExpectedError::profile_not_found)?;
        if profile.has_junit() {
            let store_dir = profile.store_dir();
            std::fs::create_dir_all(store_dir).map_err(|err| {
                ExpectedError::StoreDirCreateError {
                    store_dir: store_dir.to_owned(),
                    err,
                }
            })?;
        }
        Ok(profile)
    }
}

/// The build scope for a command, including its source.
#[derive(Clone, Copy, Debug)]
pub(crate) enum ResolvedBuildScope<'a> {
    CommandLine(&'a BuildScope),
    InheritedFromRoot(&'a BuildScope),
    CommandLineOverridesRoot(&'a BuildScope),
}

impl<'a> ResolvedBuildScope<'a> {
    pub(crate) fn scope(self) -> &'a BuildScope {
        match self {
            Self::CommandLine(scope)
            | Self::InheritedFromRoot(scope)
            | Self::CommandLineOverridesRoot(scope) => scope,
        }
    }
}

/// Returns the current nextest version.
pub(crate) fn current_version() -> Version {
    // This is a test-only, not part of the public API.
    match std::env::var("__NEXTEST_TEST_VERSION") {
        Ok(version) => version
            .parse()
            .expect("__NEXTEST_TEST_VERSION should be a valid semver version"),
        Err(VarError::NotPresent) => env!("CARGO_PKG_VERSION")
            .parse()
            .expect("CARGO_PKG_VERSION should be a valid semver version"),
        Err(error) => {
            panic!("error reading __NEXTEST_TEST_VERSION: {error}");
        }
    }
}

// Helper for CargoBuildSettings.
mod helpers {
    use crate::{
        ExpectedError, Result,
        cargo_cli::{CargoBuildSettings, CargoCli},
        dispatch::core::value_enums::CargoMessageFormatOpt,
        output::OutputContext,
    };
    use camino::Utf8Path;
    use guppy::graph::PackageGraph;
    use nextest_runner::{
        build_scope::BuildScope,
        list::{BinaryList, BinaryListBuilder},
        platform::BuildPlatforms,
    };
    use std::io::{BufRead, BufReader};

    impl CargoBuildSettings {
        pub(crate) fn compute_binary_list(
            &self,
            cargo_command: &str,
            build_scope: &BuildScope,
            graph: &PackageGraph,
            manifest_path: Option<&Utf8Path>,
            output: OutputContext,
            build_platforms: BuildPlatforms,
        ) -> Result<BinaryList> {
            // Don't use the manifest path from the graph to ensure that if the user cd's into a
            // particular crate and runs cargo nextest, then it behaves identically to cargo test.
            let mut cargo_cli = CargoCli::new(cargo_command, manifest_path, output);

            let message_format = CargoMessageFormatOpt::combine(&self.cargo_message_format)?;

            // Only build tests in the cargo test invocation, do not run them.
            cargo_cli
                .add_arg("--no-run")
                .add_flag_value("--message-format", message_format.cargo_arg());
            cargo_cli.add_options(build_scope, self);

            Self::run_cargo_build(
                cargo_cli,
                graph,
                build_platforms,
                message_format.forward_json(),
            )
        }

        fn run_cargo_build(
            cargo_cli: CargoCli<'_>,
            graph: &PackageGraph,
            build_platforms: BuildPlatforms,
            forward_json: bool,
        ) -> Result<BinaryList> {
            let expression = cargo_cli.to_expression();
            let reader_handle = expression
                .stdout_capture()
                .unchecked()
                .reader()
                .map_err(|err| ExpectedError::build_exec_failed(cargo_cli.all_args(), err))?;

            // Read lines as they arrive, forwarding JSON to stdout if requested and building the
            // binary list incrementally.
            let mut binary_list_builder = BinaryListBuilder::new(graph, build_platforms);
            for line in BufReader::new(&reader_handle).lines() {
                let line = line
                    .map_err(|err| ExpectedError::build_exec_failed(cargo_cli.all_args(), err))?;
                if forward_json {
                    println!("{}", line);
                }
                binary_list_builder.process_message_line(&line)?;
            }

            // After reading completes (EOF), the handle is internally waited on.
            // try_wait() returns the output.
            let output = reader_handle
                .try_wait()
                .map_err(|err| ExpectedError::build_exec_failed(cargo_cli.all_args(), err))?
                .expect("child process should have exited after EOF");
            if !output.status.success() {
                return Err(ExpectedError::build_failed(
                    cargo_cli.all_args(),
                    output.status.code(),
                ));
            }

            Ok(binary_list_builder.finish())
        }
    }
}
