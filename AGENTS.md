# AGENTS.md — Contributor & AI Agent Guide for `MCPify-Your-Phone`

See [README.md](README.md) for setup and [HANDOFF.md](HANDOFF.md) for verified behavior and open work. Keep test counts and migration history in HANDOFF.

## 1. Component ownership

| Path | Responsibility |
| --- | --- |
| `crates/phone-mcp-core` | Shared TLS provider, enrollment and PKI, signed requests, master-key backup, IPC, safety rules, shared DTOs |
| `crates/phone-mcp-daemon` | On-device ARM64 musl `phone-mcpd`, MCP, paired identity scope, Android peers, display lifecycle, encrypted event payloads and RAM FTS5 |
| `crates/phone-mcp-ctl` | Deploy over ADB, phone-managed registration, backup and status |
| `crates/phone-mcp-proxy` | Headless stdio and loopback HTTP, Linux multi-device Gateway and stdio connector, mTLS, client elicitation forwarding and optional sibling viewer |
| `crates/phone-mcp-view` | Standalone GPUI and FFmpeg viewer and optional Linux Gateway panel with their own Cargo.toml and Cargo.lock |
| `phone-bridge` | Prism Manager (`io.local.phonebridge`), offline WebView, owner controls, inbox UI. Its `build.py` builds Manager and Capture |
| `phone-capture` | Prism Capture (`io.local.phonecapture`), notification listener, Android text shares and encrypted queue |
| `phone-vd-host` | Prism Display (`io.local.vdhost`), Bubble, PiP, ShellHelper and the standalone trusted `shell_helper.dex` |
| `artwork` | Prism Manager, Capture and Display SVGs. Android adaptive layers, themed icons and notification masks are built by `android-common/apk_icons.py`. GPUI reuses the Display SVG and the Gateway SVG from `packaging/linux` |
| `android-common` | Localized APK resources, shell session protocol, tests and shared compile-only stubs. Keep project-specific stubs local |
| `scripts` | Linux, Android and macOS builds, APK verification, tests, Linux packaging, root service startup |
| `packaging` | Linux desktop launcher and icon, systemd user service, example Gateway config, local Arch PKGBUILD and private Termux setup |

The stable workspace includes core, daemon, proxy and ctl. Keep both lockfiles current when changing shared dependencies. The APK builders use Python, OpenSSL, D8 and an ephemeral JDK container. No host Android SDK, NDK, Gradle or JDK is needed.

---

## 2. Hard Architectural & Security Invariants (Never Violate)

1. **Transport, identity and authorization**
   - Use TLS 1.3 only, ALPN `["h2", "http/1.1"]`, `SECP384R1MLKEM1024` (P-384 + ML-KEM-1024), `TLS13_AES_256_GCM_SHA384` and mutual authentication with RFC 9881 ML-DSA-87 certificates. No RSA-2048, Ed25519, X25519 or P-256 on the wire.
   - Require exact SHA-384 leaf pins on both ends in addition to normal certificate verification. `build_client_tls_config` requires the server pin. Check the current client pin, role and scope throughout a connection, including streaming and revocation.
   - No unauthenticated daemon routes. Unknown routes return 404 behind mTLS. Keep health local in `0600` `run/health.json`. Readonly clients must receive 403 on `/mcp/act`, supported `/internal/vd/*` routes and `/internal/agent/renew`.
   - `/mcp/act`, `POST /internal/agent/renew` and `POST /internal/vd/reopen` require detached ML-DSA-87 signatures bound to `export_keying_material("EXPORTER-phone-mcp-act-v1")`. Preserve nonce, time, body and rate checks. Never retry an ambiguous write automatically.
   - Keep the managed CA private key on the phone. Only local administration may issue or revoke. Every remote connection requires a phone-issued certificate pair. Reject missing identity or sibling leaves. Never overwrite a live PKI during setup.
   - Derive the paired identity from registered leaf pins. Both roles belong to one identity. Enforce ownership in discovery, MCP requests, resources, snapshots, events, icons, streams, input and handoff. Names and session IDs confer no rights. Remote identities have no main display, clipboard, general inbox, rule management or global pause/resume access. Only explicit conversation grants allow a restricted projection of captured notifications. Preserve owner management of the entire pool.
   - Keep the current Act pin as the pair identifier. Renewal validates both existing leaves and the original CSR keys. Use `AllowedClientEntry::scope()` for stable display ownership and queue membership and `find_by_sha384` for current, unexpired permissions. Never use the enrollment ID alone for TLS authentication.
   - Only the local phone authority may rename a pair. Match the old name, current Act pin, new name and exact request digest. Require both original keys, preserve policy and enrollment, and reject active and pending name collisions. Keep remote renewal name-bound. Recover an interrupted install from the collected grant and the client's `rename.pending`.
   - In the UI, use “paired identity” for a phone-issued profile, “route” for the Gateway configuration, and “client” for the caller. Two clients can use the same identity. Bind access to a reviewed membership, approvals to the current connection and session, and checkpoints to a consumer group and exact conversation. Different identities may share a queue. Retain the `agent` CLI and wire names. In the allowlist, `agent_id` encodes `act_pin` on both leaves. It changes on renewal.
   - Keep role counts in the signed Manager inventory scoped to the authenticated identity, including probes and viewers. Never derive client counts or names from them. The unlocked Manager's `binding_counts` query returns only counts keyed by current Act pins. Do not fetch messages on inventory refresh.
   - Both leaves carry the same `IdentityPolicy`. Missing `packages` inherits global gates. An explicit empty list blocks every display app. Scoped policies restrict captured messages separately with `permissions.message_packages`. On first edit preserve any existing source limits on previously shared chats. Check the requested package before launch, then the current foreground and visible windows on observation and input. The app list never overrides hard denials. Disconnect sessions on policy changes.
   - Require owner opt-in for remote renewal on a signed, unexpired Act connection during the last seven days. Recheck scope, pins, validity and keys under the phone PKI lock. Server rotation keeps the CA. Client pin changes require independent owner verification.
   - Accept signed renewal only as the sole request of a fresh connection. After the authority replaces the pins, only that response may drain for up to five seconds, with an unchanged policy and stable enrollment. Revocation or LAN shutdown still closes the connection. Never delay retirement of ordinary sessions.
   - Gateway renewal is opt-in per route. Run it only while idle via the sibling `phone-mcp-ctl agent sync`. For USB pass the route's verified loopback port. Keep administrative ADB separate. Preserve `pki/renewal.pending` on unknown outcomes to prevent automatic replay across restarts.
   - QR links are short-lived credentials. Never log or upload them. The unlocked root Manager must approve the displayed identity, address and request digest. Only authenticated temporary public anchors may precede mutual TLS. Keep requests and grants inside the pinned TLS channel. LAN defaults off on each daemon start. Bind only the selected private IPv4 address and close LAN sessions on stop.
   - Automatic LAN resume needs its own unlocked root Manager opt-in. Keep the reviewed saved personal Wi-Fi profile and permission in memory for this daemon lifetime only. Use only the trusted standalone DEX for network checks. Bind the selected private IPv4 and interface together, expire the old listener and sessions on association changes, check unlock on each recovery and let Stop cancel even while offline. Fail closed on monitor loss. Keep Wi-Fi details out of APK permissions, logs, MCP and Gateway.
   - LAN discovery requires a separate owner opt-in on the phone and on each Gateway route. Stop the listener, announcements and LAN sessions when the selected interface or address disappears. Send only the generic one-way service announcement. Accept hints only from private on-link addresses at the expected port. Never scan subnets or include identifiers or credentials. Authenticate each new connection with the original pinned profile before use. Never replay ambiguous requests, migrate approvals or persist learned addresses to a profile. Keep verified target updates on owner-only paths for the viewer and renewal.
   - When multicast is unavailable, a discovery-enabled Gateway may ask for the selected address via `HEAD /internal/agent/lan` on a pinned ADB connection. Derive the local socket address from the transport. Require an active discoverable listener and current authorization. Keep the hint in memory per route, verify discovery again on the new pinned connection and never include addresses in MCP, diagnostics or panel replies.
   - Treat an owner-entered `lan_fallback` on a Gateway route separately from discovery. Resolve aliases only in the desktop's `/etc/hosts` on each fallback attempt. Require one distinct private IPv4. Never query DNS or reuse a stale mapping. Validate the current subnet and profile port before dialing. With discovery off, skip address learning and multicast entirely. Keep addresses and aliases out of logs, live snapshots and client exports. Manager derives per-Agent LAN presence only from authenticated sockets on the phone LAN listener. Never infer USB from a forwarded connection.
   - Keep local HTTP loopback-only with a private bearer token, strict authority checks and rejection of `Origin`. Check the kernel UID on both ends of a Linux desktop socket and bind each profile to one client UID. Gateway never prompts or grants consent. Pass through only correlated MCP responses. Never advertise elicitation for the client.
   - The Linux Gateway fixes the desktop UID, client UID, route and role on each listener. Keep credentials and phone addresses with the desktop account. Use a dedicated phone-issued profile for each route. Isolate TLS, MCP sessions and approval state per connection. Allocate ADB forwards per route, verify the device and port mapping on reconnect and leave unrelated forwards intact. USB preference is opt-in per ADB route. Use only connected, authorized transports for the same handset. Verify each new forward with the existing pinned read-only identity before publishing it. Keep USB identifiers out of client exports and logs.
   - Check the approval capability on each authenticated Act connection. Root uses phone decisions. Map stored desktop approval on existing phone-issued profiles to phone confirmation. Shell can use explicit client elicitation for sensitive actions and must reject unsupported or declined requests. Bind phone decisions to the current Act leaf and pending request, rechecking policy, lock state and lifetime. Keep viewer and MCP grants separate. Never cache a sensitive decision.
   - Authorize display access (off, view, control), shared conversations and subscription confirmation separately. Require an authenticated Act connection and explicit viewer access to watch. Input and lifecycle commands require control. Start the viewer in watch mode and clear queued input on failure or a changed target. Each root viewer destruction requires an independent one-off phone decision. A progress-only Act connection must receive no display tools, events or viewer access. Shared conversation reads alone never grant progress confirmation. Enforce both roles at the daemon and check progress authorization again at commit.
   - Only the unlocked signed root Manager may call `manage_app_policies`. Bind the reviewed change to the complete catalog revision, assignment set and current leaf policies. Recheck under `authority::PkiLock` and atomically publish the catalog and both leaves of every affected identity. Check overlapping packages even for paused assignments. Keep ownership, viewer decisions, temporary grants and consumer group membership separate. Reject stale or inline app edits and never grant an unlisted package through a named policy.
   - Require pair-only registration through Manager. Enforce each action in the daemon against the current identity and app. Combine all applicable rules with deny taking precedence. Preflight batch steps and revalidate at dispatch. Scope temporary decisions to the authenticated connection and MCP session plus package or stable binding ID. A label never carries progress permissions. Keep viewer grants separate even on the same transport.
   - On a root phone, resolve raw taps in protected apps against a fresh tree from the exact display and window. Keep the requested coordinates. Reject ambiguity, disabled controls and incomplete trees. Recheck after approval. Never downgrade a recognized sensitive target, double tap or long press to an ordinary coordinate tap.
   - Unidentified single taps in protected apps require both Tap and the per-app Unidentified tap rule. Default to individual Manager review. Only a deliberate signed Manager policy can enable automatic or session access. Never set this permission from a broad preset. Scope its session grant independently to the Act connection, MCP session, package and current display generation, layout and human-control revision. No notification Allow shortcut.
   - For initialized stdio clients, advertise `tools.listChanged` and send a metadata-free `notifications/tools/list_changed` only after publishing a replacement session or observing a change in authenticated Act availability. Keep the initial Act check mandatory. Never replay an Act operation during recovery. Only a single unambiguous stdio `tools/list` with a pending ID on an initialized stream can be retried once after transport loss. Keep explicit missing-session recovery separate. A client may cache its catalog, so enforce current authorization on the phone for every call.
   - A signed stdio discovery request rejected before dispatch with HTTP 429 may honor a bounded Retry-After on the existing link. Limit this to a strict initialize, initialized notification or tool list in the correct session phase. Never retry a tool invocation.
   - A manual LAN check belongs to the owner panel. Use a separate pinned Readonly connection, check the configured fallback in preference to hints and never publish a new route target, disturb a session or request Act approval. Cancel checks on pause or disconnect and expire their results.
   - Keep the panel on a separate owner-only Unix socket. Verify the desktop UID on both ends. Only expose typed control messages and bounded summaries from independent, scoped read-only probes. Never log tool arguments or give the panel signing keys. Local pause cancels connections and blocks reconnection across restarts. It must not pause the phone or close another Gateway.

2. **Headless proxy isolation**
   - Termux uses stdio with `--on-device`. Check the profile at export and startup. Require numeric 127.0.0.1 and a nonzero port, no ADB selection, forwarding or viewer. Keep ordinary certificate and approval checks. Generate private keys in the terminal app. Only exchange the public request and grant, with owner digest verification in both directions. Never package an identity or profile.
   - Keep `crates/phone-mcp-view` in root `workspace.exclude`. Stable tests and headless builds must remain independent of GPUI and FFmpeg.
   - On macOS `otool -L target/release/phone-mcp-proxy` must remain headless. No LocalAuthentication, AppKit, CoreGraphics, GPUI, FFmpeg or osascript. The Linux build checks `ldd` for GUI or media linkage.
   - No scrcpy, desktop ADB preview, Xposed, LSPosed or persistent AccessibilityService.

3. **Android APK permissions and signing**
   - Root Capture must declare zero `<uses-permission>` entries. Root Manager and Display may request only `android.permission.POST_NOTIFICATIONS`. All three root APKs forbid `INTERNET`, `SYSTEM_ALERT_WINDOW` and `<queries>`. Only Manager has a launcher icon.
   - Keep launcher suggestions in the standalone DEX. Only the signed root Manager may request them when the owner opens the app picker or the app access overview. Check Keyguard before and after each enumeration, including thumbnail batches. Send package names via stdin and return only requested launcher icons as bounded PNGs. Discard thumbnails on dismissal. The launcher helper may reuse its private pipe for a short burst of requests, with a fresh package query and lock checks per batch. Discard the pipe on idle, cancellation, timeout or invalid output. Never persist or log the inventory or expose it through MCP. Use package names for policy and escape labels as untrusted text. A multi-app edit preserves distinct rules unless the owner changes them.
   - Only the signed root Manager receives pending operations. Its private receiver can wake the app without a payload. Keep notification actions immutable, one-shot, unlock-required and bound to the exact pending request. Recheck the action against the current queue on receipt. Keep session grants separate from Allow once. Limit Allow once to virtual displays in the Manager chat package allowlist for daemon-matched send/reply taps and explicit text submits. Keep blind taps, long presses, other sensitive operations and viewer control approval in Manager. The private help notification may offer view-only casting to the existing desktop connection. Never include its comparison digits in the public notification, MCP results or logs. Never include message text or recipients in a notification. Display handles Bubbles.
   - A pending ADB pairing may trigger a generic notification that opens the signed root Manager's pending list. Keep pairing details, identifiers and decisions out of the notification and MCP approval state. Verify the current request digest in Manager before approving.
   - Use private approval notifications with a generic redacted public version and authenticated decision buttons. Respect system lock-screen visibility. Derive Allow once eligibility from the pending operation and verify it again under the daemon decision lock. Wait briefly on the Manager worker for Keyguard dismissal and revalidate the exact pending request before submitting once. Restore spent notification actions only on still-pending requests without extending the deadline or automatically resending a decision. The daemon remains authoritative. On PKI lock contention retry only acquisition, rechecking Keyguard and request expiry.
   - Offer Hand back only on the signed Manager's current `assisting` notification. Bind the unlock-required action to the rotated card and its Act pin. Keep notification body taps, dismissal, timeout and old takeover actions separate from handback. Only the daemon can return the display after rechecking the original safe app, window and authorization.
   - Only the unlocked, signed root Manager can select a temporary duration from the daemon's session and viewer choices. Keep the default at 10 minutes. Bind `until_disconnect` to the same checks as a timed grant. Keep the notification Allow button at ten minutes. The duration shortcut opens only the selected pending card in Manager. It cannot submit, extend or redirect the request. Reject durations on denials and single actions. Restrict `end_temporary_grants` to the current Act pin under the PKI lock. Preserve pairing, read-only access and other agents.
   - List and end individual temporary connections only for the unlocked signed root Manager. Under the PKI lock match the current Act leaf and the exact live grant set on one transport. Reject stale handles without falling back to an identity-wide disconnect. Keep handles and lifetime markers in memory. Record only the fixed decision channel and lifetime state in addition to existing history fields. A source label identifies the UI path, never a person.
   - Keep MCP and viewer grants separate and scoped to the authenticated connection. Only the unlocked signed root Manager may read or clear the encrypted history of the last 100 phone decisions. Never persist request IDs, session IDs, tool arguments, screen content, or rule matches there.
   - Tap previews are opt-in and confined to the signed, unlocked root Manager. Resolve only the pending request and its current Act pin. Bind the original input intent, private display, app and exact window. Keep images out of inventories, notifications, history, logs and exports. Protect the preview window and discard stale callbacks. Recheck a viewed frame before approval, without holding queue, PKI or input locks over Android calls. Reject a changed frame and leave denial available without capture.
   - Keep Manager offline. Block external loads with `setBlockNetworkLoads(true)` and a 403 response in `shouldInterceptRequest`. Strip the Shizuku and pairing card UI from root builds.
   - Only Capture owns NotificationListenerService and the share receiver. Notification access is an explicit owner grant. Capture reports its own battery exemption. A missing `capture_battery_exempt` means unknown. Manager must never request package visibility to infer it.
   - Build both flavors of all three apps with independent per-app v2/v3 signing identities. Always install the trusted standalone DEX alongside the daemon. In root mode verify the installed APK digest at enrollment, pin its current signer per package and role, and verify the signer with the trusted DEX before distributing IPC secrets. Signer replacement requires the previous certificate digest and trusted new APK digest.

4. **Android IPC**
   - Explicitly allowlist every `UiRpcCmd` in `crates/phone-mcp-core/src/ipc.rs`. Only `PeerRole::Bridge` may list or delete inbox items, change owner read flags or clear the inbox. Reject unauthorized commands with `IPC_CMD_FORBIDDEN`. Keep inbox symbols out of the Display DEX.
   - Restrict paired identity inventory, decisions, policies, QR enrollment, LAN and rotation IPC to the signed root Manager. Require an unlocked phone for changes, check the exact pending request digest or current Act fingerprint under the PKI lock and run issuance in the local authority child process. Keep private keys and public grants out of WebView payloads.
   - `PeerRole::Capture` has no UI RPCs. Only it can submit notifications and Android shares. The daemon decides policy, storage and dismissal. Never dismiss on a storage failure. Preserve the Keystore-backed offline share queue.
   - `register_surface_host`, `vd_input`, `vd_resize`, `vd_human_input`, `vd_human_release`, `set_vd_human_lock` and legacy `vd_resized` belong to `PeerRole::VdHost`.
   - Use Wire v1 AES-256-GCM with monotonic nonces. Root uses reverse UDS, `0600`, `SO_PEERCRED`, `/proc` validation and SELinux MLS labels on `ipc.secret`. Shell uses independent loopback secrets for Bridge (18765), VdHost (18766) and Capture (18767). Require a fresh authenticated `PMS1` session on every shell connection. Read the Display and Capture pairing providers only from the device shell. The Manager uses its own clipboard flow. Never echo secrets.
   - Require Android shell UID 2000 for non-root deployment, pairing and Shizuku launch. Keep pairing codes out of the WebView. `shell-pair` preserves existing keys unless the owner selects a specific `--peer`. Check all selected package flavors before the first APK install. A deliberate switch requires `--replace-flavor`.

5. **Private virtual displays and three safety layers**
   - Layer 1 keeps an immutable deny-list for financial apps, password managers and all project packages in `crates/phone-mcp-core/src/safety.rs`.
   - Layer 2 checks `FLAG_SECURE` per display, FBE credential-encrypted storage and Keyguard. Fail closed on unknown windows, secure layers or failure of `ScreenshotHardwareBuffer.containsSecureLayers()`. The stream watcher checks every 600 ms, sends `FLAG_PAUSED_SENSITIVE` when blocked and refreshes the 1500 ms input cache. Invalidate the cache on pause, app change, destruction or watcher error.
   - The daemon arbitrates Bubble, viewer and MCP input per display. Preserve the same dispatch mutex, write counter and human-control revision across list refreshes. Keep approvals, settle delays and observations outside the dispatch critical section. Reject stale attempts after user takeover or a competing write. A new display gets a fresh input state.
   - Capture the display instance, human-control revision and write count before requesting permission to reuse, relaunch or destroy a display. Recheck under its dispatch guard. Stale or busy remote destruction must leave the stream and any in-flight gesture intact.
   - Keep `tap(count=2)` under one display turn through both presses and the gap. Verify the same foreground before the second DOWN, enforce a deadline in the helper FIFO, and never replay a partial gesture. Sensitive double taps require explicit review. Never issue a notification shortcut for them.
   - Validate all swipe waypoints before dispatch, including every path in a batch before step one. A continuous swipe owns the display turn from DOWN through UP or best-effort CANCEL. Interrupt before waiting for a human turn. Recheck the target and cancellation under the helper lock before each sample, and release that lock between samples. Never replay an interrupted gesture.
   - A missing private-display tree is not evidence of absence. Use only that display's top active application root. Fail on ambiguous, stale or incomplete element matches. Keep screenshots, feedback and waits under the same scope and window gates. Never fall back to display 0. Update the standalone DEX with the daemon.
   - Keep `get_screen_tree` text-only unless `image_if_sparse` is explicitly enabled and the requested projection lacks usable controls or is incomplete. Verify the same display instance, layout, foreground and policy across both observations. If Android reports no root, a separately gated frame may be returned without a snapshot. Never treat pixels as editor proof, or an empty or partial tree as a successful transition.
   - Evaluate uniqueness and stability over all matches before response limits. Reset stability on missing samples or layout changes. For explicit transitions compare against the last pre-dispatch tree after approval. Keep dispatch and observation results separate. An editor probe may only report focus on the requested private display, never focus a node, return an editor token, borrow a pending edit or authorize later input.
   - Keep input assistance hints scoped to the current live display, app and policy. A missing editor tree can justify one request for main-screen help. Stop after a refusal or expiry, and check the owner's result after handback. Never copy a grant, request ID or editor handle to a reopened display.
   - Keep each MCP edit on one transient UiAutomation connection. Bind the display, app, window and source node, consume each stage once, and expire abandoned edits. Refresh the focused non-password editor before ACTION_SET_TEXT and ACTION_IME_ENTER. Never substitute a display-wide key event or clipboard paste. Update both Prism Display and the standalone helper when changing ShellHelper.
   - Use the same password check for editor access and tree text. Revealing a password may clear Android's password flag while the field still declares a text, visible, web or numeric password type. Reject either signal and keep known passwords out of manual clipboard fallback. An IME connection or an autofill snapshot cannot authorize a write.
   - Retry sparse tree discovery only within the same display, package, window and root node on the original UiAutomation connection. A Bubble keyboard probe must leave any active editor session open. Never change service flags on a borrowed editor connection. An unavailable editor tree must stop the edit before any write.
   - Restrict batches to one owned virtual display and expected package. Charge each step, preserve the usual confirmations and stop on the first failure. Never retry a partial sequence. Handoff reopening must use the exact display and closing time, with a new observation before further action.
   - Layer 3 defaults `allow_lockscreen_vd` to false. Omit `VIRTUAL_DISPLAY_FLAG_ALWAYS_UNLOCKED` and fail locked operations with `LOCKSCREEN_VD_DISABLED`. Even with explicit opt-in, isolate the VD in an independent VirtualDeviceManager display and power group (`0x0001F5CA`, both group IDs positive). Verify `displayGroupId > 0` before waking or acquiring a per-VD Binder-tokenized wakelock. Keep physical display 0 off and locked.
   - Omit `VIRTUAL_DISPLAY_FLAG_SECURE (0x4)` and `VIRTUAL_DISPLAY_FLAG_PUBLIC (0x1)` for every VD. Keep Tier 3 clipboard fallback disabled while locked (`DEVICE_LOCKED_CLIPBOARD_PROTECTED`).

6. **Inbox privacy**
   - Keep the redacted sender and `pseudonymize: bool` inside the encrypted `EncryptedEventPayload` without SQLite schema changes. Only the local Manager may use `EventStore::list_inbox` to see real sender names.
   - Use only synthetic notifications in automated tests. Verify both timestamped and rolling snapshots, group and date filters, incremental updates, bounded DOM windows and scroll anchors. Keep global counts independent of filtered summaries. Confirm destructive retention updates on the unlocked Manager.
   - Only the signed, unlocked root Manager may attach a paired identity to a subscription with explicit conversation IDs, a history floor and a progress rule. Direct chat grants are retired. Require both the current policy and an active membership for every read, search, wait, preview, claim and confirmation. Default to no grants. Keep the same opaque IDs on both leaves and bind them to the notification source, package, normalized thread and group/contact kind. Only the matching current Readonly leaf may list and page shared messages. Intersect with message source restrictions, check the pin and policy before and after reads and drop cached MCP sessions on policy changes. Always mask senders, including when owner pseudonymization is disabled. Never expose raw conversation keys, unshared counts, manual notes, shares, inbox writes, owner queries or conversation resources to a delegated agent.
   - Bind Manager policy edits to the reviewed Act pin and policy revision. Under the phone PKI lock in the storage actor, validate new grants against retained conversations, message source scope and the reviewed subscription revision when applicable. Update both leaves together and advance their shared revision on every policy write. Reject stale forms without automatic retries.
   - Keep per-chat grant and binding details on the unlocked root Manager. Separate grant revocation, source removal, subscription deletion and history cleanup. Limit chat cleanup to the reviewed thread and event ID boundary. Preserve other grants, unaffected progress and new arrivals.
   - Keep owner read flags separate from delegated progress. Only mark messages actually visible in the foreground or explicitly selected by the unlocked owner. Bound bulk changes to the observed snapshot. Never infer reads from history, prefetch or subscription pulls. Count today's retained notifications using the phone's local day.
   - Fetch the Gateway subscription picker on demand through an independent authenticated Readonly session for the matching live and saved route. Keep the owner-only response bounded to binding IDs, names, pending counts, pause state, last confirmation and gap flags. Never forward conversation IDs, titles, receipts or payloads to the panel. Respect local pause and disconnect.
   - Scope the optional default subscription to one exported route and client. Resolve names only on explicit export through the matching live Gateway. Export the stable binding ID. Never resolve a legacy name at connect time, fall back from an unavailable ID to a name, or transfer progress confirmation to a replacement binding. Treat it as guidance in correlated initialization and tool discovery replies only. Default to no confirmation. Do not infer consent from a client name, create subscriptions, rewrite calls or send acknowledgements from the connector. Keep existing phone approval and receipt checks.
   - A subscription is an owner-managed source list. Each binding (queue) owns its checkpoints, gaps and group pause independently of members. Create and copy bindings without granting access. Copy only committed positions and gaps on the actor, never leases, receipts, members or policies. An identity joins a specific reviewed binding with its own chat selection and policy. Preserve its fixed checkpoint at join for history, including the first-visibility tie breaker, regardless of subsequent acknowledgements or resets. Resolve stable external binding IDs and aliases within one enrollment. Never reuse a removed ID, silently merge equal aliases or infer permissions from a queue. Removing the final member preserves the queue. Keep source lists, group IDs, member names and worker names local to the Manager.
   - For history, bind opaque cursors to the current Readonly leaf, member ID and exact conversation. Enforce the per-member insertion floor separately from first visibility order. Require a binding ID when selection is ambiguous. New sources grant no access. Removing a source drops its progress and membership grants only in that subscription. Reject unreviewed additions through policy RPCs or administrative flags.
   - Serialize queue changes on the storage actor. Check owner edits against the current Act pin, policy and reviewed definition or group revisions. Renewals retain enrollment, rename retains member ID. Fence pending approvals and leases on revocation, member changes, pause, removal, reset and retention losses. Keep unrelated workers live. Store durable checkpoints in the encrypted `consumer_state` ledger. The one-time reset discards only retired sharing grants and `subscription_state`. Preserve events, owner read state, pairing, app policy and retention settings.
   - Unleased pulls are previews and yield no receipts. On signed Act `claim_shared_messages` resolve a single unambiguous chat or 1–8 exact, distinct IDs. Bound the whole batch to 100 messages. Freeze and revalidate the plan around phone approval without holding locks during the wait. Reserve all selected nonempty lanes together. Never skip a prefix outside the member's history access. Allow parallel work on disjoint lanes.
   - Keep reservations in memory. Bind each to the authenticated Act connection, MCP session, current pair, policy, member, group generation, monotonic deadline and exact intervals. Only the matching Readonly identity may retrieve masked content with the lease. Require the original live Act session and all matching receipts to acknowledge once in one storage turn. Never reuse a lease after disconnect, expiry, restart or an authorization change. Late work cannot overwrite a new holder. Keep approvals, logs and owner unread flags separate from receipts.
   - Keep one checkbox per chat. A group label in the local inbox does not grant access. Legacy `g_` grants only cover marked notifications. New `r_` grants also cover messages corroborated by a marked post with the same thread, title and actual sender in the snapshot. Never infer membership from the title alone, pass uncertain messages to a group or silently upgrade existing grants. Keep `c_` grants separate.
   - Search shared notifications only after sender masking and redaction. Bind opaque cursors to the Readonly leaf and exact conversation grant. Order new matches by first visibility so late arrivals and newly corroborated rows survive paging. Subscribe before reading, signal only committed inserts and recheck access on every read. Never claim complete chat history from captured notifications.
   - The local inbox is the only general event reader. Keep masked FTS projections and test private-field isolation with synthetic storage fixtures. Remote MCP has no owner tools, main display, general inbox, clipboard, capture rules or global pause.

7. **Rust conventions**
   - Install `mimalloc::MiMalloc` as the global allocator in all four binaries.
   - Use `parking_lot::{Mutex, RwLock}` for synchronous locks. Never hold a parking_lot guard across `.await`. Use `tokio::sync::Mutex` only for guards that must span `.await`.
   - Use `bon` builders for multi-field configs and handshakes, `crossbeam-channel` for synchronous actor channels and `rayon` for parallel desktop pixel operations.

---

## 3. Build and verification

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
python3 scripts/test-gateway.py --package target/packages/phone-mcp-gateway-0.1.0-36-x86_64.pkg.tar.zst
# With all three Linux packages, both Termux archives, the daemon, six APKs and DEX built
python3 scripts/test-release.py
desktop-file-validate packaging/linux/io.local.phonemcp.{Gateway,Viewer}.desktop
# Local temporary shell daemon with test certificates and the release CLI
cargo test -p phone-mcp-daemon --locked --test renewal -- --ignored
./scripts/build-android.sh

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

# Disposable x86_64 Android 16 guest. Requires Linux KVM. No physical device needed.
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
# Signed Manager pairing decisions, isolated root handback and synthetic chat.
# Only the verified x86_64 musl guest test runner uses the sibling daemon for
# authority decisions. The normal daemon must execute its own binary.
./scripts/test-emulator.sh --chat
# Check one tap, independent editor observation and post-handback guidance.
./scripts/test-emulator.sh --chat --editor --skip-build
# Only with permission to use the selected local login and model quota.
./scripts/test-emulator.sh --chat --editor --skip-build --client codex
./scripts/test-emulator.sh --chat --editor --skip-build --client agy

# Isolated tests on an authorized Android device with ADB
python3 scripts/test-adb-linux.py
# Two Gateway routes and ADB recovery without creating virtual displays
python3 scripts/test-adb-linux.py --gateway-only
# Keep the phone unlocked for display ownership checks
python3 scripts/test-adb-linux.py --agents

# macOS build and framework check
./scripts/build-mac.sh
./scripts/build-view.sh
otool -L target/release/phone-mcp-proxy
```

Use `--viewer` from the signed-in desktop to test viewer startup. `--live-preview` opens Calculator on a temporary shell daemon. For the real Bubble and lockscreen workflow use [the managed desktop session](README.md#连接客户端). Keep APK installation, production restarts and enrollment separate from isolated tests. Follow [the deployment instructions](README.md#首次安装) for a fresh device.

Run the [full non-root setup](README.md#非-root-安装) on a separate device or emulator. Both flavors use the same package IDs. Test starting Shizuku with Manager already open, the three authenticated connections after reboot, a synthetic Capture allow/deny pair and an interactive Bubble. The isolated ADB smoke test does not install the APKs.

Prefer disposable guests and isolated Linux networks for routine verification. Reserve physical devices for behavior that needs actual hardware or the owner’s system and obtain permission first.

The [emulator test](README.md#模拟器测试) owns its AVD and selects it by serial after checking its random console name, API level, shell UID and SELinux mode. Never fall back to the default ADB device. Keep the fixed test geometry and DeskClock checks in sync with the pinned image. Keep guest state and test credentials out of reports. Verify that input on a Prism display leaves the primary keyboard connection intact. Only enable the blank keyboard in the guest for Bubble layout tests and restore the previous IME. Keep the production display's top-focus protection. Weixin text input experiments are [archived](HANDOFF.md#微信文本输入实验归档).

---

## 4. Platform constraints

### Desktop

- Only the Gateway's authenticated Readonly probe may use `HEAD /internal/identity` for the panel. Check the current pin and scope again before returning the paired label and optional bounded hardware model. Omit serial numbers, user-assigned device names and addresses. Keep the metadata out of MCP tools, resources, exports and logs. Leave absent fields unknown. Never infer identity from a route alias or profile path.
- The Gateway is an MCP server to clients and a pinned mTLS client to the phone. Linux Gateway honors per-route `auto_preview` (off by default). Keep both `--headless` and `--preview` overrides out of the systemd unit. Desktop discovery must never delay MCP replies. The desktop owner can open `phone-mcp-view --panel` and start a viewer explicitly on an Act route in either mode. Closing either window must leave the Gateway running. The single-profile stdio command uses `--preview silent` to suppress GPUI. Preview settings never change approval policy.
- The stdio transports use session-based MCP. Handle a client's initial `server/discover` probe locally with a correlated MethodNotFound reply so it can fall back to `initialize`. Exercise both the probe and direct initialization in regression tests.
- Keep Wayland and X11 enabled on Linux. Start window moves from the initiating pointer press. Run the viewer as the signed-in desktop user. For a separate client account, use [Gateway routes](README.md#常驻-gateway). Keep Python out of the runtime. The optional systemd user service uses default.target and requires an owner-supplied config. Resolve GUI variables from the owner user manager on demand, never from the connecting client.
- Bind link diagnostics to the current authenticated transport. Keep the last probe and next dial order separate from live MCP and viewer paths. Return only bounded categories and setup times. Use a private per-child pipe for Gateway viewer reports. A report can prompt an independent pinned Readonly check while disconnected, never select an endpoint, restore a grant or replay input. Clear video and control on stream loss.
- Keep the live task indicator limited to fixed tool categories, counts and elapsed time. Keep the route's aggregate approval flag separate. Only on the owner's selected route may the panel request client rows, including an allowlisted client family and default binding selector. Both are untrusted and convey no rights. Check waiting status on the very same live Act connection. Never infer it from a route, name, binding or sibling session. Never expose tool arguments, session or approval IDs, or another route's queue.
- Limit app and conversation scope summaries to policy tags and configured counts. Resolve binding names only through the scoped on-demand lookup. For an expanded client row, query temporary approval on the existing authenticated Act HTTP/2 connection with its current MCP session. Discard results on a transport or session change. Never reconnect for this check, trigger an approval or include grants in route snapshots. Preserve unknown status when information is missing.
- Limit the pairing picker to the desktop owner's local `adb devices -l` inventory. Bind submission, polling and collection to the selected authorized target. Verify the serial with ADB and never silently switch after a refresh. Keep serials out of labels, logs and exports. Use only fixed transport and failure categories in status replies. A successful probe describes its own connection.
- ADB pairing checks in the panel may only collect the existing public grant for the displayed request and original ADB target. Never poll by submitting a request. Leaving the page must cancel checks. Install credentials only after matching approval. Saving the route and restarting the service require separate user actions.
- Keep pairing and routing changes in the desktop owner's local subprocesses, separate from live control and client sockets. Identity, endpoint and transport changes require explicit restart. The owner panel may update only the presentation preference `auto_preview` live. Lock and revalidate the same profile and UID before saving it. Never include a profile, key, pairing link or token in Gateway exports.
- Keep client formats in `phone-mcp-core/src/client_config.rs`. Choose authorized endpoints before formatting. Gateway CLI exports one UID, the panel validates one route and the direct `phone-mcp-ctl` mode references the local owner's profile. Keep generic `mcpServers` JSON as the CLI default. Test new formats with both read-only and Act routes in `scripts/test-panel-setup.py`.
- GPUI expects BGRA pixels. Swap R/B via `rgba_to_bgra_in_place`. Call `window.drop_image(old)` on every replaced, evicted or closed `RenderImage` to avoid GPU atlas leaks.
- Set `.timer(hyper_util::rt::TokioTimer::new())` when configuring HTTP/2 `.keep_alive_interval(...)` on a hyper 1.x client builder.
- On Apple Silicon always unlink a binary before copying its replacement (`rm -f "$OUT" && cp "$SRC" "$OUT"`). Reusing a Mach-O inode can cause an AMFI `SIGKILL 137`. Preserve this in `scripts/build-view.sh` and `scripts/build-mac.sh`.
- On macOS keep `features = ["runtime_shaders", "font-kit"]` for `gpui_platform`. Without font-kit, NoopTextSystem renders no text. Match English and localized names from `cx.text_system().all_font_names()`, including 苹方-简, 冬青黑体简体中文 and 黑体-简, before loading fonts from disk. PingFang.ttc moved to AssetsV2 on macOS 15+.
- Under macOS `QuitMode::LastWindowClosed` the last close can exit with code 0 before `main()` returns. When `--auto-exit-when-empty` sees an empty VD list, call `std::process::exit(EXIT_CODE_AUTO_EMPTY)` directly with code 42 so an empty pool does not silence later previews.

### Android

- Under Android 17 SELinux the shell context cannot bind a filesystem socket under `/data/local/tmp/`. For `vd-stream-start` use `new LocalServerSocket("pmcp_stream_" + pid + "_" + seq)` and return an abstract `@pmcp_stream_...` address. Verify `SO_PEERCRED` (UID 0 or 2000) and compare the 32-byte token in constant time.
- Retain Tokio with epoll and mimalloc. Linux 4.19 lacks io_uring and newer Android SELinux policies can restrict io_uring_setup.
- Let the daemon resize a live VD to the settled Bubble viewport. Serialize with lifecycle changes and that display's input. Verify the active attachment token in ShellHelper before resize. Keep resize out of Binder surface callbacks. Preserve the VD identity, DPI, manual controls and ownership. PiP scales the confirmed frame.
- Keep the full Bubble host, live Surface and VD dimensions during IME transitions. Include SystemUI clipping and navigation space outside the task when mapping the occlusion to display pixels. Use daemon-serialized task insets scoped to the attachment, current package and exact visible task token. Remove the owned inset on dismissal, detachment, migration or teardown. Keep this independent of app names and device models. Test both navigation modes, top and side edges throughout the transition and the bottom action after layout.
- Keep the separate 1 px top inset limited to exact package names in the daemon's `TOP_INSET_PACKAGES` (currently `com.tencent.mm`). Recheck the single visible task and token in ShellHelper. Remove the source on task change or teardown. Never shift global coordinates, resize the VD or change keyboard or editor policy for this workaround.
- On actual layout changes expire snapshots and cached window checks and publish a fresh `layout_id` even for a return to an earlier size. Reconfigure the desktop encoder only when geometry changes. Require current layout coordinates for Bubble input and raw MCP taps and swipes, including batch steps. Never replay an interrupted operation.
- During teardown or handoff, preserve `sDestroyingVds` to suppress spurious `vd_app_exited` events. Keep monotonic per-VD `app_epoch` checks so the 350 ms follow-up after `KEYCODE_BACK` cannot close a relaunched app.
- Keep `handoff.request_help` scoped to one display and a paired identity on a root phone. Suspend all remote input, MCP observations and streaming as soon as help is requested. Ordinary takeover stays private. The only video exception requires an explicit unlocked Manager notification decision after comparing the six digits on both screens. Bind it to the already streaming, separate authenticated desktop TLS connection for this display, Act leaf and app. No reconnect, new session, input or MCP read may inherit it. Keep the normal window and policy checks and never populate the input gate cache from a view-only stream. Use independent Manager and requester tokens. Only the original connection may cancel a pending request. Owner control survives timeout and disconnect. Require an unlocked Manager decision and a safe original app for handback. Require a fresh screen read before new Agent input. Keep manual operation available in the phone Bubble.
- Keep `main_screen_input` private. Never offer casting or send text, recipients or input events to display 0. Let the owner open the app. When an accepted help task moves to the phone, retire the display and rotate the Manager card under the lifecycle lock. Preserve the exact wait, deny remote access to the held app and withhold reopening until explicit handback. Reject handback while the app is still visible on the main display. Require a separate signed reopen with the original ID and closing time, then a fresh nonempty tree or gated image on the new display before MCP input. Ordinary phone takeovers must not suggest automatic recovery.
- Launch observation is opt-in. Use the same gated display, layout and foreground for the ready check, tree and optional image. Release the launch and input locks before observing. Preserve the launch result if observation fails. A fresh post-handback observation never authorizes a send by itself.
- Only use the chat test's shell pipes with the ignored x86_64 musl test binary on the verified disposable guest. Drive simulated owner actions only against its offline fixture and Manager notifications. Keep real clients opt-in and route them solely to the temporary Gateway. Report fixed tool categories, timings, counts and sizes without identifiers, receipt values or content.
- Bound each `handoff.wait` and shared message wait to 30 seconds. Never hold an input or storage lock while waiting. A wait timeout leaves owner control and pending deadlines unchanged. Do not follow a replacement display or request, replay input or resume a declined, expired or cancelled request.
- When the main screen takes an app, stop streaming, remove the Bubble and wait for explicit reopen. Reject reopen while the phone still uses that app. Rebuild eligible displays on lockscreen policy changes, preserving the owner and respecting any concurrent pause.
- During lockscreen tests, check Keyguard and the wakefulness of the physical and virtual power groups separately. An active virtual display can keep global `mWakefulness` at `Awake` while display 0 is dozing.
- Escape captured fields with `escapeHtml()`. Guard WebView 157+ HTML-in-Canvas (`<canvas content="drawable">` and `drawElementImage`) with feature detection, try/catch and a DOM fallback watchdog. Unregister `OnBackInvokedCallback` at the root Overview for Android 17 Predictive Back.
- Keep `syncScrollLock()` synchronized across the drawer and all sheets. Lock only the document root. Setting overflow on the padded body changes the scroll container for sticky tabs. Check header positions and scroll offsets at the actual mobile viewport width.
- Apply side and bottom navigation, cutout and IME insets once in the Manager WebView container. Check that the center of each bottom action is tappable with three-button and gesture navigation and while the keyboard is visible.

---

## 5. Hygiene, Versioning & Commit Rules

- Preserve `.cache/*_release_key.pem` and matching certificate and public key files during cleanup. Deleting them changes APK signing identity. Never run a blanket `git clean -xdf` here.
- Keep release workflows manual and read-only. CI uses disposable APK signers, with no upload of keys or test-signed APKs. Assemble and verify the allowlisted release locally with `scripts/release.py` and the existing three signing identities. Creating a GitHub draft requires an explicit request and a matching signed remote tag. Keep tag creation and publication separate.
- Use `write_secret_file` for atomic private writes. Keep managed directories at `0700` and private files at `0600` on Unix. Leave caller-selected existing export directories unchanged.
- Keep TLS exporters, key material, tokens, session IDs, response bodies and captured content out of debug output and logs. See [OWASP guidance on logging](https://cheatsheetseries.owasp.org/cheatsheets/Logging_Cheat_Sheet.html#data-to-exclude).
- Keep daemon `rmcp` events and spans filtered independently of `RUST_LOG`. Use `authority::PkiLock` for daemon PKI directory locks so a descriptor inherited during a concurrent fork cannot prolong a completed operation. Preserve the existing lock order and retry only acquisition where explicitly allowed.

- Keep workspace, `phone-mcp-view`, and APK versions pinned at **`0.1.0`** (`versionCode = 1`) until the first tagged release.
- Never commit private keys (`*.key`, `BEGIN PRIVATE KEY`), certificates, device serial numbers, personal home directory paths, real user chat names/messages, or build artifacts (`target/`, `dist/`).
- Use GPG-signed commits (`git commit -S`) after running the full test suite (`cargo test --workspace` + `phone-mcp-view` tests) and verifying APK permission invariants and `otool -L` proxy checks.
