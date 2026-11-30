#!/usr/bin/env bash
# Builds the CLI and runs `provenance setup`, which also makes the TLS key
# the app pins. Safe to run again: every step
# skips what already exists, except the location setup, which is redone when
# its parameters are for an older circuit.
set -euo pipefail
# shellcheck source=lib.sh
source "$(dirname "${BASH_SOURCE[0]}")/lib.sh"
cd "$ROOT"

command -v go >/dev/null 2>&1 || die "go is not installed"
command -v cargo >/dev/null 2>&1 || die "cargo not found; install the toolchain in rust-toolchain.toml with rustup"

say "building the provenance CLI"
cargo build --release -p provenance

say "provenance setup"
"$PROVENANCE" setup

say "ready"
echo "    scripts/demo.sh phone   capture with the app, prove and verify on this laptop"
echo "    scripts/demo.sh         the laptop-only demo and every attack"
