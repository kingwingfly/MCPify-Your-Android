#!/usr/bin/env bash
set -euo pipefail

ROOT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
VIEW_DIR="$ROOT_DIR/crates/phone-mcp-view"

TOOLCHAIN="${PHONE_MCP_VIEW_TOOLCHAIN:-+nightly}"
echo "[build-view] Building cross-platform native phone-mcp-view (gpui + FFmpeg, toolchain=${TOOLCHAIN})..."
cargo ${TOOLCHAIN} build --locked --release \
  --manifest-path "$VIEW_DIR/Cargo.toml" \
  --target-dir "$VIEW_DIR/target"

mkdir -p "$ROOT_DIR/target/release"
OUT_BIN="$ROOT_DIR/target/release/phone-mcp-view"
# Unlink before copy so Apple Silicon AMFI never SIGKILLs a reused Mach-O inode
rm -f "$OUT_BIN" && cp "$VIEW_DIR/target/release/phone-mcp-view" "$OUT_BIN"
file "$OUT_BIN"
ls -lh "$OUT_BIN"
