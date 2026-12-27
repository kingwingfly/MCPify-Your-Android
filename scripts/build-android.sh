#!/usr/bin/env bash
set -euo pipefail

ROOT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$ROOT_DIR"

export AWS_LC_SYS_NO_JITTER_ENTROPY=1
# Explicit target flags keep host-only Linux linker settings (e.g. mold) out of rust-lld.
unset CARGO_ENCODED_RUSTFLAGS
export RUSTFLAGS="-C linker=rust-lld -C linker-flavor=ld.lld -C link-self-contained=yes"

# Ensure Zig/zigbuild caches work inside restricted or clean environments
export XDG_CACHE_HOME="${XDG_CACHE_HOME:-/tmp/zigbuild-cache}"
export ZIG_GLOBAL_CACHE_DIR="${ZIG_GLOBAL_CACHE_DIR:-/tmp/zig-global-cache}"
export ZIG_LOCAL_CACHE_DIR="${ZIG_LOCAL_CACHE_DIR:-/tmp/zig-local-cache}"

echo "[build-android] Building static aarch64-unknown-linux-musl phone-mcpd (CNSA 2.0 PQC, zero NDK)..."
cargo zigbuild --locked --release --target aarch64-unknown-linux-musl -p phone-mcp-daemon --target-dir "$ROOT_DIR/target"

BIN="$ROOT_DIR/target/aarch64-unknown-linux-musl/release/phone-mcpd"
if [[ ! -f "$BIN" ]]; then
  echo "[build-android] ERROR: expected binary not found at $BIN" >&2
  exit 1
fi

file "$BIN"
ls -lh "$BIN"
