use phone_mcp_core::pqc::{hex_encode, random_bytes};
use phone_mcp_core::safety;
use phone_mcp_core::types::{
    ClipboardDto, McpListConversationsResponse, McpListRulesResponse,
    McpQueryNotificationsResponse, ScreenTreeDto,
};
use rmcp::{
    ErrorData as McpError, ServerHandler,
    handler::server::{router::tool::ToolRouter, wrapper::Parameters},
    model::{
        CallToolResult, ContentBlock, ListResourceTemplatesResult, ListResourcesResult,
        PaginatedRequestParams, ReadResourceRequestParams, ReadResourceResponse,
        ReadResourceResult, Resource, ResourceContents, ResourceTemplate, ServerCapabilities,
        ServerConfig as McpServerConfig,
    },
    service::{RequestContext, RoleServer},
    tool, tool_handler, tool_router,
};
use schemars::JsonSchema;
use serde::Deserialize;

use crate::gate::{self, GateDecision};
use crate::image_som::{OutputImageFormat, process_screenshot};
use crate::screen_tree::{PruneOptions, make_snapshot};
use crate::state::{DaemonState, now_epoch_ms};
use crate::storage::EventQuery;

const CONVERSATION_URI_PREFIX: &str = "phone://conversations/";

#[derive(Debug, Deserialize, JsonSchema)]
pub struct ListConversationsParams {
    /// Filter by Android package name (e.g. "com.tencent.mm").
    #[serde(default)]
    pub package: Option<String>,
    /// Include only conversations with unread/unconsumed events (default true).
    #[serde(default = "default_true")]
    pub only_unread: bool,
    /// Only include events posted on or after this UTC epoch millisecond timestamp.
    #[serde(default)]
    pub since_ms: Option<i64>,
    /// Maximum conversations to return (default 30, max 100).
    #[serde(default = "default_30")]
    pub limit: u32,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct QueryNotificationsParams {
    /// Monotonic cursor: return events strictly after this event ID.
    #[serde(default)]
    pub after_id: Option<i64>,
    /// Upper bound cursor: return events strictly before this event ID.
    #[serde(default)]
    pub before_id: Option<i64>,
    /// Filter by Android package name.
    #[serde(default)]
    pub package: Option<String>,
    /// Filter by conversation key.
    #[serde(default)]
    pub conv_key: Option<String>,
    /// Full-text search query (CJK/Unicode supported via RAM-only trigram FTS5).
    #[serde(default)]
    pub fts_query: Option<String>,
    /// Include already-consumed events (default false).
    #[serde(default)]
    pub include_consumed: bool,
    /// Filter by minimum posted_at_ms (UTC epoch ms).
    #[serde(default)]
    pub since_ms: Option<i64>,
    /// Filter by maximum posted_at_ms (UTC epoch ms).
    #[serde(default)]
    pub until_ms: Option<i64>,
    /// Maximum events to return (default 50, max 200).
    #[serde(default = "default_50")]
    pub limit: u32,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct GetScreenTreeParams {
    /// Target Android display ID (default 0 = primary physical display; >0 = active managed VirtualDisplay).
    #[serde(default)]
    pub display_id: Option<u32>,
    /// Optional maximum UI tree depth to retain.
    #[serde(default)]
    pub max_depth: Option<u32>,
    /// Keep only clickable/scrollable/editable nodes (default false).
    #[serde(default)]
    pub interactive_only: bool,
    /// Include invisible nodes (default false).
    #[serde(default)]
    pub include_invisible: bool,
    /// Maximum pruned elements to return (default 250, max 1000).
    #[serde(default = "default_250")]
    pub max_nodes: u32,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct GetScreenImageParams {
    /// Target Android display ID (default 0 = primary display, or inherited from `snapshot_id`).
    #[serde(default)]
    pub display_id: Option<u32>,
    /// Downscale long edge to at most this many pixels (default 1024, range 256..=1600).
    #[serde(default = "default_1024")]
    pub max_long_edge: u32,
    /// Output format: "jpeg" (default) or "png".
    #[serde(default = "default_jpeg")]
    pub format: String,
    /// JPEG quality (default 78, range 30..=95).
    #[serde(default = "default_78")]
    pub quality: u8,
    /// Draw Set-of-Mark (SoM) bounding boxes and eid badges (default false).
    #[serde(default)]
    pub som_overlay: bool,
    /// Optional snapshot_id returned by a prior get_screen_tree call to synchronize SoM boxes.
    #[serde(default)]
    pub snapshot_id: Option<String>,
}

fn default_true() -> bool {
    true
}
fn default_30() -> u32 {
    30
}
fn default_50() -> u32 {
    50
}
fn default_250() -> u32 {
    250
}
fn default_1024() -> u32 {
    1024
}
fn default_jpeg() -> String {
    "jpeg".to_string()
}
fn default_78() -> u8 {
    78
}

#[derive(Clone)]
pub struct ReadonlyMcpServer {
    state: DaemonState,
    tool_router: ToolRouter<Self>,
}

impl ReadonlyMcpServer {
    pub fn new(state: DaemonState) -> Self {
        let mut tool_router = Self::tool_router();
        if state.is_agent() {
            for tool in tool_router.list_all() {
                if !matches!(tool.name.as_ref(), "get_screen_tree" | "get_screen_image") {
                    tool_router.remove_route(&tool.name);
                }
            }
        }
        Self { state, tool_router }
    }

    async fn check_preflight_gate_on_display(
        &self,
        display_id: u32,
    ) -> Result<gate::DeviceWindowState, McpError> {
        if !self.state.can_access_display(display_id) {
            return Err(McpError::invalid_request(
                "INVALID_DISPLAY_ID: select your own virtual display",
                None,
            ));
        }
        let active_vd = self.state.is_active_vd(display_id).then_some(display_id);
        let allow_lockscreen_vd = self.state.effective_vd_allow_lockscreen(display_id);
        if display_id > 0 {
            if active_vd.is_none() {
                return Err(McpError::invalid_request(
                    self.state.format_inactive_vd_error(display_id),
                    None,
                ));
            }
            self.state.touch_vd(display_id);
        }
        gate::check_display_context(display_id, active_vd, allow_lockscreen_vd)
            .await
            .and_then(|window| {
                self.state.check_window_apps(&window)?;
                Ok(window)
            })
            .map_err(|e| McpError::invalid_request(e.to_string(), None))
    }

    async fn display_dimensions(&self, display_id: u32) -> (u32, u32) {
        if display_id > 0
            && let Some(vd) = self.state.active_vd(display_id)
        {
            return (vd.width, vd.height);
        }
        let m = self.state.android.read_display_metrics().await;
        (m.width_px, m.height_px)
    }

    async fn read_status_resource(&self) -> Result<String, McpError> {
        let (health, stats, battery, display, win_state, vd_list) = tokio::join!(
            self.state.health_status(),
            self.state.store.stats(),
            self.state.android.read_battery(),
            self.state.android.read_display_metrics(),
            gate::probe_window_state(),
            self.state.sync_vd_list(),
        );
        let vd_info = vd_list
            .first()
            .cloned()
            .unwrap_or_else(|| self.state.inactive_vd_info());
        let stats = stats.unwrap_or(crate::storage::StorageStats {
            total_events: 0,
            unread_events: 0,
            latest_id: 0,
        });
        let (screen_on, locked, fg_pkg, flag_secure, is_sensitive) = match win_state {
            Ok(w) => {
                let sens =
                    safety::is_sensitive_context(&w.foreground_pkg, Some(&w.foreground_activity))
                        || w.flag_secure;
                (w.screen_on, w.locked, w.foreground_pkg, w.flag_secure, sens)
            }
            Err(_) => (false, true, String::new(), false, false),
        };
        let now = now_epoch_ms();
        let uptime_s = (now - self.state.started_at_ms).max(0) / 1_000;
        let payload = serde_json::json!({
            "daemon_ver": health.daemon_ver,
            "mode": health.mode,
            "battery_pct": battery.battery_pct,
            "charging": battery.charging,
            "screen_on": screen_on,
            "locked": locked,
            "foreground_pkg": fg_pkg,
            "is_sensitive_app": is_sensitive,
            "flag_secure": flag_secure,
            "display": {
                "width_px": display.width_px,
                "height_px": display.height_px,
                "density_dpi": display.density_dpi,
                "rotation": display.rotation,
            },
            "virtual_display": vd_info,
            "virtual_displays": vd_list,
            "total_buffer_count": stats.total_events,
            "unread_buffer_count": stats.unread_events,
            "latest_event_id": stats.latest_id,
            "bridge_connected": health.bridge_connected,
            "vdhost_connected": health.vdhost_connected,
            "bridge_flavor": health.bridge_flavor,
            "capture_paused": health.capture_paused,
            "act_paused": health.act_paused,
            "allow_lockscreen_vd": health.allow_lockscreen_vd,
            "vd_bubble_enabled": health.vd_bubble_enabled,
            "uptime_s": uptime_s,
            "server_time_ms": now,
        });
        serde_json::to_string_pretty(&payload)
            .map_err(|e| McpError::internal_error(e.to_string(), None))
    }

    async fn read_clipboard_resource(&self) -> Result<String, McpError> {
        let win_state = gate::probe_window_state()
            .await
            .map_err(|e| McpError::internal_error(e.to_string(), None))?;

        let dto = match gate::evaluate_display_gate(
            &win_state,
            None,
            false,
            safety::is_hard_denied_package,
            safety::is_sensitive_activity,
        ) {
            GateDecision::Block { reason } => ClipboardDto {
                available: false,
                locked: win_state.locked,
                sensitive_redacted: true,
                blocked_reason: Some(reason),
                source_pkg: None,
                text: None,
            },
            GateDecision::Allow => match self.state.android.read_clipboard().await {
                Ok(snap) if !snap.ok => ClipboardDto {
                    available: false,
                    locked: snap.locked,
                    sensitive_redacted: false,
                    blocked_reason: snap.error,
                    source_pkg: None,
                    text: None,
                },
                Ok(snap) if snap.locked => ClipboardDto {
                    available: false,
                    locked: true,
                    sensitive_redacted: true,
                    blocked_reason: Some("device_locked".into()),
                    source_pkg: None,
                    text: None,
                },
                Ok(snap)
                    if snap.sensitive
                        || snap
                            .source
                            .as_deref()
                            .is_some_and(safety::is_hard_denied_package) =>
                {
                    ClipboardDto {
                        available: true,
                        locked: false,
                        sensitive_redacted: true,
                        blocked_reason: Some("sensitive_clipboard_redacted".into()),
                        source_pkg: snap.source,
                        text: None,
                    }
                }
                Ok(snap) => {
                    let clean_text = snap.text.map(|t| safety::redact_sensitive_text(&t));
                    ClipboardDto {
                        available: snap.has_clip,
                        locked: false,
                        sensitive_redacted: false,
                        blocked_reason: None,
                        source_pkg: snap.source,
                        text: clean_text,
                    }
                }
                Err(e) => ClipboardDto {
                    available: false,
                    locked: false,
                    sensitive_redacted: false,
                    blocked_reason: Some(format!("clipboard_unavailable: {e}")),
                    source_pkg: None,
                    text: None,
                },
            },
        };

        serde_json::to_string_pretty(&dto)
            .map_err(|e| McpError::internal_error(e.to_string(), None))
    }
}

#[tool_router]
impl ReadonlyMcpServer {
    #[tool(
        name = "list_conversations",
        description = "List buffered conversations/threads captured from allowlisted apps and Share Intents.",
        annotations(
            title = "List Buffered Conversations",
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = false
        )
    )]
    async fn list_conversations(
        &self,
        Parameters(p): Parameters<ListConversationsParams>,
    ) -> Result<CallToolResult, McpError> {
        let conversations = self
            .state
            .store
            .list_conversations(p.package, p.only_unread, p.since_ms, p.limit)
            .await
            .map_err(|e| McpError::internal_error(e.to_string(), None))?;
        let resp = McpListConversationsResponse { conversations };
        let json = serde_json::to_string_pretty(&resp)
            .map_err(|e| McpError::internal_error(e.to_string(), None))?;
        Ok(CallToolResult::success(vec![ContentBlock::text(json)]))
    }

    #[tool(
        name = "query_notifications",
        description = "Query buffered notifications, shared notes, and manual inbox entries with monotonic after_id cursor pagination and CJK-safe RAM FTS5 search.",
        annotations(
            title = "Query Buffered Notifications",
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = false
        )
    )]
    async fn query_notifications(
        &self,
        Parameters(p): Parameters<QueryNotificationsParams>,
    ) -> Result<CallToolResult, McpError> {
        let res = self
            .state
            .store
            .query_notifications(
                EventQuery::builder()
                    .maybe_after_id(p.after_id)
                    .maybe_before_id(p.before_id)
                    .maybe_package(p.package)
                    .maybe_conv_key(p.conv_key)
                    .maybe_fts_query(p.fts_query)
                    .include_consumed(p.include_consumed)
                    .maybe_since_ms(p.since_ms)
                    .maybe_until_ms(p.until_ms)
                    .limit(p.limit)
                    .build(),
            )
            .await
            .map_err(|e| McpError::internal_error(e.to_string(), None))?;

        let resp = McpQueryNotificationsResponse {
            items: res.items,
            next_after_id: res.next_after_id,
            has_more: res.has_more,
            latest_id: res.latest_id,
        };
        let json = serde_json::to_string_pretty(&resp)
            .map_err(|e| McpError::internal_error(e.to_string(), None))?;
        Ok(CallToolResult::success(vec![ContentBlock::text(json)]))
    }

    #[tool(
        name = "list_capture_rules",
        description = "List active Silent Capture notification whitelist rules (read-only).",
        annotations(
            title = "List Capture Rules",
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = false
        )
    )]
    async fn list_capture_rules(&self) -> Result<CallToolResult, McpError> {
        let resp = McpListRulesResponse {
            rules: self.state.list_rules(),
        };
        let json = serde_json::to_string_pretty(&resp)
            .map_err(|e| McpError::internal_error(e.to_string(), None))?;
        Ok(CallToolResult::success(vec![ContentBlock::text(json)]))
    }

    #[tool(
        name = "get_screen_tree",
        description = "Capture a pruned, read-only UI accessibility tree with stable element IDs (eid) and snapshot_id on primary display 0 or the active managed VirtualDisplay. Automatically blocked on sensitive/bank/FLAG_SECURE screens.",
        annotations(
            title = "Get Pruned Screen UI Tree",
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = false
        )
    )]
    async fn get_screen_tree(
        &self,
        Parameters(p): Parameters<GetScreenTreeParams>,
    ) -> Result<CallToolResult, McpError> {
        let display_id = p.display_id.unwrap_or(0);
        let win_state = self.check_preflight_gate_on_display(display_id).await?;
        let (disp_w, disp_h) = self.display_dimensions(display_id).await;

        let opts = PruneOptions {
            max_depth: p.max_depth,
            interactive_only: p.interactive_only,
            include_invisible: p.include_invisible,
            max_nodes: p.max_nodes.clamp(1, 1000) as usize,
        };
        let dump = self
            .state
            .android
            .dump_screen_tree(display_id, opts)
            .await
            .map_err(|e| {
                let msg = e.to_string();
                if msg.starts_with("SHELL_HELPER_TIMEOUT:") {
                    McpError::internal_error(msg, None)
                } else {
                    McpError::internal_error(format!("screen tree dump failed: {msg}"), None)
                }
            })?;

        if !dump.package.is_empty() {
            self.state
                .check_app(&dump.package)
                .map_err(|e| McpError::invalid_request(e.to_string(), None))?;
        }
        let fg_pkg = if !dump.package.is_empty() {
            dump.package
        } else {
            win_state.foreground_pkg
        };
        // Secondary post-dump check in case foreground switched during dump
        if safety::is_hard_denied_package(&fg_pkg) {
            return Err(McpError::invalid_request(
                format!(
                    "BLOCKED_SENSITIVE_CONTEXT: display {display_id} switched to deny-listed '{fg_pkg}'"
                ),
                None,
            ));
        }

        let rnd = random_bytes::<6>().map_err(|e| McpError::internal_error(e.to_string(), None))?;
        let snapshot_id = format!("snap_{}", hex_encode(rnd.as_ref()));
        let captured_at_ms = now_epoch_ms();

        self.state.snapshots.insert(make_snapshot(
            snapshot_id.clone(),
            captured_at_ms,
            display_id,
            fg_pkg.clone(),
            disp_w,
            disp_h,
            dump.elements.clone(),
        ));

        let dto = ScreenTreeDto {
            snapshot_id,
            captured_at_ms,
            display_id,
            foreground_pkg: fg_pkg,
            display: [disp_w, disp_h],
            source: dump.source.to_string(),
            elements: dump.elements,
        };
        let json = serde_json::to_string_pretty(&dto)
            .map_err(|e| McpError::internal_error(e.to_string(), None))?;
        Ok(CallToolResult::success(vec![ContentBlock::text(json)]))
    }

    #[tool(
        name = "get_screen_image",
        description = "Capture a downscaled screenshot (JPEG/PNG) with optional Set-of-Mark (SoM) numeric overlays on primary display 0 or the active managed VirtualDisplay. Blocked on sensitive/bank/FLAG_SECURE screens.",
        annotations(
            title = "Get Screen Image (with optional SoM)",
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = false
        )
    )]
    async fn get_screen_image(
        &self,
        Parameters(p): Parameters<GetScreenImageParams>,
    ) -> Result<CallToolResult, McpError> {
        // Resolve display_id consistently with optional snapshot_id
        let cached_for_sid = p
            .snapshot_id
            .as_deref()
            .and_then(|sid| self.state.snapshots.get(sid))
            .filter(|s| self.state.can_access_display(s.display_id));
        if p.snapshot_id.is_some() && cached_for_sid.is_none() {
            return Err(McpError::invalid_params(
                "SNAPSHOT_EXPIRED_OR_NOT_FOUND",
                None,
            ));
        }
        let display_id = match (p.display_id, cached_for_sid.as_ref()) {
            (Some(d), Some(snap)) if d != snap.display_id => {
                return Err(McpError::invalid_params(
                    format!(
                        "DISPLAY_ID_MISMATCH: snapshot '{}' belongs to display {}, but request specified display {d}",
                        snap.snapshot_id, snap.display_id
                    ),
                    None,
                ));
            }
            (Some(d), _) => d,
            (None, Some(snap)) => snap.display_id,
            (None, None) => 0,
        };

        let win_state = self.check_preflight_gate_on_display(display_id).await?;
        let fmt = match p.format.trim().to_ascii_lowercase().as_str() {
            "png" => OutputImageFormat::Png,
            _ => OutputImageFormat::Jpeg,
        };

        let mut resolved_snapshot_id = p.snapshot_id.clone();
        let mut expected_size = cached_for_sid.as_ref().map(|s| (s.display_w, s.display_h));
        if cached_for_sid
            .as_ref()
            .is_some_and(|s| s.foreground_pkg != win_state.foreground_pkg)
        {
            return Err(McpError::invalid_params(
                "SNAPSHOT_FOREGROUND_CHANGED",
                None,
            ));
        }
        let som_elements = if p.som_overlay {
            let cached = match cached_for_sid {
                Some(snap) => Some(snap),
                None if p.snapshot_id.is_none() => self
                    .state
                    .snapshots
                    .latest_for_display(display_id)
                    .filter(|s| s.foreground_pkg == win_state.foreground_pkg),
                None => None,
            };
            if let Some(snap) = cached {
                expected_size = Some((snap.display_w, snap.display_h));
                resolved_snapshot_id = Some(snap.snapshot_id);
                Some(snap.elements)
            } else {
                // Capture fresh tree atomically on target display_id so SoM labels align with snapshot_id
                let (disp_w, disp_h) = self.display_dimensions(display_id).await;
                let dump = self
                    .state
                    .android
                    .dump_screen_tree(display_id, PruneOptions::default())
                    .await
                    .map_err(|e| {
                        let msg = e.to_string();
                        if msg.starts_with("SHELL_HELPER_TIMEOUT:") {
                            McpError::internal_error(msg, None)
                        } else {
                            McpError::internal_error(format!("SoM tree dump failed: {msg}"), None)
                        }
                    })?;
                if !dump.package.is_empty() {
                    self.state
                        .check_app(&dump.package)
                        .map_err(|e| McpError::invalid_request(e.to_string(), None))?;
                }
                let fg_pkg = if !dump.package.is_empty() {
                    dump.package
                } else {
                    win_state.foreground_pkg.clone()
                };
                if safety::is_hard_denied_package(&fg_pkg) {
                    return Err(McpError::invalid_request(
                        format!("BLOCKED_SENSITIVE_CONTEXT: '{fg_pkg}'"),
                        None,
                    ));
                }
                let rnd = random_bytes::<6>()
                    .map_err(|e| McpError::internal_error(e.to_string(), None))?;
                let sid = format!("snap_{}", hex_encode(rnd.as_ref()));
                self.state.snapshots.insert(make_snapshot(
                    sid.clone(),
                    now_epoch_ms(),
                    display_id,
                    fg_pkg,
                    disp_w,
                    disp_h,
                    dump.elements.clone(),
                ));
                expected_size = Some((disp_w, disp_h));
                resolved_snapshot_id = Some(sid);
                Some(dump.elements)
            }
        } else {
            None
        };

        // Re-check per-display gate right before capture
        let latest = self.check_preflight_gate_on_display(display_id).await?;
        if latest.foreground_pkg != win_state.foreground_pkg
            || latest.foreground_activity != win_state.foreground_activity
            || resolved_snapshot_id.as_deref().is_some_and(|sid| {
                self.state
                    .snapshots
                    .get(sid)
                    .is_none_or(|snap| snap.foreground_pkg != latest.foreground_pkg)
            })
        {
            return Err(McpError::invalid_request(
                "SNAPSHOT_FOREGROUND_CHANGED",
                None,
            ));
        }
        let raw_png = self
            .state
            .android
            .capture_screenshot_png(display_id)
            .await
            .map_err(|e| {
                let msg = e.to_string();
                if msg.contains("BLOCKED_SENSITIVE_CONTEXT") || msg.contains("FLAG_SECURE") {
                    McpError::invalid_request(msg, None)
                } else if msg.starts_with("SHELL_HELPER_TIMEOUT:") {
                    McpError::internal_error(msg, None)
                } else {
                    McpError::internal_error(format!("screencap failed: {msg}"), None)
                }
            })?;

        let max_edge = p.max_long_edge;
        let quality = p.quality;
        let processed = tokio::task::spawn_blocking(move || {
            process_screenshot(&raw_png, max_edge, fmt, quality, som_elements.as_deref())
        })
        .await
        .map_err(|e| McpError::internal_error(format!("image worker join error: {e}"), None))?
        .map_err(|e| McpError::internal_error(format!("image processing failed: {e}"), None))?;

        if expected_size.is_some_and(|dims| dims != (processed.orig_w, processed.orig_h)) {
            return Err(McpError::invalid_params(
                "SNAPSHOT_DISPLAY_SIZE_CHANGED",
                None,
            ));
        }
        let meta = serde_json::json!({
            "display_id": display_id,
            "foreground_pkg": win_state.foreground_pkg,
            "snapshot_id": resolved_snapshot_id,
            "orig_size": [processed.orig_w, processed.orig_h],
            "out_size": [processed.out_w, processed.out_h],
            "scale": processed.scale,
            "mime_type": processed.mime_type,
            "encoded_bytes": processed.encoded_bytes,
            "som_overlay": p.som_overlay,
            "som_count": processed.som_count,
            "captured_at_ms": now_epoch_ms(),
        });
        let meta_str = serde_json::to_string(&meta)
            .map_err(|e| McpError::internal_error(e.to_string(), None))?;

        Ok(CallToolResult::success(vec![
            ContentBlock::text(meta_str),
            ContentBlock::image(processed.base64_data, processed.mime_type),
        ]))
    }
}

#[tool_handler(router = self.tool_router)]
impl ServerHandler for ReadonlyMcpServer {
    fn get_info(&self) -> McpServerConfig {
        if self.state.is_agent() {
            return McpServerConfig::new(ServerCapabilities::builder().enable_tools().enable_resources().build())
                .with_instructions("Use only your own virtual displays. Create one on the Act endpoint and pass its display_id for all screen operations. Phone-wide actions are reserved for the owner.");
        }
        McpServerConfig::new(
            ServerCapabilities::builder()
                .enable_tools()
                .enable_resources()
                .build(),
        )
        .with_instructions(
            "phone-mcpd strictly read-only MCP endpoint (/mcp/readonly). Provides passive context resources, buffered notification search, and gated read-only screen perception across primary display 0 and managed VirtualDisplay.",
        )
    }

    async fn list_resources(
        &self,
        _request: Option<PaginatedRequestParams>,
        _context: RequestContext<RoleServer>,
    ) -> Result<ListResourcesResult, McpError> {
        if self.state.is_agent() {
            return Ok(ListResourcesResult::with_all_items(vec![
                Resource::new("phone://status", "My virtual displays")
                    .with_mime_type("application/json"),
            ]));
        }
        let resources = vec![
            Resource::new("phone://status", "Device & Daemon Status")
                .with_description("Battery, screen/lock state, foreground package, display & VirtualDisplay metrics, and buffer statistics.")
                .with_mime_type("application/json"),
            Resource::new("phone://clipboard", "Clipboard Snapshot")
                .with_description("Read-only clipboard snapshot (auto-redacted on Keyguard lock, EXTRA_IS_SENSITIVE, or sensitive apps).")
                .with_mime_type("application/json"),
            Resource::new("phone://rules", "Active Capture Rules")
                .with_description("Active Silent Capture notification whitelist rules.")
                .with_mime_type("application/json"),
        ];
        Ok(ListResourcesResult::with_all_items(resources))
    }

    async fn list_resource_templates(
        &self,
        _request: Option<PaginatedRequestParams>,
        _context: RequestContext<RoleServer>,
    ) -> Result<ListResourceTemplatesResult, McpError> {
        if self.state.is_agent() {
            return Ok(ListResourceTemplatesResult::with_all_items(Vec::new()));
        }
        let templates = vec![
            ResourceTemplate::new(
                "phone://conversations/{conv_key}",
                "Conversation Event History",
            )
            .with_description("Recent buffered messages for a specific conversation key.")
            .with_mime_type("application/json"),
        ];
        Ok(ListResourceTemplatesResult::with_all_items(templates))
    }

    async fn read_resource(
        &self,
        request: ReadResourceRequestParams,
        _context: RequestContext<RoleServer>,
    ) -> Result<ReadResourceResponse, McpError> {
        let uri = request.uri.as_str();
        if self.state.is_agent() && uri != "phone://status" {
            return Err(McpError::resource_not_found("unknown resource", None));
        }
        let json = match uri {
            "phone://status" if self.state.is_agent() => serde_json::json!({
                "virtual_displays": self.state.sync_vd_list().await,
                "act_paused": self.state.kill_switch().act_paused,
                "approval": self.state.agent_policy().ok().map(|policy|policy.approval),
            })
            .to_string(),
            "phone://status" => self.read_status_resource().await?,
            "phone://clipboard" => self.read_clipboard_resource().await?,
            "phone://rules" => {
                let resp = McpListRulesResponse {
                    rules: self.state.list_rules(),
                };
                serde_json::to_string_pretty(&resp)
                    .map_err(|e| McpError::internal_error(e.to_string(), None))?
            }
            other if other.starts_with(CONVERSATION_URI_PREFIX) => {
                let raw_key = &other[CONVERSATION_URI_PREFIX.len()..];
                let conv_key = percent_decode(raw_key);
                if conv_key.is_empty() {
                    return Err(McpError::invalid_params("empty conv_key in URI", None));
                }
                let events = self
                    .state
                    .store
                    .get_conversation(conv_key.clone(), 100)
                    .await
                    .map_err(|e| McpError::internal_error(e.to_string(), None))?;
                serde_json::to_string_pretty(&serde_json::json!({
                    "conv_key": conv_key,
                    "events": events,
                }))
                .map_err(|e| McpError::internal_error(e.to_string(), None))?
            }
            _ => {
                return Err(McpError::resource_not_found(
                    format!("unknown resource URI: {uri}"),
                    None,
                ));
            }
        };

        Ok(ReadResourceResult::new(vec![
            ResourceContents::text(json, request.uri).with_mime_type("application/json"),
        ])
        .into())
    }
}

fn percent_decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && i + 2 < bytes.len()
            && let (Ok(hi), Ok(lo)) = (hex_val(bytes[i + 1]), hex_val(bytes[i + 2]))
        {
            out.push((hi << 4) | lo);
            i += 3;
            continue;
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn hex_val(b: u8) -> Result<u8, ()> {
    match b {
        b'0'..=b'9' => Ok(b - b'0'),
        b'a'..=b'f' => Ok(b - b'a' + 10),
        b'A'..=b'F' => Ok(b - b'A' + 10),
        _ => Err(()),
    }
}

#[cfg(all(test, not(target_os = "android")))]
mod review {
    use super::*;
    use phone_mcp_core::config::{DaemonConfig, ModePaths};
    use phone_mcp_core::types::RuntimeMode;
    use zeroize::Zeroizing;

    #[tokio::test]
    async fn review_expired_vd_snapshot_rejected_before_display_probe() {
        let dir = tempfile::tempdir().unwrap();
        let paths = ModePaths::for_mode(RuntimeMode::Shell, Some(dir.path()));
        paths.ensure_dirs().unwrap();
        let state = DaemonState::new(
            RuntimeMode::Shell,
            paths,
            DaemonConfig::default(),
            Zeroizing::new([0x55; 32]),
            vec![],
        )
        .unwrap();
        state.snapshots.insert(make_snapshot(
            "snap_fixture".into(),
            now_epoch_ms(),
            9,
            "test.example".into(),
            1080,
            2340,
            vec![],
        ));
        state.snapshots.clear_display(9);
        let args: GetScreenImageParams =
            serde_json::from_value(serde_json::json!({"snapshot_id":"snap_fixture"})).unwrap();
        let err = ReadonlyMcpServer::new(state)
            .get_screen_image(Parameters(args))
            .await
            .unwrap_err();
        assert!(
            err.message.contains("SNAPSHOT_EXPIRED_OR_NOT_FOUND"),
            "{}",
            err.message
        );
    }
}
