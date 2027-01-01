# Android shell and Shizuku

Tested on the Android 16 emulator. A full run on a non-root ARM64 phone is still pending. The service shares Android shell privileges with ADB and Shizuku. Only authorize trusted devices and apps. The computer manages identities and package scope. Ordinary actions follow that scope. Sensitive actions require explicit MCP client confirmation and fail if the client does not support it or declines. The root Manager’s approval and LAN controls are unavailable.

## Deploy and restrict access

[Get the files](build.md) and connect one fresh device. Check that the first line returns `2000` before continuing. Skip initialization for an existing installation and reuse an existing profile. Stop if the installer detects the root flavor. Switching flavors does not migrate your data.

```bash
adb shell id -u
profile="$HOME/.config/phone-mcp/agents/shell-office"
phone-mcp-ctl deploy --repo-dir . --mode shell
phone-mcp-ctl agent init --mode shell
phone-mcp-ctl --pki-dir "$profile/pki" agent enroll --mode shell --name shell-office
```

Limit the identity to your test app before connecting it. Substitute your Calculator package name if necessary. Repeat `--package` for more apps or use `--no-apps` to deny all apps. A policy change resets renewal permission. Include `--auto-renew` only if you want to retain it.

```bash
pin=$(openssl x509 -in "$profile/pki/client-act-cert.pem" -outform DER | sha384sum | cut -d' ' -f1)
phone-mcp-ctl agent policy --mode shell --name shell-office --sha384 "$pin" --package com.android.calculator2
```

## Pair the phone components

Unlock Manager, copy its pairing code under Settings → Manager pairing and immediately run `phone-mcp-ctl shell-pair` on the computer. Keep the code out of the terminal. Clear the clipboard manually if prompted. After reinstalling a component, re-pair only its `--peer bridge`, `--peer capture` or `--peer vdhost`. Copy a new code for Manager first.

## Start the service

Start Shizuku as the shell user via ADB or wireless debugging. Authorize Shizuku in Manager → Settings → Shizuku and start the phone service. Restart both after each reboot. Alternatively keep this foreground command running in another terminal.

```bash
adb shell /data/local/tmp/phone_mcpd/bin/phone-mcpd --mode shell serve
```

Check the daemon and three components with `phone-mcp-ctl status --mode shell`. In Gateway choose Add device → Existing config and select `$profile/proxy.toml`. You can also [configure the route manually](gateway.md). An ADB route still requires a debugging connection.
