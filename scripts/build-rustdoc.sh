#!/usr/bin/env bash

set -e -o pipefail

# A denylist of crates to skip.
#
# libc emits ~14k HTML pages (one per constant), and is not a public dependency
# of nextest, so we strip it.
EXCLUDE_RE='^(libc)@'

# Build docs for all crates and direct dependencies. The gawk script turns e.g.
# "quick-junit v0.1.0" into "quick-junit@0.1.0".
#
# --cfg=doc_cfg makes these crates turn on the nightly doc_cfg feature, so each
# one must be listed in RUSTC_BOOTSTRAP, or rustdoc fails on stable with E0554.
cargo tree --depth 1 -e normal --prefix none \
    | gawk '{ gsub(" v", "@", $0); printf("%s\n", $1); }' \
    | grep -Ev "$EXCLUDE_RE" \
    | xargs printf -- '-p %s\n' \
    | RUSTC_BOOTSTRAP=nextest_metadata,camino,guppy,iddqd,owo_colors RUSTDOCFLAGS="${RUSTDOCFLAGS:-} --cfg=doc_cfg" xargs cargo doc --no-deps --lib --all-features
