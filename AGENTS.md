# AGENTS.md — Contributor & AI Agent Guide for `MCPify-Your-Phone`

This file defines the repository architecture, hard security/platform invariants, build & test commands, platform gotchas, and hygiene rules for contributors and AI coding agents working in `MCPify-Your-Phone`.

---

## 1. Repository Layout & Component Ownership

```text
.
├── Cargo.toml                 # Workspace root (excludes `crates/phone-mcp-view` for stable headless builds)
├── Cargo.lock                 # Reproducible lockfile for workspace crates
├── README.md                  # Architecture, security model, build & quickstart documentation
├── HANDOFF.md                 # Current milestone state (v0.1.0 / Phase 5.2) & prioritized roadmap
├── AGENTS.md                  # This file — invariants, commands & gotchas
├── crates/
│   ├── phone-mcp-core/        # CNSA 2.0 rustls provider, ML-DSA-87 PKI/CSR/signing, ML-KEM-1024 backup,
│   │                          # Wire v1 AES-256-GCM IPC framing, PeerRole allowlists, Layer 1 deny-list,
│   │                          # CJK-safe PII/OTP redactor, HMAC-SHA384 pseudonymizer, shared DTOs
│   ├── phone-mcp-daemon/      # Static ARM64 musl on-device daemon (`phone-mcpd`, --mode=root|shell),
│   │                          # /mcp/readonly & /mcp/act rmcp servers, /internal/vd/* Act-only routes,
│   │                          # encrypted SQLite + :memory: FTS5 trigram, ShellHelper & dual Peer IPC
│   ├── phone-mcp-proxy/       # 100% headless host stdio/HTTP PQC mTLS proxy, macOS Touch ID elicitation,
│   │                          # sibling `phone-mcp-view` launcher (`--preview=native|silent`)
│   ├── phone-mcp-ctl/         # Offline ML-DSA-87 Root CA, ADB pairing, deploy, signed pause/resume,
│   │                          # cert rotate/revoke, ML-KEM-1024 backup verify, status inspection
│   └── phone-mcp-view/        # Standalone cross-platform native viewer (gpui 0.3.0 + ffmpeg-next 9.1.0),
│                              # kept in `workspace.exclude` with its own Cargo.toml & Cargo.lock
├── phone-vd-host/             # Launcher-invisible VD runtime APK (`io.local.vdhost`, v0.1.0),
│                              # ShellHelper (+ standalone `shell_helper.dex`), 60 FPS SurfaceView Bubble
│                              # & TextureView PiP, pure-Python zero-SDK build (`build.py`)
├── phone-bridge/              # Optional standalone companion app 棱镜 / Prism (`io.local.phonebridge`, v0.1.0),
│                              # NotificationListenerService, ShareReceiverActivity, Material 3 Expressive +
│                              # HTML-in-Canvas offline WebView UI, zero-SDK build (`build.py`)
└── scripts/
    ├── build-android.sh       # Cross-compile static aarch64-unknown-linux-musl `phone-mcpd` (cargo-zigbuild)
    ├── build-mac.sh           # Build headless macOS `phone-mcp-proxy` & `phone-mcp-ctl` (AMFI-safe unlink)
    ├── build-view.sh          # Build standalone `phone-mcp-view` (+nightly) & copy beside proxy (AMFI-safe)
    └── 90-phone-mcpd.sh       # Universal `/data/adb/service.d/` root boot script (Magisk/KernelSU/APatch)
```

---

## 2. Hard Architectural & Security Invariants (Never Violate)

1. **CNSA 2.0 PQC Transport & Pinning**:
   - TLS 1.3 only, ALPN `["h2", "http/1.1"]`, key exchange strictly **`SECP384R1MLKEM1024`** (hybrid P-384 + FIPS 203 ML-KEM-1024), cipher suite **`TLS13_AES_256_GCM_SHA384`**, mutual authentication via **RFC 9881 `ML-DSA-87` (FIPS 204)** certificates with exact **SHA-384 leaf pinning** on both ends.
   - Zero RSA-2048, Ed25519, X25519, or P-256 on the wire; zero unauthenticated HTTP routes (every non-MCP path returns `404` behind mTLS; local health lives in `0600` `run/health.json`).
   - `/mcp/act`, `POST /internal/vd/pause`, and `POST /internal/vd/resume` require channel-bound detached `ML-DSA-87` signatures bound to `export_keying_material("EXPORTER-phone-mcp-act-v1")`.
   - `ClientRole::Readonly` MUST always receive `403 Forbidden` on `/mcp/act` and `/internal/vd/*`.

2. **Zero Bloat & Headless Proxy Isolation**:
   - `crates/phone-mcp-view` MUST remain in root `workspace.exclude` so `cargo test --workspace` and `scripts/build-android.sh` / `scripts/build-mac.sh` build cleanly on stable Rust with zero GUI or FFmpeg dependencies.
   - `phone-mcp-proxy` MUST remain 100% headless on macOS: `otool -L target/release/phone-mcp-proxy` may link ONLY `LocalAuthentication` and `Foundation` — **zero `AppKit`, zero `CoreGraphics`, zero `gpui`, zero `ffmpeg`, zero `osascript`**.
   - **Zero `scrcpy`, zero desktop `adb` preview, zero Xposed/LSPosed, zero persistent `AccessibilityService`**.

3. **Strict Android APK Permission Minimization**:
   - `phone-bridge/dist/phone-bridge-root.apk` (**Prism**) MUST declare **literal 0 `<uses-permission>`** entries (`INTERNET=false`, `POST_NOTIFICATIONS=false`, `SYSTEM_ALERT_WINDOW=false`, zero `<queries>`), zero external URLs/CDNs (`setBlockNetworkLoads(true)` + `403` `shouldInterceptRequest`), and strip `shizuku`/`pairingCard` UI in root flavor.
   - `phone-vd-host/dist/phone-vd-host-root.apk` MUST declare **strictly ONLY `android.permission.POST_NOTIFICATIONS`** (zero `INTERNET`, zero `SYSTEM_ALERT_WINDOW`, zero `CATEGORY_LAUNCHER`, zero `<queries>`).
   - Both root APKs are v2/v3 signed via pure-Python zero-SDK `build.py` (no host Android SDK, NDK, Gradle, or JDK).

4. **Strict Dual-Peer IPC Role Isolation (`PeerRole::Bridge` vs `PeerRole::VdHost`)**:
   - Every `UiRpcCmd` MUST be explicitly allowlisted in `crates/phone-mcp-core/src/ipc.rs` (`UiRpcCmd::allowed_for`).
   - Captured inbox management commands (`list_inbox`, `delete_event`, `clear_inbox`) MUST remain allowed **ONLY** on `PeerRole::Bridge` (and rejected with `IPC_CMD_FORBIDDEN` on `PeerRole::VdHost`; zero inbox symbols in `phone-vd-host` DEX).
   - `register_surface_host`, `vd_human_input`, `vd_human_release`, `set_vd_human_lock`, `vd_resized` belong to `PeerRole::VdHost`.
   - Both peers use Wire v1 monotonic-nonce AES-256-GCM over root-authenticated reverse UDS (`0600` + `SO_PEERCRED` + `/proc` + SELinux MLS xattr `ipc.secret`) in `--mode=root`, or per-peer secret loopback TCP in `--mode=shell`.

5. **Three-Layer Safety Gates & Private VirtualDisplays**:
   - **Layer 1**: Immutable financial/password-manager/self-package hard deny-list (`crates/phone-mcp-core/src/safety.rs`).
   - **Layer 2**: Per-display `FLAG_SECURE` + FBE CE unlock + Keyguard inspection, 600ms linked video-stream gate watcher (`FLAG_PAUSED_SENSITIVE`) refreshing the 1500ms input fast-path cache (instantly invalidated on pause, app change, destroy, or watcher error), plus `ScreenshotHardwareBuffer.containsSecureLayers()` fail-closed checks.
   - **Layer 3**: `allow_lockscreen_vd` defaults to **`false`** (omits `VIRTUAL_DISPLAY_FLAG_ALWAYS_UNLOCKED`; locked operations fail closed with `LOCKSCREEN_VD_DISABLED`). When explicitly enabled by the user, `ShellHelper` isolates VDs into an independent `VirtualDeviceManager` `DisplayGroup >= 1` / `PowerGroup >= 1` (`0x0001F5CA`, strictly verified `displayGroupId > 0` before waking or holding per-VD `Binder`-tokenized wakelocks) so physical Display 0 stays `STATE_OFF` and locked.
   - All VirtualDisplays omit **`VIRTUAL_DISPLAY_FLAG_SECURE (0x4)`** (so Android protects secure surfaces) and **`VIRTUAL_DISPLAY_FLAG_PUBLIC (0x1)`** (preventing enumeration via `DisplayManager.getDisplays()`).
   - Tier 3 clipboard fallback remains fail-closed on lockscreen (`DEVICE_LOCKED_CLIPBOARD_PROTECTED`).

6. **Read-Time MCP Pseudonymization & Zero FTS5 Oracle Leak**:
   - Raw captured notification senders are redacted and encrypted at rest alongside `pseudonymize: bool` inside `EncryptedEventPayload` (zero SQLite schema migrations).
   - `EventStore::list_inbox` (`PeerRole::Bridge` local offline Prism ONLY) returns real human speaker names.
   - ALL `/mcp/readonly` endpoints (`query_notifications`, `list_conversations`, `get_conversation`) and the RAM `:memory:` `fts_events` index MUST strictly use `mcp_sender` (`User_<hex8>` when `pseudonymize=true`) so AI agents can never deanonymize speakers via FTS5 or `<3`-char `LIKE` queries.

7. **Modern Rust Systems Stack**:
   - All 4 binaries (`phone-mcpd`, `phone-mcp-proxy`, `phone-mcp-ctl`, `phone-mcp-view`) install `mimalloc::MiMalloc` as `#[global_allocator]`.
   - Use `parking_lot::{Mutex, RwLock}` for non-async locks (never hold a `parking_lot` guard across `.await`; use `tokio::sync::Mutex` only when a lock must span `.await`).
   - Use `bon` builders for multi-field configs/handshakes, `crossbeam-channel` for sync/actor channels, and `rayon` for desktop parallel pixel operations (`phone-mcp-view`).

---

## 3. Build, Test & Deploy Command Matrix

All Rust commands support `--offline` once dependencies are cached. Always verify **0 compiler warnings**.

```bash
# 1. Run headless workspace unit & integration tests (stable Rust; core + daemon + proxy + ctl)
cargo test --workspace

# 2. Run standalone native viewer tests (Rust >= 1.100 / +nightly)
cargo +nightly test \
  --manifest-path crates/phone-mcp-view/Cargo.toml \
  --target-dir crates/phone-mcp-view/target

# 3. Cross-compile static aarch64-unknown-linux-musl phone-mcpd (mimalloc + aws-lc-sys + sqlite3, zero NDK)
./scripts/build-android.sh

# 4. Build headless macOS host binaries (phone-mcp-proxy + phone-mcp-ctl; verify 0 AppKit)
./scripts/build-mac.sh
otool -L target/release/phone-mcp-proxy

# 5. Build standalone native PQC viewer & install beside proxy (AMFI-safe unlink + copy)
./scripts/build-view.sh

# 6. Build zero-SDK Android APKs + standalone fallback DEX (ephemeral podman Temurin 21 + Python AXML/v2+v3 signer)
python3 phone-vd-host/build.py
python3 phone-bridge/build.py

# 7. Deploy to connected device over USB/wireless ADB
./target/release/phone-mcp-ctl deploy --mode root     # or: --mode shell
./target/release/phone-mcp-ctl status --mode root
```

---

## 4. Hard-Won Platform Gotchas

- **Apple Silicon AMFI Inode Cache (`SIGKILL 137`)**: Never overwrite an existing macOS arm64 binary in place with `cp`. Always unlink first (`rm -f "$OUT" && cp "$SRC" "$OUT"`), as enforced in `scripts/build-view.sh` and `scripts/build-mac.sh`.
- **`gpui_platform` macOS Text Rendering**: `crates/phone-mcp-view/Cargo.toml` MUST keep `features = ["runtime_shaders", "font-kit"]` on `gpui_platform`. Omitting `"font-kit"` compiles `gpui_platform_macos` with `NoopTextSystem` (`total_fonts = 0`) and renders zero text across the entire window.
- **`gpui::RenderImage` Pixel Layout & GPU Atlas Cleanup**: `RenderImage` expects **BGRA** pixels (not RGBA — always swap R/B via `rgba_to_bgra_in_place`), and every replaced/evicted/closed `RenderImage` MUST be released via `window.drop_image(old)` to avoid GPU texture atlas leaks.
- **macOS `QuitMode::LastWindowClosed` Exit Codes**: On macOS, closing the last window triggers `[NSApp terminate:]` with exit code `0` without returning to `main()`. When `phone-mcp-view --auto-exit-when-empty` exits on an empty VD list, call `std::process::exit(EXIT_CODE_AUTO_EMPTY)` (`42`) directly so `phone-mcp-proxy --pause-on-preview-close` never fires a false emergency pause.
- **`hyper 1.x` HTTP/2 Keepalive Timer**: Configuring `.keep_alive_interval(...)` on `hyper::client::conn::http2::Builder` panics at runtime unless `.timer(hyper_util::rt::TokioTimer::new())` is also configured.
- **zh-CN macOS CoreText Font Names**: CoreText exposes localized family names (`"苹方-简"`, `"冬青黑体简体中文"`, `"黑体-简"`) and `/System/Library/Fonts/PingFang.ttc` moved to AssetsV2 on macOS 15+. Always match both English and localized names via `cx.text_system().all_font_names()` before falling back to disk loads.
- **Android 17 SELinux & Video Stream UDS**: `u:r:shell:s0` cannot bind a filesystem `sock_file` under `/data/local/tmp/`. `ShellHelper` `vd-stream-start` MUST use a **Linux abstract-namespace Unix socket** (`new LocalServerSocket("pmcp_stream_" + pid + "_" + seq)` returning `"@pmcp_stream_..."`), which requires zero filesystem permissions, auto-cleans on `kill -9`, and retains `SO_PEERCRED` (`uid 0/2000`) + 32B constant-time token validation.
- **Legacy Non-GKI Android Kernels & `io_uring`**: Devices on Linux 4.19 lack `io_uring` entirely, and newer Android SELinux policies restrict `io_uring_setup`. Keep tuned `tokio` (`epoll`) + `mimalloc` for maximum compatibility.
- **VD Exit & Relaunch Race Guards**: `ShellHelper` tracks `sDestroyingVds` around deliberate teardown/handoff so `TaskStackListener.onTaskRemoved` never emits false `vd_app_exited` events; `phone-mcpd` tracks per-VD monotonic `app_epoch` so the non-blocking 350ms post-`KEYCODE_BACK` check turns into a no-op if the app was already relaunched.
- **Prism WebView Hardening & UX**: Always escape untrusted captured fields via `escapeHtml()` before rendering; wrap WebView 157+ **HTML-in-Canvas** (`<canvas content="drawable">` + `drawElementImage`) in feature detection + `try/catch` + DOM fallback watchdog; keep `MainActivity` `OnBackInvokedCallback` unregistered at root Overview so Android 17 Predictive Back exits cleanly; keep `syncScrollLock()` synchronized across drawer and bottom sheets.

---

## 5. Hygiene, Versioning & Commit Rules

- **Version Pin**: Keep workspace, `phone-mcp-view`, and APK versions pinned at **`0.1.0`** (`versionCode = 1`) until the first tagged release.
- **Zero Sensitive/Personal Leaks**: Never commit private keys (`*.key`, `BEGIN PRIVATE KEY`), certificates, device serial numbers, personal home directory paths, real user chat names/messages, or build artifacts (`target/`, `dist/`).
- **Clean Commits**: Use GPG-signed commits (`git commit -S`) after running the full test suite (`cargo test --workspace` + `phone-mcp-view` tests) and verifying APK permission invariants and `otool -L` proxy checks.
