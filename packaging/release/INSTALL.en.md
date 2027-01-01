# Install Prism

Work in a fresh directory **on Linux**. Use the files from a single release. Download `SHA256SUMS`, `SHA256SUMS.asc` and the packages you need. Verify the signature with a maintainer public key and fingerprint you already trust. Check that each selected file is listed and reports OK. The signed list also covers `manifest.json` with the source commit, file sizes and Android app signer digests.

```bash
gpg --verify SHA256SUMS.asc SHA256SUMS
sha256sum --check --ignore-missing SHA256SUMS
```

## Linux x86_64

Choose one package and keep only one version in the download directory.

| Package | Use |
| --- | --- |
| `phone-mcp-gateway-*-linux-x86_64.tar.gz` | Headless CLI and Gateway for SSH or servers |
| `phone-mcp-gateway-*-linux-x86_64-desktop.tar.gz` | Adds a panel and viewer. Requires compatible FFmpeg and desktop libraries for Wayland or X11 |
| `phone-mcp-gateway-*.pkg.tar.zst` | Arch Linux desktop. Install with `sudo pacman -U ./phone-mcp-gateway-*.pkg.tar.zst` in the download directory |

For a Linux tar archive, extract it in the download directory and make the tools available in this terminal. Skip this step if you installed the system package.

```bash
mkdir prism-linux
tar -xzf phone-mcp-gateway-*-linux-x86_64*.tar.gz -C prism-linux
export PATH="$PWD/prism-linux/usr/bin:$PATH"
```

## Android ARM64

The phone archive contains the daemon, standalone DEX, startup script, pairing relay and both flavors of the three apps. Use one flavor only. Connect one authorized ADB device for deployment.

```bash
mkdir prism-phone
tar -xzf prism-android-*-aarch64.tar.gz -C prism-phone
cd prism-phone
adb devices
```

In the same Linux terminal, check that only the target phone is listed as `device`. Open `README.en.md` in the extracted directory for the diagram and offline guide. Choose one path for installation or updates.

- **Without root** check that `adb shell id -u` reports `2000`. Follow `docs/guide/en/shell.md` to install and pair the three components and start the service with Shizuku or ADB.
- **With root** check that `su` and `service.d` work. Follow `docs/guide/en/root.md` to install or update.

Keep existing keys and skip initialization on upgrades. Both modes use Manager for approvals. Once connected, [try Calculator](https://kingwingfly.github.io/MCPify-Your-Android/en/start.html).

## Local clients on Android

With the phone service running, transfer `prism-termux-*-aarch64.tar.gz` and its `.sha256` to the phone. Follow `docs/guide/en/termux.md` in the Android archive. For a non-root service, use `./scripts/pair-termux.sh --mode shell` on Linux. Keep keys in the private client home. The x86_64 package is for emulator testing. Daily local use needs no desktop Gateway, viewer or LAN listener.
