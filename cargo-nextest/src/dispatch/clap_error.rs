// Copyright (c) The nextest Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Clap error handling with pager support for help output.
//!
//! This module provides early argument extraction and clap error handling,
//! enabling paged help output.
//!
//! The early argument extraction uses clap's own parsing with `ignore_errors`
//! to properly handle the `--` separator.

use crate::output::Color;
use clap::{ArgAction, Args, Command};
use nextest_runner::{
    pager::PagedOutput,
    user_config::{
        EarlyUserConfig, UserConfigLocation,
        elements::{PagerSetting, PaginateSetting},
    },
    write_str::WriteStr,
};
use std::io::{IsTerminal, Write};
use tracing::debug;

/// Early arguments extracted before full CLI parsing.
///
/// These are needed to handle clap errors (especially help output) before
/// the full argument parsing completes. Using clap's derive system with
/// `global = true` ensures proper handling of the `--` separator.
#[derive(Clone, Debug, Default, Args)]
pub struct EarlyArgs {
    /// Produce color output: auto, always, never.
    #[arg(
        long,
        value_enum,
        default_value_t,
        hide_possible_values = true,
        global = true,
        value_name = "WHEN",
        env = "CARGO_TERM_COLOR"
    )]
    pub color: Color,

    /// Do not pipe output through a pager.
    #[arg(long, global = true)]
    pub no_pager: bool,

    /// User config file [default: ~/.config/nextest/config.toml or platform equivalent].
    ///
    /// User configuration stores per-user preferences like UI settings. Use "none" to skip
    /// loading user config entirely.
    #[arg(
        long,
        global = true,
        value_name = "PATH",
        env = "NEXTEST_USER_CONFIG_FILE",
        help_heading = "Config options"
    )]
    pub user_config_file: Option<String>,
}

impl EarlyArgs {
    /// Extracts early arguments from CLI args using clap's parsing.
    ///
    /// This should be called once at startup, before full CLI parsing.
    ///
    /// This approach uses clap's own argument parsing with `ignore_errors(true)`
    /// to properly handle the `--` separator and other edge cases.
    ///
    /// The technique is inspired by Jujutsu, which uses a similar approach for
    /// early argument extraction.
    pub fn extract(args: &[String], app: &Command) -> Self {
        // Clone the command and configure it for early parsing:
        //
        // - disable_version_flag: Don't stop at --version
        // - disable_help_flag: Don't stop at -h/--help (we add a dummy instead)
        // - ignore_errors: Continue parsing even with errors
        //
        // We add a dummy help flag that counts occurrences instead of triggering
        // the DisplayHelp error. This allows early parsing to complete and extract
        // our global options.
        let early_cmd = app
            .clone()
            .disable_version_flag(true)
            .disable_help_flag(true)
            // Add a dummy help arg that doesn't stop parsing.
            .arg(
                clap::Arg::new("help")
                    .short('h')
                    .long("help")
                    .global(true)
                    .action(ArgAction::Count),
            )
            .ignore_errors(true);

        // Try to parse. With ignore_errors, this should always succeed.
        match early_cmd.try_get_matches_from(args) {
            Ok(matches) => {
                // Extract early args manually from matches.
                // We use try_get_one to handle cases where the arg might not be
                // present (e.g., if parsing failed partway through).
                let no_pager = matches
                    .try_get_one::<bool>("no_pager")
                    .ok()
                    .flatten()
                    .copied()
                    .unwrap_or(false);
                let color = matches
                    .try_get_one::<Color>("color")
                    .ok()
                    .flatten()
                    .copied()
                    .unwrap_or_default();
                let user_config_file = matches
                    .try_get_one::<String>("user_config_file")
                    .ok()
                    .flatten()
                    .cloned();
                EarlyArgs {
                    color,
                    no_pager,
                    user_config_file,
                }
            }
            Err(_) => {
                // This shouldn't happen with ignore_errors, but fall back to defaults.
                EarlyArgs::default()
            }
        }
    }

    /// Returns the user config location.
    pub fn user_config_location(&self) -> UserConfigLocation<'_> {
        UserConfigLocation::from_cli_or_env(self.user_config_file.as_deref())
    }

    /// Returns the effective pager and paginate settings, given the pager
    /// and paginate settings from the user config.
    ///
    /// If `--no-pager` is specified, returns `PaginateSetting::Never`.
    /// Otherwise, falls back to the resolved config values.
    pub fn resolve_pager(
        &self,
        config_pager: &PagerSetting,
        config_paginate: PaginateSetting,
    ) -> (PagerSetting, PaginateSetting) {
        if self.no_pager {
            // --no-pager disables paging entirely.
            return (config_pager.clone(), PaginateSetting::Never);
        }

        // Fall back to resolved config.
        (config_pager.clone(), config_paginate)
    }
}

/// Handles a clap error, potentially paging help output.
///
/// Returns the exit code to use.
pub fn handle_clap_error(err: clap::Error, early_args: &EarlyArgs) -> i32 {
    use clap::error::ErrorKind;

    match err.kind() {
        ErrorKind::DisplayHelp | ErrorKind::DisplayHelpOnMissingArgumentOrSubcommand => {
            handle_help_output(err, early_args);
            0
        }
        ErrorKind::DisplayVersion => {
            // Version output is short, no paging needed.
            let _ = err.print();
            0
        }
        _ => {
            // Other errors go to stderr.
            let _ = err.print();
            err.exit_code()
        }
    }
}

/// Handles help output, potentially through a pager.
fn handle_help_output(err: clap::Error, early_args: &EarlyArgs) {
    let should_colorize = early_args
        .color
        .should_colorize(supports_color::Stream::Stdout);

    let help_text = if should_colorize {
        err.render().ansi().to_string()
    } else {
        err.render().to_string()
    };

    let should_page = !early_args.no_pager && std::io::stdout().is_terminal();

    if !should_page {
        // No paging: write output directly. Do this as an early check before
        // loading the user config.
        let _ = std::io::stdout().write_all(help_text.as_bytes());
        return;
    }

    // Logging is normally set up after arguments are parsed, but --help is
    // translated by clap to a parse error. Without this, warnings about the
    // pager would be lost.
    early_args.color.init();

    let early_config = EarlyUserConfig::load(early_args.user_config_location());
    let (pager, paginate) = early_args.resolve_pager(&early_config.pager, early_config.paginate);
    let mut paged = PagedOutput::request_pager(&pager, paginate, &early_config.streampager);

    if let Err(error) = paged.write_str(&help_text) {
        // If writing to pager fails, try stdout directly.
        debug!("failed to write to pager: {error}, falling back to stdout");
        let _ = std::io::stdout().write_all(help_text.as_bytes());
        return;
    }

    if let Err(error) = paged.write_str_flush() {
        debug!("failed to flush pager: {error}");
        // Don't write to stdout if flushing fails, because the text probably
        // got written out.
    }

    paged.finalize();
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::dispatch::app::CargoNextestApp;
    use clap::CommandFactory;

    fn cmd() -> Command {
        CargoNextestApp::command()
    }

    fn args(s: &str) -> Vec<String> {
        s.split_whitespace().map(Into::into).collect()
    }

    #[test]
    fn test_extract() {
        // Remove this env var (which is set in CI) so that without arguments,
        // color is auto.
        unsafe {
            std::env::remove_var("CARGO_TERM_COLOR");
        }

        // Empty args.
        let early = EarlyArgs::extract(&[], &cmd());
        assert!(!early.no_pager);
        assert!(matches!(early.color, Color::Auto));

        // --no-pager before subcommand.
        let early = EarlyArgs::extract(&args("cargo nextest --no-pager run"), &cmd());
        assert!(early.no_pager);

        // --color=always (equals syntax).
        let early = EarlyArgs::extract(&args("cargo nextest --color=always"), &cmd());
        assert!(matches!(early.color, Color::Always));

        // --color=never (equals syntax).
        let early = EarlyArgs::extract(&args("cargo nextest --color=never"), &cmd());
        assert!(matches!(early.color, Color::Never));

        // --color always (space syntax).
        let early = EarlyArgs::extract(&args("cargo nextest --color always"), &cmd());
        assert!(matches!(early.color, Color::Always));

        // Combined --no-pager and --color.
        let early = EarlyArgs::extract(&args("cargo nextest --no-pager --color=never run"), &cmd());
        assert!(early.no_pager);
        assert!(matches!(early.color, Color::Never));

        // --no-pager after -- should be ignored.
        let early = EarlyArgs::extract(&args("cargo nextest run -- --no-pager"), &cmd());
        assert!(!early.no_pager, "--no-pager after -- should be ignored");

        // --no-pager before -- should work.
        let early = EarlyArgs::extract(&args("cargo nextest --no-pager run -- test_name"), &cmd());
        assert!(early.no_pager, "--no-pager before -- should work");

        // --color after -- should be ignored.
        let early = EarlyArgs::extract(&args("cargo nextest run -- --color=never"), &cmd());
        assert!(
            matches!(early.color, Color::Auto),
            "--color after -- should be ignored"
        );
    }

    #[test]
    fn test_resolve_pager() {
        let config = PagerSetting::Builtin;

        let cases = [
            // (--no-pager value, config paginate, expected paginate)
            (false, PaginateSetting::Auto, PaginateSetting::Auto),
            (false, PaginateSetting::Never, PaginateSetting::Never),
            (true, PaginateSetting::Auto, PaginateSetting::Never),
        ];

        for (no_pager, config_paginate, expected) in cases {
            let early_args = EarlyArgs {
                no_pager,
                ..EarlyArgs::default()
            };
            assert_eq!(
                early_args.resolve_pager(&config, config_paginate),
                (config.clone(), expected),
                "no_pager: {no_pager}, config paginate: {config_paginate:?}",
            );
        }
    }
}
