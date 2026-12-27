#!/usr/bin/env bash
# One disposable x86 Android guest. Never select a USB device or a user's AVD.
set -euo pipefail
cd "$(dirname "$0")/.."
case "$*" in
  ""|--skip-build) ;;
  -h|--help) echo "Usage: $0 [--skip-build]  # reuse local Linux, emulator and APK builds"; exit 0 ;;
  *) echo "Usage: $0 [--skip-build]" >&2; exit 2 ;;
esac
[[ $(uname -sm) == 'Linux x86_64' && -r /dev/kvm && -w /dev/kvm ]] || {
  echo 'Linux x86_64 and access to /dev/kvm are required.' >&2; exit 1;
}
for tool in adb curl unzip python3 flock; do
  command -v "$tool" >/dev/null || { echo "Missing tool: $tool" >&2; exit 1; }
done
cache="$PWD/target/emulator-cache-$UID"
mkdir -p "$cache"
chmod 700 "$cache"
exec 9>"$cache/test.lock"
flock -n 9 || { echo 'An emulator test is already running.' >&2; exit 1; }
if [[ $# == 0 ]]; then
  ./scripts/build-linux.sh
  triple=x86_64-unknown-linux-musl
  if [[ ! -d "$(rustc --print target-libdir --target "$triple")" ]]; then
    rustup target add "$triple"
  fi
  (
    if ! command -v cargo-zigbuild >/dev/null; then
      export PATH="$cache/tools/bin:$PATH"
      if ! command -v cargo-zigbuild >/dev/null; then
        cargo install --locked --root "$cache/tools" --version 0.25.1 cargo-zigbuild
      fi
    fi
    export AWS_LC_SYS_NO_JITTER_ENTROPY=1
    unset CARGO_ENCODED_RUSTFLAGS
    export RUSTFLAGS="-C linker=rust-lld -C linker-flavor=ld.lld -C link-self-contained=yes"
    cargo zigbuild --locked --target "$triple" -p phone-mcp-daemon --target-dir "$cache/build"
    strip -o "$cache/phone-mcpd" "$cache/build/$triple/debug/phone-mcpd"
  )
  python3 phone-vd-host/build.py
  python3 phone-bridge/build.py
  python3 scripts/emulator_input.py
fi
python3 scripts/check-apks.py
exec python3 -u scripts/test-emulator.py
