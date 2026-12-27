#!/usr/bin/env bash
set -euo pipefail
cd "$(dirname "$0")/.."
[[ $(uname -s) == Linux ]] || { echo "Requires Linux" >&2; exit 1; }
case "$*" in
  ""|--with-view) ;;
  *) echo "Usage: $0 [--with-view]" >&2; exit 2 ;;
esac
cargo build --locked --release --target-dir target -p phone-mcp-proxy -p phone-mcp-ctl
for bin in phone-mcp-proxy phone-mcp-ctl; do
  file "target/release/$bin"
  "target/release/$bin" --help >/dev/null
done
deps=$(ldd target/release/phone-mcp-proxy)
if grep -Eiq 'lib(gtk|gdk|X11|wayland|avcodec|avformat|avutil|swscale)|not found' <<<"$deps"; then
  echo "Unexpected headless proxy linkage" >&2
  echo "$deps" >&2
  exit 1
fi
if [[ $* == --with-view ]]; then
  bash scripts/build-view.sh
fi
