use std::time::Duration;

use phone_mcp_core::types::{
    AndroidKey, CaptureRule, ConsumeInboxAction, ManageRuleOp, McpActExecResponse,
    McpManageRulesResponse, RuleAction, ScrollDirection,
};
use rmcp::{
    ErrorData as McpError, ServerHandler, elicit_safe,
    handler::server::{router::tool::ToolRouter, wrapper::Parameters},
    model::{
        CallToolResult, ContentBlock, ProgressNotificationParam, ServerCapabilities,
        ServerConfig as McpServerConfig,
    },
    service::{ElicitationError, RequestContext, RoleServer},
    tool, tool_handler, tool_router,
};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::actuation::{
    self, ScrollFeedParamsInternal, preflight_act, resolve_eid_checked, run_read_scroll_feed,
    tap_requires_elicitation, validate_launch_target,
};
use crate::state::DaemonState;
use crate::storage::ConsumeInboxRequest;

const ELICITATION_TIMEOUT: Duration = Duration::from_secs(60);

#[derive(Debug, Serialize, Deserialize, JsonSchema)]
struct ActConfirmForm {
    /// Explicitly set to true to approve this high-risk phone action.
    confirm: bool,
}
elicit_safe!(ActConfirmForm);

#[derive(Debug, Deserialize, JsonSchema)]
pub struct ConsumeInboxParams {
    /// Consume events with id <= up_to_id.
    #[serde(default)]
    pub up_to_id: Option<i64>,
    /// Explicit list of event IDs to consume.
    #[serde(default)]
    pub ids: Option<Vec<i64>>,
    /// Optional package filter.
    #[serde(default)]
    pub package: Option<String>,
    /// Optional conversation key filter.
    #[serde(default)]
    pub conv_key: Option<String>,
    /// Action: "mark_read" (default), "archive", or "delete" (requires Elicitation).
    #[serde(default = "default_mark_read")]
    pub action: ConsumeInboxAction,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct ManageRuleInput {
    #[serde(default)]
    pub id: String,
    pub package: String,
    #[serde(default)]
    pub title_regex: Option<String>,
    #[serde(default)]
    pub body_regex: Option<String>,
    pub action: RuleAction,
    #[serde(default = "default_true")]
    pub pseudonymize: bool,
    #[serde(default = "default_true")]
    pub enabled: bool,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct ManageCaptureRulesParams {
    /// Operation: "list", "upsert", or "delete".
    pub op: ManageRuleOp,
    /// Rule payload for "upsert".
    #[serde(default)]
    pub rule: Option<ManageRuleInput>,
    /// Target rule ID for "delete".
    #[serde(default)]
    pub rule_id: Option<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct ReadScrollFeedParams {
    /// Maximum pages to read (default 3, hard max 8).
    #[serde(default = "default_3")]
    pub max_pages: u32,
    /// Scroll direction: "down" (default) or "up".
    #[serde(default = "default_down")]
    pub direction: ScrollDirection,
    /// Settle delay after each swipe in ms (default 450).
    #[serde(default = "default_450")]
    pub settle_ms: u32,
    /// Stop early when page duplicate ratio >= this threshold (default 0.85).
    #[serde(default = "default_dup_ratio")]
    pub stop_on_duplicate_ratio: f32,
    /// Optional TOCTOU expected foreground package guard.
    #[serde(default)]
    pub expected_package: Option<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct TapParams {
    /// Element ID from a recent get_screen_tree snapshot.
    #[serde(default)]
    pub eid: Option<u32>,
    /// Snapshot ID matching `eid` (defaults to latest cached snapshot).
    #[serde(default)]
    pub snapshot_id: Option<String>,
    /// Raw X pixel coordinate (used if `eid` is omitted).
    #[serde(default)]
    pub x: Option<u32>,
    /// Raw Y pixel coordinate (used if `eid` is omitted).
    #[serde(default)]
    pub y: Option<u32>,
    /// Optional long-press duration in ms.
    #[serde(default)]
    pub long_press_ms: Option<u32>,
    /// Optional TOCTOU expected foreground package guard.
    #[serde(default)]
    pub expected_package: Option<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct SwipeParams {
    pub x1: u32,
    pub y1: u32,
    pub x2: u32,
    pub y2: u32,
    /// Swipe duration in ms (default 300).
    #[serde(default = "default_300")]
    pub duration_ms: u32,
    /// Optional TOCTOU expected foreground package guard.
    #[serde(default)]
    pub expected_package: Option<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct InputTextParams {
    /// UTF-8 / CJK text to input into the focused field via atomic clip-paste.
    pub text: String,
    /// Optional element ID to tap first for focus.
    #[serde(default)]
    pub eid: Option<u32>,
    /// Optional snapshot ID for `eid`.
    #[serde(default)]
    pub snapshot_id: Option<String>,
    /// Send KEYCODE_ENTER after pasting (default false).
    #[serde(default)]
    pub submit: bool,
    /// Optional TOCTOU expected foreground package guard.
    #[serde(default)]
    pub expected_package: Option<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct PressKeyParams {
    /// Strictly allowlisted Android key.
    pub key: AndroidKey,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct LaunchAppParams {
    /// Target Android package name (Layer 1 bank/sensitive packages are hard-blocked).
    pub package: String,
    /// Optional activity component name.
    #[serde(default)]
    pub activity: Option<String>,
}

fn default_mark_read() -> ConsumeInboxAction {
    ConsumeInboxAction::MarkRead
}
fn default_true() -> bool {
    true
}
fn default_3() -> u32 {
    3
}
fn default_down() -> ScrollDirection {
    ScrollDirection::Down
}
fn default_450() -> u32 {
    450
}
fn default_dup_ratio() -> f32 {
    0.85
}
fn default_300() -> u32 {
    300
}

#[derive(Clone)]
pub struct ActMcpServer {
    state: DaemonState,
    #[allow(dead_code)]
    tool_router: ToolRouter<Self>,
}

impl ActMcpServer {
    pub fn new(state: DaemonState) -> Self {
        Self {
            state,
            tool_router: Self::tool_router(),
        }
    }

    /// Mandatory fail-closed MCP Elicitation gate.
    /// Rejects if user declines, cancels, times out, sends confirm=false, or client lacks Elicitation support.
    async fn require_elicitation(
        ctx: &RequestContext<RoleServer>,
        prompt: String,
    ) -> Result<(), McpError> {
        match ctx
            .peer
            .elicit_with_timeout::<ActConfirmForm>(prompt, Some(ELICITATION_TIMEOUT))
            .await
        {
            Ok(Some(form)) if form.confirm => Ok(()),
            Ok(Some(_)) => Err(McpError::invalid_request(
                "ELICITATION_DECLINED: user set confirm=false",
                None,
            )),
            Ok(None) => Err(McpError::invalid_request(
                "ELICITATION_DECLINED: empty confirmation payload",
                None,
            )),
            Err(ElicitationError::UserDeclined) => Err(McpError::invalid_request(
                "ELICITATION_DECLINED: user declined high-risk action",
                None,
            )),
            Err(ElicitationError::UserCancelled) => Err(McpError::invalid_request(
                "ELICITATION_CANCELLED: user cancelled high-risk action",
                None,
            )),
            Err(ElicitationError::CapabilityNotSupported) => Err(McpError::invalid_request(
                "ELICITATION_UNSUPPORTED: client does not support MCP Elicitation (fail-closed)",
                None,
            )),
            Err(e) => Err(McpError::invalid_request(
                format!("ELICITATION_FAILED (fail-closed): {e}"),
                None,
            )),
        }
    }
}

#[tool_router]
impl ActMcpServer {
    #[tool(
        name = "consume_inbox",
        description = "Mark buffered inbox events as read, archived, or permanently deleted (Delete requires mandatory MCP Elicitation confirmation).",
        annotations(
            title = "Consume / Archive / Delete Inbox Events",
            read_only_hint = false,
            destructive_hint = true,
            idempotent_hint = true,
            open_world_hint = false
        )
    )]
    async fn consume_inbox(
        &self,
        Parameters(p): Parameters<ConsumeInboxParams>,
        ctx: RequestContext<RoleServer>,
    ) -> Result<CallToolResult, McpError> {
        if p.action == ConsumeInboxAction::Delete {
            let prompt = format!(
                "Confirm PERMANENT DELETE of inbox events (up_to_id={:?}, ids={:?}, package={:?}, conv_key={:?})?",
                p.up_to_id, p.ids, p.package, p.conv_key
            );
            Self::require_elicitation(&ctx, prompt).await?;
        }

        let resp = self
            .state
            .store
            .consume_inbox(ConsumeInboxRequest {
                up_to_id: p.up_to_id,
                ids: p.ids,
                package: p.package,
                conv_key: p.conv_key,
                action: p.action,
            })
            .await
            .map_err(|e| McpError::invalid_params(e.to_string(), None))?;
        let _ = self.state.write_health_file().await;

        let json = serde_json::to_string_pretty(&resp)
            .map_err(|e| McpError::internal_error(e.to_string(), None))?;
        Ok(CallToolResult::success(vec![ContentBlock::text(json)]))
    }

    #[tool(
        name = "manage_capture_rules",
        description = "List, upsert, or delete Route A notification capture whitelist rules. Hard-blocks Layer 1 sensitive packages; Delete and capture_and_dismiss require mandatory MCP Elicitation.",
        annotations(
            title = "Manage Route A Capture Rules",
            read_only_hint = false,
            destructive_hint = true,
            idempotent_hint = true,
            open_world_hint = false
        )
    )]
    async fn manage_capture_rules(
        &self,
        Parameters(p): Parameters<ManageCaptureRulesParams>,
        ctx: RequestContext<RoleServer>,
    ) -> Result<CallToolResult, McpError> {
        let changed = match p.op {
            ManageRuleOp::List => false,
            ManageRuleOp::Upsert => {
                let r = p
                    .rule
                    .ok_or_else(|| McpError::invalid_params("missing 'rule' for op=upsert", None))?;
                // Check Layer 1 deny-list BEFORE prompting user
                if phone_mcp_core::safety::is_hard_denied_package(&r.package) {
                    return Err(McpError::invalid_request(
                        format!(
                            "BLOCKED_SENSITIVE_CONTEXT: package '{}' is in immutable Layer 1 deny-list",
                            r.package
                        ),
                        None,
                    ));
                }
                if r.action == RuleAction::CaptureAndDismiss {
                    let prompt = format!(
                        "Confirm creating/updating SILENT DISMISS rule (capture_and_dismiss) for package='{}' title_regex={:?} body_regex={:?}?",
                        r.package, r.title_regex, r.body_regex
                    );
                    Self::require_elicitation(&ctx, prompt).await?;
                }
                self.state
                    .upsert_rule(CaptureRule {
                        id: r.id,
                        package: r.package,
                        title_regex: r.title_regex.filter(|s| !s.trim().is_empty()),
                        body_regex: r.body_regex.filter(|s| !s.trim().is_empty()),
                        action: r.action,
                        pseudonymize: r.pseudonymize,
                        enabled: r.enabled,
                    })
                    .map_err(|e| McpError::invalid_params(e.to_string(), None))?;
                let _ = self.state.write_health_file().await;
                true
            }
            ManageRuleOp::Delete => {
                let id = p
                    .rule_id
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .ok_or_else(|| {
                        McpError::invalid_params("missing 'rule_id' for op=delete", None)
                    })?;
                let prompt = format!("Confirm DELETING capture rule '{id}'?");
                Self::require_elicitation(&ctx, prompt).await?;
                let deleted = self
                    .state
                    .delete_rule(id)
                    .map_err(|e| McpError::internal_error(e.to_string(), None))?;
                let _ = self.state.write_health_file().await;
                deleted
            }
        };

        let resp = McpManageRulesResponse {
            rules: self.state.list_rules(),
            changed,
        };
        let json = serde_json::to_string_pretty(&resp)
            .map_err(|e| McpError::internal_error(e.to_string(), None))?;
        Ok(CallToolResult::success(vec![ContentBlock::text(json)]))
    }

    #[tool(
        name = "read_scroll_feed",
        description = "Scroll and read deduplicated text items across up to 8 pages (25s budget) with per-swipe Layer 2 sensitive-screen checks and MCP progress notifications.",
        annotations(
            title = "Read Scrollable Feed",
            read_only_hint = false,
            destructive_hint = false,
            idempotent_hint = false,
            open_world_hint = false
        )
    )]
    async fn read_scroll_feed(
        &self,
        Parameters(p): Parameters<ReadScrollFeedParams>,
        ctx: RequestContext<RoleServer>,
    ) -> Result<CallToolResult, McpError> {
        let progress_token = ctx.meta.get_progress_token();
        let peer = ctx.peer.clone();

        let resp = run_read_scroll_feed(
            &self.state,
            ScrollFeedParamsInternal {
                max_pages: p.max_pages,
                direction: p.direction,
                settle_ms: p.settle_ms,
                stop_on_duplicate_ratio: p.stop_on_duplicate_ratio,
                expected_package: p.expected_package,
            },
            move |done, total, item_count| {
                let tok = progress_token.clone();
                let peer = peer.clone();
                async move {
                    if let Some(token) = tok {
                        let param = ProgressNotificationParam::new(token, f64::from(done))
                            .with_total(f64::from(total))
                            .with_message(format!(
                                "Page {done}/{total} captured ({item_count} unique items)"
                            ));
                        let _ = peer.notify_progress(param).await;
                    }
                }
            },
        )
        .await
        .map_err(|e| McpError::invalid_request(e.to_string(), None))?;

        let json = serde_json::to_string_pretty(&resp)
            .map_err(|e| McpError::internal_error(e.to_string(), None))?;
        Ok(CallToolResult::success(vec![ContentBlock::text(json)]))
    }

    #[tool(
        name = "tap",
        description = "Tap an element by (eid, snapshot_id) or raw (x, y) coordinates. Protected by kill-switch, Layer 2 gate, TOCTOU foreground check, and mandatory MCP Elicitation on high-risk actions.",
        annotations(
            title = "Tap Screen Element",
            read_only_hint = false,
            destructive_hint = true,
            idempotent_hint = false,
            open_world_hint = false
        )
    )]
    async fn tap(
        &self,
        Parameters(p): Parameters<TapParams>,
        ctx: RequestContext<RoleServer>,
    ) -> Result<CallToolResult, McpError> {
        let win_state = preflight_act(&self.state, false, p.expected_package.as_deref())
            .await
            .map_err(|e| McpError::invalid_request(e.to_string(), None))?;

        let (resolved_el, rx, ry) = if let Some(eid) = p.eid {
            let el = resolve_eid_checked(
                &self.state,
                p.snapshot_id.as_deref(),
                eid,
                &win_state.foreground_pkg,
            )
            .map_err(|e| McpError::invalid_params(e.to_string(), None))?;
            let x = el.center[0].max(0) as u32;
            let y = el.center[1].max(0) as u32;
            (Some(el), x, y)
        } else if let (Some(x), Some(y)) = (p.x, p.y) {
            (None, x, y)
        } else {
            return Err(McpError::invalid_params(
                "tap requires either 'eid' or both 'x' and 'y'",
                None,
            ));
        };

        if let Some(reason) = tap_requires_elicitation(resolved_el.as_ref(), &win_state.foreground_pkg)
        {
            let prompt = format!(
                "Confirm high-risk TAP in '{}' at ({rx}, {ry}): {reason}",
                win_state.foreground_pkg
            );
            Self::require_elicitation(&ctx, prompt).await?;
            // Re-verify gate after waiting for user confirmation (prevents TOCTOU window switch!)
            preflight_act(&self.state, false, Some(&win_state.foreground_pkg))
                .await
                .map_err(|e| McpError::invalid_request(e.to_string(), None))?;
        }

        self.state
            .android
            .input_tap(rx, ry, p.long_press_ms)
            .await
            .map_err(|e| McpError::internal_error(e.to_string(), None))?;

        let resp = McpActExecResponse {
            executed: true,
            action: if p.long_press_ms.is_some() {
                "long_press".into()
            } else {
                "tap".into()
            },
            foreground_pkg: win_state.foreground_pkg,
            resolved_xy: Some([rx as i32, ry as i32]),
            detail: resolved_el.map(|e| format!("eid={}", e.eid)),
        };
        let json = serde_json::to_string_pretty(&resp)
            .map_err(|e| McpError::internal_error(e.to_string(), None))?;
        Ok(CallToolResult::success(vec![ContentBlock::text(json)]))
    }

    #[tool(
        name = "swipe",
        description = "Perform a guarded touch swipe gesture with subtle duration/endpoint humanization.",
        annotations(
            title = "Swipe Gesture",
            read_only_hint = false,
            destructive_hint = false,
            idempotent_hint = false,
            open_world_hint = false
        )
    )]
    async fn swipe(
        &self,
        Parameters(p): Parameters<SwipeParams>,
    ) -> Result<CallToolResult, McpError> {
        let win_state = preflight_act(&self.state, false, p.expected_package.as_deref())
            .await
            .map_err(|e| McpError::invalid_request(e.to_string(), None))?;
        let display = self.state.android.read_display_metrics().await;
        let (x1, y1, x2, y2, dur) = actuation::humanize_swipe(
            p.x1,
            p.y1,
            p.x2,
            p.y2,
            p.duration_ms,
            display.width_px,
            display.height_px,
        );
        self.state
            .android
            .input_swipe(x1, y1, x2, y2, dur)
            .await
            .map_err(|e| McpError::internal_error(e.to_string(), None))?;

        let resp = McpActExecResponse {
            executed: true,
            action: "swipe".into(),
            foreground_pkg: win_state.foreground_pkg,
            resolved_xy: Some([x2 as i32, y2 as i32]),
            detail: Some(format!("({x1},{y1})->({x2},{y2}) {dur}ms")),
        };
        let json = serde_json::to_string_pretty(&resp)
            .map_err(|e| McpError::internal_error(e.to_string(), None))?;
        Ok(CallToolResult::success(vec![ContentBlock::text(json)]))
    }

    #[tool(
        name = "input_text",
        description = "Input UTF-8/CJK text via atomic ShellHelper clip-paste (optional eid tap-to-focus and submit). ALWAYS requires mandatory MCP Elicitation confirmation.",
        annotations(
            title = "Input Text (Elicitation Required)",
            read_only_hint = false,
            destructive_hint = true,
            idempotent_hint = false,
            open_world_hint = false
        )
    )]
    async fn input_text(
        &self,
        Parameters(p): Parameters<InputTextParams>,
        ctx: RequestContext<RoleServer>,
    ) -> Result<CallToolResult, McpError> {
        if p.text.is_empty() || p.text.len() > 8_192 {
            return Err(McpError::invalid_params(
                "input_text requires non-empty UTF-8 text (<= 8192 bytes)",
                None,
            ));
        }
        let win_state = preflight_act(&self.state, false, p.expected_package.as_deref())
            .await
            .map_err(|e| McpError::invalid_request(e.to_string(), None))?;

        let focus_el = if let Some(eid) = p.eid {
            Some(
                resolve_eid_checked(
                    &self.state,
                    p.snapshot_id.as_deref(),
                    eid,
                    &win_state.foreground_pkg,
                )
                .map_err(|e| McpError::invalid_params(e.to_string(), None))?,
            )
        } else {
            None
        };

        let preview: String = p.text.chars().take(80).collect();
        let prompt = format!(
            "Confirm INPUT_TEXT into '{}' (submit={}): \"{}\"",
            win_state.foreground_pkg, p.submit, preview
        );
        Self::require_elicitation(&ctx, prompt).await?;

        // Re-check Layer 2 gate & foreground package after user confirmation
        preflight_act(&self.state, false, Some(&win_state.foreground_pkg))
            .await
            .map_err(|e| McpError::invalid_request(e.to_string(), None))?;

        let mut resolved_xy = None;
        if let Some(el) = focus_el {
            let x = el.center[0].max(0) as u32;
            let y = el.center[1].max(0) as u32;
            resolved_xy = Some([x as i32, y as i32]);
            self.state
                .android
                .input_tap(x, y, None)
                .await
                .map_err(|e| McpError::internal_error(e.to_string(), None))?;
            tokio::time::sleep(Duration::from_millis(200)).await;
        }

        self.state
            .android
            .clip_paste(&p.text)
            .await
            .map_err(|e| McpError::internal_error(e.to_string(), None))?;

        if p.submit {
            tokio::time::sleep(Duration::from_millis(120)).await;
            self.state
                .android
                .input_keyevent(AndroidKey::Enter.keycode())
                .await
                .map_err(|e| McpError::internal_error(e.to_string(), None))?;
        }

        let resp = McpActExecResponse {
            executed: true,
            action: "input_text".into(),
            foreground_pkg: win_state.foreground_pkg,
            resolved_xy,
            detail: Some(format!("method=bridge_paste submit={}", p.submit)),
        };
        let json = serde_json::to_string_pretty(&resp)
            .map_err(|e| McpError::internal_error(e.to_string(), None))?;
        Ok(CallToolResult::success(vec![ContentBlock::text(json)]))
    }

    #[tool(
        name = "press_key",
        description = "Send an allowlisted Android navigation/hardware key event (back, home, recents, enter, delete, volume_up, volume_down, wake).",
        annotations(
            title = "Press Allowlisted Android Key",
            read_only_hint = false,
            destructive_hint = false,
            idempotent_hint = false,
            open_world_hint = false
        )
    )]
    async fn press_key(
        &self,
        Parameters(p): Parameters<PressKeyParams>,
    ) -> Result<CallToolResult, McpError> {
        let allow_screen_off = p.key == AndroidKey::Wake;
        let win_state = preflight_act(&self.state, allow_screen_off, None)
            .await
            .map_err(|e| McpError::invalid_request(e.to_string(), None))?;

        self.state
            .android
            .input_keyevent(p.key.keycode())
            .await
            .map_err(|e| McpError::internal_error(e.to_string(), None))?;

        let resp = McpActExecResponse {
            executed: true,
            action: "press_key".into(),
            foreground_pkg: win_state.foreground_pkg,
            resolved_xy: None,
            detail: Some(format!("key={:?} keycode={}", p.key, p.key.keycode())),
        };
        let json = serde_json::to_string_pretty(&resp)
            .map_err(|e| McpError::internal_error(e.to_string(), None))?;
        Ok(CallToolResult::success(vec![ContentBlock::text(json)]))
    }

    #[tool(
        name = "launch_app",
        description = "Launch a non-sensitive Android application by package name (and optional activity). Hard-blocks Layer 1 financial/bank/password/Magisk packages.",
        annotations(
            title = "Launch Non-Sensitive App",
            read_only_hint = false,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = false
        )
    )]
    async fn launch_app(
        &self,
        Parameters(p): Parameters<LaunchAppParams>,
    ) -> Result<CallToolResult, McpError> {
        validate_launch_target(
            self.state.kill_switch().act_paused,
            &p.package,
            p.activity.as_deref(),
        )
        .map_err(|e| McpError::invalid_request(e.to_string(), None))?;

        let win_state = preflight_act(&self.state, false, None)
            .await
            .map_err(|e| McpError::invalid_request(e.to_string(), None))?;

        self.state
            .android
            .launch_app(&p.package, p.activity.as_deref())
            .await
            .map_err(|e| McpError::internal_error(e.to_string(), None))?;

        let resp = McpActExecResponse {
            executed: true,
            action: "launch_app".into(),
            foreground_pkg: win_state.foreground_pkg,
            resolved_xy: None,
            detail: Some(format!("launched={}", p.package)),
        };
        let json = serde_json::to_string_pretty(&resp)
            .map_err(|e| McpError::internal_error(e.to_string(), None))?;
        Ok(CallToolResult::success(vec![ContentBlock::text(json)]))
    }
}

#[tool_handler]
impl ServerHandler for ActMcpServer {
    fn get_info(&self) -> McpServerConfig {
        McpServerConfig::new(ServerCapabilities::builder().enable_tools().build()).with_instructions(
            "phone-mcpd Phase 2 gated actuation endpoint (/mcp/act). Enforces ML-DSA-87 channel-bound request signatures, kill-switch, Layer 1/2 sensitive-app blocking, TOCTOU guards, and fail-closed MCP Elicitation for high-risk actions.",
        )
    }
}
