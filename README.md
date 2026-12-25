# MCPify-Your-Phone

A standalone, post-quantum secured **Model Context Protocol (MCP)** server for Android devices, built in Rust with an ultra-thin offline dual-flavor Android companion app (**棱镜 / Prism**, package `io.local.phonebridge`, `v0.1.0`).

Designed for **zero Xposed / LSPosed**, **zero persistent Accessibility Service**, **zero `SYSTEM_ALERT_WINDOW`**, **zero Android SDK / NDK / Gradle bloat** on the host, **CNSA 2.0 post-quantum cryptography**, and a **3-slot managed off-screen VirtualDisplay pool** with **Android native `Bubble ⇄ PiP`** & **macOS native `AppKit` floating preview**.

---

## Architecture

```text
+----------------------------------+          CNSA 2.0 PQC mTLS over HTTP/2 (h2)          +---------------------------------------+
| Host (macOS / Linux)             |   SECP384R1MLKEM1024 + TLS13_AES_256_GCM_SHA384      | Android Device (arm64-v8a)            |
|                                  |          RFC 9881 ML-DSA-87 Client/Server Certs      |                                       |
|  MCP Host (Claude / agy / etc.)  |  + Channel-Bound Detached ML-DSA-87 Sig (/mcp/act)   |  phone-mcpd (static aarch64 musl)     |
|          |  stdio / local HTTP   |                                                      |    ├── /mcp/readonly (5 tools, 4 res) |
|          v                       |        ADB forward / LAN / Tailscale (untrusted)     |    ├── /mcp/act      (9 tools + gate) |
|  phone-mcp-proxy                 | ===================================================> |    ├── /internal/vd/*/frame & /pause  |
|    ├── Touch ID 10m TTL (/act)   |                                                      |    ├── SQLite AES-256-GCM + RAM FTS5  |
|    ├── AppKit Floating Preview   |                                                      |    └── Warm ShellHelper (UID 2000)    |
|    └── Server SHA-384 pin        |                                                      |         ├── 3-VD VirtualDisplay Pool  |
|                                  |                                                      |         └── Transient UiAutomation    |
|  phone-mcp-ctl                   |        Offline ML-DSA-87 Root CA & ADB Pairing       |                ^                      |
|    └── ML-KEM-1024 key backup    | ---------------------------------------------------> |   Wire v1 AES-256-GCM (monotonic seq) |
+----------------------------------+                                                      |                v                      |
                                                                                          |  棱镜 / Prism (io.local.phonebridge) |
                                                                                          |    ├── NotificationListener         |
                                                                                          |    ├── ShareReceiverActivity        |
                                                                                          |    ├── Native Bubble ⇄ PiP Console  |
                                                                                          |    ├── Obsidian 3-tab WebView UI    |
                                                                                          |    └── Bundled ShellHelper DEX      |
                                                                                          +---------------------------------------+
```

### Workspace Crates & Components

| Component | Path | Purpose |
| :--- | :--- | :--- |
| **`phone-mcp-core`** | `crates/phone-mcp-core/` | CNSA 2.0 `rustls` provider, RFC 9881 `ML-DSA-87` PKI/CSR & detached request signing, `ML-KEM-1024` master-key backup, Wire Protocol v1 AES-256-GCM framing, Layer 1 immutable deny-list, CJK-safe PII/OTP redactor, keyed HMAC-SHA384 pseudonymizer, and shared VirtualDisplay/MCP DTOs. |
| **`phone-mcp-daemon`** (`phone-mcpd`) | `crates/phone-mcp-daemon/` | Static `aarch64-unknown-linux-musl` daemon (`--mode=root\|shell`), dual isolated `rmcp 3.17` Streamable HTTP servers (`/mcp/readonly` & `/mcp/act`), mTLS `/internal/vd/*/frame` & signed `/internal/vd/pause`, encrypted SQLite + `:memory:` FTS5 `trigram`, per-display Layer 2 `FLAG_SECURE`/Keyguard gate, foreground & cross-VD anti-steal guards, 3-VD pool + 10-min per-VD idle reaper, real-time `VdStateEvent` push, warm `ShellHelper` worker, NEON screenshot resize & bitmap Set-of-Mark overlays. |
| **`phone-mcp-proxy`** | `crates/phone-mcp-proxy/` | Host MCP `stdio` and local loopback HTTP reverse proxy over direct `tokio-rustls` + multiplexed `hyper` `h2`, channel-bound `/mcp/act` detached signing, non-blocking bidirectional SSE + MCP Elicitation, native macOS `LocalAuthentication.framework` (Touch ID / password) 10-minute session unlock, and non-focus-stealing macOS `AppKit` floating VD preview panel (`--silent-preview` / `PHONE_MCP_SILENT_PREVIEW=1`). |
| **`phone-mcp-ctl`** | `crates/phone-mcp-ctl/` | Offline `ML-DSA-87` Root CA management, on-device CSR signing & USB/wireless ADB pairing, certificate rotation/revocation, `ML-KEM-1024` backup verification, status inspection (including all active VDs & `vd_bubble` state), and `print-mcp-config`. |
| **`phone-bridge`** (**棱镜 / Prism**, `io.local.phonebridge`) | `phone-bridge/` | Standalone offline dual-flavor APK (`v0.1.0`, Adaptive Icon, zero `SYSTEM_ALERT_WINDOW`, `POST_NOTIFICATIONS` only on root flavor): `NotificationListenerService` (Silent Capture Rules), translucent `ShareReceiverActivity` (`存入棱镜`) with offline JSONL spill queue, native Android `Bubble ⇄ PiP` live VD collaboration console, hardened obsidian dark-glass 3-tab `WebView` UI (**总览 / 随手记 / 捕获规则**), and bundled multi-VD `ShellHelper` (3-VD pool, multi-display transient `UiAutomation` ~90–140 ms, `ImageReader` VD frame grab, SDK 37 `IClipboard` CJK `clip-paste`). |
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
  - On macOS, `phone-mcp-proxy --endpoint act` defers interactive Touch ID / password (`LAContext`, 10-minute sliding RAM session) until the first actual `tools/call` so MCP host discovery (`initialize`/`tools/list`) stays instantaneous.
- **At-Rest Encryption & Backup**:
  - SQLite (`rusqlite 0.44` / SQLite `3.55.0`, `WAL`, `temp_store=MEMORY`, `secure_delete=ON`) encrypts every row with **`HKDF-SHA384`** + **`AES-256-GCM`** (`AAD = events:{id}:v1`) and keyed **`HMAC-SHA384`** dedup keys — zero plaintext notification text/title/sender ever hits flash.
  - Full-text CJK search runs exclusively in a RAM-only `:memory:` SQLite **FTS5 `trigram`** index hydrated on startup with 7-day automatic TTL purge.
  - Device `master.key` (`0600`, FBE-protected at rest) supports offline backup wrapped with **FIPS 203 `ML-KEM-1024`** + `HKDF-SHA384` + `AES-256-GCM` (`phone-mcp-ctl backup-master-key`).
  - Daemon hardens process memory with `prctl(PR_SET_DUMPABLE, 0)` and `zeroize` (`Zeroizing<T>`).

---

## Managed Off-Screen VirtualDisplay Pool & Live Preview (Phase 3A–3B)

`phone-mcpd` and `ShellHelper` manage a **3-slot isolated off-screen Android VirtualDisplay pool** (`MAX_VIRTUAL_DISPLAYS = 3`, `1080×2340 @ 440dpi` default) so the agent can read muted group chats or run parallel background tasks without disturbing the physical screen:

- **Lockscreen Policy — Disabled by Default (`allow_lockscreen_vd = false`)**:
  - By default, `allow_lockscreen_vd` is **`false`** and VirtualDisplays are created with flag mask `0x0001EDCB` (explicitly **omitting** `VIRTUAL_DISPLAY_FLAG_ALWAYS_UNLOCKED = 0x1000` at the Android OS level).
  - If the phone is locked while `allow_lockscreen_vd = false`, `phone-mcpd` hard-blocks VirtualDisplay operations with **`LOCKSCREEN_VD_DISABLED`** and self-explanatory instructions guiding the agent to ask the user to unlock the phone or explicitly enable **「允许锁屏后台副屏」** in **棱镜 → 总览**.
  - Only when the user manually enables **「允许锁屏后台副屏」** on the phone (surfaced read-only in `phone://status` as `allow_lockscreen_vd: true`) does `ShellHelper` include `ALWAYS_UNLOCKED` (`0x0001FDCB`, still requiring post-first-unlock FBE `sys.user.0.ce_available=true`). Switching `allow_lockscreen_vd` in either direction immediately destroys active VirtualDisplays to prevent OS flag desync.
- **`FLAG_SECURE` Preserved**: Intentionally **omits** `VIRTUAL_DISPLAY_FLAG_SECURE (0x4)` so Android blacks out any `FLAG_SECURE` content on every VD, reinforced by per-display Layer 2 window inspection (and `423 Locked` / dark redaction placeholders on live previews).
- **Foreground & Cross-VD Anti-Steal Guards**: Before `launch_app(..., display_id > 0)`, `phone-mcpd` checks both (a) `display 0` awake+unlocked foreground (`FOREGROUND_CONFLICT`) and (b) every other active VD (`VD_APP_CONFLICT`) so single-instance apps are never yanked between screens, and serializes `clip-paste` behind a global clipboard mutex.
- **Phone Native `Bubble ⇄ PiP` Collaboration Console (Zero `SYSTEM_ALERT_WINDOW`)**:
  - When any VD becomes active and **「副屏操作弹出气泡」** (`vd_bubble_enabled`, default `true`) is enabled, `phone-mcpd` pushes real-time `VdStateEvent` updates to **棱镜**, which displays a non-intrusive native Android Bubble (requiring only `POST_NOTIFICATIONS`, zero overlay permission, zero `INTERNET` on root flavor).
  - Tapping the Bubble opens a lightweight native dark-obsidian console (`BubbleActivity`, live ~4 FPS `get_vd_frame`, multi-VD switcher, **「销毁此副屏」**, **「暂停远程操控」**, and one-tap **「画中画」** handoff to sibling `PipPreviewActivity` with native `RemoteAction` buttons to expand back to Bubble or pause immediately).
- **Mac Native `AppKit` Floating Preview Panel**:
  - `phone-mcp-proxy --endpoint act` automatically launches a zero-Dock-icon (`NSApplicationActivationPolicyAccessory`), non-focus-stealing dark-glass `NSPanel` on macOS GUI sessions (pass `--silent-preview` or set `PHONE_MCP_SILENT_PREVIEW=1` to disable).
  - Uses a zero-idle event-driven ~5 FPS poller over the existing multiplexed `h2` CNSA 2.0 mTLS socket (`GET /internal/vd/active/frame` / `GET /internal/vd/{display_id}/frame`), showing a multi-VD switcher pill when >1 VD is active, dark redaction placeholder on `423 Locked`, auto-hiding/disarming on `204 No Content`, plus one-click **「静默隐藏」** and **「紧急暂停」** (instant channel-bound `ML-DSA-87` signed `POST /internal/vd/pause`, bypassing Touch ID).
- **Automatic Lifecycle Hygiene**: Per-VD idle auto-reaper destroys unused VDs after **600s (10 min)**; toggling `act_paused=true`, changing `allow_lockscreen_vd`, or stopping `phone-mcpd` tears down all VDs immediately (backed by JVM shutdown hooks in `ShellHelper`).

---

## Root-Optional Dual-Mode Operation

| Feature | `--mode=root` (Default) | `--mode=shell` (Non-Root ADB / Shizuku) |
| :--- | :--- | :--- |
| **Daemon Data Dir** | `/data/adb/phone_mcpd/` (`0700 root:root`) | `/data/local/tmp/phone_mcpd/` |
| **Companion APK** | `phone-bridge-root.apk` (**`POST_NOTIFICATIONS` only — zero `INTERNET`, zero `SYSTEM_ALERT_WINDOW`**) | `phone-bridge-noroot.apk` (`POST_NOTIFICATIONS` + `INTERNET` for `127.0.0.1:18765` only) |
| **Bridge IPC** | Reverse filesystem Unix Domain Socket (`files/bridge.sock` `0600`, zero `sepolicy.rule`), `SO_PEERCRED` + `/proc` + `security.selinux` MLS xattr `ipc.secret`, AES-256-GCM Wire v1 | Loopback TCP `127.0.0.1:18765` with app-generated `SecureRandom` 32B secret imported via stdin (`phone-mcpd --mode=shell import-noroot-key`), AES-256-GCM Wire v1 |
| **`ShellHelper` Execution** | Downgraded via `su -Z u:r:shell:s0 -d 2000` (required for Android `IClipboard` reads & VirtualDisplay) | Direct `app_process64` as UID 2000 (`u:r:shell:s0`) |
| **Boot Persistence** | Universal `/data/adb/service.d/90-phone-mcpd.sh` (Magisk / KernelSU / APatch) | Manual start via ADB shell / Shizuku |

---

## Zero-Bloat Build Instructions

No Android Studio, no Android SDK, no Android NDK, no Gradle, and no host JDK are required.

### Prerequisites (macOS arm64 / Linux)
- Rust toolchain (`rustup target add aarch64-unknown-linux-musl`)
- `zig` + `cargo-zigbuild` (for compiling bundled `aws-lc-sys` and `libsqlite3-sys` C code)
- `podman` (ephemeral `eclipse-temurin:21-jdk-alpine` container via tar-over-stdio) + `python3` + `openssl` + `rsvg-convert`/`magick` (only for building **棱镜** APKs & Adaptive Icons)
- `adb` (Android Platform-Tools)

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

# 4. Build both dual-flavor offline APKs (棱镜 / Prism v0.1.0, zero host JDK/SDK)
# Requires standalone r8.jar cached at .cache/r8.jar
python3 phone-bridge/build.py
# Output:
#   phone-bridge/dist/phone-bridge-root.apk   (POST_NOTIFICATIONS only; zero INTERNET / zero overlay)
#   phone-bridge/dist/phone-bridge-noroot.apk (POST_NOTIFICATIONS + loopback-only 127.0.0.1:18765)
```

---

## Quickstart (`--mode=root`)

### 1. Install 棱镜 (Prism) & Deploy `phone-mcpd` on Device

```bash
# Install zero-INTERNET root flavor APK and enable Notification Listener + Bubbles
adb install -r phone-bridge/dist/phone-bridge-root.apk
adb shell pm grant io.local.phonebridge android.permission.POST_NOTIFICATIONS
adb shell appops set io.local.phonebridge ACCESS_RESTRICTED_SETTINGS allow
adb shell cmd notification allow_listener io.local.phonebridge/io.local.phonebridge.BridgeNotificationService 0
adb shell cmd notification set_bubbles io.local.phonebridge 1
adb shell dumpsys deviceidle whitelist +io.local.phonebridge

# Deploy static phone-mcpd binary & universal service.d boot script
adb push target/aarch64-unknown-linux-musl/release/phone-mcpd /data/local/tmp/phone-mcpd
adb push scripts/90-phone-mcpd.sh /data/local/tmp/90-phone-mcpd.sh
adb shell "su -c 'mkdir -p /data/adb/phone_mcpd/bin /data/adb/phone_mcpd/pki /data/adb/phone_mcpd/db /data/adb/phone_mcpd/tmp /data/adb/phone_mcpd/run && chmod 700 /data/adb/phone_mcpd /data/adb/phone_mcpd/bin /data/adb/phone_mcpd/pki /data/adb/phone_mcpd/db /data/adb/phone_mcpd/tmp /data/adb/phone_mcpd/run && mv /data/local/tmp/phone-mcpd /data/adb/phone_mcpd/bin/phone-mcpd && chown 0:0 /data/adb/phone_mcpd/bin/phone-mcpd && chmod 700 /data/adb/phone_mcpd/bin/phone-mcpd && mv /data/local/tmp/90-phone-mcpd.sh /data/adb/service.d/90-phone-mcpd.sh && chown 0:0 /data/adb/service.d/90-phone-mcpd.sh && chmod 755 /data/adb/service.d/90-phone-mcpd.sh'"
```

*(For `--mode=shell`, install `phone-bridge-noroot.apk`, push `phone-mcpd` to `/data/local/tmp/phone_mcpd/bin/phone-mcpd`, open **棱镜** to copy the generated 64-hex IPC secret, and pipe it into `adb shell /data/local/tmp/phone_mcpd/bin/phone-mcpd --mode=shell import-noroot-key`.)*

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

### Certificate Lifecycle

```bash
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
  - `manage_virtual_display` (`op: create | status | list | destroy | destroy_all`, optional `name`/`display_id`/`width`/`height`/`dpi`, max 3 concurrent VDs)
  - `consume_inbox` (`mark_read`, `archive`, `delete`)
  - `manage_capture_rules` (`list`, `upsert`, `delete`; hard-rejects Layer 1 packages)
  - `read_scroll_feed` (optional `display_id`, bounded pages & 25s budget, SSE `notifications/progress`, per-swipe Layer 2 gate)
  - `tap` (optional `display_id`, by `eid`+`snapshot_id` or raw coordinates with TOCTOU foreground & display verification)
  - `swipe` (optional `display_id`)
  - `input_text` (optional `display_id`, UTF-8/CJK via atomic `ShellHelper` `clip-paste` preserving sensitive original clipboards)
  - `press_key` (optional `display_id`, `back | home | recents | enter | delete | volume_up | volume_down | wake`)
  - `launch_app` (optional `display_id`, strictly blocks Layer 1, cross-package activities, `display 0` foreground conflicts, and cross-VD app collisions)

### Internal mTLS Preview & Emergency-Stop Routes (Same `127.0.0.1:8765` CNSA 2.0 Listener)
- `GET /internal/vd/active/frame` & `GET /internal/vd/{display_id}/frame` (`?max_width=480&quality=65`) — Requires `client-readonly` or `client-act` mTLS cert; returns `200 image/jpeg` (+ `X-VD-Id`/`X-VD-Name`/`X-VD-Package`/`X-VD-All-Ids`), `204 No Content` when no VD is active, or `423 Locked` (zero image bytes) when Layer 1/2 blocks capture. Never mutates `SnapshotCache`.
- `POST /internal/vd/pause` — Requires `client-act` mTLS cert + channel-bound detached `ML-DSA-87` signature; atomically sets `act_paused=true`, destroys all active VDs, and notifies **棱镜** via `VdStateEvent`.

---

## 4-Layer Safety & Privacy Guardrails

1. **Layer 1 — Immutable Sensitive Deny-List**: Hard-coded in both Rust (`phone-mcp-core::safety`) and Java (`HardDenyList.java`) covering banking, payment, securities, password managers, 2FA authenticators, Magisk, and payment/auth/biometric/keyguard sub-activities. Cannot be overridden by rules or cross-package `launch_app`.
2. **Layer 2 — Per-Display Pre-Flight Window & `FLAG_SECURE` Gate**: Every screen perception, clipboard, and UI actuation call inspects live `dumpsys` display/window state scoped to the target `display_id` and hard-aborts (`BLOCKED_SENSITIVE_CONTEXT`) if the target display shows any Layer 1 app/activity or `FLAG_SECURE` window (plus screen-OFF/Keyguard on `display 0`, and `LOCKSCREEN_VD_DISABLED` when locked with default `allow_lockscreen_vd=false`, post-FBE check, and foreground anti-steal guard on VirtualDisplay) — re-checked after Elicitation approval to defeat TOCTOU races.
3. **Layer 3 — Silent Capture & PII Protection**: Default-Deny Silent Capture Rules whitelist (managed in **棱镜 / Prism** with one-tap QQ/WeChat/Xiaohongshu/WeRead presets); preserves Android OS OTP redaction; applies secondary CJK-safe regex redaction (OTP, CN mobile, CN ID, Luhn bank cards) and default-on keyed `HMAC-SHA384` sender pseudonymization (`User_<8 hex>`).
4. **Layer 4 — Fail-Closed MCP Elicitation & Kill-Switches**: High-risk `/mcp/act` calls (`input_text`, high-risk keyword/raw-XY `tap`, `consume_inbox(delete)`, `manage_capture_rules(delete | capture_and_dismiss)`) require interactive MCP Elicitation confirmation and fail closed if unsupported, declined, cancelled, or timed out. One-tap **暂停静默捕获** (`capture_paused`) and **暂停远程操控** (`act_paused`, which also tears down any active VirtualDisplay immediately) live in the offline **棱镜** UI.

---

## License

MIT
