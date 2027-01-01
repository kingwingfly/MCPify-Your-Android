#!/usr/bin/env bash
# Stage an explicit allowlist. Never package a profile or any other build output.
set -euo pipefail
cd "$(dirname "$0")/.."
umask 022
arch=false
view=()
for arg in "$@"; do
    case "$arg" in
        --arch) arch=true ;;
        --with-view) view=(--with-view) ;;
        *) echo "Usage: $0 [--arch] [--with-view]" >&2; exit 2 ;;
    esac
done
if "$arch"; then
    [[ $(uname -m) == x86_64 ]] && command -v makepkg >/dev/null || {
        echo "Arch packages require x86_64 and makepkg." >&2
        exit 1
    }
fi
./scripts/build-linux.sh "${view[@]}"
version=$(awk -F'"' '/^version = / {print $2; exit}' Cargo.toml)
[[ -n "$version" && "$(sed -n 's/^pkgver=//p' packaging/arch/PKGBUILD)" == "$version" ]] || {
    echo "Linux and workspace versions do not match." >&2
    exit 1
}
out="$PWD/target/packages"
mkdir -p "$out"
work=$(mktemp -d)
trap 'rm -rf -- "$work"' EXIT
root="$work/root/usr"
install -Dm755 -t "$root/bin" target/release/phone-mcp-{proxy,ctl}
if ((${#view[@]})); then
    install -Dm755 -t "$root/bin" target/release/phone-mcp-view
    install -Dm644 -t "$root/share/applications" packaging/linux/io.local.phonemcp.{Gateway,Viewer}.desktop
    install -Dm644 -t "$root/share/icons/hicolor/scalable/apps" packaging/linux/io.local.phonemcp.Gateway.svg
    install -Dm644 artwork/display.svg "$root/share/icons/hicolor/scalable/apps/io.local.phonemcp.Viewer.svg"
fi
install -Dm644 -t "$root/lib/systemd/user" packaging/linux/phone-mcp-gateway.service
install -Dm644 -t "$root/share/doc/phone-mcp-gateway" packaging/linux/gateway.example.toml
if "$arch"; then
    install -m644 packaging/arch/PKGBUILD "$work/"
    (cd "$work" && PKGDEST="$out" PKGEXT='.pkg.tar.zst' makepkg --force --nosign)
    package=$(cd "$work" && PKGDEST="$out" PKGEXT='.pkg.tar.zst' makepkg --packagelist)
    printf 'Install with\n'
    printf '%q ' sudo pacman -U "$package"
    printf '\n'
else
    variant=""
    if ((${#view[@]})); then variant="-desktop"; fi
    package="$out/phone-mcp-gateway-$version-linux-$(uname -m)$variant.tar.gz"
    tar --owner=0 --group=0 --numeric-owner -C "$work/root" -czf "$package" usr
    printf '%s\n' "$package"
fi
