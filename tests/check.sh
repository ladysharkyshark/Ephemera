#!/usr/bin/env bash
set -euo pipefail

cargo fmt --all --check
cargo build --quiet --locked --workspace
cargo clippy --quiet --locked --workspace --all-targets -- -D warnings
cargo test --quiet --locked --workspace
daemon="${CARGO_TARGET_DIR:-target}/debug/ephemerad"
python3 tests/headless.py "$daemon"
python3 tests/subscriptions.py "$daemon"

# Drive the Wayland client through a fresh instance of the same loopback
# DVR used above by the GStreamer packet and playback tests.
EPHEMERA_TEST_DESKTOP="$(realpath "${CARGO_TARGET_DIR:-target}/debug/ephemera-desktop")" \
    PYTHONDONTWRITEBYTECODE=1 \
    cargo test --quiet --locked -p ephemerad --bin ephemerad growing_source_dvr
EPHEMERA_TEST_DESKTOP="$(realpath "${CARGO_TARGET_DIR:-target}/debug/ephemera-desktop")" \
    EPHEMERA_DVR_CATCH_UP=1 \
    PYTHONDONTWRITEBYTECODE=1 \
    cargo test --quiet --locked -p ephemerad --bin ephemerad growing_source_dvr
