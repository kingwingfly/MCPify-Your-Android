#!/usr/bin/env bash
set -euo pipefail

ROOT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$ROOT_DIR"

echo "[build-mac] Building native macOS phone-mcp-proxy and phone-mcp-ctl..."
# Unlink previous Mach-O binaries before linking so Apple Silicon AMFI never SIGKILLs a reused inode
rm -f "$ROOT_DIR/target/release/phone-mcp-proxy" "$ROOT_DIR/target/release/phone-mcp-ctl"
cargo build --release -p phone-mcp-proxy -p phone-mcp-ctl --target-dir "$ROOT_DIR/target"

for bin in phone-mcp-proxy phone-mcp-ctl; do
  path="$ROOT_DIR/target/release/$bin"
  file "$path"
  ls -lh "$path"
done
