#!/usr/bin/env bash
# On every change: format → clippy → test (Linux / macOS counterpart of check.ps1).
# Stops at the first failure.
set -euo pipefail
cd "$(dirname "$0")"

echo '== cargo fmt --check'
cargo fmt --all --check

echo '== cargo clippy'
cargo clippy --workspace --all-targets -- -D warnings

echo '== cargo test'
cargo test --workspace

echo 'OK: fmt + clippy + test passed.'
