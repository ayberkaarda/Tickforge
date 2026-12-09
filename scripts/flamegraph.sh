#!/usr/bin/env bash
# Records CPU flamegraphs of both books for the current release and writes them
# to web/public/flamegraphs/<version>/ (baseline.svg, dense.svg, manifest.json),
# where the web terminal's Latency page reads them.
#
# Runs the `flame` example (crates/engine/examples/flame.rs) in a Linux
# container, so it works from any host with Docker. Commit the output: one
# directory per release.
#
#   bash scripts/flamegraph.sh [commands] [rounds]
set -euo pipefail

cd "$(dirname "$0")/.."
version="$(sed -n 's/^version = "\(.*\)"/\1/p' Cargo.toml | head -n 1)"
toolchain="$(sed -n 's/^channel = "\(.*\)"/\1/p' rust-toolchain.toml)"
out="web/public/flamegraphs/$version"
commands="${1:-1000000}"
rounds="${2:-100}"

mkdir -p "$out"
# MSYS_NO_PATHCONV keeps Git Bash on Windows from rewriting the container paths.
MSYS_NO_PATHCONV=1 docker run --rm \
  -v "$(pwd):/src" \
  -v tickforge-flame-target:/target \
  -v tickforge-flame-cargo:/usr/local/cargo/registry \
  -e CARGO_TARGET_DIR=/target \
  -w /src \
  "rust:${toolchain}-bookworm" \
  cargo run --locked --release -p engine --example flame -- "/src/$out" "$commands" "$rounds"

echo "wrote $out"
