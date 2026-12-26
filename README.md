# MCPify-Your-Phone

A standalone, post-quantum secured **Model Context Protocol (MCP)** server for Android devices, built in Rust with a decoupled three-layer Android architecture (`v0.1.0`):

1. **Core Runtime** (`phone-mcpd` + launcher-invisible `phone-vd-host` / `io.local.vdhost` + read-only `shell_helper.dex` fallback) — runs completely standalone without needing the user-facing companion app.
2. **Host Tooling** (`phone-mcp-proxy` + `phone-mcp-ctl` + native host `scrcpy`) — pure Rust PQC mTLS proxy (zero AppKit bloat; 50-LOC Touch ID gate on macOS) dynamically launching staggered 60 FPS `scrcpy --display-id=<vid>` windows over USB or wireless ADB.
3. **Optional User App** (**棱镜 / Prism**, `io.local.phonebridge`) — zero-permission root flavor (no `POST_NOTIFICATIONS`, no `INTERNET`, no `SYSTEM_ALERT_WINDOW`) for configuration, environment self-check, silent notification capture rules, and scratchpad inbox (`noroot` flavor also ships a pure-Java Shizuku v13 launcher).

Designed for **zero Xposed / LSPosed**, **zero persistent Accessibility Service**, **zero `SYSTEM_ALERT_WINDOW`**, **zero Android SDK / NDK / Gradle bloat** on the host, **CNSA 2.0 post-quantum cryptography**, and a **3-slot managed off-screen VirtualDisplay pool** with **1 App = 1 real-icon native Bubble ⇄ PiP** and **human-priority co-control**.

---

## Architecture

```text
+----------------------------------+          CNSA 2.0 PQC mTLS over HTTP/2 (h2)          +----------------------------------------+
| Host (macOS / Linux)             |   SECP384R1MLKEM1024 + TLS13_AES_256_GCM_SHA384      | Android Core Runtime (Standalone)      |
|                                  |          RFC 9881 ML-DSA-87 Client/Server Certs      |                                        |
|  MCP Host (Claude / agy / etc.)  |  + Channel-Bound Detached ML-DSA-87 Sig (/mcp/act)   |  phone-mcpd (static aarch64 musl)      |
|          |  stdio / local HTTP   |                                                      |    ├── /mcp/readonly (5 tools, 4 res)  |
|          v                       |        ADB forward / LAN / Tailscale (untrusted)     |    ├── /mcp/act      (9 tools + gate)  |
|  phone-mcp-proxy                 | ===================================================> |    ├── POST /internal/vd/{pause,resume}|
|    ├── Touch ID 10m TTL (/act)   |                                                      |    ├── SQLite AES-256-GCM + RAM FTS5   |
|    ├── scrcpy --display-id mgr   |     scrcpy (USB & wireless ADB, 60 FPS co-control)   |    ├── 3-VD Pool + 5s Human Yield      |
|    └── Server SHA-384 pin        |  - - - - - - - - - - - - - - - - - - - - - - - - ->  |    └── Warm ShellHelper (UID 2000)     |
|                                  |                                                      |          (vdhost APK or 0444 .dex)     |
|  phone-mcp-ctl                   |        Offline ML-DSA-87 CA / deploy / pause|resume  |        ^                       ^       |
|    └── ML-KEM-1024 key backup    | ---------------------------------------------------> |  UDS/18766 (VdHost)     UDS/18765 (UI) |
+----------------------------------+                                                      |        v                       v       |
|                                                                                          | phone-vd-host        棱镜 / Prism    |
|                                                                                          | (io.local.vdhost)    (optional app)  |
|                                                                                          | • No launcher icon   • 0 perms(root) |
|                                                                                          | • 1 App = 1 Bubble   • Notif capture |
|                                                                                          | • 60 FPS GPU Surface • Self-check    |
|                                                                                          | • 0.33ms 1-hop touch • Shizuku(shell)|
|                                                                                          | • Seamless PiP swap                  |
+----------------------------------+                                                      +----------------------------------------+
```

### Workspace Crates & Components

| Component | Path | Purpose |
| :--- | :--- | :--- |
| **`phone-mcp-core`** | `crates/phone-mcp-core/` | CNSA 2.0 `rustls` provider, RFC 9881 `ML-DSA-87` PKI/CSR & detached request signing, `ML-KEM-1024` master-key backup, Wire Protocol v1 AES-256-GCM framing, `PeerRole::{Bridge, VdHost}` fail-closed `UiRpcCmd` allowlists, Layer 1 immutable deny-list, CJK-safe PII/OTP redactor, keyed HMAC-SHA384 pseudonymizer, and shared VD/input DTOs. |
| **`phone-mcp-daemon`** (`phone-mcpd`) | `crates/phone-mcp-daemon/` | Static `aarch64-unknown-linux-musl` daemon (`--mode=root\|shell`), dual isolated `rmcp 3.17` Streamable HTTP servers (`/mcp/readonly` & `/mcp/act`), channel-bound `ML-DSA-87` `POST /internal/vd/{pause,resume}`, dual full-duplex `PeerIpcTransport` (`Bridge` + `VdHost`), async event-driven `ShellHelper` loader (`io.local.vdhost` / `0444` `shell_helper.dex`, `vd_task_handoff`, `vd_human_input`, `vd_resized`, `register-surface-host`), encrypted SQLite + `:memory:` FTS5 `trigram`, per-display Layer 2 `FLAG_SECURE`/Keyguard gate, foreground & cross-VD anti-steal guards, 3-VD pool + 5s `HUMAN_ACTIVE_YIELD` + per-VD `VD_HUMAN_LOCKED` + 10-min idle reaper, NEON resize & SoM overlays. |
| **`phone-mcp-proxy`** | `crates/phone-mcp-proxy/` | Pure-Rust host MCP `stdio` and local loopback HTTP reverse proxy over direct `tokio-rustls` + multiplexed `hyper` `h2`, channel-bound `/mcp/act` detached signing, transparent HTTP `404 Session not found` auto-recovery (replays cached `initialize` + `notifications/initialized` and re-signs), non-blocking bidirectional SSE + local native macOS Touch ID MCP Elicitation handler (`--elicitation=local-biometric\|passthrough`, auto-advertising `capabilities.elicitation = {}`, fresh uncached `LAContext` per high-risk prompt, zero AppKit), 10-minute `LocalAuthentication` `/mcp/act` session unlock, and dynamic host `scrcpy --display-id=<vid>` window manager (`--preview=scrcpy\|silent`, `--pause-on-preview-close`, USB & wireless ADB). |
| **`phone-mcp-ctl`** | `crates/phone-mcp-ctl/` | Offline `ML-DSA-87` Root CA management, on-device CSR signing & ADB pairing, one-command `deploy --mode root\|shell`, 15ms signed `pause` / `resume`, certificate rotation/revocation, `ML-KEM-1024` backup verification, status inspection (all active VDs, yield/lock states, `bridge_connected` & `vdhost_connected`), and `print-mcp-config`. |
| **`phone-vd-host`** (`io.local.vdhost`) | `phone-vd-host/` | Launcher-invisible VD runtime companion (`v0.1.0`, `ACTION_MAIN`-only `.DummyMainActivity`, root APK requests **only `POST_NOTIFICATIONS`** — zero `INTERNET`, zero `SYSTEM_ALERT_WINDOW`, zero `<queries>`): bundles `io.local.vdhost.ShellHelper` (also emitted standalone as `dist/shell_helper.dex`) with cross-process zero-copy GPU `Surface` Binder (`VdSurfaceProvider` + `VirtualDisplay.resize`), `0.33 ms` 1-hop Binder touch, unified 3-tier zero-clipboard text engine (`KeyCharacterMap` → `ACTION_SET_TEXT` → `EXTRA_IS_SENSITIVE` fallback) + `TX_IS_FOCUSED_EDITABLE` main-screen IME proxy, `IWindowManager.captureDisplay` (`ScreenCaptureInternal`) flicker-free capture, real-time `TaskStackListener` desktop handoff & `removeTask` cleanup, non-exported `IconProvider`, **1 App = 1 real-icon 60 FPS `SurfaceView` Bubble** (`VdBubbleActivity`: zero-modal Display 0 live IME `ImeProxyView`, native side-swipe Back passthrough via `OnBackInvokedCallback`, pure 2-button double-tap pill `PiP | 锁定`, `deleteIntent`/`Disable_Bubble` cleanup), and full-screen GPU-scaled `TextureView` in-place `VdPipActivity` with native PiP controls only. |
| **`phone-bridge`** (**棱镜 / Prism**, `io.local.phonebridge`) | `phone-bridge/` | Optional standalone user app (`v0.1.0`, Adaptive Icon; **`root` APK has 0 permissions**): `NotificationListenerService` (Silent Capture Rules), translucent `ShareReceiverActivity` (`存入棱镜`), hardened obsidian dark-glass 3-tab `WebView` UI (**总览 + 环境自检 / 随手记 / 捕获规则**), and in `noroot` flavor only, a pure-Java **Shizuku v13 Binder launcher** + clipboard pairing helper. |
| **Scripts** | `scripts/` | `build-android.sh` (static musl cross-build), `build-mac.sh` (native macOS build), `90-phone-mcpd.sh` (universal `/data/adb/service.d/` boot script). |

---

## CNSA 2.0 Post-Quantum Security

All transport, authentication, backup, and storage layers eliminate RSA-2048, Ed25519, X25519, and P-256 on the wire (aligned with NSA CNSA 2.0 and Dec 2026 advisory `PP-26-4956`):

- **Transport (TLS 1.3 Only, ALPN `h2` / `http/1.1`)**:
  - Key exchange: **`SECP384R1MLKEM1024`** (RFC 10024 hybrid P-384 + FIPS 203 ML-KEM-1024).
  - Cipher suite: **`TLS13_AES_256_GCM_SHA384`**.
  - Mutual auth: **RFC 9881 `ML-DSA-87` (FIPS 204)** private Root CA (kept offline on host), on-device server keygen + signed PoP CSR (`server.key` never leaves the phone), exact **SHA-384 leaf certificate pinning** on both client and server (`allowed_clients.toml`).
  - Zero unauthenticated HTTP endpoints: TCP `127.0.0.1:8765` enforces PQC mTLS at handshake; all non-MCP paths (including `/healthz`) return `404` behind mTLS; local health lives in `0600` `run/health.json`.
- **Privilege Separation & Channel Binding (`/mcp/readonly` vs `/mcp/act`)**:
  - Physically separated `rmcp` `StreamableHttpService` instances and role-scoped `ML-DSA-87` client certificates (`client-readonly` 90d vs `client-act` 30d; `client-readonly` receives `403 Forbidden` on `/mcp/act`).
  - Every `/mcp/act` request carries a detached **`ML-DSA-87`** signature (`X-Phone-Mcp-Ts`, `X-Phone-Mcp-Nonce`, `X-Phone-Mcp-Sig`) over the canonical `SHA-384` transcript bound to the active TLS 1.3 socket's **`export_keying_material("EXPORTER-phone-mcp-act-v1")`** (`±30s` clock skew, `60s` per-cert nonce LRU, `256 KiB` body cap, `30 req/min` burst `10` rate limit).
  - On macOS, `phone-mcp-proxy --endpoint act` defers interactive Touch ID / password (`LAContext`, 10-minute sliding RAM session; reports structured `BIOMETRIC_SESSION_TIMEOUT` if the 60s prompt expires) until the first actual `tools/call` so MCP host discovery (`initialize`/`tools/list`) stays instantaneous, and defaults to `--elicitation=local-biometric` (configurable via CLI or `proxy.toml` `elicitation = "local-biometric" | "passthrough"`): automatically advertises `capabilities.elicitation = {}`, intercepts inbound `elicitation/create` requests locally, blocks forged `stdin` responses/batches, requires a **fresh uncached** `LAContext` (`touchIDAuthenticationAllowableReuseDuration = 0.0`, 55s timeout) Touch ID / Apple Watch / password confirmation per high-risk prompt (zero `AppKit` / `osascript`, fail-closed), and posts a channel-bound `ML-DSA-87`-signed JSON-RPC reply distinguishing `accept`, `cancel`, `decline`, `-32001` `ELICITATION_TIMED_OUT`, and `-32002` `ELICITATION_UNAVAILABLE`.
- **At-Rest Encryption & Backup**:
  - SQLite (`rusqlite 0.44` / SQLite `3.55.0`, `WAL`, `temp_store=MEMORY`, `secure_delete=ON`) encrypts every row with **`HKDF-SHA384`** + **`AES-256-GCM`** (`AAD = events:{id}:v1`) and keyed **`HMAC-SHA384`** dedup keys — zero plaintext notification text/title/sender ever hits flash.
  - Full-text CJK search runs exclusively in a RAM-only `:memory:` SQLite **FTS5 `trigram`** index hydrated on startup with 7-day automatic TTL purge.
  - Device `master.key` (`0600`, FBE-protected at rest) supports offline backup wrapped with **FIPS 203 `ML-KEM-1024`** + `HKDF-SHA384` + `AES-256-GCM` (`phone-mcp-ctl backup-master-key`).
  - Daemon hardens process memory with `prctl(PR_SET_DUMPABLE, 0)` and `zeroize` (`Zeroizing<T>`).

---

## Managed Off-Screen VirtualDisplay Pool & Native-Grade Co-Control (Phase 3A–3D)

`phone-mcpd` and `io.local.vdhost.ShellHelper` manage a **3-slot isolated off-screen Android VirtualDisplay pool** (`MAX_VIRTUAL_DISPLAYS = 3`, `1080×2340 @ 440dpi` default) so the agent and user can view and co-control multiple background apps concurrently without disturbing the physical screen:

- **Lockscreen Policy — Disabled by Default (`allow_lockscreen_vd = false`) & True Lockscreen-OFF Independent `PowerGroup >= 1` (`VirtualDeviceManager`, Root & Non-Root UID 2000)**:
  - By default, `allow_lockscreen_vd` is **`false`** and VirtualDisplays stay on the `DisplayManager` `0x0001EDCB` path (explicitly **omitting** `VIRTUAL_DISPLAY_FLAG_ALWAYS_UNLOCKED = 0x1000`, zero `VirtualDevice`, zero wakelock).
  - If the phone is locked while `allow_lockscreen_vd = false`, `phone-mcpd` hard-blocks VirtualDisplay operations with **`LOCKSCREEN_VD_DISABLED`** and self-explanatory instructions guiding the agent to ask the user to unlock the phone or explicitly enable **「允许锁屏后台副屏」** in **棱镜 → 总览**.
  - Only when the user manually enables **「允许锁屏后台副屏」** on the phone (still requiring post-first-unlock FBE `sys.user.0.ce_available=true`) does `ShellHelper` (running as UID 2000 in both `--mode=root` and `--mode=shell`) bypass the Android 17 `separate_timeouts` `LogicalDisplayMapper` `DisplayGroup 0` bug by reusing a single idempotent self-managed `COMPANION_DEVICE_APP_STREAMING` association (`02:00:00:56:44:01`) + shared `VirtualDevice(LOCK_STATE_ALWAYS_UNLOCKED)` + VDM `VirtualDisplay` (`0x0001F5CB`: `VIRTUAL_DISPLAY_FLAG_DEVICE_DISPLAY_GROUP` set, `VIRTUAL_DISPLAY_FLAG_OWN_DISPLAY_GROUP` cleared, `SECURE` omitted, `STEAL_TOP_FOCUS_DISABLED` preserved; graceful fallback to `0x0001FDCB` on Android <14). Strictly guarded on `displayGroupId > 0`, `ShellHelper` wakes only that independent `PowerGroup >= 1` via `IPowerManager.wakeUpWithDisplayId` and holds a dedicated per-VD `Binder`-tokenized `SCREEN_BRIGHT_WAKE_LOCK` (auto-released on destroy or `kill -9`) so **physical Display 0 (`PowerGroup 0`) stays 100% `STATE_OFF` & locked** while VDs render at 60 FPS with Tier 1/2 zero-clipboard input (Tier 3 clipboard fallback remains fail-closed with `DEVICE_LOCKED_CLIPBOARD_PROTECTED`). Switching `allow_lockscreen_vd` in either direction immediately destroys active VirtualDisplays to prevent OS flag desync.
- **`FLAG_SECURE` Preserved**: Intentionally **omits** `VIRTUAL_DISPLAY_FLAG_SECURE (0x4)` so Android blacks out any `FLAG_SECURE` content on every VD (including in `scrcpy` mirrors), reinforced by per-display Layer 2 window inspection and `ScreenshotHardwareBuffer.containsSecureLayers()` fail-closed rejection on `get_screen_image`.
- **Foreground & Cross-VD Anti-Steal Guards**: Before `launch_app(..., display_id > 0)`, `phone-mcpd` checks both (a) `display 0` awake+unlocked foreground (`FOREGROUND_CONFLICT`) and (b) every other active VD (`VD_APP_CONFLICT`), and serializes `clip-paste` behind a global clipboard mutex.
- **60 FPS Zero-Copy GPU `SurfaceView` Bubble ⇄ PiP & `0.33 ms` 1-Hop Binder Touch (`phone-vd-host`)**:
  - `io.local.vdhost` is 100% invisible in the app drawer (`ACTION_MAIN`-only `.DummyMainActivity`) and requests **only `POST_NOTIFICATIONS`** in root mode (zero `INTERNET`, zero `SYSTEM_ALERT_WINDOW`, zero `<queries>`).
  - `ShellHelper` (UID 2000) pushes a live `IVdSurface` `IBinder` (strictly validating `Binder.getCallingUid() == expectedVdHostUid` on every transaction) to `VdSurfaceProvider` (`INTERACT_ACROSS_USERS_FULL` + UID `2000`/`0` gate).
  - Expanding any real-icon App Bubble (`vd_<id>`) attaches its fullscreen `SurfaceView` directly to the VirtualDisplay (`VirtualDisplay.resize(w, h, dpi)` + `setSurface` in `<1 ms` — **native 60 FPS GPU zero-copy, zero black bars, zero JPEG polling**), while Agent `get_screen_image` uses `IWindowManager.captureDisplay` (`ScreenCaptureInternal`) with zero Bubble flicker; collapsing cleanly re-attaches an off-screen `ImageReader` so background Agent automation continues uninterrupted.
  - Touches forward in **`0.33 ms`** (1-hop Binder → `InputManagerGlobal.injectInputEvent`), refreshing a **5-second human-priority yield window** (`HUMAN_ACTIVE_YIELD` + immediate per-VD `SnapshotCache` invalidation; cleared on collapse/PiP) alongside per-VD manual takeover (`VD_HUMAN_LOCKED`). System side-swipe Back gestures are intercepted via **`OnBackInvokedCallback`** and forwarded over 1-hop Binder (`KEYCODE_BACK`) without collapsing the Bubble, while **double-tapping the top `44dp` edge** reveals a pure **2-button dark-glass pill (`PiP` | `锁定`)** (`返回` handled by side-swipe Back, `销毁` by drag-to-`×` / `Disable_Bubble`, and `⌨` removed since Display 0 IME auto-pops on tap).
  - **Main-Screen Display 0 Live IME Proxy & Unified 3-Tier Zero-Clipboard Text Engine**: `VdBubbleActivity` embeds an invisible `1×1px` `ImeProxyView` + `ProxyInputConnection` hosting Display 0's native Chinese/English keyboard while preserving `0x0001EDCB` (`STEAL_TOP_FOCUS_DISABLED`) so background AI never steals Display 0 focus. Short-tapping any VD input field runs a debounced 2-stage transient `TX_IS_FOCUSED_EDITABLE` check (~44 ms, immediately disconnecting `UiAutomation` in `finally`), auto-popping Display 0's real IME and shrinking the Bubble `SurfaceView` above the keyboard via `WindowInsets.Type.ime()` → `VirtualDisplay.resize(w, h - imeBottom, dpi)`. Both Human Display 0 IME (`TX_COMMIT_TEXT`) and Agent `input_text` (supporting `clear_first: bool`) share one 3-tier zero-clipboard engine in `ShellHelper`:
    1. **Tier 1 (`key_events`)**: printable ASCII / `\n` / `\t` via `KeyCharacterMap` (`~1 ms/char`, zero clipboard, zero `UiAutomation`, lockscreen-safe);
    2. **Tier 2 (`action_set_text`)**: CJK/Unicode/Emoji and `clear_first` via transient `UiAutomation` `ACTION_SET_TEXT` + `ACTION_SET_SELECTION` (respecting `isShowingHintText()`, skipping `isPassword()`, splicing at live cursor selection `[lo..hi]`, zero clipboard, lockscreen-safe);
    3. **Tier 3 (`clip_paste_fallback`)**: only if Tier 2 returns `false` (custom Canvas/WebView) — marks temporary `ClipData` `EXTRA_IS_SENSITIVE = true`, fails closed on lockscreen (`DEVICE_LOCKED_CLIPBOARD_PROTECTED`), pastes via 1-hop `KEYCODE_PASTE (279)`, and atomically restores the original clipboard under `CLIP_LOCK`.
  - **Full-Screen GPU-Scaled `TextureView` PiP**: `VdPipActivity` renders via `TextureView` with `SurfaceTexture.setDefaultBufferSize(vdW, vdH)` (zero top-left cropping, full VD bilinear-scaled into aspect-ratio-clamped PiP without resizing VD logical dims), uses native Android PiP controls only (no custom colored-dot `RemoteAction`s), swaps displays **in-place** with zero flicker when switching apps, and exits immediately if its watched VD closes (never hijacking to another VD).
- **Seamless Desktop↔Bubble Handoff & `Disable_Bubble` Lifecycle Cleanup**:
  - `ShellHelper` registers an Android `TaskStackListener`: opening a VD app on physical Display 0 fires `vd_task_handoff` in `<5 ms`, immediately tearing down the VD (`remove_task=false`) and dismissing its Bubble so zero black-screen ghost Bubbles linger while keeping the user's Display 0 app untouched.
  - Swiping a Bubble to `×`, tapping `Manage → Don't bubble` (`Disable_Bubble`), or disabling app bubbles fires `BubbleMetadata.deleteIntent` / `Notification.deleteIntent` + a 1.5s active-VD watchdog → instant `destroy_vd(remove_task=true)` + `nm.cancel()` + orphaned conversation child channel cleanup.
- **Host Native 60 FPS `scrcpy` Preview, Event-Driven Lifecycle Sync & Transparent 404 Session Recovery (`phone-mcp-proxy`)**:
  - `phone-mcp-proxy --endpoint act` defaults to `--preview=scrcpy` (pass `--preview=silent` / `--silent-preview` or `PHONE_MCP_SILENT_PREVIEW=1` to disable; gracefully degrades if `scrcpy` is absent), subscribing silently to real-time `phone_mcp.vd_state` SSE pushes (0 LLM tokens / never emitted to `stdout`, with bounded-backoff `GET` SSE auto-reconnect). `scrcpy` launch is **deferred until a VD has a ready `foreground_pkg`** (triggered immediately by `TaskStackListener` `vd_app_ready` or 1-call `manage_virtual_display(create, package=...)` / `launch_app`), eliminating the 5-second empty-VD black screen and always showing the real app title (`设置 · VD #84`); dismissing a Bubble, handing off an app to Display 0, or pausing on the phone immediately closes the corresponding Mac `scrcpy` window (`<50 ms`, optional `--pause-on-preview-close` sends signed `POST /internal/vd/pause`).
  - In `stdio` mode, `phone-mcp-proxy` caches the client's `initialize` / `notifications/initialized` handshake; if a long-idle or restarted daemon returns `HTTP 404: Session not found`, the proxy transparently re-initializes once, re-signs `/mcp/act` with the fresh `Mcp-Session-Id` + `tls_exporter`, restarts the background `GET` SSE stream, and retries cleanly without leaking duplicate `initialize` replies.
- **Automatic Lifecycle Hygiene & VD Tombstones**: Per-VD idle auto-reaper destroys unused VDs after **600s (10 min)**; toggling `act_paused=true` (via Prism or `phone-mcp-ctl pause`), changing `allow_lockscreen_vd`, or stopping `phone-mcpd` tears down all VDs immediately. The daemon retains tombstones for the last **10** destroyed VDs so subsequent calls referencing an inactive `display_id` receive an actionable close-reason code (`VD_IDLE_EXPIRED`, `VD_HANDED_OFF_TO_USER`, `VD_DISMISSED_BY_USER`, `VD_CLOSED_BY_PAUSE`, or `INVALID_DISPLAY_ID`), while stalled `ShellHelper` commands return structured `SHELL_HELPER_TIMEOUT` errors.

---

## Root-Optional Dual-Mode Operation

| Feature | `--mode=root` (Default) | `--mode=shell` (Non-Root ADB / Shizuku) |
| :--- | :--- | :--- |
| **Daemon Data Dir** | `/data/adb/phone_mcpd/` (`0700 root:root`) | `/data/local/tmp/phone_mcpd/` |
| **VD Host APK** | `phone-vd-host-root.apk` (**`POST_NOTIFICATIONS` only** — zero `INTERNET`, zero overlay, zero `<queries>`, invisible in launcher) | `phone-vd-host-noroot.apk` (`POST_NOTIFICATIONS` + `INTERNET` for `127.0.0.1:18766` only, invisible in launcher) |
| **Prism Companion APK** | `phone-bridge-root.apk` (**0 permissions** — optional!) | `phone-bridge-noroot.apk` (`INTERNET` for `127.0.0.1:18765` + Shizuku `API_V23` launcher — optional!) |
| **Dual Peer IPC** | Reverse UDS (`io.local.phonebridge/files/bridge.sock` & `io.local.vdhost/files/vdhost.sock` `0600`, zero `sepolicy.rule`), `SO_PEERCRED` + `/proc` + SELinux MLS xattr `ipc.secret`, AES-256-GCM Wire v1 | Loopback TCP `127.0.0.1:18765` (Bridge) & `127.0.0.1:18766` (VdHost) with per-peer 32B secret (`phone-mcpd --mode=shell import-noroot-key --peer bridge\|vdhost [--from-clipboard]`), AES-256-GCM Wire v1 |
| **`ShellHelper` Loader** | `io.local.vdhost` `base.apk` or read-only `0444` `<bin_dir>/shell_helper.dex` via `su -Z u:r:shell:s0 -d 2000` (zero dependency on Prism) | `io.local.vdhost` `base.apk` or `0444` `shell_helper.dex` via `app_process64` as UID 2000 |
| **Boot Persistence** | Universal `/data/adb/service.d/90-phone-mcpd.sh` (Magisk / KernelSU / APatch) | ADB shell or pure-Java Shizuku v13 launcher inside `phone-bridge-noroot.apk` |

---

## Zero-Bloat Build Instructions

No Android Studio, no Android SDK, no Android NDK, no Gradle, and no host JDK are required.

### Prerequisites (macOS arm64 / Linux)
- Rust toolchain (`rustup target add aarch64-unknown-linux-musl`)
- `zig` + `cargo-zigbuild` (for compiling bundled `aws-lc-sys` and `libsqlite3-sys` C code)
- `podman` (ephemeral `eclipse-temurin:21-jdk-alpine` container via tar-over-stdio) + `python3` + `openssl` + `rsvg-convert`/`magick` (only for building **棱镜** APKs & Adaptive Icons)
- `adb` (Android Platform-Tools) and optional `scrcpy` (for 60 FPS host VD mirroring; degrades silently if omitted)

### Build Commands

```bash
# 1. Run full Rust workspace unit & integration tests
cargo test --workspace

# 2. Cross-compile static aarch64-unknown-linux-musl phone-mcpd (~11 MB, zero NDK)
./scripts/build-android.sh
# Output: target/aarch64-unknown-linux-musl/release/phone-mcpd

# 3. Build host Mac binaries (phone-mcp-proxy & phone-mcp-ctl)
./scripts/build-mac.sh
# Output: target/release/phone-mcp-proxy, target/release/phone-mcp-ctl

# 4. Build phone-vd-host APKs + standalone shell_helper.dex (v0.1.0, zero host JDK/SDK)
python3 phone-vd-host/build.py
# Output:
#   phone-vd-host/dist/phone-vd-host-root.apk   (POST_NOTIFICATIONS only; zero INTERNET/overlay/launcher icon)
#   phone-vd-host/dist/phone-vd-host-noroot.apk (POST_NOTIFICATIONS + loopback 127.0.0.1:18766)
#   phone-vd-host/dist/shell_helper.dex         (standalone read-only fallback DEX)

# 5. Build optional 棱镜 / Prism APKs (v0.1.0, zero host JDK/SDK)
python3 phone-bridge/build.py
# Output:
#   phone-bridge/dist/phone-bridge-root.apk     (0 permissions; zero INTERNET/overlay/POST_NOTIFICATIONS)
#   phone-bridge/dist/phone-bridge-noroot.apk   (loopback 127.0.0.1:18765 + Shizuku v13 launcher)
```

---

## Quickstart (`--mode=root`)

### 1. One-Command Deploy (`--mode root` or `--mode shell`)

```bash
# Deploy core runtime (phone-mcpd + 0444 shell_helper.dex + phone-vd-host) + optional 棱镜 (Prism)
./target/release/phone-mcp-ctl deploy --mode root

# Or deploy standalone core runtime WITHOUT 棱镜 (Prism):
./target/release/phone-mcp-ctl deploy --mode root --skip-bridge

# Or non-root UID 2000 ADB / Shizuku deploy:
./target/release/phone-mcp-ctl deploy --mode shell
```

*(In `--mode=shell` non-root mode, pair `phone-vd-host-noroot` over UID 2000 without any launcher UI by fetching the loopback secret via `adb shell content call --uri content://io.local.vdhost.pair --method get_secret` — gated by `INTERACT_ACROSS_USERS_FULL` + UID `2000`/`0` check — and piping the 64-hex secret into `adb shell /data/local/tmp/phone_mcpd/bin/phone-mcpd --mode=shell import-noroot-key --peer vdhost`. For optional `phone-bridge-noroot`, copy the secret from Prism or pass `--peer bridge --from-clipboard`.)*

### 2. Initialize Offline `ML-DSA-87` CA & Pair Device

```bash
# Generate offline ML-DSA-87 Root CA + ML-KEM-1024 backup keypair in ~/.config/phone-mcp/pki/ (0700)
./target/release/phone-mcp-ctl init-ca

# Pair device (generates server.key on-device, signs RFC 9881 certs, writes ~/.config/phone-mcp/proxy.toml)
./target/release/phone-mcp-ctl pair --mode root

# Start daemon via universal boot script and verify status
adb shell "su -c '/data/adb/service.d/90-phone-mcpd.sh'"
./target/release/phone-mcp-ctl status --mode root

# Export & locally verify ML-KEM-1024 encrypted backup of SQLite master.key
./target/release/phone-mcp-ctl backup-master-key --mode root
./target/release/phone-mcp-ctl backup-master-key --verify ~/.config/phone-mcp/pki/master-key-backup.mlkem1024.json
```

### 3. Export MCP Client Configuration

```bash
./target/release/phone-mcp-ctl print-mcp-config
```

Paste the generated `mcpServers` block (`phone-readonly` and `phone-act`) into your MCP client (Claude Desktop, Cursor, Antigravity `mcp_config.json`, etc.).

### Emergency Pause / Resume & Certificate Lifecycle

```bash
# Instant 15ms channel-bound ML-DSA-87 emergency stop / resume (destroys all VDs & blocks /mcp/act)
./target/release/phone-mcp-ctl pause
./target/release/phone-mcp-ctl resume

# Certificate rotation & revocation
./target/release/phone-mcp-ctl rotate --role readonly --mode root
./target/release/phone-mcp-ctl revoke <sha384-prefix> --mode root
```

---

## MCP Endpoints, Tools & Resources

### `/mcp/readonly` (Strictly Read-Only)
- **Resources**:
  - `phone://status` — Daemon health, battery, display, bridge state, active PQC profile, and VirtualDisplay state
  - `phone://clipboard` — Live clipboard (reports `locked: true` on Keyguard; redacts `EXTRA_IS_SENSITIVE` & Layer 2 sensitive contexts)
  - `phone://rules` — Active Silent Capture Rules whitelist
  - `phone://conversations/{conv_key}` — Recent encrypted-at-rest events for a conversation
- **Tools**:
  - `list_conversations`
  - `query_notifications` (monotonic `after_id` cursor + RAM-only `:memory:` FTS5 `trigram` CJK search)
  - `list_capture_rules`
  - `get_screen_tree` (optional `display_id`, warm transient `ShellHelper` ~90–140 ms + 30s `snapshot_id` cache + `uiautomator` fallback on display `0`)
  - `get_screen_image` (optional `display_id`, `screencap` on display `0` or `ImageReader` `vd-grab` on VD, NEON downscale + JPEG/PNG + optional Set-of-Mark `eid` badges)

### `/mcp/act` (Channel-Bound `ML-DSA-87` + Touch ID + Fail-Closed Elicitation)
- **Tools**:
  - `manage_virtual_display` (`op: create | status | list | destroy | destroy_all`, optional `name`/`display_id`/`width`/`height`/`dpi` and 1-call `package`/`activity` launch with `vd_app_ready` wait & pre-create conflict check, max 3 concurrent VDs)
  - `consume_inbox` (`mark_read`, `archive`, `delete`)
  - `manage_capture_rules` (`list`, `upsert`, `delete`; hard-rejects Layer 1 packages and self-packages `io.local.vdhost` / `io.local.phonebridge`)
  - `read_scroll_feed` (optional `display_id`, bounded pages & 25s budget, SSE `notifications/progress`, per-swipe Layer 2 gate)
  - `tap` (optional `display_id`, by `eid`+`snapshot_id` or validated in-bounds raw `(x, y)` coordinates, `long_press_ms` bounded to `50..=10000`, with TOCTOU foreground & display verification)
  - `swipe` (optional `display_id`)
  - `input_text` (optional `display_id` & `clear_first`, unified 3-tier zero-clipboard `ShellHelper` engine: `KeyCharacterMap` ASCII → `ACTION_SET_TEXT` CJK/clear → `EXTRA_IS_SENSITIVE` atomic `clip-paste` fallback)
  - `press_key` (optional `display_id`, `back | home | recents | enter | delete | volume_up | volume_down | wake`)
  - `launch_app` (optional `display_id`, strictly blocks Layer 1, `io.local.vdhost`, cross-package activities, `display 0` foreground conflicts, and cross-VD app collisions)

### Internal mTLS Emergency Control Routes (Same `127.0.0.1:8765` CNSA 2.0 Listener)
- `POST /internal/vd/pause` — Requires `client-act` mTLS cert + channel-bound detached `ML-DSA-87` signature (exempt from rate limits); atomically sets `act_paused=true`, destroys all active VDs, and notifies both `phone-vd-host` and **棱镜** via `VdStateEvent`.
- `POST /internal/vd/resume` — Requires `client-act` mTLS cert + channel-bound detached `ML-DSA-87` signature (exempt from `act_paused` block); atomically clears `act_paused=false` and broadcasts updated `VdStateEvent`.

---

## 4-Layer Safety & Privacy Guardrails

1. **Layer 1 — Immutable Sensitive Deny-List**: Hard-coded in both Rust (`phone-mcp-core::safety`) and Java (`HardDenyList.java`) covering banking, payment, securities, password managers, 2FA authenticators, Magisk, and payment/auth/biometric/keyguard sub-activities. Cannot be overridden by rules or cross-package `launch_app`.
2. **Layer 2 — Per-Display Pre-Flight Window & `FLAG_SECURE` Gate**: Every screen perception, clipboard, and UI actuation call inspects live `dumpsys` display/window state scoped to the target `display_id` and hard-aborts (`BLOCKED_SENSITIVE_CONTEXT`) if the target display shows any Layer 1 app/activity or `FLAG_SECURE` window (plus screen-OFF/Keyguard on `display 0`, and `LOCKSCREEN_VD_DISABLED` when locked with default `allow_lockscreen_vd=false`, post-FBE check, and foreground anti-steal guard on VirtualDisplay) — re-checked after Elicitation approval to defeat TOCTOU races.
3. **Layer 3 — Silent Capture & PII Protection**: Default-Deny Silent Capture Rules whitelist (managed in **棱镜 / Prism** with one-tap QQ/WeChat/Xiaohongshu/WeRead presets); preserves Android OS OTP redaction; applies secondary CJK-safe regex redaction (OTP, CN mobile, CN ID, Luhn bank cards) and default-on keyed `HMAC-SHA384` sender pseudonymization (`User_<8 hex>`).
4. **Layer 4 — Streamlined 4-Trigger Fail-Closed MCP Elicitation & Kill-Switches**: High-risk `/mcp/act` calls require interactive MCP Elicitation strictly for **4 irreversible / outbound triggers** (keeping reversible searches, typing, `submit=false`, and rule deletion at L1 without duplicate Touch ID prompts):
   1. **Money / destructive / privilege `tap`** in any app (`支付|付款|确认支付|转账|下单|购买|删除|清空|卸载|授权|允许|Pay|Transfer|Delete|Uninstall|Buy|Allow|Grant`);
   2. **Outbound messaging / posting / commerce**: `tap` on send/publish/reply buttons in messaging/social/commerce apps, blind raw `(x, y)` `tap` without `eid` in sensitive messaging/commerce apps, or `input_text(submit=true)` in outbound messaging/commerce apps;
   3. **Permanent data deletion**: `consume_inbox(action="delete")`;
   4. **Notification-swallowing rules**: `manage_capture_rules(upsert, action="capture_and_dismiss")` (reversible `delete` is L1).

   All 4 triggers fail closed with structured agent-actionable error codes (`ELICITATION_TIMED_OUT`, `ELICITATION_CANCELLED`, `ELICITATION_DECLINED`, `ELICITATION_UNAVAILABLE`, plus `BIOMETRIC_SESSION_TIMEOUT` for 60s session-unlock timeouts). On macOS, `phone-mcp-proxy stdio --endpoint act` handles `elicitation/create` locally by default (`--elicitation=local-biometric`, pass `--elicitation=passthrough` to forward to the MCP host) via a fresh uncached Touch ID / Apple Watch / login password prompt (`LocalAuthentication` + `Foundation` only, zero `AppKit`, 55s timeout, forged `stdin` response/batch protection), enabling fail-closed hardware confirmation even in terminal/CLI MCP hosts that auto-cancel elicitations. One-tap **暂停静默捕获** (`capture_paused`) and **暂停远程操控** (`act_paused`, which also tears down any active VirtualDisplay immediately) live in the offline **棱镜** UI.

---

## License

MIT
