# Verification commands

Choose the section relevant to your change. Run both Rust suites and APK verification before signing a commit. Use the matching platform linkage check. Device tests, model calls and publication each require their own explicit authorization. Prefer [disposable emulator runs](emulator.md) and local synthetic data.

Run commands from the repository root. Require zero compiler warnings. With cached dependencies use `--offline` for Cargo or set `CARGO_NET_OFFLINE=true` for build scripts.

```bash
cargo fmt --all --check
cargo clippy --workspace --locked --all-targets -- -D warnings
cargo +nightly fmt --manifest-path crates/phone-mcp-view/Cargo.toml --check
cargo +nightly clippy --locked --manifest-path crates/phone-mcp-view/Cargo.toml --target-dir crates/phone-mcp-view/target --all-targets -- -D warnings
# Review both lockfiles. cargo-audit and cargo-machete are development tools.
cargo machete crates
cargo audit --file Cargo.lock
cargo audit --file crates/phone-mcp-view/Cargo.lock

cargo test --workspace --locked
# Private loopback only, requires rsvg-convert and zbarimg
cargo test -p phone-mcp-ctl --locked --test qr -- --ignored
cargo +nightly test --locked --manifest-path crates/phone-mcp-view/Cargo.toml --target-dir crates/phone-mcp-view/target

```

## Linux

```bash
# Linux desktop and static ARM64 daemon
./scripts/build-linux.sh --with-view
# Isolated Linux daemons, UID checks, recovery and a real 55-second approval timeout
cargo build --locked -p phone-mcp-daemon
python3 scripts/test-gateway.py --approval-timeout
# Offline panel edits and ADB approval with a fake ADB transport and a real local authority
python3 scripts/test-panel-setup.py
# Static Termux archives, owner pairing via mock ADB and both local roles
./scripts/package-termux.sh x86_64
./scripts/package-termux.sh aarch64
python3 scripts/test-termux.py x86_64
python3 scripts/test-termux.py aarch64   # requires qemu-aarch64
python3 scripts/test-termux.py --proot  # optional Linux PRoot mount check
# Requires private Linux user, network and mount namespaces, util-linux, iproute2 and the binaries above.
# Synthetic phones, fixed IP and isolated /etc/hosts, USB fallback, multicast, address loss and renewal.
python3 scripts/test-lan.py
# USB preference and wireless fallback with synthetic ADB and independent TLS peers
python3 scripts/test-adb-preference.py
# Optional Linux resource sampling with local synthetic traffic and repeated reconnects
python3 scripts/test-gateway.py --soak-seconds 600
python3 scripts/test-gateway.py --soak-seconds 170 --rapid-reconnect
# Local Linux archives, staged systemd validation and tests using packaged binaries
./scripts/package-linux.sh
python3 scripts/test-gateway.py --package target/packages/phone-mcp-gateway-0.1.0-linux-$(uname -m).tar.gz
# On Arch x86_64
./scripts/package-linux.sh --arch --with-view
python3 scripts/test-gateway.py --package target/packages/phone-mcp-gateway-0.1.0-$(sed -n 's/^pkgrel=//p' packaging/arch/PKGBUILD)-x86_64.pkg.tar.zst
# With all three Linux packages, both Termux archives, the daemon, six APKs and DEX built
python3 scripts/test-release.py
desktop-file-validate packaging/linux/io.local.phonemcp.{Gateway,Viewer}.desktop
# Local temporary shell daemon with test certificates and the release CLI
cargo test -p phone-mcp-daemon --locked --test renewal -- --ignored
./scripts/build-android.sh

```

## Android components

```bash
# All APKs, standalone DEX, JVM and WebView logic
python3 phone-vd-host/build.py
python3 phone-bridge/build.py
python3 scripts/check-apks.py
./scripts/test-java.sh
node phone-bridge/tests/check-agents.cjs phone-bridge/dist/phone-bridge-root.apk
node phone-bridge/tests/check-environment.cjs
node phone-bridge/tests/check-toggle.cjs
# Set CHROME to the local Chromium executable if it isn't google-chrome-stable.
node phone-bridge/tests/check-inbox.cjs phone-bridge/dist/phone-bridge-root.apk

```

## Android emulator

```bash
# Disposable x86_64 Android 16 guest. Requires Linux KVM. No physical device needed.
# Check PiP source size and visible Clock controls through zoom, rotation, app switches and wake.
./scripts/test-emulator.sh
# Storage actor, membership, claim fencing and rmcp tests on synthetic captures
./scripts/test-emulator.sh --queues
# Two fresh identities, two Gateways, real MCP claims, disconnect, abrupt daemon restart and revocation
./scripts/test-emulator.sh --delivery
# Optional single model turn in a fresh project and AVD per invocation. Uses the local login and quota.
./scripts/test-emulator.sh --delivery --skip-build --client codex
./scripts/test-emulator.sh --delivery --skip-build --client agy
# Task-local top insets, scaled MCP frames and rotated Bubbles on a disposable guest. Requires Pillow.
./scripts/test-emulator.sh --touch
# Disposable protected Wi-Fi, signed Manager, address loss, locked resume and Stop
./scripts/test-emulator.sh --wifi
# Terminal app UID, Manager approval, signed loopback MCP without forwarding
./scripts/test-emulator.sh --on-device
# Optional two-hour soak of three MCP clients on a separate guest tunnel
./scripts/test-emulator.sh --wifi --skip-build --soak-seconds 7200
# GPUI on private headless GNOME Wayland, with a real guest and two simulated ADB paths.
./scripts/test-emulator.sh --viewer
# Signed Manager pairing, temporary app requests, isolated root handback and synthetic chat.
# Only the verified x86_64 musl guest test runner uses the sibling daemon for
# authority decisions. The normal daemon must execute its own binary.
./scripts/test-emulator.sh --chat
# Check one tap, independent editor observation and post-handback guidance.
./scripts/test-emulator.sh --chat --editor --skip-build
# Only with permission to use the selected local login and model quota.
./scripts/test-emulator.sh --chat --editor --skip-build --client codex
./scripts/test-emulator.sh --chat --editor --skip-build --client agy

```

### Non-root phone approvals

Run from the Linux repository root. Each command uses a disposable Android guest, the signed non-root Manager and the shell service. Use the prerequisites in the [emulator guide](emulator.md). No physical device or model login is required.

```bash
# Pending actions, previews, editor checks and takeover
./scripts/test-emulator.sh --shell-owner --chat --editor
# Shared progress, competing clients and restarts
./scripts/test-emulator.sh --shell-owner --delivery
# An on-device client without a Gateway
./scripts/test-emulator.sh --shell-owner --on-device
# Linux viewer and reconnection in an isolated graphical session
./scripts/test-emulator.sh --shell-owner --viewer
# Manual LAN access, Wi-Fi loss, unlock and cancellation
./scripts/test-emulator.sh --shell-owner --wifi
```

## Opt-in physical tests

```bash
# Isolated tests on an authorized Android device with ADB
python3 scripts/test-adb-linux.py
# Two Gateway routes and ADB recovery without creating virtual displays
python3 scripts/test-adb-linux.py --gateway-only
# Keep the phone unlocked for display ownership checks
python3 scripts/test-adb-linux.py --agents

```

## macOS

```bash
# macOS build and framework check
./scripts/build-mac.sh
./scripts/build-view.sh
otool -L target/release/phone-mcp-proxy
```

## 并发回归

```bash
cargo test --offline --locked -p phone-mcp-daemon --bin phone-mcpd -- storage::shared::subscriptions::tests app_policies::tests app_policy_publish_invalidates
./scripts/test-emulator.sh --queues
```

第一条验证[实际存储实现](../../crates/phone-mcp-daemon/src/storage/shared/subscription_tests.rs)，覆盖并发领取、重复提交、过期重领、权限撤销、重启和策略复制。第二条在一次性 Android 16 模拟器上运行队列、应用策略和 MCP 路由测试。另用 `./scripts/test-emulator.sh --delivery` 验证两条独立连接的竞争、断线恢复和撤权。
