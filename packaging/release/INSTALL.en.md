# Install Prism

Use the files from a single release. Download `SHA256SUMS`, `SHA256SUMS.asc` and the packages you need. Verify the signature with a maintainer public key and fingerprint you already trust. Check that each selected file is listed and reports OK. The signed list also covers `manifest.json` with the source commit, file sizes and Android app signer digests.

```bash
gpg --verify SHA256SUMS.asc SHA256SUMS
sha256sum --check --ignore-missing SHA256SUMS
```

## Linux x86_64

Choose one package and keep only one version in the download directory.

| Package | Use |
| --- | --- |
| `phone-mcp-gateway-*.pkg.tar.zst` | Arch Linux desktop. Install with `sudo pacman -U ./phone-mcp-gateway-*.pkg.tar.zst` |
| `phone-mcp-gateway-*-linux-x86_64-desktop.tar.gz` | CLI, Gateway, panel and viewer. Needs FFmpeg and desktop dependencies for Wayland or X11 |
| `phone-mcp-gateway-*-linux-x86_64.tar.gz` | Headless CLI and Gateway for SSH or servers |

Extract tar archives into clean directories and add the extracted `usr/bin` to `PATH`. Install the packaged `usr/` tree according to your distribution for a persistent service.

## Android ARM64

The phone archive contains the daemon, standalone DEX, startup script, pairing relay and both flavors of the three apps. Use one flavor only. Connect one authorized ADB device for deployment.

```bash
mkdir prism-phone
tar -xzf prism-android-*-aarch64.tar.gz -C prism-phone
cd prism-phone
adb devices
```

For a **fresh rooted phone** with working `su` and `service.d`, run the following in the extracted directory. For upgrades, skip initialization and follow `docs/guide/en/root.md` in the archive.

```bash
phone-mcp-ctl deploy --repo-dir . --mode root --no-restart
phone-mcp-ctl agent init
adb shell "su -c '/data/adb/service.d/90-phone-mcpd.sh'"
phone-mcp-ctl status --mode root
```

Without root, check that `adb shell id -u` reports `2000` and follow `docs/guide/en/shell.md`. Start with `README.en.md` for the offline guide or [try Calculator](https://kingwingfly.github.io/MCPify-Your-Android/en/start.html).

## Local clients on Android

With the root service running, transfer `prism-termux-*-aarch64.tar.gz` and its `.sha256` to the phone. Follow `docs/guide/en/termux.md` in the Android archive. Keep keys in the private client home. The x86_64 package is for emulator testing. Daily local use needs no desktop Gateway, viewer or LAN listener.
