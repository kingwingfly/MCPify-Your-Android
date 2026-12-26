# MCPify-Your-Phone

A standalone, post-quantum secured **Model Context Protocol (MCP)** server for Android devices, built in Rust with a decoupled three-layer Android architecture (`v0.1.0`):

1. **Core Runtime** (`phone-mcpd` + launcher-invisible `phone-vd-host` / `io.local.vdhost` + read-only `shell_helper.dex` fallback) — runs completely standalone without needing the user-facing companion app.
2. **Host Tooling** (`phone-mcp-proxy` + `phone-mcp-ctl` + standalone native `phone-mcp-view`) — headless pure-Rust PQC mTLS proxy (zero `scrcpy`, zero desktop ADB preview, zero AppKit/FFmpeg bloat; 50-LOC Touch ID gate on macOS) + cross-platform `gpui 0.3.0` + `ffmpeg-next 9.1.0` hardware-accelerated PQC video viewer (`--preview=native|silent`) streaming directly over CNSA 2.0 mTLS.
3. **Optional User App** (**棱镜 / Prism**, `io.local.phonebridge`) — zero-permission root flavor (no `POST_NOTIFICATIONS`, no `INTERNET`, no `SYSTEM_ALERT_WINDOW`) for configuration, environment self-check, silent notification capture rules, and scratchpad inbox (`noroot` flavor also ships a pure-Java Shizuku v13 launcher).

Designed for **zero Xposed / LSPosed**, **zero persistent Accessibility Service**, **zero `SYSTEM_ALERT_WINDOW`**, **zero Android SDK / NDK / Gradle bloat** on the host, **CNSA 2.0 post-quantum cryptography**, and a **3-slot managed off-screen VirtualDisplay pool** with **1 App = 1 real-icon native Bubble ⇄ PiP** and **human-priority co-control**.

---

## Architecture

```text
+----------------------------------+          CNSA 2.0 PQC mTLS over HTTP/2 (h2)          +----------------------------------------+
| Host (macOS / Linux / Windows)   |   SECP384R1MLKEM1024 + TLS13_AES_256_GCM_SHA384      | Android Core Runtime (Standalone)      |
|                                  |          RFC 9881 ML-DSA-87 Client/Server Certs      |                                        |
|  MCP Host (Claude / agy / etc.)  |  + Channel-Bound Detached ML-DSA-87 Sig (/mcp/act)   |  phone-mcpd (static aarch64 musl)      |
|          |  stdio / local HTTP   |                                                      |    ├── /mcp/readonly (5 tools, 4 res)  |
|          v                       |        ADB forward / LAN / Tailscale (untrusted)     |    ├── /mcp/act      (9 tools + gate)  |
|  phone-mcp-proxy (100% headless) | ===================================================> |    ├── /internal/vd/{events,stream,in} |
|    ├── Touch ID 10m + Elicit     |                                                      |    ├── POST /internal/vd/{pause,resume}|
|    ├── Silent vd_state SSE sync  |    PMV1 60 FPS H.264/HEVC + Touch/Scroll/IME over    |    ├── SQLite AES-256-GCM + RAM FTS5   |
|    └── Server SHA-384 pin        |  <================================================>  |    ├── 3-VD Pool + 5s Human Yield      |
|                                  |         Pure CNSA 2.0 PQC mTLS (ZERO scrcpy!)        |    └── Warm ShellHelper (UID 2000)     |
|  phone-mcp-view (gpui + FFmpeg)  |                                                      |          (vdhost APK or 0444 .dex)     |
|    ├── macOS VideoToolbox Metal  |                                                      |        ^                       ^       |
|    ├── Linux/Win BGRA RenderImg  |        Offline ML-DSA-87 CA / deploy / pause|resume  |  UDS/18766 (VdHost)     UDS/18765 (UI) |
|    └── Native OS CJK IME + 熔断  | ---------------------------------------------------> |        v                       v       |
|  phone-mcp-ctl (ML-KEM backup)   |                                                      | phone-vd-host        棱镜 / Prism    |
+----------------------------------+                                                      | (io.local.vdhost)    (optional app)  |
                                                                                          | • No launcher icon   • 0 perms(root) |
                                                                                          | • 1 App = 1 Bubble   • Notif capture |
                                                                                          | • MediaCodec H264/HEVC • Self-check  |
                                                                                          | • 0.33ms 1-hop touch • Shizuku(shell)|
                                                                                          | • Seamless PiP swap                  |
                                                                                          +----------------------------------------+
```

### Workspace Crates & Components

| Component | Path | Purpose |
| :--- | :--- | :--- |
| **`phone-mcp-core`** | `crates/phone-mcp-core/` | CNSA 2.0 `rustls` provider, RFC 9881 `ML-DSA-87` PKI/CSR & detached request signing, `ML-KEM-1024` master-key backup, Wire Protocol v1 AES-256-GCM framing, `PeerRole::{Bridge, VdHost}` fail-closed `UiRpcCmd` allowlists, Layer 1 immutable deny-list, CJK-safe PII/OTP redactor, keyed HMAC-SHA384 pseudonymizer, and shared VD/input DTOs. |
| **`phone-mcp-daemon`** (`phone-mcpd`) | `crates/phone-mcp-daemon/` | Static `aarch64-unknown-linux-musl` daemon (`--mode=root\|shell`, **`mimalloc`** global allocator + `parking_lot` + `bon` + `crossbeam-channel` on tuned `tokio` `epoll`), dual isolated `rmcp 3.17` Streamable HTTP servers (`/mcp/readonly` & `/mcp/act`), `PeerRole::Act`-gated CNSA 2.0 internal VD routes (`GET /internal/vd/events` SSE with `preview_open_seq`/`preview_focus_display_id`, `GET /internal/vd/{id}/icon`, cancel-safe `GET /internal/vd/{id}/stream` `PMV1` binary video relay with 600ms linked `FLAG_SECURE`/Layer-1 gate watcher & live `FLAG_PAUSED_SENSITIVE`, `POST /internal/vd/{id}/input` with 1500ms gate cache, 13-keycode allowlist, `relaunch` with FBE/lockscreen/Layer-1/conflict + `app_epoch` guard, & automatic 5s `HUMAN_ACTIVE_YIELD`), channel-bound `ML-DSA-87` `POST /internal/vd/{pause,resume}`, dual full-duplex `PeerIpcTransport` (`Bridge` + `VdHost`, with `list_inbox`/`delete_event`/`clear_inbox` restricted strictly to `PeerRole::Bridge`), async event-driven `ShellHelper` loader (`io.local.vdhost` / `0444` `shell_helper.dex`, `vd_app_ready`, `vd_app_exited`, `vd_task_handoff`, `vd_human_input`, `vd_resized`, `register-surface-host`), encrypted SQLite + `:memory:` FTS5 `trigram`, per-display Layer 2 `FLAG_SECURE`/Keyguard gate, foreground & cross-VD anti-steal guards, 3-VD pool + 10-entry VD tombstones + 10-min idle reaper, NEON resize & SoM overlays. |
| **`phone-mcp-proxy`** | `crates/phone-mcp-proxy/` | Pure-Rust 100% headless host MCP `stdio` and local loopback HTTP reverse proxy (`mimalloc` + `parking_lot` + `bon`) over direct `tokio-rustls` + multiplexed `hyper` `h2` (zero `scrcpy`, zero desktop ADB preview, zero `AppKit`/`gpui`/`ffmpeg`), channel-bound `/mcp/act` detached signing, transparent HTTP `404 Session not found` auto-recovery, non-blocking bidirectional SSE + local native macOS Touch ID MCP Elicitation handler (`--elicitation=local-biometric\|passthrough`, fresh uncached `LAContext`, forged-stdin response protection), 10-minute `LocalAuthentication` `/mcp/act` session unlock, and on-demand sibling `phone-mcp-view` lifecycle launcher (`--preview=native\|silent`, `--pause-on-preview-close`, phone-triggered `preview_open_seq` auto-reopen). |
| **`phone-mcp-view`** *(standalone)* | `crates/phone-mcp-view/` | Cross-platform native adaptive Day/Night Google Material 3 + Apple PQC mTLS VirtualDisplay viewer (`gpui 0.3.0` with `font-kit` + `ffmpeg-next 9.1.0` + `mimalloc` + `parking_lot` + `bon` + `crossbeam-channel` + `rayon`, kept in `workspace.exclude` so headless crates build on stable Rust with zero GUI/FFmpeg deps): connects directly to `phone-mcpd` over CNSA 2.0 mTLS (works even while phone screen is OFF & locked!), decodes `PMV1` hardware H.264/HEVC via **macOS VideoToolbox zero-copy `CVPixelBuffer` (`420f`) Metal `gpui::surface`** or cross-platform **BGRA `gpui::RenderImage`** (with mandatory `window.drop_image(old)`), sunny rainbow Prism macOS Dock icon, adaptive Light/Dark + bilingual `zh`/`en` UI, **pure-icon circular toolbar** (real Android app-icon tabs + Back / Lock / Close / `ML-DSA-87` Stop-Resume with native tooltips), 1-click **App-Exited Recovery Card** & Privacy Shield, ordered FIFO touch/scroll/keyboard input (120 Hz move coalescing), and full native OS Chinese/CJK IME (`gpui::EntityInputHandler`). |
| **`phone-mcp-ctl`** | `crates/phone-mcp-ctl/` | Offline `ML-DSA-87` Root CA management (`mimalloc`), on-device CSR signing & ADB pairing, one-command `deploy --mode root\|shell`, 15ms signed `pause` / `resume`, certificate rotation/revocation, `ML-KEM-1024` backup verification, status inspection (all active VDs, yield/lock states, `bridge_connected` & `vdhost_connected`), and `print-mcp-config`. |
| **`phone-vd-host`** (`io.local.vdhost`) | `phone-vd-host/` | Launcher-invisible VD runtime companion (`v0.1.0`, `ACTION_MAIN`-only `.DummyMainActivity`, root APK requests **only `POST_NOTIFICATIONS`** — zero `INTERNET`, zero `SYSTEM_ALERT_WINDOW`, zero `<queries>`): bundles `io.local.vdhost.ShellHelper` (also emitted standalone as `dist/shell_helper.dex`) with private non-enumerable VDs (`VIRTUAL_DISPLAY_FLAG_PUBLIC` dropped: `0x0001F5CA` / `0x0001EDCA`), hardware `MediaCodec` H.264/HEVC `PMV1` streaming (`COLOR_RANGE_FULL`, `@pmcp_stream_*` abstract UDS + `SO_PEERCRED` + 32B token, simultaneous Bubble/PiP VDM mirror `0x8010`), `inject-scroll` + `0.33 ms` 1-hop Binder touch, cross-process zero-copy GPU `Surface` Binder (`VdSurfaceProvider` + `VirtualDisplay.resize`), unified 3-tier zero-clipboard text engine + `TX_IS_FOCUSED_EDITABLE` main-screen IME proxy, `IWindowManager.captureDisplay` (`ScreenCaptureInternal`) flicker-free capture, real-time `TaskStackListener` (`vd_app_ready`, `vd_app_exited`, `vd_task_handoff`), **1 App = 1 real-icon 60 FPS `SurfaceView` Bubble** (`VdBubbleActivity` with adaptive Day/Night Google Material 3 **pure-icon** double-tap floating pill & App-Exited recovery card), and full-screen GPU-scaled `TextureView` in-place `VdPipActivity`. |
| **`phone-bridge`** (**棱镜 / Prism**, `io.local.phonebridge`) | `phone-bridge/` | Optional standalone user app (`v0.1.0`, sunny rainbow Crystal Prism Adaptive Icon; **`root` APK has 0 permissions**): `NotificationListenerService` (Silent Capture Rules), translucent `ShareReceiverActivity` (`存入棱镜`), sunny Material 3 Expressive + **HTML-in-Canvas** (WebView 157+ progressive enhancement) Day/Night & bilingual `zh`/`en` UI with collapsible left navigation drawer (**总览 + 环境自检 / 捕获消息管理 / 随手记 / 捕获规则** — full search, filter, single/batch delete & clear via `PeerRole::Bridge`-only IPC), and in `noroot` flavor only, a pure-Java **Shizuku v13 Binder launcher** + clipboard pairing helper. |
| **Scripts** | `scripts/` | `build-android.sh` (static musl cross-build), `build-mac.sh` (headless macOS `proxy`/`ctl` build on stable Rust), `build-view.sh` (native `gpui` + FFmpeg `phone-mcp-view` build), `90-phone-mcpd.sh` (universal `/data/adb/service.d/` boot script). |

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

## Managed Off-Screen VirtualDisplay Pool, Phase 5 Expressive UI & Rust Systems Stack (Phase 3A–5)

`phone-mcpd` and `io.local.vdhost.ShellHelper` manage a **3-slot isolated off-screen Android VirtualDisplay pool** (`MAX_VIRTUAL_DISPLAYS = 3`, `1080×2340 @ 440dpi` default) so the agent and user can view and co-control multiple background apps concurrently without disturbing the physical screen:

- **Private Non-Enumerable VirtualDisplays (`VIRTUAL_DISPLAY_FLAG_PUBLIC` Dropped)**: Because external `scrcpy` mirroring is completely removed, all VirtualDisplays omit `VIRTUAL_DISPLAY_FLAG_PUBLIC (0x1)` (`0x0001EDCA` default-OFF / `0x0001F5CA` VDM lockscreen-ON / `0x0001FDCA` legacy fallback) — third-party apps cannot enumerate our VDs via `DisplayManager.getDisplays()`, further shrinking the detection surface.
- **Lockscreen Policy — Disabled by Default (`allow_lockscreen_vd = false`) & True Lockscreen-OFF Independent `PowerGroup >= 1` (`VirtualDeviceManager`, Root & Non-Root UID 2000)**:
  - By default, `allow_lockscreen_vd` is **`false`** and VirtualDisplays stay on the `DisplayManager` `0x0001EDCA` path (explicitly **omitting** `VIRTUAL_DISPLAY_FLAG_ALWAYS_UNLOCKED = 0x1000`, zero `VirtualDevice`, zero wakelock).
  - If the phone is locked while `allow_lockscreen_vd = false`, `phone-mcpd` hard-blocks VirtualDisplay operations with **`LOCKSCREEN_VD_DISABLED`** and self-explanatory instructions guiding the agent to ask the user to unlock the phone or explicitly enable **「允许锁屏后台副屏」** in **棱镜 → 总览**.
  - Only when the user manually enables **「允许锁屏后台副屏」** on the phone (still requiring post-first-unlock FBE `sys.user.0.ce_available=true`) does `ShellHelper` (running as UID 2000 in both `--mode=root` and `--mode=shell`) bypass the Android 17 `separate_timeouts` `LogicalDisplayMapper` `DisplayGroup 0` bug by reusing a single idempotent self-managed `COMPANION_DEVICE_APP_STREAMING` association (`02:00:00:56:44:01`) + shared `VirtualDevice(LOCK_STATE_ALWAYS_UNLOCKED)` + VDM `VirtualDisplay` (`0x0001F5CA`: `VIRTUAL_DISPLAY_FLAG_DEVICE_DISPLAY_GROUP` set, `VIRTUAL_DISPLAY_FLAG_OWN_DISPLAY_GROUP` cleared, `PUBLIC` and `SECURE` omitted, `STEAL_TOP_FOCUS_DISABLED` preserved; graceful fallback to `0x0001FDCA` on Android <14). Strictly guarded on `displayGroupId > 0`, `ShellHelper` wakes only that independent `PowerGroup >= 1` via `IPowerManager.wakeUpWithDisplayId` and holds a dedicated per-VD `Binder`-tokenized `SCREEN_BRIGHT_WAKE_LOCK` (auto-released on destroy or `kill -9`) so **physical Display 0 (`PowerGroup 0`) stays 100% `STATE_OFF` & locked** while VDs render at 60 FPS with Tier 1/2 zero-clipboard input (Tier 3 clipboard fallback remains fail-closed with `DEVICE_LOCKED_CLIPBOARD_PROTECTED`). Switching `allow_lockscreen_vd` in either direction immediately destroys active VirtualDisplays to prevent OS flag desync.
- **`FLAG_SECURE` Preserved**: Intentionally **omits** `VIRTUAL_DISPLAY_FLAG_SECURE (0x4)` so Android blacks out any `FLAG_SECURE` content on every VD, reinforced by per-display Layer 2 window inspection, out-of-band 1 Hz `FLAG_SECURE` / Layer 1 video stream cancellation (`FLAG_PAUSED_SENSITIVE`), and `ScreenshotHardwareBuffer.containsSecureLayers()` fail-closed rejection on `get_screen_image`.
- **Foreground & Cross-VD Anti-Steal Guards**: Before `launch_app(..., display_id > 0)`, `phone-mcpd` checks both (a) `display 0` awake+unlocked foreground (`FOREGROUND_CONFLICT`) and (b) every other active VD (`VD_APP_CONFLICT`), and serializes `clip-paste` behind a global clipboard mutex.
- **60 FPS Zero-Copy GPU `SurfaceView` Bubble ⇄ PiP & `0.33 ms` 1-Hop Binder Touch (`phone-vd-host`)**:
  - `io.local.vdhost` is 100% invisible in the app drawer (`ACTION_MAIN`-only `.DummyMainActivity`) and requests **only `POST_NOTIFICATIONS`** in root mode (zero `INTERNET`, zero `SYSTEM_ALERT_WINDOW`, zero `<queries>`).
  - `ShellHelper` (UID 2000) pushes a live `IVdSurface` `IBinder` (strictly validating `Binder.getCallingUid() == expectedVdHostUid` on every transaction) to `VdSurfaceProvider` (`INTERACT_ACROSS_USERS_FULL` + UID `2000`/`0` gate).
  - Expanding any real-icon App Bubble (`vd_<id>`) attaches its fullscreen `SurfaceView` directly to the VirtualDisplay (`VirtualDisplay.resize(w, h, dpi)` + `setSurface` in `<1 ms` — **native 60 FPS GPU zero-copy, zero black bars, zero JPEG polling**), while Agent `get_screen_image` uses `IWindowManager.captureDisplay` (`ScreenCaptureInternal`) with zero Bubble flicker; collapsing cleanly re-attaches an off-screen `ImageReader` so background Agent automation continues uninterrupted.
  - Touches forward in **`0.33 ms`** (1-hop Binder → `InputManagerGlobal.injectInputEvent`), refreshing a **5-second human-priority yield window** (`HUMAN_ACTIVE_YIELD` + immediate per-VD `SnapshotCache` invalidation; cleared on collapse/PiP) alongside per-VD manual takeover (`VD_HUMAN_LOCKED`). System side-swipe Back gestures are intercepted via **`OnBackInvokedCallback`** and forwarded over 1-hop Binder (`KEYCODE_BACK`) without collapsing the Bubble, while **double-tapping the top `44dp` edge** reveals an adaptive Day/Night Google Material 3 **pure-icon floating pill** (**PiP** | **Desktop Cast** | **Lock/Unlock**, 42dp ripple targets with zero text clutter). When pressing Back exits the root Activity on an empty VD, `TaskStackListener` emits `vd_app_exited` and displays an adaptive **App-Exited Recovery Card** (`relaunch_vd_app` 1-click relaunch or close).
  - **Main-Screen Display 0 Live IME Proxy & Unified 3-Tier Zero-Clipboard Text Engine**: `VdBubbleActivity` embeds an invisible `1×1px` `ImeProxyView` + `ProxyInputConnection` hosting Display 0's native Chinese/English keyboard while preserving `0x0001EDCB` (`STEAL_TOP_FOCUS_DISABLED`) so background AI never steals Display 0 focus. Short-tapping any VD input field runs a debounced 2-stage transient `TX_IS_FOCUSED_EDITABLE` check (~44 ms, immediately disconnecting `UiAutomation` in `finally`), auto-popping Display 0's real IME and shrinking the Bubble `SurfaceView` above the keyboard via `WindowInsets.Type.ime()` → `VirtualDisplay.resize(w, h - imeBottom, dpi)`. Both Human Display 0 IME (`TX_COMMIT_TEXT`) and Agent `input_text` (supporting `clear_first: bool`) share one 3-tier zero-clipboard engine in `ShellHelper`:
    1. **Tier 1 (`key_events`)**: printable ASCII / `\n` / `\t` via `KeyCharacterMap` (`~1 ms/char`, zero clipboard, zero `UiAutomation`, lockscreen-safe);
    2. **Tier 2 (`action_set_text`)**: CJK/Unicode/Emoji and `clear_first` via transient `UiAutomation` `ACTION_SET_TEXT` + `ACTION_SET_SELECTION` (respecting `isShowingHintText()`, skipping `isPassword()`, splicing at live cursor selection `[lo..hi]`, zero clipboard, lockscreen-safe);
    3. **Tier 3 (`clip_paste_fallback`)**: only if Tier 2 returns `false` (custom Canvas/WebView) — marks temporary `ClipData` `EXTRA_IS_SENSITIVE = true`, fails closed on lockscreen (`DEVICE_LOCKED_CLIPBOARD_PROTECTED`), pastes via 1-hop `KEYCODE_PASTE (279)`, and atomically restores the original clipboard under `CLIP_LOCK`.
  - **Full-Screen GPU-Scaled `TextureView` PiP**: `VdPipActivity` renders via `TextureView` with `SurfaceTexture.setDefaultBufferSize(vdW, vdH)` (zero top-left cropping, full VD bilinear-scaled into aspect-ratio-clamped PiP without resizing VD logical dims), uses native Android PiP controls only (no custom colored-dot `RemoteAction`s), swaps displays **in-place** with zero flicker when switching apps, and exits immediately if its watched VD closes (never hijacking to another VD).
- **Seamless Desktop↔Bubble Handoff & `Disable_Bubble` Lifecycle Cleanup**:
  - `ShellHelper` registers an Android `TaskStackListener`: opening a VD app on physical Display 0 fires `vd_task_handoff` in `<5 ms`, immediately tearing down the VD (`remove_task=false`) and dismissing its Bubble so zero black-screen ghost Bubbles linger while keeping the user's Display 0 app untouched.
  - Swiping a Bubble to `×`, tapping `Manage → Don't bubble` (`Disable_Bubble`), or disabling app bubbles fires `BubbleMetadata.deleteIntent` / `Notification.deleteIntent` + a 1.5s active-VD watchdog → instant `destroy_vd(remove_task=true)` + `nm.cancel()` + orphaned conversation child channel cleanup.
- **End-to-End CNSA 2.0 PQC Native Video Viewer (`phone-mcp-view` + `PMV1` Stream, Zero `scrcpy` / Zero Desktop ADB)**:
  - **Phone (`ShellHelper`)**: Encodes active VDs via hardware `MediaCodec` H.264/HEVC (`c2.qti.avc.encoder` / `c2.qti.hevc.encoder`, `COLOR_RANGE_FULL`, `priority=0`, `latency=1`, `prepend-sps-pps-to-idr-frames=1`) into the compact **`PMV1`** binary framing (16B stream header + 20B per-packet header, `4 MiB` frame cap) over a single-accept Linux abstract-namespace Unix socket (`@pmcp_stream_<pid>_<seq>`, kernel auto-cleaned on exit) gated by `SO_PEERCRED` (`uid 0/2000`) + constant-time 32B token handshake. Attaches directly to the VD when Phone Bubble/PiP is closed (zero extra GPU pass, works seamlessly while Display 0 is `STATE_OFF` & locked!) and spawns an on-demand VDM mirror VD (`0x8010` sharing the exact `PowerGroup >= 1`) whenever Bubble/PiP opens simultaneously so both phone and desktop run at 60 FPS concurrently.
  - **Daemon (`phone-mcpd`)**: Relays `PMV1` video, live state SSE, app icons, and low-latency human input directly over the existing CNSA 2.0 PQC mTLS `h2` listener (`ClientRole::Act` required, `403` for `readonly`):
    - `GET /internal/vd/events` (`text/event-stream` live VD pool snapshots including `preview_open_seq` / `preview_focus_display_id` + 15s keepalive);
    - `GET /internal/vd/{display_id}/icon` (real Android app icon PNG, `<= 256 KiB`, `Cache-Control: no-store`, Layer-1 guarded);
    - `GET /internal/vd/{display_id}/stream?codec=h264|hevc&bitrate=...&fps=...` (cancel-safe reader with out-of-band linked 600 ms `FLAG_SECURE`/Layer-1 gate watcher emitting `FLAG_PAUSED_SENSITIVE (0x08)` and refreshing the 1.5s input gate cache, per-VD single-stream replacement, and leak-free `VdStreamDropGuard` calling `vd-stream-stop`);
    - `POST /internal/vd/{display_id}/input` (`<= 64 KiB`; `touch`, `scroll`, 13-keycode allowlist `key`, unified 3-tier zero-clipboard `commit_text`, `set_lock`, `destroy`), enforcing Layer 1/2 gates via the watcher-refreshed fast-path cache (instantly invalidated on pause/app-change/destroy) and **automatically triggering 5s `HUMAN_ACTIVE_YIELD` + `SnapshotCache` invalidation** on every desktop human interaction.
  - **Desktop (`phone-mcp-proxy` + `phone-mcp-view`)**: `phone-mcp-proxy --endpoint act` stays 100% headless (`--preview=native|silent`, default `native`, `PHONE_MCP_SILENT_PREVIEW=1` disables; zero `scrcpy`, zero `adb`, zero `AppKit`/`gpui`/`ffmpeg`), silently consuming `/mcp/act` `phone_mcp.vd_state` SSE pushes (0 LLM tokens, bounded-backoff `GET` SSE auto-reconnect + transparent `404 Session not found` recovery), spawning ONE sibling multi-VD `phone-mcp-view` window once `>= 1` VD has a ready `foreground_pkg` (exiting with dedicated code `42` on `--auto-exit-when-empty` so `--pause-on-preview-close` never races with phone-side VD close), and **auto-reopening from phone** whenever Prism (`桌面投屏`) or Bubble (`桌面`) fires `open_desktop_preview` (`preview_open_seq` advances, clearing any manual-close silence). `phone-mcp-view` (`gpui 0.3.0` with `font-kit` + `ffmpeg-next 9.1.0`) auto-fits **exact 1:1 aspect-ratio** window dimensions (portrait `372×850` for `1080×2340`, landscape, and Bubble resizes with zero black bars without fighting manual resizing), renders **zero-copy Metal `gpui::surface(CFRetained<CVPixelBuffer>)`** (`420f`) via macOS VideoToolbox or cross-platform **BGRA `gpui::RenderImage`** (with mandatory `window.drop_image(old)`), adapts live to system Light/Dark mode (`window.appearance()`) and `zh`/`en` locale, displays a **pure-icon circular toolbar** (real Android app-icon tabs + Back / Lock / Close / `ML-DSA-87` Stop-Resume with native tooltips), sunny rainbow Prism macOS Dock icon, 1-click **App-Exited Recovery Card** (`{"action":"relaunch"}`), and adaptive Privacy Shield, routes interactive inputs over a single persistent HTTP/2 mTLS connection through an ordered FIFO worker (120 Hz move coalescing), and supports full native OS Chinese/CJK IME via `EntityInputHandler`.
- **Sunny Material 3 Expressive Prism UI & Captured Inbox Manager (Phase 5)**:
  - **Prism (`phone-bridge`)** adopts a sunlit Material 3 Expressive + progressive **HTML-in-Canvas** (`<canvas content="drawable">` on Android WebView 157+ with automatic fallback) Day/Night design, system-default `zh`/`en` localization, a collapsible left navigation drawer, and a full **Captured Inbox Manager** (`list_inbox`, `delete_event`, `clear_inbox` — strictly allowed **only** on `PeerRole::Bridge` over root-authenticated local UDS, rejected on `PeerRole::VdHost`) with search, source/package filters, single/batch delete, and atomic FTS5 cleanup while keeping `phone-bridge-root.apk` at **0 permissions**.
- **Modern Rust Systems Stack (Phase 5)**:
  - All 4 Rust binaries (`phone-mcpd`, `phone-mcp-proxy`, `phone-mcp-ctl`, `phone-mcp-view`) run **`mimalloc`** as their global allocator (`#[global_allocator]`), replacing musl's contended `mallocng` on Android and speeding up frame/buffer allocations on desktop; non-async locks use **`parking_lot`** (zero poison boilerplate), multi-parameter configs/handshakes use compile-time **`bon`** builders, cross-thread queues use **`crossbeam-channel`**, and `phone-mcp-view` parallelizes BGRA pixel swizzling & 256×256 Prism Dock icon synthesis with **`rayon`**.
  - On-device async I/O intentionally uses tuned **`tokio` (`epoll`) + `mimalloc`** rather than `io_uring` because legacy non-GKI Android kernels (e.g., Linux 4.19) lack `io_uring` and newer Android SELinux policies restrict `io_uring_setup` syscalls.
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

### Prerequisites
- **Headless Core & Daemon (macOS / Linux / Windows)**:
  - Stable Rust toolchain (`rustup target add aarch64-unknown-linux-musl`) — `crates/phone-mcp-view` lives in `workspace.exclude`, so `phone-mcp-{core,daemon,proxy,ctl}` compile on stable Rust with **zero GUI or FFmpeg dependencies**.
  - `zig` + `cargo-zigbuild` (for cross-compiling `phone-mcpd` with bundled `aws-lc-sys` and `libsqlite3-sys`, zero Android NDK)
  - `podman` (ephemeral `eclipse-temurin:21-jdk-alpine` container via tar-over-stdio) + `python3` + `openssl` + `rsvg-convert`/`magick` (only for building Android APKs)
  - `adb` (Android Platform-Tools — only for initial USB/wireless deploy & pairing, NOT required for desktop preview!)
- **Optional Cross-Platform Native Viewer (`phone-mcp-view` — `gpui 0.3.0` + `ffmpeg-next 9.1.0`, zero `scrcpy`)**:
  - Rust `>= 1.100` (or `rustup toolchain install nightly` for `gpui-macros 0.3.0`)
  - **macOS (Apple Silicon / Intel — zero Xcode required, uses `gpui_platform` `runtime_shaders`)**:
    ```bash
    brew install ffmpeg pkg-config
    ./scripts/build-view.sh
    ```
  - **Linux (Wayland & X11 enabled automatically via target deps in `crates/phone-mcp-view/Cargo.toml`)**:
    ```bash
    # Debian / Ubuntu:
    sudo apt install libavcodec-dev libavformat-dev libavutil-dev libswscale-dev pkg-config clang \
                     libxkbcommon-dev libwayland-dev libxcb1-dev libvulkan-dev
    ./scripts/build-view.sh
    ```
  - **Windows (x64 / arm64)**:
    - Install LLVM (`clang` for `ffmpeg-sys-next` bindgen) and `libav*` development libraries via **vcpkg** (`vcpkg install ffmpeg:x64-windows` + `VCPKG_ROOT`) **or** download a prebuilt FFmpeg **shared-dev** archive (Gyan.dev / BtbN `ffmpeg-master-latest-win64-gpl-shared.zip`), set `FFMPEG_DIR=<path-to-ffmpeg-dev>` (and add `%FFMPEG_DIR%\bin` to `PATH`), then build:
      ```powershell
      cargo +nightly build --release --manifest-path crates\phone-mcp-view\Cargo.toml --target-dir crates\phone-mcp-view\target
      copy crates\phone-mcp-view\target\release\phone-mcp-view.exe target\release\phone-mcp-view.exe
      ```

### Build Commands

```bash
# 1. Run full headless Rust workspace unit & integration tests (stable Rust, zero GUI/FFmpeg)
cargo test --workspace

# 2. Cross-compile static aarch64-unknown-linux-musl phone-mcpd (~11 MB, zero NDK)
./scripts/build-android.sh
# Output: target/aarch64-unknown-linux-musl/release/phone-mcpd

# 3. Build headless host Mac binaries (phone-mcp-proxy & phone-mcp-ctl, stable Rust, zero AppKit)
./scripts/build-mac.sh
# Output: target/release/phone-mcp-proxy, target/release/phone-mcp-ctl

# 4. Build optional native PQC desktop viewer (phone-mcp-view, gpui + FFmpeg, zero scrcpy)
./scripts/build-view.sh
# Output: target/release/phone-mcp-view (placed beside phone-mcp-proxy for automatic discovery)

# 5. Build phone-vd-host APKs + standalone shell_helper.dex (v0.1.0, zero host JDK/SDK)
python3 phone-vd-host/build.py
# Output:
#   phone-vd-host/dist/phone-vd-host-root.apk   (POST_NOTIFICATIONS only; zero INTERNET/overlay/launcher icon)
#   phone-vd-host/dist/phone-vd-host-noroot.apk (POST_NOTIFICATIONS + loopback 127.0.0.1:18766)
#   phone-vd-host/dist/shell_helper.dex         (standalone read-only fallback DEX)

# 6. Build optional 棱镜 / Prism APKs (v0.1.0, zero host JDK/SDK)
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

### Internal mTLS VD Streaming, Human Input & Emergency Control Routes (Same `127.0.0.1:8765` CNSA 2.0 Listener)
All routes strictly require `client-act` CNSA 2.0 mTLS (`403 Forbidden` for `client-readonly`; legacy `/internal/vd/.../frame` remains `404`):
- `GET /internal/vd/events` — `text/event-stream` pushing immediate and real-time VD pool snapshots (`active_displays`, `act_paused`, `allow_lockscreen_vd`, `screen_on`, `locked`) with 15s keepalives.
- `GET /internal/vd/{display_id}/stream` (`codec=h264|hevc`, `bitrate`, `fps`) — Streams hardware `MediaCodec` `PMV1` binary video directly from `ShellHelper` over HTTP/2 with an out-of-band 1 Hz `FLAG_SECURE`/Layer-1 gate watcher emitting `FLAG_PAUSED_SENSITIVE (0x08)` and leak-free `vd-stream-stop` on disconnect.
- `POST /internal/vd/{display_id}/input` (`<= 64 KiB`) — Delivers desktop human `touch`, `scroll`, 13-keycode allowlist `key`, 3-tier zero-clipboard `commit_text`, `set_lock`, and `destroy` (`DismissedByUser`), enforcing Layer 1/2 gates and automatically triggering 5s `HUMAN_ACTIVE_YIELD` + `SnapshotCache` invalidation.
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
