#!/usr/bin/env bash
# Self-contained command line programs for Android. No systemd, ADB or GUI in the archive.
set -euo pipefail
umask 022
cd "$(dirname "$0")/.."
arch=${1:-aarch64}
[[ $# -le 1 && ($arch == aarch64 || $arch == x86_64) ]] || {
    echo "Usage: $0 [aarch64|x86_64]" >&2
    exit 2
}
triple="$arch-unknown-linux-musl"
export AWS_LC_SYS_NO_JITTER_ENTROPY=1
unset CARGO_ENCODED_RUSTFLAGS
export RUSTFLAGS="-C linker=rust-lld -C linker-flavor=ld.lld -C link-self-contained=yes"
cargo zigbuild --locked --release --target "$triple" --target-dir target \
    -p phone-mcp-proxy -p phone-mcp-ctl
out="$PWD/target/packages"
mkdir -p "$out"
stage=$(mktemp -d)
trap 'rm -rf -- "$stage"' EXIT
for tool in phone-mcp-ctl phone-mcp-proxy; do
    bin="target/$triple/release/$tool"
    headers=$(readelf -lWd "$bin")
    if grep -Eq 'INTERP|NEEDED' <<<"$headers"; then
        echo "Expected a static $tool" >&2
        exit 1
    fi
    install -m 0755 "$bin" "$stage/$tool"
done
install -m 0644 packaging/termux/setup.sh "$stage/"
version=$(awk -F'"' '/^version = / {print $2; exit}' Cargo.toml)
[[ -n "$version" ]]
package="prism-termux-$version-$arch.tar.gz"
tar --owner=0 --group=0 --numeric-owner --mtime=@0 -C "$stage" -czf "$out/$package" \
    phone-mcp-ctl phone-mcp-proxy setup.sh
cd "$out"
sha256sum "$package" | tee "$package.sha256"
