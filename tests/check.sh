#!/usr/bin/env bash
set -euo pipefail

cargo fmt --all --check
cargo build --quiet --locked --workspace
cargo clippy --quiet --locked --workspace --all-targets -- -D warnings
cargo test --quiet --locked --workspace
daemon="${CARGO_TARGET_DIR:-target}/debug/ephemerad"
python3 tests/headless.py "$daemon"
python3 tests/subscriptions.py "$daemon"
