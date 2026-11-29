// Copyright (c) The nextest Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! User-level experimental features.
//!
//! These features are configured in the user config file (`~/.config/nextest/config.toml`)
//! or via environment variables. They are separate from the repository-level experimental
//! features in [`ConfigExperimental`](crate::config::core::ConfigExperimental).

use serde::Deserialize;
use std::{collections::BTreeSet, env, fmt, str::FromStr};

/// Toggles for user-level experimental, non-stable features.
///
/// Configured in the `[experimental]` table of the user config file. Unknown
/// keys here produce a warning rather than an error so that older nextest
/// binaries can load configs written for newer ones.
#[derive(Clone, Copy, Debug, Default, Deserialize)]
#[cfg_attr(feature = "config-schema", derive(schemars::JsonSchema))]
#[serde(rename_all = "kebab-case")]
pub struct ExperimentalConfig {
    /// Enables the record-replay-rerun feature: stores test run results on
    /// disk for replay or selective rerun.
    #[serde(default)]
    pub record: bool,

    /// Enables load-aware scheduling: test concurrency shared with the other
    /// nextest runs on this machine, adapting to CPU and memory load.
    #[serde(default)]
    pub load_aware_scheduling: bool,
}

impl ExperimentalConfig {
    /// Converts to a set of enabled experimental features.
    pub fn to_set(self) -> BTreeSet<UserConfigExperimental> {
        let Self {
            record,
            load_aware_scheduling,
        } = self;
        let mut set = BTreeSet::new();
        if record {
            set.insert(UserConfigExperimental::Record);
        }
        if load_aware_scheduling {
            set.insert(UserConfigExperimental::LoadAwareScheduling);
        }
        set
    }
}

/// User-level experimental features.
///
/// These features can be enabled in the user config file or via environment variables.
/// Unlike repository-level experimental features, these are personal preferences that
/// aren't version-controlled with the project.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash, Ord, PartialOrd)]
#[non_exhaustive]
pub enum UserConfigExperimental {
    /// Enable recording of test runs.
    Record,

    /// Share test concurrency with other nextest runs on this machine.
    LoadAwareScheduling,
}

impl UserConfigExperimental {
    /// Returns the environment variable name that enables this feature.
    pub fn env_var(&self) -> &'static str {
        match self {
            Self::Record => "NEXTEST_EXPERIMENTAL_RECORD",
            Self::LoadAwareScheduling => "NEXTEST_EXPERIMENTAL_LOAD_AWARE_SCHEDULING",
        }
    }

    /// Returns the feature name as used in configuration.
    pub fn name(&self) -> &'static str {
        match self {
            Self::Record => "record",
            Self::LoadAwareScheduling => "load-aware-scheduling",
        }
    }

    /// Returns all known experimental features.
    pub fn all() -> &'static [Self] {
        &[Self::Record, Self::LoadAwareScheduling]
    }

    /// Returns the set of experimental features enabled via environment variables.
    ///
    /// A feature is enabled if its corresponding environment variable is set to "1".
    pub fn from_env() -> BTreeSet<Self> {
        Self::all()
            .iter()
            .filter(|feature| env::var(feature.env_var()).is_ok_and(|v| v == "1"))
            .copied()
            .collect()
    }
}

impl fmt::Display for UserConfigExperimental {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.name())
    }
}

impl FromStr for UserConfigExperimental {
    type Err = UnknownUserExperimentalError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "record" => Ok(Self::Record),
            "load-aware-scheduling" => Ok(Self::LoadAwareScheduling),
            _ => Err(UnknownUserExperimentalError {
                feature: s.to_owned(),
            }),
        }
    }
}

/// Error returned when parsing an unknown experimental feature name.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct UnknownUserExperimentalError {
    /// The unknown feature name.
    pub feature: String,
}

impl fmt::Display for UnknownUserExperimentalError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "unknown experimental feature `{}`; known features: {}",
            self.feature,
            UserConfigExperimental::all()
                .iter()
                .map(|f| f.name())
                .collect::<Vec<_>>()
                .join(", ")
        )
    }
}

impl std::error::Error for UnknownUserExperimentalError {}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_from_str() {
        assert!("unknown".parse::<UserConfigExperimental>().is_err());
    }

    #[test]
    fn test_all_features_round_trip() {
        for &feature in UserConfigExperimental::all() {
            let name = feature.name();
            assert_eq!(
                name.parse::<UserConfigExperimental>(),
                Ok(feature),
                "{name} parses back to itself"
            );
            assert_eq!(feature.to_string(), name, "{name} displays as its name");
            assert_eq!(
                feature.env_var(),
                format!(
                    "NEXTEST_EXPERIMENTAL_{}",
                    name.to_ascii_uppercase().replace('-', "_")
                ),
                "{name} has an environment variable derived from its name"
            );
        }
    }
}
