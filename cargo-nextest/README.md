<!-- cargo-sync-rdme title [[ -->
# cargo-nextest
<!-- cargo-sync-rdme ]] -->
<!-- cargo-sync-rdme badge [[ -->
![License: Apache-2.0 OR MIT](https://img.shields.io/crates/l/cargo-nextest.svg?)
[![crates.io](https://img.shields.io/crates/v/cargo-nextest.svg?logo=rust)](https://crates.io/crates/cargo-nextest)
[![docs.rs](https://img.shields.io/docsrs/cargo-nextest.svg?logo=docs.rs)](https://docs.rs/cargo-nextest)
[![Rust: ^1.91.0](https://img.shields.io/badge/rust-%5E1.91.0-93450a.svg?logo=rust)](https://doc.rust-lang.org/cargo/reference/manifest.html#the-rust-version-field)
<!-- cargo-sync-rdme ]] -->
[![Documentation (main)](https://img.shields.io/badge/docs-main-purple)](https://nexte.st/rustdoc/cargo_nextest)
[![Changelog](https://img.shields.io/badge/changelog-latest-blue)](https://nexte.st/CHANGELOG)
<!-- cargo-sync-rdme rustdoc [[ -->
cargo-nextest is a next-generation test runner for Rust.

For documentation and usage, see [the nextest site](https://nexte.st).

## Installation

To install nextest binaries (quicker), see [*Pre-built
binaries*](https://nexte.st/docs/installation/pre-built-binaries).

To install from source, run:

````sh
cargo install --locked cargo-nextest
````

**The `--locked` flag is required.** Builds without `--locked` are, and will
remain, broken.

## Minimum supported Rust versions

Nextest has two minimum supported Rust versions (MSRVs): one for *building*
nextest itself, and one for *running tests* with `cargo nextest run`.

For more information about the MSRVs and the stability policy around them,
see [*Minimum supported Rust
versions*](https://nexte.st/docs/stability/#minimum-supported-rust-versions)
on the nextest site.
<!-- cargo-sync-rdme ]] -->

## Contributing

See the [contributing guide](https://nexte.st/docs/contributing/) for how to help out.

## License

This project is available under the terms of either the [Apache 2.0 license](../LICENSE-APACHE) or
the [MIT license](../LICENSE-MIT).

<!--
Parts of README.md are generated from the crate's documentation by cargo-sync-rdme. To regenerate,
run `just generate-readmes` from the repository root.
-->
