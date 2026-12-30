#!/usr/bin/env bash

set -e -o pipefail

# The site serves its own copies of these charts because
# raw.githubusercontent.com limits requests, and is blocked on some networks.
charts_url="https://raw.githubusercontent.com/nextest-rs/download-stats/main/charts"
output_dir="site/src/static/download-stats"

mkdir -p "$output_dir"
for file in \
    source-comparison.png \
    source-comparison-dark.png \
    cumulative-total.png \
    cumulative-total-dark.png \
    social-card.png; do
    curl --fail --silent --show-error --location --retry 5 --retry-all-errors \
        --output "$output_dir/$file" "$charts_url/$file"
done
