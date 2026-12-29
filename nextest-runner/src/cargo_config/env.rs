// Copyright (c) The nextest Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

use super::{CargoConfigSource, CargoConfigs, DiscoveredConfig};
use camino::{Utf8Path, Utf8PathBuf};
use std::{
    collections::{BTreeMap, BTreeSet, btree_map::Entry},
    ffi::OsString,
    process::Command,
};

/// Environment variables to set when running tests.
#[derive(Clone, Debug)]
pub struct EnvironmentMap {
    map: BTreeMap<imp::EnvKey, CargoEnvironmentVariable>,
    /// The directory that relative values specified via `--config KEY=VALUE` are resolved against.
    cwd: Utf8PathBuf,
}

impl EnvironmentMap {
    /// Creates a new `EnvironmentMap` from the given Cargo configs.
    pub fn new(configs: &CargoConfigs) -> Self {
        let env_configs = configs
            .discovered_configs()
            .filter_map(|config| match config {
                DiscoveredConfig::CliOption { config, source }
                | DiscoveredConfig::File { config, source } => Some((config, source)),
                DiscoveredConfig::Env => None,
            })
            .flat_map(|(config, source)| {
                let source = match source {
                    CargoConfigSource::CliOption => None,
                    CargoConfigSource::File(path) => Some(path.clone()),
                };
                config
                    .env
                    .clone()
                    .into_iter()
                    .map(move |(name, value)| (source.clone(), name, value))
            });

        let mut map = BTreeMap::<imp::EnvKey, CargoEnvironmentVariable>::new();

        for (source, name, value) in env_configs {
            match map.entry(imp::EnvKey::from(name.clone())) {
                Entry::Occupied(mut entry) => {
                    // Ignore the value lower in precedence, but do look at force and relative if
                    // they haven't been set already.
                    let var = entry.get_mut();
                    if var.force.is_none() && value.force().is_some() {
                        var.force = value.force();
                    }
                    if var.relative.is_none() && value.relative().is_some() {
                        var.relative = value.relative();
                    }
                }
                Entry::Vacant(entry) => {
                    let force = value.force();
                    let relative = value.relative();
                    let value = value.into_value();
                    entry.insert(CargoEnvironmentVariable {
                        source,
                        name,
                        value,
                        force,
                        relative,
                    });
                }
            }
        }

        Self {
            map,
            cwd: configs.cwd().to_owned(),
        }
    }

    /// Creates an empty `EnvironmentMap`.
    ///
    /// Used for replay and testing where actual environment variables
    /// are not needed.
    pub fn empty() -> Self {
        Self {
            map: BTreeMap::new(),
            // This is never used, since there are no variables to resolve.
            cwd: Utf8PathBuf::new(),
        }
    }

    pub(crate) fn apply_env(&self, command: &mut Command) {
        #[cfg_attr(not(windows), expect(clippy::useless_conversion))]
        let existing_keys: BTreeSet<imp::EnvKey> =
            std::env::vars_os().map(|(k, _v)| k.into()).collect();

        for (name, var) in &self.map {
            let should_set_value = if existing_keys.contains(name) {
                var.force.unwrap_or_default()
            } else {
                true
            };
            if !should_set_value {
                continue;
            }

            let value = if var.relative.unwrap_or_default() {
                let relative_dir = match &var.source {
                    Some(source_path) => relative_dir_for(source_path),
                    // A single `--config KEY=VALUE` option can't set both `value` and `relative`,
                    // but `relative` can be inherited from a config lower in precedence. Cargo
                    // resolves these values against the current directory.
                    None => Some(self.cwd.as_path()),
                };
                relative_dir.map_or_else(
                    || var.value.clone(),
                    |rel_dir| rel_dir.join(&var.value).into_string(),
                )
            } else {
                var.value.clone()
            };

            command.env(name, value);
        }
    }
}

/// An environment variable set in `config.toml`. See
/// <https://doc.rust-lang.org/cargo/reference/config.html#env>.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CargoEnvironmentVariable {
    /// The source `config.toml` file, or `None` if the value was specified via
    /// `--config KEY=VALUE`. See
    /// <https://doc.rust-lang.org/cargo/reference/config.html#hierarchical-structure> for the
    /// lookup order.
    pub source: Option<Utf8PathBuf>,

    /// The name of the environment variable to set.
    pub name: String,

    /// The value of the environment variable to set.
    pub value: String,

    /// If the environment variable is already set in the environment, it is not reassigned unless
    /// `force` is set to `true`.
    ///
    /// Note: None means false.
    pub force: Option<bool>,

    /// Interpret the environment variable as a path relative to the parent of the directory
    /// containing the source `config.toml` file, or to the current directory if the value was
    /// specified via `--config KEY=VALUE`.
    ///
    /// Note: None means false.
    pub relative: Option<bool>,
}

/// Returns the directory against which relative paths are computed for the given config path.
pub fn relative_dir_for(config_path: &Utf8Path) -> Option<&Utf8Path> {
    // Need to call parent() twice here, since in Cargo land relative means relative to the *parent*
    // of the directory the config is in. First parent() gets the directory the config is in, and
    // the second one gets the parent of that.
    let relative_dir = config_path.parent()?.parent()?;

    // On Windows, remove the UNC prefix since Cargo does so as well.
    Some(imp::strip_unc_prefix(relative_dir))
}

#[cfg(windows)]
mod imp {
    use super::*;
    use std::{borrow::Borrow, cmp, ffi::OsStr, os::windows::prelude::OsStrExt};
    use windows_sys::Win32::Globalization::{
        CSTR_EQUAL, CSTR_GREATER_THAN, CSTR_LESS_THAN, CompareStringOrdinal,
    };

    pub(super) fn strip_unc_prefix(path: &Utf8Path) -> &Utf8Path {
        dunce::simplified(path.as_std_path())
            .try_into()
            .expect("stripping verbatim components from a UTF-8 path should result in a UTF-8 path")
    }

    // The definition of EnvKey is borrowed from
    // https://github.com/rust-lang/rust/blob/a24a020e6d926dffe6b472fc647978f92269504e/library/std/src/sys/windows/process.rs.

    #[derive(Clone, Debug, Eq)]
    #[doc(hidden)]
    pub(super) struct EnvKey {
        os_string: OsString,
        // This stores a UTF-16 encoded string to workaround the mismatch between
        // Rust's OsString (WTF-8) and the Windows API string type (UTF-16).
        // Normally converting on every API call is acceptable but here
        // `c::CompareStringOrdinal` will be called for every use of `==`.
        utf16: Vec<u16>,
    }

    // Comparing Windows environment variable keys[1] are behaviourally the
    // composition of two operations[2]:
    //
    // 1. Case-fold both strings. This is done using a language-independent
    // uppercase mapping that's unique to Windows (albeit based on data from an
    // older Unicode spec). It only operates on individual UTF-16 code units so
    // surrogates are left unchanged. This uppercase mapping can potentially change
    // between Windows versions.
    //
    // 2. Perform an ordinal comparison of the strings. A comparison using ordinal
    // is just a comparison based on the numerical value of each UTF-16 code unit[3].
    //
    // Because the case-folding mapping is unique to Windows and not guaranteed to
    // be stable, we ask the OS to compare the strings for us. This is done by
    // calling `CompareStringOrdinal`[4] with `bIgnoreCase` set to `TRUE`.
    //
    // [1] https://docs.microsoft.com/en-us/dotnet/standard/base-types/best-practices-strings#choosing-a-stringcomparison-member-for-your-method-call
    // [2] https://docs.microsoft.com/en-us/dotnet/standard/base-types/best-practices-strings#stringtoupper-and-stringtolower
    // [3] https://docs.microsoft.com/en-us/dotnet/api/system.stringcomparison?view=net-5.0#System_StringComparison_Ordinal
    // [4] https://docs.microsoft.com/en-us/windows/win32/api/stringapiset/nf-stringapiset-comparestringordinal
    impl Ord for EnvKey {
        fn cmp(&self, other: &Self) -> cmp::Ordering {
            unsafe {
                let result = CompareStringOrdinal(
                    self.utf16.as_ptr(),
                    self.utf16.len() as _,
                    other.utf16.as_ptr(),
                    other.utf16.len() as _,
                    1, /* ignore case */
                );
                match result {
                    CSTR_LESS_THAN => cmp::Ordering::Less,
                    CSTR_EQUAL => cmp::Ordering::Equal,
                    CSTR_GREATER_THAN => cmp::Ordering::Greater,
                    // `CompareStringOrdinal` should never fail so long as the parameters are correct.
                    _ => panic!(
                        "comparing environment keys failed: {}",
                        std::io::Error::last_os_error()
                    ),
                }
            }
        }
    }
    impl PartialOrd for EnvKey {
        fn partial_cmp(&self, other: &Self) -> Option<cmp::Ordering> {
            Some(self.cmp(other))
        }
    }
    impl PartialEq for EnvKey {
        fn eq(&self, other: &Self) -> bool {
            if self.utf16.len() != other.utf16.len() {
                false
            } else {
                self.cmp(other) == cmp::Ordering::Equal
            }
        }
    }

    // Environment variable keys should preserve their original case even though
    // they are compared using a caseless string mapping.
    impl From<OsString> for EnvKey {
        fn from(k: OsString) -> Self {
            EnvKey {
                utf16: k.encode_wide().collect(),
                os_string: k,
            }
        }
    }

    impl From<String> for EnvKey {
        fn from(k: String) -> Self {
            OsString::from(k).into()
        }
    }

    impl From<EnvKey> for OsString {
        fn from(k: EnvKey) -> Self {
            k.os_string
        }
    }

    impl Borrow<OsStr> for EnvKey {
        fn borrow(&self) -> &OsStr {
            &self.os_string
        }
    }

    impl AsRef<OsStr> for EnvKey {
        fn as_ref(&self) -> &OsStr {
            &self.os_string
        }
    }
}

#[cfg(not(windows))]
mod imp {
    use super::*;

    pub(super) fn strip_unc_prefix(path: &Utf8Path) -> &Utf8Path {
        path
    }

    pub(super) type EnvKey = OsString;
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        cargo_config::test_helpers::{setup_include_dir, setup_temp_dir},
        errors::CargoConfigError,
    };
    use camino_tempfile::Utf8TempDir;
    use std::{ffi::OsStr, process::Command};

    #[test]
    fn test_env_var_precedence() {
        let dir = setup_temp_dir().unwrap();
        let dir_path = Utf8PathBuf::try_from(dir.path().canonicalize().unwrap()).unwrap();
        let dir_foo_path = dir_path.join("foo");
        let dir_foo_bar_path = dir_foo_path.join("bar");

        let configs = CargoConfigs::new_with_isolation(
            &[] as &[&str],
            &dir_foo_bar_path,
            &dir_path,
            Vec::new(),
        )
        .unwrap();
        let env = EnvironmentMap::new(&configs);
        let var = env
            .map
            .get(OsStr::new("SOME_VAR"))
            .expect("SOME_VAR is specified in test config");
        assert_eq!(var.value, "foo-bar-config");

        let configs = CargoConfigs::new_with_isolation(
            ["env.SOME_VAR=\"cli-config\""],
            &dir_foo_bar_path,
            &dir_path,
            Vec::new(),
        )
        .unwrap();
        let env = EnvironmentMap::new(&configs);
        let var = env
            .map
            .get(OsStr::new("SOME_VAR"))
            .expect("SOME_VAR is specified in test config");
        assert_eq!(var.value, "cli-config");

        let configs = CargoConfigs::new_with_isolation(
            [
                "env.SOME_VAR=\"cli-config-1\"",
                "env.SOME_VAR=\"cli-config-2\"",
            ],
            &dir_foo_bar_path,
            &dir_path,
            Vec::new(),
        )
        .unwrap();
        let env = EnvironmentMap::new(&configs);
        let var = env
            .map
            .get(OsStr::new("SOME_VAR"))
            .expect("SOME_VAR is specified in test config");
        assert_eq!(var.value, "cli-config-2");
    }

    /// Builds configs from a `.cargo` directory laid out by [`setup_include_dir`].
    ///
    /// The returned temp dir must be kept alive for as long as the configs are in use.
    fn include_configs(files: &[(&str, &str)]) -> (Utf8TempDir, CargoConfigs) {
        let dir = setup_include_dir(files).unwrap();
        let dir_path = Utf8PathBuf::try_from(dir.path().canonicalize().unwrap()).unwrap();
        let configs =
            CargoConfigs::new_with_isolation(&[] as &[&str], &dir_path, &dir_path, Vec::new())
                .unwrap();
        (dir, configs)
    }

    #[test]
    fn test_env_var_from_included_config() {
        // Cargo's `include` directive pulls in another config file. Its `[env]` entries must reach
        // the environment map just like entries in the including file.
        let (_dir, configs) = include_configs(&[
            (
                "config.toml",
                "include = [\"included.toml\"]\n\n[env]\nMAIN_VAR = \"from-main\"\n",
            ),
            ("included.toml", "[env]\nINCLUDED_VAR = \"from-included\"\n"),
        ]);
        let env = EnvironmentMap::new(&configs);

        assert_eq!(env.map[OsStr::new("INCLUDED_VAR")].value, "from-included");
        assert_eq!(env.map[OsStr::new("MAIN_VAR")].value, "from-main");
    }

    #[test]
    fn test_include_precedence() {
        // The including file wins over every file it includes, and a later entry in the include
        // array wins over an earlier one.
        let (_dir, configs) = include_configs(&[
            (
                "config.toml",
                "include = [\"first.toml\", \"second.toml\"]\n\n[env]\nSHARED = \"from-main\"\nONLY_MAIN = \"main\"\n",
            ),
            (
                "first.toml",
                "[env]\nSHARED = \"from-first\"\nAB = \"first\"\nONLY_FIRST = \"first\"\n",
            ),
            (
                "second.toml",
                "[env]\nSHARED = \"from-second\"\nAB = \"second\"\nONLY_SECOND = \"second\"\n",
            ),
        ]);
        let env = EnvironmentMap::new(&configs);

        assert_eq!(env.map[OsStr::new("SHARED")].value, "from-main");
        assert_eq!(env.map[OsStr::new("AB")].value, "second");
        assert_eq!(env.map[OsStr::new("ONLY_MAIN")].value, "main");
        assert_eq!(env.map[OsStr::new("ONLY_FIRST")].value, "first");
        assert_eq!(env.map[OsStr::new("ONLY_SECOND")].value, "second");
    }

    #[test]
    fn test_include_optional_missing_file_is_skipped() {
        let (_dir, configs) = include_configs(&[(
            "config.toml",
            "include = [{ path = \"missing.toml\", optional = true }]\n\n[env]\nMAIN_VAR = \"from-main\"\n",
        )]);
        let env = EnvironmentMap::new(&configs);

        assert_eq!(env.map[OsStr::new("MAIN_VAR")].value, "from-main");
    }

    #[test]
    fn test_include_required_missing_file_errors() {
        let dir = setup_include_dir(&[("config.toml", "include = [\"missing.toml\"]\n")]).unwrap();
        let dir_path = Utf8PathBuf::try_from(dir.path().canonicalize().unwrap()).unwrap();

        CargoConfigs::new_with_isolation(&[] as &[&str], &dir_path, &dir_path, Vec::new())
            .expect_err("a missing required include should be an error");
    }

    #[test]
    fn test_include_cycle_errors() {
        let dir = setup_include_dir(&[
            ("config.toml", "include = [\"included.toml\"]\n"),
            ("included.toml", "include = [\"config.toml\"]\n"),
        ])
        .unwrap();
        let dir_path = Utf8PathBuf::try_from(dir.path().canonicalize().unwrap()).unwrap();

        CargoConfigs::new_with_isolation(&[] as &[&str], &dir_path, &dir_path, Vec::new())
            .expect_err("config files that include each other should be an error");
    }

    #[test]
    fn test_include_non_toml_errors() {
        let dir = setup_include_dir(&[
            ("config.toml", "include = [\"not-a-config.txt\"]\n"),
            ("not-a-config.txt", ""),
        ])
        .unwrap();
        let dir_path = Utf8PathBuf::try_from(dir.path().canonicalize().unwrap()).unwrap();

        let error =
            CargoConfigs::new_with_isolation(&[] as &[&str], &dir_path, &dir_path, Vec::new())
                .expect_err("only .toml files may be included");

        assert!(
            matches!(error, CargoConfigError::IncludeNotToml { .. }),
            "expected IncludeNotToml, got: {error}"
        );
    }

    #[test]
    fn test_include_relative_resolves_against_the_defining_file() {
        // `relative = true` resolves against the parent of the directory holding the config file
        // that defined the variable, so an included file in a subdirectory has a different base
        // from the top-level config.
        let (dir, configs) = include_configs(&[
            ("config.toml", "include = [\"sub/included.toml\"]\n"),
            (
                "sub/included.toml",
                "[env]\nREL_VAR = { value = \"rel-target\", relative = true }\n",
            ),
        ]);
        let env = EnvironmentMap::new(&configs);

        let mut command = Command::new("test");
        env.apply_env(&mut command);
        let value = command
            .get_envs()
            .find(|(key, _)| *key == OsStr::new("REL_VAR"))
            .and_then(|(_, value)| value)
            .expect("REL_VAR should be set");

        let expected = dir.path().canonicalize().unwrap().join(".cargo/rel-target");
        assert_eq!(value, expected.as_os_str());
    }

    #[test]
    fn test_cli_env_var_relative() {
        let dir = setup_temp_dir().unwrap();
        let dir_path = Utf8PathBuf::try_from(dir.path().canonicalize().unwrap()).unwrap();
        let dir_foo_path = dir_path.join("foo");
        let dir_foo_bar_path = dir_foo_path.join("bar");

        CargoConfigs::new_with_isolation(
            ["env.SOME_VAR={value = \"path\", relative = true }"],
            &dir_foo_bar_path,
            &dir_path,
            Vec::new(),
        )
        .expect_err("CLI configs can't be relative");

        CargoConfigs::new_with_isolation(
            ["env.SOME_VAR.value=\"path\"", "env.SOME_VAR.relative=true"],
            &dir_foo_bar_path,
            &dir_path,
            Vec::new(),
        )
        .expect_err("CLI configs can't be relative");
    }

    #[test]
    fn test_relative_value_resolution() {
        const VAR: &str = "__NEXTEST_TEST_RELATIVE_VAR";

        let dir = camino_tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize_utf8().unwrap();
        let cwd = root.join("member");
        std::fs::create_dir_all(root.join(".cargo")).unwrap();
        std::fs::create_dir_all(cwd.join(".cargo")).unwrap();
        std::fs::write(
            root.join(".cargo/config.toml"),
            format!("[env]\n{VAR} = {{ value = \"root-file\", relative = true }}\n"),
        )
        .unwrap();
        // This file has a higher precedence than the one above, and doesn't set `relative`.
        std::fs::write(
            root.join("extra.toml"),
            format!("[env]\n{VAR} = {{ value = \"extra-file\" }}\n"),
        )
        .unwrap();

        let extra_path = root.join("extra.toml").into_string();
        let cli_value = format!("env.{VAR}.value=\"cli\"");
        let simplified_root = imp::strip_unc_prefix(&root);

        let cases: &[(&str, &[&str], Utf8PathBuf)] = &[
            (
                "value and relative from the same file",
                &[],
                simplified_root.join("root-file"),
            ),
            (
                "value from --config FILE, relative from a discovered file",
                &[&extra_path],
                relative_dir_for(&root.join("extra.toml"))
                    .expect("the temp dir has a parent")
                    .join("extra-file"),
            ),
            (
                "value from --config KEY=VALUE, relative from a discovered file",
                &[&cli_value],
                cwd.join("cli"),
            ),
            (
                "value from --config KEY=VALUE, with --config FILE also present",
                &[&extra_path, &cli_value],
                cwd.join("cli"),
            ),
        ];

        for (description, cli_configs, expected) in cases {
            let configs =
                CargoConfigs::new_with_isolation(*cli_configs, &cwd, &root, Vec::new()).unwrap();
            let mut command = Command::new("unused");
            EnvironmentMap::new(&configs).apply_env(&mut command);

            let actual = command
                .get_envs()
                .find_map(|(key, value)| (key == VAR).then_some(value))
                .flatten();
            assert_eq!(actual, Some(expected.as_os_str()), "{description}");
        }
    }

    #[test]
    #[cfg(unix)]
    fn test_relative_dir_for_unix() {
        assert_eq!(
            relative_dir_for("/foo/bar/.cargo/config.toml".as_ref()),
            Some("/foo/bar".as_ref()),
        );
        assert_eq!(
            relative_dir_for("/foo/bar/.cargo/config".as_ref()),
            Some("/foo/bar".as_ref()),
        );
        assert_eq!(
            relative_dir_for("/foo/bar/config".as_ref()),
            Some("/foo".as_ref())
        );
        assert_eq!(relative_dir_for("/foo/config".as_ref()), Some("/".as_ref()));
        assert_eq!(relative_dir_for("/config.toml".as_ref()), None);
    }

    #[test]
    #[cfg(windows)]
    fn test_relative_dir_for_windows() {
        assert_eq!(
            relative_dir_for("C:\\foo\\bar\\.cargo\\config.toml".as_ref()),
            Some("C:\\foo\\bar".as_ref()),
        );
        assert_eq!(
            relative_dir_for("C:\\foo\\bar\\.cargo\\config".as_ref()),
            Some("C:\\foo\\bar".as_ref()),
        );
        assert_eq!(
            relative_dir_for("C:\\foo\\bar\\config".as_ref()),
            Some("C:\\foo".as_ref())
        );
        assert_eq!(
            relative_dir_for("C:\\foo\\config".as_ref()),
            Some("C:\\".as_ref())
        );
        assert_eq!(relative_dir_for("C:\\config.toml".as_ref()), None);
    }
}
