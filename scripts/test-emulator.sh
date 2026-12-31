#!/usr/bin/env bash
# One disposable x86 Android guest. Never select a USB device or a user's AVD.
set -euo pipefail
cd "$(dirname "$0")/.."
usage="Usage: $0 [--skip-build] [--touch | --viewer | --chat [--editor] [--client codex|agy]]"
build=1
chat=0
touch_args=()
client=()
editor=()
viewer=()
while (($#)); do
  case "$1" in
    --skip-build) build=0 ;;
    --chat) chat=1 ;;
    --viewer) viewer=(--viewer) ;;
    --editor) editor=(--editor) ;;
    --touch) touch_args=(--touch) ;;
    --client)
      [[ ${2:-} == codex || ${2:-} == agy ]] || { echo "$usage" >&2; exit 2; }
      client=(--client "$2")
      shift ;;
    -h|--help) echo "$usage"; echo 'Only --client uses the local login and model quota.'; exit 0 ;;
    *) echo "$usage" >&2; exit 2 ;;
  esac
  shift
done
((chat + ${#viewer[@]} + ${#touch_args[@]} <= 1)) || { echo "$usage" >&2; exit 2; }
if ((${#touch_args[@]})); then
  python3 -c 'from PIL import Image, ImageChops' || { echo 'Touch calibration requires Pillow.' >&2; exit 1; }
fi
((chat || (!${#client[@]} && !${#editor[@]}))) || { echo "$usage" >&2; exit 2; }
[[ $(uname -sm) == 'Linux x86_64' && -r /dev/kvm && -w /dev/kvm ]] || {
  echo 'Linux x86_64 and access to /dev/kvm are required.' >&2; exit 1;
}
if ((${#viewer[@]})); then
  chat=1  # Share the signed Manager and offline app fixture.
  command -v dbus-daemon >/dev/null && command -v gnome-shell >/dev/null || {
    echo 'Viewer test needs GNOME Shell, D-Bus and a working Vulkan driver.' >&2; exit 1;
  }
fi
for tool in adb curl unzip python3 flock; do
  command -v "$tool" >/dev/null || { echo "Missing tool: $tool" >&2; exit 1; }
done
cache="$PWD/target/emulator-cache-$UID"
mkdir -p "$cache"
chmod 700 "$cache"
exec 9>"$cache/test.lock"
flock -n 9 || { echo 'An emulator test is already running.' >&2; exit 1; }
if ((build)); then
  ./scripts/build-linux.sh
  if ((${#viewer[@]})); then ./scripts/build-view.sh; fi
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
    if ((chat)); then
      # Only this test binary accepts the userdebug emulator's pre-opened worker pipes.
      cargo zigbuild --locked --target "$triple" -p phone-mcp-daemon --target-dir "$cache/build" \
        --tests --bin phone-mcpd --message-format=json-render-diagnostics |
        python3 -c 'import json, subprocess, sys
binary, = [r["executable"] for r in map(json.loads, sys.stdin)
           if r.get("executable") and r["profile"]["test"] and r["target"]["name"] == "phone-mcpd"]
subprocess.run(["strip", "-o", sys.argv[1], binary], check=True)' "$cache/chat-guest"
    fi
  )
  python3 phone-vd-host/build.py
  python3 phone-bridge/build.py
  python3 scripts/emulator_input.py "${touch_args[@]}"
fi
python3 scripts/check-apks.py
if ((chat)); then
  exec python3 -u scripts/test-chat.py "${viewer[@]}" "${client[@]}" "${editor[@]}"
fi
exec python3 -u scripts/test-emulator.py "${touch_args[@]}"
