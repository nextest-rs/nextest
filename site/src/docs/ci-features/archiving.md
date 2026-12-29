---
icon: material/archive-cog
description: Archiving and reusing builds to run on another machine.
---

# Archiving and reusing builds

In some cases, it can be useful to separate out building tests from running them. Nextest supports archiving builds on one machine, and then extracting the archive to run tests on another machine.

## Terms

- **Build machine:** The computer that builds tests.
- **Target machine:** The computer that runs tests.

## Use cases

- **Cross-compilation.** The build machine has a different architecture, or runs a different operating system, from the target machine.
- **Test partitioning.** Build once on the build machine, then [partition test execution](partitioning.md) across multiple target machines.
- **Saving execution time on more valuable machines.** For example, build tests on a regular machine, then run them on a machine with a GPU attached to it.

## Requirements

- **The project source must be checked out to the same revision on the target machine.** This might be needed for test fixtures and other assets, and nextest sets the right working directory relative to the workspace root when executing tests.
- **It is your responsibility to transfer over the archive.** Use the examples below as a template.
- **Nextest must be installed on the target machine.** For best results, use the same version of nextest on both machines.

### Non-requirements

- **Cargo does not need to be installed on the target machine.** If `cargo` is unavailable, replace `cargo nextest` with `cargo-nextest nextest` in the following examples.

## Creating archives

Use this command to create archives:

```shell
cargo nextest archive --archive-file <name-of-archive.tar.zst>
```

This command creates an archive with the following contents:

- Cargo-related metadata, at the location `target/nextest/cargo-metadata.json`.
- Metadata about test binaries, at the location `target/nextest/binaries-metadata.json`.
- All test binaries.
- Other relevant files:

  - Dynamic libraries that test binaries might link to.
  - Non-test binaries used by integration tests.
  - <!-- md:version 0.9.66 --> Build script output directories for workspace packages that have associated test binaries.

    Currently, `OUT_DIR`s are only archived one level deep to avoid bloating archives too much. In the future, we may add configuration to archive more or less of the output directory. If you have a use case that would benefit from this, please [file an issue](https://github.com/nextest-rs/nextest/issues/new).

!!! info "Source code"

    Currently, **archives do not include the source code for your project.** It is your responsibility to ensure that the source code for your workspace is transferred over to the target machine and has the same contents.

    Support for this may be added in the future, though there are some tricky matters to handle such as whether to transfer over untracked and ignored files.

Currently, the only format supported is a Zstandard-compressed tarball (`.tar.zst`).

### Filtering test binaries from an archive

<!-- md:version 0.9.109 -->

In some cases, you may wish to include only a subset of test binaries in an archive.

One option is to not build those binaries in the first place, using Cargo's `--package` and `--workspace --exclude` options.

If you would like to build _many_ test binaries but only archive _a subset_ of them, nextest supports using [`--filterset` or `-E`](../filtersets/index.md) to filter the set of test binaries.

For example, to build an entire workspace, but only archive the reverse transitive dependencies of `db-test-utils`, run:

```shell
cargo nextest archive --workspace -E 'rdeps(db-test-utils)' --archive-file archive.tar.zst
```

### Adding extra files to an archive

<!-- md:version 0.9.70 -->

Archives can also have extra files included in them. This can be useful if your
build process creates artifacts outside of Cargo that are required for Rust tests.

Use the `profile.<profile-name>.archive.include` configuration option for this. For example:

```toml title="Extra archive files in .config/nextest.toml"
[profile.default]
archive.include = [
    { path = "my-extra-path", relative-to = "target" },
    { path = "other-path", relative-to = "target", depth = 2, on-missing = "error" },
]
```

`archive.include` takes a list of tables, with the following parameters:

- `path` — Path to include, relative to `relative-to`.
- `relative-to` — Base directory `path` is interpreted relative to. Currently, only `"target"` is
  supported, to indicate the target directory.
- `depth` — Maximum recursion depth for directories: a non-negative integer, or `"infinite"`. The
  default is 16, which should cover most non-degenerate use cases.
- `on-missing` — What to do if `path` is missing. One of `"warn"` (default), `"ignore"`, or
  `"error"`.

Archives only contain regular files and directories. If `path` is a symbolic link, it is archived as
the file or directory it points to. Within an included directory, a symbolic link to a file is
archived as that file, and a symbolic link to a directory is skipped with a warning, so that
extracting the archive doesn't put a real directory where a tool such as Cargo expects a link.

> NOTE: The following features are not currently supported:
>
> - Excluding subdirectories ([#1456]).
> - Paths relative to something other than the target directory ([#1457]).
> - Per-test-binary and per-platform overrides ([#1460]).
>
> Help on any of these would be greatly appreciated!

[#1456]: https://github.com/nextest-rs/nextest/issues/1456
[#1457]: https://github.com/nextest-rs/nextest/issues/1457
[#1460]: https://github.com/nextest-rs/nextest/issues/1460

## Running tests from archives

`cargo nextest list` and `run` support an `--archive-file` option. This option accepts archives created by `cargo nextest archive`.

By default, archives are extracted to a temporary directory, and nextest remaps paths to use the new
target directory. To specify the directory archives should be extracted to, use the `--extract-to`
option.

<!-- md:version 0.9.155 --> By default, archives don't include the contents of [`CARGO_TARGET_TMPDIR`][cargo-target-tmpdir]. Nextest creates this directory when it extracts an archive. Tests that use this environment variable don't have relocatable target directories. For more, see [_Making tests relocatable_](#making-tests-relocatable).

[cargo-target-tmpdir]: https://doc.rust-lang.org/cargo/reference/environment-variables.html#environment-variables-cargo-sets-for-crates

### Specifying a new location for the source code

By default, nextest expects the workspace's source code to be in the same location on both the build and target machines. To specify a new location for the workspace, use the `--workspace-remap <path-to-workspace-root>` option with the `list` or `run` commands.

## Example: Simple build/run split

1. Build and archive tests:

   Here you should specify all the options you would normally use to build your tests.

   ```shell
   cargo nextest archive --workspace --all-features --archive-file my-archive.tar.zst
   ```

2. Run the tests:

   Archive keeps the options used to build the tests, so you **should not** specify them again.

   ```shell
   cargo nextest run --archive-file my-archive.tar.zst
   ```

## Example: Use in GitHub Actions

See [this working example](https://github.com/nextest-rs/reuse-build-partition-example/blob/main/.github/workflows/ci.yml) for how to reuse builds and [partition test runs](partitioning.md) on GitHub Actions.

## Example: Cross-compilation

While cross-compiling code, some tests may need to be run on the host platform. (See [_Filtering by build platform_](../selecting.md#filtering-by-build-platform) for more.)

### On the build machine

1. Build and run host-only tests:

   ```shell
   cargo nextest run --target <TARGET> -E 'platform(host)'
   ```

2. Archive tests:

   ```shell
   cargo nextest archive --target <TARGET> --archive-file my-archive.tar.zst
   ```

3. Copy `my-archive.tar.zst` to the target machine.

### On the target machine

1. Check out the project repository to a path `<REPO-PATH>`, to the same revision as the build machine.
2. List target-only tests:

   ```shell
   cargo nextest list -E 'platform(target)' \
       --archive-file my-archive.tar.zst \
       --workspace-remap <REPO-PATH>
   ```

3. Run target-only tests:

   ```shell
   cargo nextest run -E 'platform(target)' \
       --archive-file my-archive.tar.zst \
       --workspace-remap <REPO-PATH>
   ```

## Manually creating your own archives

You can also create and manage your own archives, with the following options to `cargo nextest list` and `run`:

`--binaries-metadata`
: The path to JSON metadata generated by `cargo nextest list --list-type binaries-only --message-format json`.

`--target-dir-remap`
: A possible new location for the target directory. Requires `--binaries-metadata`.

`--cargo-metadata`
: The path to JSON metadata generated by `cargo metadata --format-version 1`.

    <!-- md:version 0.9.138 --> If the Cargo metadata contains a single default member, e.g., if the metadata was generated with `--manifest-path <path/to/package/Cargo.toml>`, and if `--binaries-metadata` isn't provided, then the build will be anchored to that member's `Cargo.toml` rather than the workspace root.

## Making tests relocatable

Some tests may need to be modified to handle changes in the workspace and target directories. Some common situations:

- To obtain the path to the source directory, Cargo provides the `CARGO_MANIFEST_DIR` option at both build time and runtime. For relocatable tests, use the value of `CARGO_MANIFEST_DIR` at runtime. This means `std::env::var("CARGO_MANIFEST_DIR")`, not `env!("CARGO_MANIFEST_DIR")`.

  If the workspace is remapped, nextest automatically sets `CARGO_MANIFEST_DIR` to the new location.

- To obtain the path to a crate's executables, Cargo provides the [`CARGO_BIN_EXE_<name>`][cargo-bin-exe] option to integration tests and benchmarks at build time. To make tests relocatable, use one of the below environment variables _at runtime_:

  - <!-- md:version 0.9.113 --> `NEXTEST_BIN_EXE_<name>`, with hyphens in the name replaced with underscores. (For example, to get the path to a binary named `my-program`, use `NEXTEST_BIN_EXE_my_program`.)
  
    Because some shells and [debuggers](../integrations/debuggers-tracers.md) drop [environment variables with hyphens in their names](https://unix.stackexchange.com/a/23714), the underscore form is recommended when possible.

  - `NEXTEST_BIN_EXE_<name>`, where hyphens in the name are preserved as-is.
  - <!-- md:version 0.9.130 --> `CARGO_BIN_EXE_<name>`, where hyphens in the name are preserved as-is. This matches `cargo test` in Rust 1.94 and above (though nextest sets this variable on all Rust versions).

- <!-- md:version 0.9.155 --> The [`CARGO_TARGET_TMPDIR`][cargo-target-tmpdir] environment variable is only set at build time, so tests that use it don't have relocatable target directories. (If the target directory is at the same path on the target machine, tests that use this environment variable will work.)

  To make tests relocatable, create a temporary directory at runtime instead.

[cargo-bin-exe]: https://doc.rust-lang.org/cargo/reference/environment-variables.html#environment-variables-cargo-sets-for-crates

## Options and arguments for `cargo nextest archive`

=== "Summarized output"

    The output of `cargo nextest archive -h`:

    === "Colorized"

        ```bash exec="true" result="ansi"
        CLICOLOR_FORCE=1 cargo nextest archive -h | ../scripts/strip-hyperlinks.sh
        ```

    === "Plaintext"

        ```bash exec="true" result="text"
        cargo nextest archive -h | ../scripts/strip-ansi.sh | ../scripts/strip-hyperlinks.sh
        ```

=== "Full output"

    The output of `cargo nextest archive --help`:

    === "Colorized"

        ```bash exec="true" result="ansi"
        CLICOLOR_FORCE=1 cargo nextest archive --help | ../scripts/strip-hyperlinks.sh
        ```

    === "Plaintext"

        ```bash exec="true" result="text"
        cargo nextest archive --help | ../scripts/strip-ansi.sh | ../scripts/strip-hyperlinks.sh
        ```
