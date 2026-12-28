use crate::state::approval::{ConnectionPermit, Operation};
use std::time::Duration;

use phone_mcp_core::types::{
    AndroidKey, CaptureRule, ConsumeInboxAction, ManageRuleOp, McpActExecResponse,
    McpManageRulesResponse, McpManageVirtualDisplayResponse, RuleAction, ScrollDirection,
    VirtualDisplayInfo, VirtualDisplayOp,
};
use rmcp::{
    ErrorData as McpError, ServerHandler, elicit_safe,
    handler::server::{router::tool::ToolRouter, wrapper::Parameters},
    model::{
        CallToolResult, ContentBlock, ErrorCode, ProgressNotificationParam, ServerCapabilities,
        ServerConfig as McpServerConfig,
    },
    service::{ElicitationError, NotificationContext, RequestContext, RoleServer, ServiceError},
    tool, tool_handler, tool_router,
};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::actuation::{
    self, InputIntent, ScrollFeedParamsInternal, input_text_requires_elicitation,
    preflight_act_on_display, resolve_display_dimensions, resolve_snapshot_for_action,
    run_read_scroll_feed, tap_requires_elicitation, validate_launch_target,
};
use crate::gate;
use crate::state::{ActCommit, DaemonState, VdCloseReason, sanitize_vd_name};
use crate::storage::{ConsumeInboxRequest, shared::subscriptions};
use crate::ui_action::{ActionScreen, Feedback};
use crate::ui_query::Selector;

const ELICITATION_TIMEOUT: Duration = Duration::from_secs(60);
const VD_APP_READY_TIMEOUT: Duration = Duration::from_millis(1_500);
const RPC_ERR_ELICITATION_TIMED_OUT: i32 = -32001;
const RPC_ERR_ELICITATION_UNAVAILABLE: i32 = -32002;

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
pub struct ManageVirtualDisplayParams {
    /// Operation: "create", "status", "list", "destroy", or "destroy_all".
    pub op: VirtualDisplayOp,
    /// Optional logical name for op="create" (default "default"; pool supports up to 3 concurrent VDs).
    #[serde(default)]
    pub name: Option<String>,
    /// Optional target display ID for op="destroy" (required when >1 VD is active unless using op="destroy_all").
    #[serde(default)]
    pub display_id: Option<u32>,
    /// Virtual display width in pixels for op="create" (default 1080 for new VDs; omits to keep existing VD's live dimensions; range 240..=2160).
    #[serde(default)]
    pub width: Option<u32>,
    /// Virtual display height in pixels for op="create" (default 2340 for new VDs; omits to keep existing VD's live dimensions; range 240..=4096).
    #[serde(default)]
    pub height: Option<u32>,
    /// Virtual display density in DPI for op="create" (default 440 for new VDs; omits to keep existing VD's live dimensions; range 120..=640).
    #[serde(default)]
    pub dpi: Option<u32>,
    /// Optional Android package name to launch immediately on op="create" (1-call create + launch + wait-for-ready; pre-validates Layer 1 & FOREGROUND_CONFLICT/VD_APP_CONFLICT before creating VD).
    #[serde(default)]
    pub package: Option<String>,
    /// Optional Android activity component paired with `package` on op="create".
    #[serde(default)]
    pub activity: Option<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct ReadScrollFeedParams {
    /// Target Android display ID (default 0 = primary display; >0 = active managed VirtualDisplay).
    #[serde(default)]
    pub display_id: Option<u32>,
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
#[serde(deny_unknown_fields)]
pub struct TapParams {
    /// For raw coordinates copy layout_id from the latest image or tree if present. Required after a display resize.
    #[serde(default)]
    pub layout_id: Option<String>,
    /// Opt into a fresh compact change summary and reusable snapshot after this action.
    #[serde(default)]
    pub feedback: Option<Feedback>,
    /// Exact combination of attributes. Must match one enabled visible element. Do not mix with eid or coordinates.
    #[serde(default)]
    pub selector: Option<Selector>,
    /// Target Android display ID (default 0, or automatically inherited from `snapshot_id` when using `eid`).
    #[serde(default)]
    pub display_id: Option<u32>,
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
    /// Set count=2 for one double tap at the same point. Defaults to 1.
    /// Never use two separate tap calls for a double tap.
    #[serde(default = "single_tap")]
    #[schemars(range(min = 1, max = 2))]
    pub count: u8,
    /// Optional long-press duration in ms. Only valid with count=1.
    #[serde(default)]
    pub long_press_ms: Option<u32>,
    /// Optional TOCTOU expected foreground package guard.
    #[serde(default)]
    pub expected_package: Option<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SwipeParams {
    /// For raw coordinates copy layout_id from the latest image or tree if present. Required after a display resize.
    #[serde(default)]
    pub layout_id: Option<String>,
    /// Opt into a fresh compact change summary and reusable snapshot after this action.
    #[serde(default)]
    pub feedback: Option<Feedback>,
    /// Target Android display ID (default 0 = primary display; >0 = active managed VirtualDisplay).
    #[serde(default)]
    pub display_id: Option<u32>,
    pub x1: u32,
    pub y1: u32,
    pub x2: u32,
    pub y2: u32,
    /// Up to 32 intermediate touch points in pixel coordinates, in order. Keep
    /// one finger down for the whole path. Set at_ms on all points or on none.
    #[serde(default)]
    #[schemars(length(max = 32))]
    pub via: Vec<gesture::Waypoint>,
    /// Hold at (x1,y1) before moving, included in duration_ms.
    #[serde(default)]
    pub hold_ms: u32,
    /// Total duration in ms (default 300, 120..4500 for a path or a hold).
    #[serde(default = "default_300")]
    pub duration_ms: u32,
    /// Optional TOCTOU expected foreground package guard.
    #[serde(default)]
    pub expected_package: Option<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct InputTextParams {
    /// Opt into a fresh compact change summary and reusable snapshot after this action.
    #[serde(default)]
    pub feedback: Option<Feedback>,
    /// Exact combination of attributes. Must match one enabled visible element. Do not mix with eid or coordinates.
    #[serde(default)]
    pub selector: Option<Selector>,
    /// Target Android display ID (default 0, or automatically inherited from `snapshot_id` when using `eid`).
    #[serde(default)]
    pub display_id: Option<u32>,
    /// UTF-8 text for the verified editor via ACTION_SET_TEXT. No clipboard or keystroke fallback.
    pub text: String,
    /// Optional editable element ID to focus. Omit both eid and selector to use the focused editor.
    #[serde(default)]
    pub eid: Option<u32>,
    /// Optional snapshot ID for `eid`.
    #[serde(default)]
    pub snapshot_id: Option<String>,
    /// Replace existing text in the focused field instead of inserting at cursor (default false).
    #[serde(default)]
    pub clear_first: bool,
    /// Request the same editor’s IME action after writing (default false). Unsupported editors may keep the text without submitting.
    #[serde(default)]
    pub submit: bool,
    /// Optional TOCTOU expected foreground package guard.
    #[serde(default)]
    pub expected_package: Option<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct PressKeyParams {
    /// Opt into a fresh compact change summary and reusable snapshot after this action.
    #[serde(default)]
    pub feedback: Option<Feedback>,
    /// Refuse if the foreground application has changed.
    #[serde(default)]
    pub expected_package: Option<String>,
    /// Target Android display ID (default 0 = primary display; >0 = active managed VirtualDisplay).
    #[serde(default)]
    pub display_id: Option<u32>,
    /// Strictly allowlisted Android key.
    pub key: AndroidKey,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct LaunchAppParams {
    /// Target Android display ID (default 0 = primary display; >0 = active managed VirtualDisplay with foreground anti-steal guard).
    #[serde(default)]
    pub display_id: Option<u32>,
    /// Target Android package name (Layer 1 bank/sensitive packages are hard-blocked).
    pub package: String,
    /// Optional activity component name.
    #[serde(default)]
    pub activity: Option<String>,
}

/// A launch acknowledgement is not a rendered window. Require the same
/// gated foreground twice, even when Android already had the package open.
/// Never turn a late observation into a request to launch the app again.
async fn launch_status(state: &DaemonState, display_id: u32, package: &str) -> serde_json::Value {
    let check = async {
        loop {
            if display_id > 0 && state.check_vd_human_control(display_id).is_err() {
                return None;
            }
            if let Ok(context) = crate::ui_query::begin_capture(state, display_id).await
                && context.window.foreground_pkg == package
            {
                tokio::time::sleep(Duration::from_millis(120)).await;
                if context.recheck(state).await.is_ok()
                    && (display_id == 0 || state.check_vd_human_control(display_id).is_ok())
                {
                    return Some(
                        serde_json::json!({"ready":true,"source":"foreground","package":package,"layout_id":context.layout_id()}),
                    );
                }
            }
            tokio::time::sleep(Duration::from_millis(130)).await;
        }
    };
    tokio::time::timeout(VD_APP_READY_TIMEOUT,check).await.ok().flatten()
        .unwrap_or_else(||serde_json::json!({"ready":false,"next":"wait_for","condition":"foreground","package":package,"do_not_relaunch":true}))
}

fn input_error(error: anyhow::Error) -> McpError {
    McpError::invalid_request(error.to_string(), None)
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
    tool_router: ToolRouter<Self>,
}

impl ActMcpServer {
    pub fn new(state: DaemonState) -> Self {
        let mut tool_router = Self::tool_router();
        let ack_allowed = state.is_agent()
            && state.mode == phone_mcp_core::types::RuntimeMode::Root
            && state.agent_policy().is_ok_and(|p| {
                !p.shared_threads.is_empty()
                    && p.approval != phone_mcp_core::config::AgentApproval::ReadOnly
            });
        if !ack_allowed {
            tool_router.remove_route("ack_shared_messages");
        }
        if state.is_agent() {
            for tool in tool_router.list_all() {
                if !matches!(
                    tool.name.as_ref(),
                    "manage_virtual_display"
                        | "ack_shared_messages"
                        | "read_scroll_feed"
                        | "tap"
                        | "swipe"
                        | "press_key"
                        | "input_text"
                        | "launch_app"
                        | "batch"
                        | "handoff"
                ) {
                    tool_router.remove_route(&tool.name);
                }
            }
        }
        Self { state, tool_router }
    }

    fn commit_permit(ctx: &RequestContext<RoleServer>) -> Result<ActCommit, McpError> {
        ctx.extensions
            .get::<ActCommit>()
            .cloned()
            .ok_or_else(|| McpError::invalid_request("missing Act permit", None))
    }

    async fn run_gesture(
        &self,
        ctx: &RequestContext<RoleServer>,
        gesture: gesture::Gesture,
        intent: InputIntent,
        window: &gate::DeviceWindowState,
    ) -> Result<(), McpError> {
        let access = ctx
            .extensions
            .get::<ConnectionPermit>()
            .cloned()
            .ok_or_else(|| McpError::invalid_request("missing connection authorization", None))?;
        gesture
            .run(
                &self.state,
                intent,
                window,
                access,
                Self::commit_permit(ctx)?,
            )
            .await
    }

    fn check_access(&self, ctx: &RequestContext<RoleServer>) -> Result<(), McpError> {
        ctx.extensions
            .get::<ConnectionPermit>()
            .ok_or_else(|| McpError::invalid_request("missing connection authorization", None))?
            .check(&self.state)
            .map_err(|e| McpError::invalid_request(e.to_string(), None))
    }

    async fn confirm_risk(
        &self,
        ctx: &RequestContext<RoleServer>,
        action: Operation,
        prompt: String,
    ) -> Result<(), McpError> {
        let permit = ctx
            .extensions
            .get::<ConnectionPermit>()
            .ok_or_else(|| McpError::invalid_request("missing connection authorization", None))?;
        if permit.approval().uses_phone() {
            return permit
                .single(&self.state, action)
                .await
                .map_err(|e| McpError::invalid_request(e.to_string(), None));
        }
        Self::require_elicitation(ctx, prompt).await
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
            Err(e) => Err(map_elicitation_error(e)),
        }
    }
}

fn map_elicitation_error(err: ElicitationError) -> McpError {
    match err {
        ElicitationError::Service(ServiceError::Timeout { .. }) => McpError::invalid_request(
            "ELICITATION_TIMED_OUT: Touch ID confirmation timed out (user may not have noticed the Mac prompt — notify the user before retrying)",
            None,
        ),
        ElicitationError::Service(ServiceError::McpError(mcp_err)) => {
            if mcp_err.code == ErrorCode(RPC_ERR_ELICITATION_TIMED_OUT)
                || mcp_err.message.contains("ELICITATION_TIMED_OUT")
            {
                McpError::invalid_request(
                    "ELICITATION_TIMED_OUT: Touch ID confirmation timed out (user may not have noticed the Mac prompt — notify the user before retrying)",
                    None,
                )
            } else if mcp_err.code == ErrorCode(RPC_ERR_ELICITATION_UNAVAILABLE)
                || mcp_err.message.contains("ELICITATION_UNAVAILABLE")
            {
                McpError::invalid_request(
                    "ELICITATION_UNAVAILABLE: local biometric confirmation unavailable in current session (fail-closed)",
                    None,
                )
            } else {
                McpError::invalid_request(
                    format!("ELICITATION_FAILED (fail-closed): {mcp_err}"),
                    None,
                )
            }
        }
        ElicitationError::UserCancelled => McpError::invalid_request(
            "ELICITATION_CANCELLED: user explicitly cancelled high-risk action — do NOT retry without explicit user instruction",
            None,
        ),
        ElicitationError::UserDeclined => McpError::invalid_request(
            "ELICITATION_DECLINED: user declined or biometric verification failed",
            None,
        ),
        ElicitationError::NoContent => {
            McpError::invalid_request("ELICITATION_DECLINED: empty confirmation payload", None)
        }
        ElicitationError::CapabilityNotSupported => McpError::invalid_request(
            "ELICITATION_UNSUPPORTED: client does not support MCP Elicitation (fail-closed)",
            None,
        ),
        other => {
            McpError::invalid_request(format!("ELICITATION_FAILED (fail-closed): {other}"), None)
        }
    }
}

#[tool_router]
impl ActMcpServer {
    #[tool(
        name = "ack_shared_messages",
        description = "Confirm processing of exactly one pull_shared_messages batch. Only use after the requested work succeeds and the user wants subscription progress advanced. Changes only this subscription. On a stale or uncertain result check subscription status before continuing. Never retry a write automatically.",
        annotations(
            read_only_hint = false,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = false
        )
    )]
    async fn ack_shared_messages(
        &self,
        Parameters(p): Parameters<subscriptions::Ack>,
        ctx: RequestContext<RoleServer>,
    ) -> Result<CallToolResult, McpError> {
        self.check_access(&ctx)?;
        let client = ctx
            .extensions
            .get::<ConnectionPermit>()
            .and_then(ConnectionPermit::subscription_client)
            .ok_or_else(|| McpError::invalid_request("AGENT_REQUIRED", None))?;
        let request =
            subscriptions::Request::ack(&self.state.paths, client, Self::commit_permit(&ctx)?, p)
                .map_err(|_| McpError::invalid_request("AGENT_REQUIRED", None))?;
        let result = self.state.store.subscriptions(request).await.map_err(|_| {
            McpError::invalid_request(
                "ACK_UNAVAILABLE: check subscription status and access before continuing",
                None,
            )
        })?;
        self.check_access(&ctx)?;
        Ok(CallToolResult::success(vec![ContentBlock::text(
            result.to_string(),
        )]))
    }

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
        let permit = Self::commit_permit(&ctx)?;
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
            .consume_with_permit(
                ConsumeInboxRequest {
                    up_to_id: p.up_to_id,
                    ids: p.ids,
                    package: p.package,
                    conv_key: p.conv_key,
                    action: p.action,
                },
                permit,
            )
            .await
            .map_err(|e| McpError::invalid_params(e.to_string(), None))?;
        let _ = self.state.write_health_file().await;

        let json = serde_json::to_string_pretty(&resp)
            .map_err(|e| McpError::internal_error(e.to_string(), None))?;
        Ok(CallToolResult::success(vec![ContentBlock::text(json)]))
    }

    #[tool(
        name = "manage_capture_rules",
        description = "List, upsert, or delete Silent Capture notification whitelist rules. Hard-blocks Layer 1 sensitive packages; capture_and_dismiss requires mandatory MCP Elicitation (delete is a reversible L1 rule edit).",
        annotations(
            title = "Manage Silent Capture Rules",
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
        let permit = Self::commit_permit(&ctx)?;
        let changed = match p.op {
            ManageRuleOp::List => false,
            ManageRuleOp::Upsert => {
                let r = p.rule.ok_or_else(|| {
                    McpError::invalid_params("missing 'rule' for op=upsert", None)
                })?;
                // Check Layer 1 & self-package capture deny-list BEFORE prompting user
                if phone_mcp_core::safety::is_capture_denied_package(&r.package) {
                    return Err(McpError::invalid_request(
                        format!(
                            "BLOCKED_SENSITIVE_CONTEXT: package '{}' is in immutable capture deny-list",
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
                permit
                    .run(|| {
                        self.state.upsert_rule(CaptureRule {
                            id: r.id,
                            package: r.package,
                            title_regex: r.title_regex.filter(|s| !s.trim().is_empty()),
                            body_regex: r.body_regex.filter(|s| !s.trim().is_empty()),
                            action: r.action,
                            pseudonymize: r.pseudonymize,
                            enabled: r.enabled,
                        })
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
                let deleted = permit
                    .run(|| self.state.delete_rule(id))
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
        name = "manage_virtual_display",
        description = "Create (optionally launching `package` + waiting for app-ready in 1 call with fail-closed pre-create conflict checks), list/query, or destroy off-screen managed VirtualDisplays (up to 3 concurrent named VDs; per-VD 600s idle auto-reaper; pause closes all VDs; a lockscreen policy change retires old IDs and can reopen live apps, so list displays again; lockscreen disabled by default until enabled in 棱镜 -> 总览). Blocked when act_paused=true.",
        annotations(
            title = "Manage Off-Screen VirtualDisplays (Pool up to 3)",
            read_only_hint = false,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = false
        )
    )]
    async fn manage_virtual_display(
        &self,
        Parameters(p): Parameters<ManageVirtualDisplayParams>,
    ) -> Result<CallToolResult, McpError> {
        let ks = self.state.kill_switch();
        if ks.act_paused {
            return Err(McpError::invalid_request(
                "ACT_PAUSED_BY_USER: actuation is paused via kill-switch",
                None,
            ));
        }

        let mut launched = None;
        let (virtual_display, virtual_displays, changed) = match p.op {
            VirtualDisplayOp::Create => {
                let _launch = self.state.launch_lock.lock().await;
                let clean_pkg = p
                    .package
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty());
                let clean_activity = p
                    .activity
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty());
                if clean_activity.is_some() && clean_pkg.is_none() {
                    return Err(McpError::invalid_params(
                        "activity requires package to be specified for manage_virtual_display(op=create)",
                        None,
                    ));
                }

                // Fail-closed pre-create validation when `package` is requested (zero orphan VDs!)
                if let Some(pkg) = clean_pkg {
                    self.state
                        .check_app(pkg)
                        .map_err(|e| McpError::invalid_request(e.to_string(), None))?;
                    validate_launch_target(ks.act_paused, pkg, clean_activity)
                        .map_err(|e| McpError::invalid_request(e.to_string(), None))?;

                    let clean_name = sanitize_vd_name(p.name.as_deref());
                    let existing_same_name_id = self
                        .state
                        .active_vds()
                        .into_iter()
                        .find(|e| e.name == clean_name)
                        .map(|e| e.display_id);
                    if let Some(same_id) = existing_same_name_id {
                        self.state
                            .check_vd_human_control(same_id)
                            .map_err(|e| McpError::invalid_request(e.to_string(), None))?;
                    }
                    self.state
                        .check_tracked_vd_app_conflict(pkg, existing_same_name_id)
                        .map_err(|e| McpError::invalid_request(e.to_string(), None))?;
                    let other_vd_ids: Vec<u32> = self
                        .state
                        .all_vd_ids_for_conflict_check()
                        .into_iter()
                        .filter(|&id| Some(id) != existing_same_name_id)
                        .collect();
                    gate::probe_and_check_launch_conflicts(
                        pkg,
                        existing_same_name_id.unwrap_or(0),
                        &other_vd_ids,
                    )
                    .await
                    .map_err(|e| McpError::invalid_request(e.to_string(), None))?;
                }

                if gate::probe_keyguard_locked().await && !ks.allow_lockscreen_vd {
                    return Err(McpError::invalid_request(
                        gate::LOCKSCREEN_VD_DISABLED_MSG,
                        None,
                    ));
                }
                if !gate::probe_ce_unlocked().await {
                    return Err(McpError::invalid_request(
                        "BLOCKED_SENSITIVE_CONTEXT: device is pre-first-unlock (FBE CE locked)",
                        None,
                    ));
                }
                let (mut target, mut all, mut changed) = self
                    .state
                    .create_or_get_vd(p.name.as_deref(), p.width, p.height, p.dpi)
                    .await
                    .map_err(|e| {
                        let msg = e.to_string();
                        if msg.contains("MAX_VIRTUAL_DISPLAYS_REACHED")
                            || msg.contains("VD_HUMAN_LOCKED")
                            || msg.contains("HUMAN_ACTIVE_YIELD")
                        {
                            McpError::invalid_request(msg, None)
                        } else {
                            McpError::internal_error(msg, None)
                        }
                    })?;

                if let Some(pkg) = clean_pkg {
                    let display_id = target.display_id.ok_or_else(|| {
                        McpError::internal_error(
                            "VirtualDisplay created without valid display_id",
                            None,
                        )
                    })?;
                    let mut intent =
                        InputIntent::observe(&self.state, display_id).map_err(input_error)?;
                    let turn = intent.commit(&self.state).map_err(input_error)?;
                    let result = self
                        .state
                        .android
                        .launch_app(pkg, clean_activity, display_id)
                        .await;
                    drop(turn);
                    if let Err(e) = result {
                        if changed {
                            let _ = self
                                .state
                                .destroy_vd_by_id(
                                    Some(display_id),
                                    true,
                                    VdCloseReason::ExplicitDestroy,
                                )
                                .await;
                        }
                        return Err(McpError::internal_error(e.to_string(), None));
                    }
                    let ready = self
                        .state
                        .wait_for_vd_app_ready(display_id, pkg, VD_APP_READY_TIMEOUT)
                        .await;
                    let meta_changed = self.state.refresh_vd_app_metadata(display_id, pkg).await;
                    if !ready || meta_changed {
                        let _ = self.state.write_health_file().await;
                        self.state.notify_vd_state_changed().await;
                    }
                    let ids = self.state.active_vd_ids();
                    let fg_map = gate::probe_foreground_pkgs_for_displays(&ids).await;
                    all = self.state.virtual_displays_snapshot(&fg_map);
                    target = all
                        .iter()
                        .find(|v| v.display_id == Some(display_id))
                        .cloned()
                        .unwrap_or_else(|| self.state.inactive_vd_info());
                    changed = true;
                    launched = Some((display_id, pkg));
                }

                (target, all, changed)
            }
            VirtualDisplayOp::Status | VirtualDisplayOp::List => {
                let list = self.state.sync_vd_list().await;
                let first = list
                    .first()
                    .cloned()
                    .unwrap_or_else(|| self.state.inactive_vd_info());
                (first, list, false)
            }
            VirtualDisplayOp::Destroy => {
                if p.display_id == Some(0) {
                    return Err(McpError::invalid_params(
                        "INVALID_DISPLAY_ID: cannot destroy primary physical display 0",
                        None,
                    ));
                }
                if let Some(did) = p.display_id
                    && !self.state.is_active_vd(did)
                {
                    return Err(McpError::invalid_request(
                        self.state.format_inactive_vd_error(did),
                        None,
                    ));
                }
                let check_id = match p.display_id {
                    Some(id) if id > 0 => Some(id),
                    None => {
                        let active = self.state.active_vds();
                        if active.len() == 1 {
                            Some(active[0].display_id)
                        } else {
                            None
                        }
                    }
                    _ => None,
                };
                if let Some(did) = check_id {
                    self.state
                        .check_vd_human_control(did)
                        .map_err(|e| McpError::invalid_request(e.to_string(), None))?;
                }
                let (destroyed, remaining) = self
                    .state
                    .destroy_vd_by_id(p.display_id, true, VdCloseReason::ExplicitDestroy)
                    .await
                    .map_err(|e| McpError::invalid_params(e.to_string(), None))?;
                let first = remaining
                    .first()
                    .cloned()
                    .unwrap_or_else(|| self.state.inactive_vd_info());
                (first, remaining, destroyed)
            }
            VirtualDisplayOp::DestroyAll => {
                for vd in self.state.active_vds() {
                    self.state
                        .check_vd_human_control(vd.display_id)
                        .map_err(|e| McpError::invalid_request(e.to_string(), None))?;
                }
                let count = self
                    .state
                    .destroy_all_vds(true, VdCloseReason::ExplicitDestroy)
                    .await
                    .map_err(|e| McpError::internal_error(e.to_string(), None))?;
                (self.state.inactive_vd_info(), Vec::new(), count > 0)
            }
        };

        let resp = McpManageVirtualDisplayResponse {
            virtual_display,
            virtual_displays,
            changed,
        };
        let mut value = serde_json::to_value(resp)
            .map_err(|e| McpError::internal_error(e.to_string(), None))?;
        if let Some((display_id, pkg)) = launched {
            value["launch"] = launch_status(&self.state, display_id, pkg).await;
        }
        Ok(CallToolResult::success(vec![ContentBlock::text(format!(
            "{value:#}"
        ))]))
    }

    #[tool(
        name = "read_scroll_feed",
        description = "Scroll and read deduplicated text items across up to 8 pages (25s budget) on primary display 0 or the active managed VirtualDisplay with per-swipe Layer 2 sensitive-screen checks and MCP progress notifications.",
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
                display_id: p.display_id.unwrap_or(0),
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
        description = "Use count=2 for one double tap. Do not repeat an interrupted gesture. Tap a unique live selector, an element by (eid, snapshot_id) or raw (x, y) coordinates on primary display 0 or the active managed VirtualDisplay. Protected by kill-switch, per-display Layer 2 gate, TOCTOU foreground check, and mandatory MCP Elicitation on money/destructive/privilege keywords (any app), outbound send/post/comment buttons (messaging/social/commerce apps), or blind raw (x, y) taps without eid in sensitive messaging/commerce apps.",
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
        p.validate_gesture()?;
        if p.selector.is_some() && (p.eid.is_some() || p.snapshot_id.is_some())
            || (p.eid.is_some() || p.selector.is_some()) && (p.x.is_some() || p.y.is_some())
            || p.snapshot_id.is_some() && p.eid.is_none()
        {
            return Err(McpError::invalid_params(
                "AMBIGUOUS_TARGET: use selector, eid, or coordinates separately",
                None,
            ));
        }
        if let Some(did) = p.display_id
            && did > 0
            && !self.state.is_active_vd(did)
        {
            return Err(McpError::invalid_request(
                self.state.format_inactive_vd_error(did),
                None,
            ));
        }

        let (resolved_snap, display_id) = if p.eid.is_some() {
            let (snap, did) =
                resolve_snapshot_for_action(&self.state, p.snapshot_id.as_deref(), p.display_id)
                    .map_err(|e| McpError::invalid_params(e.to_string(), None))?;
            (Some(snap), did)
        } else {
            (None, p.display_id.unwrap_or(0))
        };

        let mut intent = InputIntent::observe(&self.state, display_id).map_err(input_error)?;
        if p.x.is_some() {
            intent
                .coordinates(p.layout_id.as_deref())
                .map_err(input_error)?;
        } else if p.layout_id.is_some() {
            return Err(McpError::invalid_params(
                "layout_id is only for x and y",
                None,
            ));
        }
        let win_state = preflight_act_on_display(
            &self.state,
            display_id,
            false,
            p.expected_package.as_deref(),
        )
        .await
        .map_err(|e| McpError::invalid_request(e.to_string(), None))?;

        let observation = ActionScreen::prepare(
            &self.state,
            display_id,
            &win_state.foreground_pkg,
            resolved_snap.as_ref().zip(p.eid),
            p.selector.as_ref(),
            p.feedback.as_ref(),
        )
        .await?;
        let resolved_el = observation.target.as_ref();
        let (rx, ry) = if let Some(el) = resolved_el {
            let (w, h) = resolve_display_dimensions(&self.state, display_id).await;
            let [x, y] = el.center;
            validate_raw_tap_bounds(display_id, x as u32, y as u32, w, h)?;
            (x as u32, y as u32)
        } else if let (Some(x), Some(y)) = (p.x, p.y) {
            let (disp_w, disp_h) = resolve_display_dimensions(&self.state, display_id).await;
            validate_raw_tap_bounds(display_id, x, y, disp_w, disp_h)?;
            (x, y)
        } else {
            return Err(McpError::invalid_params(
                "tap requires a selector, eid or both x and y",
                None,
            ));
        };

        if let Some(risk) = tap_requires_elicitation(resolved_el, &win_state.foreground_pkg) {
            let action = if p.count == 2 { "DOUBLE TAP" } else { "TAP" };
            let prompt = format!(
                "Confirm high-risk {action} on display {display_id} in '{}' at ({rx}, {ry}): {}",
                win_state.foreground_pkg, risk.reason
            );
            let operation = if p.count == 2 {
                Operation::DoubleTap {
                    package: win_state.foreground_pkg.clone(),
                    display_id,
                    x: rx,
                    y: ry,
                    keyword: risk.keyword,
                }
            } else {
                Operation::Tap {
                    package: win_state.foreground_pkg.clone(),
                    display_id,
                    x: rx,
                    y: ry,
                    keyword: risk.keyword,
                    long_press_ms: p.long_press_ms,
                }
            };
            self.confirm_risk(&ctx, operation, prompt).await?;
            intent.verify(&self.state).map_err(input_error)?;
            observation
                .recheck(&self.state, p.selector.as_ref())
                .await?;
            if resolved_snap
                .as_ref()
                .is_some_and(|s| self.state.snapshots.get(&s.snapshot_id).is_none())
            {
                return Err(McpError::invalid_request(
                    "SNAPSHOT_EXPIRED_OR_NOT_FOUND",
                    None,
                ));
            }
            // Re-verify per-display gate after waiting for user confirmation (prevents TOCTOU window switch!)
            preflight_act_on_display(
                &self.state,
                display_id,
                false,
                Some(&win_state.foreground_pkg),
            )
            .await
            .map_err(|e| McpError::invalid_request(e.to_string(), None))?;
        }

        self.check_access(&ctx)?;
        let action = if p.count == 2 {
            self.run_gesture(
                &ctx,
                gesture::Gesture::DoubleTap { x: rx, y: ry },
                intent,
                &win_state,
            )
            .await?;
            "double_tap"
        } else {
            let turn = intent.commit(&self.state).map_err(input_error)?;
            self.state
                .android
                .input_tap(turn, display_id, rx, ry, p.long_press_ms)
                .await
                .map_err(|e| McpError::internal_error(e.to_string(), None))?;
            if p.long_press_ms.is_some() {
                "long_press"
            } else {
                "tap"
            }
        };

        let resp = McpActExecResponse {
            executed: true,
            display_id,
            action: action.into(),
            foreground_pkg: win_state.foreground_pkg,
            resolved_xy: Some([rx as i32, ry as i32]),
            detail: resolved_el.map(|e| format!("eid={}", e.eid)),
        };
        observation
            .finish(&self.state, resp, p.feedback.as_ref())
            .await
    }

    #[tool(
        name = "swipe",
        description = "Swipe or drag on one display. For continuous scrubbing use via points in one call, not separate swipes. duration_ms includes hold_ms. Paths use exact endpoints and constant speed unless each waypoint has at_ms. On interruption inspect the result and do not replay.",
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
        ctx: RequestContext<RoleServer>,
    ) -> Result<CallToolResult, McpError> {
        let plan = p.plan()?;
        let display_id = p.display_id.unwrap_or(0);
        let mut intent = InputIntent::observe(&self.state, display_id).map_err(input_error)?;
        intent
            .coordinates(p.layout_id.as_deref())
            .map_err(input_error)?;
        let win_state = preflight_act_on_display(
            &self.state,
            display_id,
            false,
            p.expected_package.as_deref(),
        )
        .await
        .map_err(|e| McpError::invalid_request(e.to_string(), None))?;
        let observation = ActionScreen::prepare(
            &self.state,
            display_id,
            &win_state.foreground_pkg,
            None,
            None,
            p.feedback.as_ref(),
        )
        .await?;
        let (disp_w, disp_h) = resolve_display_dimensions(&self.state, display_id).await;
        p.check_bounds(display_id, disp_w, disp_h)?;
        let (end, detail) = if let Some(plan) = plan {
            // Explicit paths can begin with a long press, or end at their
            // origin. Apply the raw-coordinate gate once to the entire path.
            if tap_requires_elicitation(None, &win_state.foreground_pkg).is_some() {
                let op = Operation::Swipe {
                    package: win_state.foreground_pkg.clone(),
                    display_id,
                    duration_ms: p.duration_ms,
                    points: p.via.len() + 2,
                    hold_ms: p.hold_ms,
                };
                let prompt = format!(
                    "Confirm a continuous gesture in '{}' on display {display_id} ({} points, {} ms, starting hold {} ms)",
                    win_state.foreground_pkg,
                    p.via.len() + 2,
                    p.duration_ms,
                    p.hold_ms
                );
                self.confirm_risk(&ctx, op, prompt).await?;
                intent.verify(&self.state).map_err(input_error)?;
            }
            self.run_gesture(&ctx, gesture::Gesture::Swipe(plan), intent, &win_state)
                .await?;
            (
                [p.x2 as i32, p.y2 as i32],
                format!(
                    "continuous gesture, {} points, {} ms",
                    p.via.len() + 2,
                    p.duration_ms
                ),
            )
        } else {
            let (x1, y1, x2, y2, dur) =
                actuation::humanize_swipe(p.x1, p.y1, p.x2, p.y2, p.duration_ms, disp_w, disp_h);
            let turn = intent.commit(&self.state).map_err(input_error)?;
            self.state
                .android
                .input_swipe(turn, display_id, (x1, y1), (x2, y2), dur)
                .await
                .map_err(|e| McpError::internal_error(e.to_string(), None))?;
            (
                [x2 as i32, y2 as i32],
                format!("({x1},{y1})->({x2},{y2}) {dur}ms"),
            )
        };
        let resp = McpActExecResponse {
            executed: true,
            display_id,
            action: "swipe".into(),
            foreground_pkg: win_state.foreground_pkg,
            resolved_xy: Some(end),
            detail: Some(detail),
        };
        observation
            .finish(&self.state, resp, p.feedback.as_ref())
            .await
    }

    #[tool(
        name = "input_text",
        description = "Edit a verified, enabled, non-password field via ACTION_SET_TEXT. A unique live selector or eid uses ACTION_FOCUS. The active display, app and editor are checked again before writing and before optional submission. On NO_FOCUSED_EDITOR, only focus a verified field. If none is exposed, use handoff for manual input. On EDITOR_TREE_UNAVAILABLE stop tapping. If the error includes handoff arguments, use them to request manual input on the phone. Otherwise ask the user. High-risk targets and outbound submissions require confirmation.",
        annotations(
            title = "Input Text",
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
        validate_input_text_args(&p.text, p.clear_first)?;
        if p.selector.is_some() && p.eid.is_some() || p.snapshot_id.is_some() && p.eid.is_none() {
            return Err(McpError::invalid_params(
                "AMBIGUOUS_TARGET: use selector or eid separately",
                None,
            ));
        }
        if let Some(did) = p.display_id
            && did > 0
            && !self.state.is_active_vd(did)
        {
            return Err(McpError::invalid_request(
                self.state.format_inactive_vd_error(did),
                None,
            ));
        }
        let (resolved_snap, display_id) = if p.eid.is_some() {
            let (snap, did) =
                resolve_snapshot_for_action(&self.state, p.snapshot_id.as_deref(), p.display_id)
                    .map_err(|e| McpError::invalid_params(e.to_string(), None))?;
            (Some(snap), did)
        } else {
            (None, p.display_id.unwrap_or(0))
        };

        let mut intent = InputIntent::observe(&self.state, display_id).map_err(input_error)?;
        let win_state = preflight_act_on_display(
            &self.state,
            display_id,
            false,
            p.expected_package.as_deref(),
        )
        .await
        .map_err(|e| McpError::invalid_request(e.to_string(), None))?;

        let observation = ActionScreen::prepare(
            &self.state,
            display_id,
            &win_state.foreground_pkg,
            resolved_snap.as_ref().zip(p.eid),
            p.selector.as_ref(),
            p.feedback.as_ref(),
        )
        .await
        .or_else(|e| {
            ActionScreen::focused_edit_fallback(e, p.eid.is_some() || p.selector.is_some())
        })?;
        let focus_el = observation.target.as_ref();
        let risk = editor_risk(focus_el, p.submit, &win_state.foreground_pkg)?;
        if let Some(reason) = risk {
            let preview: String = p.text.chars().take(80).collect();
            let prompt = format!(
                "Confirm high-risk INPUT_TEXT on display {display_id} into '{}' (clear_first={}, submit={}): \"{}\" ({reason})",
                win_state.foreground_pkg, p.clear_first, p.submit, preview
            );
            self.confirm_risk(
                &ctx,
                Operation::Input {
                    package: win_state.foreground_pkg.clone(),
                    display_id,
                    submit: p.submit,
                    clear_first: p.clear_first,
                    characters: p.text.chars().count(),
                },
                prompt,
            )
            .await?;
            observation
                .recheck(&self.state, p.selector.as_ref())
                .await?;
        }

        let recheck = async || -> Result<(), McpError> {
            preflight_act_on_display(
                &self.state,
                display_id,
                false,
                Some(&win_state.foreground_pkg),
            )
            .await
            .map_err(|e| McpError::invalid_request(e.to_string(), None))?;
            self.check_access(&ctx)
        };
        recheck().await?;
        if resolved_snap
            .as_ref()
            .is_some_and(|s| self.state.snapshots.get(&s.snapshot_id).is_none())
        {
            return Err(McpError::invalid_request(
                "SNAPSHOT_EXPIRED_OR_NOT_FOUND",
                None,
            ));
        }
        let edit = |op: &str| {
            serde_json::json!({
                "cmd": "agent-edit", "op": op, "display_id": display_id, "package": win_state.foreground_pkg,
            })
        };
        let mut target = edit("focus");
        let resolved_xy = focus_el.map(|el| el.center);
        if let Some(el) = focus_el {
            for (key, value) in ["left", "top", "right", "bottom"]
                .into_iter()
                .zip(el.bounds)
            {
                target[key] = value.into();
            }
            target["res_id"] = el.res_id.clone().into();
        }
        let turn = intent.commit(&self.state).map_err(input_error)?;
        let focused = self
            .state
            .android
            .edit_focused_node(target)
            .await
            .map_err(map_input_text_error)?;
        drop(turn);
        let editor = focused["editor"]
            .as_str()
            .ok_or_else(|| McpError::invalid_request("NO_FOCUSED_EDITOR", None))?;
        if focus_el.is_some() {
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
        recheck().await?;
        let mut write = edit("write");
        write["editor"] = editor.into();
        write["text"] = p.text.into();
        write["clear_first"] = p.clear_first.into();
        write["submit"] = p.submit.into();
        let turn = intent.commit(&self.state).map_err(input_error)?;
        self.state
            .android
            .edit_focused_node(write)
            .await
            .map_err(map_input_text_error)?;

        drop(turn);
        if p.submit {
            tokio::time::sleep(Duration::from_millis(120)).await;
            // Text was already applied. Never advise replaying the edit if
            // focus changed or the editor did not accept its own IME action.
            let submit_failed = || {
                McpError::invalid_request(
                    "EDITOR_SUBMIT_FAILED: text already written, submission unconfirmed. Inspect before continuing. Do not replay input_text.",
                    None,
                )
            };
            recheck().await.map_err(|_| submit_failed())?;
            let _turn = intent.commit(&self.state).map_err(|_| submit_failed())?;
            let mut submit = edit("submit");
            submit["editor"] = editor.into();
            self.state
                .android
                .edit_focused_node(submit)
                .await
                .map_err(|_| submit_failed())?;
        }

        let resp = McpActExecResponse {
            executed: true,
            display_id,
            action: "input_text".into(),
            foreground_pkg: win_state.foreground_pkg,
            resolved_xy,
            detail: Some(format!(
                "method=action_set_text clear_first={} submit={}",
                p.clear_first, p.submit
            )),
        };
        observation
            .finish(&self.state, resp, p.feedback.as_ref())
            .await
    }

    #[tool(
        name = "press_key",
        description = "Send an allowlisted Android navigation/hardware key event (back, home, recents, enter, delete, volume_up, volume_down, wake) on primary display 0 or the active managed VirtualDisplay.",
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
        let display_id = p.display_id.unwrap_or(0);
        if self.state.is_agent()
            && !matches!(
                p.key,
                AndroidKey::Back | AndroidKey::Enter | AndroidKey::Delete
            )
        {
            return Err(McpError::invalid_request("PHONE_OWNER_REQUIRED", None));
        }
        let allow_screen_off = p.key == AndroidKey::Wake && display_id == 0;
        let mut intent = InputIntent::observe(&self.state, display_id).map_err(input_error)?;
        let win_state = preflight_act_on_display(
            &self.state,
            display_id,
            allow_screen_off,
            p.expected_package.as_deref(),
        )
        .await
        .map_err(|e| McpError::invalid_request(e.to_string(), None))?;
        let observation = ActionScreen::prepare(
            &self.state,
            display_id,
            &win_state.foreground_pkg,
            None,
            None,
            p.feedback.as_ref(),
        )
        .await?;

        let turn = intent.commit(&self.state).map_err(input_error)?;
        #[cfg(test)]
        let recorded = self
            .state
            .test_vd_input_log
            .lock()
            .as_mut()
            .is_some_and(|log| {
                log.push((display_id, format!("key:{}", p.key.keycode())));
                true
            });
        #[cfg(not(test))]
        let recorded = false;
        if recorded {
            drop(turn);
        } else {
            self.state
                .android
                .input_keyevent(turn, display_id, p.key.keycode())
                .await
                .map_err(|e| McpError::internal_error(e.to_string(), None))?;
        }

        let resp = McpActExecResponse {
            executed: true,
            display_id,
            action: "press_key".into(),
            foreground_pkg: win_state.foreground_pkg,
            resolved_xy: None,
            detail: Some(format!("key={:?} keycode={}", p.key, p.key.keycode())),
        };
        observation
            .finish(&self.state, resp, p.feedback.as_ref())
            .await
    }

    #[tool(
        name = "launch_app",
        description = "Launch a non-sensitive Android application by package name (and optional activity) on primary display 0 or the active managed VirtualDisplay. Hard-blocks Layer 1 financial/bank/password/Magisk packages and enforces foreground anti-steal guard when targeting VirtualDisplay.",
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
        let _launch = self.state.launch_lock.lock().await;
        let display_id = p.display_id.unwrap_or(0);
        self.state
            .check_app(p.package.trim())
            .map_err(|e| McpError::invalid_request(e.to_string(), None))?;
        validate_launch_target(
            self.state.kill_switch().act_paused,
            &p.package,
            p.activity.as_deref(),
        )
        .map_err(|e| McpError::invalid_request(e.to_string(), None))?;

        let mut intent = InputIntent::observe(&self.state, display_id).map_err(input_error)?;
        preflight_act_on_display(&self.state, display_id, false, None)
            .await
            .map_err(|e| McpError::invalid_request(e.to_string(), None))?;

        if display_id > 0 {
            self.state
                .check_tracked_vd_app_conflict(&p.package, Some(display_id))
                .map_err(|e| McpError::invalid_request(e.to_string(), None))?;
            let other_vd_ids: Vec<u32> = self
                .state
                .all_vd_ids_for_conflict_check()
                .into_iter()
                .filter(|&id| id != display_id)
                .collect();
            gate::probe_and_check_launch_conflicts(&p.package, display_id, &other_vd_ids)
                .await
                .map_err(|e| McpError::invalid_request(e.to_string(), None))?;
        }

        let prev_fg = if display_id > 0 {
            self.state
                .active_vd(display_id)
                .and_then(|vd| vd.foreground_pkg)
        } else {
            None
        };
        let turn = intent.commit(&self.state).map_err(input_error)?;
        let launched = self
            .state
            .android
            .launch_app(&p.package, p.activity.as_deref(), display_id)
            .await
            .map_err(|e| McpError::internal_error(e.to_string(), None))?;

        drop(turn);
        if display_id > 0 {
            let pkg_trimmed = p.package.trim();
            let ready = self
                .state
                .wait_for_vd_app_ready(display_id, pkg_trimmed, VD_APP_READY_TIMEOUT)
                .await;
            let meta_changed = self
                .state
                .refresh_vd_app_metadata(display_id, pkg_trimmed)
                .await;
            if !ready || meta_changed || prev_fg.as_deref() == Some(pkg_trimmed) {
                let _ = self.state.write_health_file().await;
                self.state.notify_vd_state_changed().await;
            }
        }

        drop(_launch);
        let status = launch_status(&self.state, display_id, p.package.trim()).await;
        let resp = McpActExecResponse {
            executed: true,
            display_id,
            action: "launch_app".into(),
            foreground_pkg: if status["ready"] == true {
                p.package.trim().to_owned()
            } else {
                String::new()
            },
            resolved_xy: None,
            detail: Some(format!("launched={launched}")),
        };
        let mut value = serde_json::to_value(resp)
            .map_err(|e| McpError::internal_error(e.to_string(), None))?;
        value["launch"] = status;
        Ok(CallToolResult::success(vec![ContentBlock::text(format!(
            "{value:#}"
        ))]))
    }

    #[tool(
        name = "batch",
        description = "Run 1–8 ordered tap, swipe, input_text or press_key steps on one managed display in one expected package. All normal approvals apply. Stops at the first failure. No rollback or automatic retry. Inspect completed and stopped_at (1-based) before continuing. Verify uncertain results on screen.",
        annotations(
            title = "Run Display Actions",
            read_only_hint = false,
            destructive_hint = true,
            idempotent_hint = false,
            open_world_hint = false
        )
    )]
    async fn batch(
        &self,
        Parameters(p): Parameters<flow::BatchParams>,
        ctx: RequestContext<RoleServer>,
    ) -> Result<CallToolResult, McpError> {
        flow::batch(self, p, &ctx).await
    }

    #[tool(
        name = "handoff",
        description = "On a live display request_help once for manual_input, login or verification on a paired root phone. Follow with op=wait on that display. Keep calling wait while help_requested or owner_assisting, even on wait_timed_out. Do not ask the user to message you to resume. Status returns immediately. Only cancel a pending request with cancel_help and its request_id. After last_help=returned read the screen again and check what was completed. Stop on decline, expiry or cancellation. For on_phone wait for the owner to leave the app before explicit reopen with display_id and closed_at_ms. Never repeat an uncertain action.",
        annotations(
            title = "Ask the Phone Owner for Help or Reopen a Display",
            read_only_hint = false,
            destructive_hint = false,
            idempotent_hint = false,
            open_world_hint = false
        )
    )]
    async fn handoff(
        &self,
        Parameters(p): Parameters<flow::HandoffParams>,
        ctx: RequestContext<RoleServer>,
    ) -> Result<CallToolResult, McpError> {
        flow::handoff(self, p, &ctx).await
    }
}

#[path = "mcp_gesture.rs"]
mod gesture;

#[path = "mcp_flow.rs"]
mod flow;
pub(crate) use flow::observation_error;

#[tool_handler(router = self.tool_router)]
impl ServerHandler for ActMcpServer {
    async fn call_tool(
        &self,
        request: rmcp::model::CallToolRequestParams,
        mut context: RequestContext<RoleServer>,
    ) -> Result<rmcp::model::CallToolResponse, McpError> {
        let parts = context
            .extensions
            .get::<http::request::Parts>()
            .ok_or_else(|| McpError::invalid_request("missing connection", None))?;
        let access = parts
            .extensions
            .get::<ConnectionPermit>()
            .cloned()
            .ok_or_else(|| McpError::invalid_request("missing connection authorization", None))?;
        let connection = access.stop.clone();
        let session = parts.headers.get("mcp-session-id").cloned();
        if !self
            .tool_router
            .list_all()
            .iter()
            .any(|tool| tool.name == request.name)
        {
            return Err(McpError::invalid_request("unknown tool", None));
        }
        let permit = self
            .state
            .act_commit(connection.clone())
            .map_err(|e| McpError::invalid_request(e.to_string(), None))?;
        // Carry the original policy generation through elicitation and the SQLite queue.
        context.extensions.insert(permit.clone());
        context.extensions.insert(access.clone());
        let display_tool = matches!(
            request.name.as_ref(),
            "tap"
                | "input_text"
                | "press_key"
                | "swipe"
                | "batch"
                | "handoff"
                | "manage_virtual_display"
                | "launch_app"
                | "read_scroll_feed"
        );
        let multi_stage = matches!(request.name.as_ref(), "input_text" | "swipe")
            || (request.name == "tap"
                && request
                    .arguments
                    .as_ref()
                    .and_then(|v| v.get("count"))
                    .and_then(|n| n.as_u64())
                    == Some(2));
        let progress = (request.name == "batch").then(flow::Progress::default);
        if let Some(cursor) = &progress {
            context.extensions.insert(cursor.clone());
        }
        let cancelled = context.ct.clone();
        let target = request
            .arguments
            .as_ref()
            .and_then(|args| args.get("display_id"))
            .and_then(|v| v.as_u64())
            .and_then(|id| u32::try_from(id).ok())
            .filter(|id| *id > 0);
        tokio::select! {
            biased;
            _ = connection.cancelled() => Err(McpError::invalid_request("CLIENT_DISCONNECTED", None)),
            _ = permit.policy_changed() => match progress.and_then(|p| p.paused()) {
                Some(result) => Ok(result.into()),
                None => Err(McpError::invalid_request(
                    "ACT_PAUSED_BY_USER: policy changed during operation", None,
                )),
            },
            _ = cancelled.cancelled() => Err(McpError::invalid_request("OPERATION_CANCELLED", None)),
            result = async {
                // Capture the intended instance before the initial session prompt as well.
                let asking_help = request.name == "handoff" && request.arguments.as_ref().and_then(|a|a.get("op")).and_then(|v|v.as_str()) == Some("request_help");
                let before = if asking_help || matches!(request.name.as_ref(), "tap" | "swipe" | "input_text" | "press_key" | "batch" | "launch_app" | "read_scroll_feed") {
                    if let Some(id) = target {
                        let _layout = self.state.read_layout(id).await;
                        Some(InputIntent::observe(&self.state, id).map_err(input_error)?)
                    } else { None }
                } else { None };
                access.authorize_tool(&self.state, session.as_ref().map(|h|h.as_bytes()), &request.name)
                    .await.map_err(|e|McpError::invalid_request(e.to_string(),None))?;
                if let Some(intent) = before { intent.verify(&self.state).map_err(input_error)?; }
                let feedback = request.arguments.as_ref().is_some_and(|args| args.contains_key("feedback"));
                let call=rmcp::handler::server::tool::ToolCallContext::new(self,request,context);
                let result = self.tool_router.call(call).await?;
                if feedback {
                    access.check(&self.state).map_err(|_|McpError::invalid_request(
                        "AGENT_AUTHORIZATION_CHANGED: action may have executed, verify before continuing", None
                    ))?;
                }
                Ok(result)
            } => result,
        }.map_err(|error| if display_tool { flow::with_recovery(error,multi_stage,target.filter(|_|self.state.supports_help())) } else { error })
    }

    #[allow(deprecated)]
    fn get_info(&self) -> McpServerConfig {
        if self.state.is_agent() {
            return McpServerConfig::new(ServerCapabilities::builder().enable_tools().enable_logging().build())
                .with_instructions("For chat summaries use the Readonly shared conversation tools. If unavailable, explain that the owner must share conversations in Prism Manager. Do not create displays, open apps or search local files as a fallback. For explicit screen tasks create your own display. Check launch.ready before acting and use wait_for if false. Pass display_id and the latest layout_id for coordinates when present. Use feedback for compact changes. For owner help request_help once. While help_requested or owner_assisting, stop input and use handoff op=wait until the owner finishes. After return, read the display again and check what was already completed. Follow error.data.next. Never repeat uncertain writes or automatically resend a denied or expired request. Phone-wide actions are reserved for the owner.");
        }
        McpServerConfig::new(
            ServerCapabilities::builder()
                .enable_tools()
                .enable_logging()
                .build(),
        )
        .with_instructions(
            "phone-mcpd gated actuation endpoint (/mcp/act). Enforces ML-DSA-87 channel-bound request signatures, kill-switch, per-display Layer 1/2 sensitive-app blocking, managed VirtualDisplay lifecycle, foreground anti-steal guard, TOCTOU guards, and fail-closed MCP Elicitation for high-risk actions.",
        )
    }

    async fn on_initialized(&self, context: NotificationContext<RoleServer>) {
        let peer = context.peer.clone();
        let peer_id = self.state.register_act_mcp_peer(peer.clone());
        tracing::debug!(
            peer_id,
            "/mcp/act peer initialized and registered for phone_mcp.vd_state SSE"
        );
        if !self.state.active_vds().is_empty() {
            let state = self.state.clone();
            tokio::spawn(async move {
                let (entries, fg_map) = state.collect_vd_state_snapshot().await;
                if !entries.is_empty() {
                    let displays: Vec<VirtualDisplayInfo> = entries
                        .iter()
                        .map(|e| state.entry_to_vd_info(e, fg_map.get(&e.display_id).cloned()))
                        .collect();
                    let act_paused = state.kill_switch().act_paused;
                    state.push_vd_state_to_single_act_peer(peer_id, peer, displays, act_paused);
                }
            });
        }
    }
}

fn single_tap() -> u8 {
    1
}

impl TapParams {
    fn validate_gesture(&self) -> Result<(), McpError> {
        match self.count {
            1 => validate_long_press_ms(self.long_press_ms),
            2 if self.long_press_ms.is_none() => Ok(()),
            2 => Err(McpError::invalid_params(
                "Double tap cannot include long_press_ms",
                None,
            )),
            _ => Err(McpError::invalid_params("tap count must be 1 or 2", None)),
        }
    }
}

fn validate_long_press_ms(long_press_ms: Option<u32>) -> Result<(), McpError> {
    if let Some(ms) = long_press_ms
        && !(50..=10_000).contains(&ms)
    {
        return Err(McpError::invalid_params(
            "long_press_ms must be between 50 and 10000 ms",
            None,
        ));
    }
    Ok(())
}

fn validate_raw_tap_bounds(
    display_id: u32,
    x: u32,
    y: u32,
    disp_w: u32,
    disp_h: u32,
) -> Result<(), McpError> {
    if x >= disp_w || y >= disp_h {
        return Err(McpError::invalid_params(
            format!(
                "tap coordinates ({x}, {y}) out of bounds for display {display_id} ({disp_w}x{disp_h})"
            ),
            None,
        ));
    }
    Ok(())
}

fn editor_risk(
    target: Option<&phone_mcp_core::types::UiElement>,
    submit: bool,
    package: &str,
) -> Result<Option<String>, McpError> {
    if target.is_some_and(|el| !el.editable || !el.enabled) {
        return Err(McpError::invalid_params("TARGET_NOT_EDITABLE", None));
    }
    Ok(
        input_text_requires_elicitation(submit, package).or_else(|| {
            target
                .and_then(|el| tap_requires_elicitation(Some(el), package).map(|risk| risk.reason))
        }),
    )
}

fn validate_input_text_args(text: &str, clear_first: bool) -> Result<(), McpError> {
    if text.is_empty() && !clear_first {
        return Err(McpError::invalid_params(
            "input_text requires non-empty UTF-8 text unless clear_first=true",
            None,
        ));
    }
    if text.encode_utf16().count() > 4_096 {
        return Err(McpError::invalid_params(
            "input_text exceeds maximum length of 4096 UTF-16 code units",
            None,
        ));
    }
    Ok(())
}

fn map_input_text_error(e: anyhow::Error) -> McpError {
    let msg = e.to_string();
    if msg == "EDITOR_TREE_UNAVAILABLE" {
        return McpError::invalid_request(
            "EDITOR_TREE_UNAVAILABLE: Android exposed no usable editor tree for this window. No text written. Stop tapping and ask the user to enter text on the phone.",
            None,
        );
    }
    if msg.contains("DEVICE_LOCKED")
        || msg.contains("LOCKSCREEN_VD_DISABLED")
        || msg.contains("ORIGINAL_CLIPBOARD_")
        || msg.contains("EDITOR")
        || msg.contains("BLOCKED_SENSITIVE_CONTEXT")
    {
        McpError::invalid_request(msg, None)
    } else {
        McpError::internal_error(msg, None)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unavailable_editor_tree_stops_without_retrying_or_suggesting_a_tap() {
        let error = map_input_text_error(anyhow::anyhow!("EDITOR_TREE_UNAVAILABLE"));
        assert!(error.message.contains("No text written"));
        let shell = flow::with_recovery(error.clone(), true, None);
        assert!(shell.data.unwrap().get("handoff").is_none());
        let error = flow::with_recovery(error, true, Some(7));
        let data = error.data.unwrap();
        assert_eq!(
            data["handoff"],
            serde_json::json!({"op":"request_help","display_id":7,"reason":"manual_input"})
        );
        assert_eq!(data["reason"], "EDITOR_TREE_UNAVAILABLE");
        assert_eq!(data["uncertain"], false);
        assert_eq!(data["auto_retry"], false);
        assert_eq!(data["next"], "ask_user_to_enter_text");
    }

    #[test]
    fn input_rejects_buttons_disabled_editors_and_checks_risk() {
        let mut el: phone_mcp_core::types::UiElement = serde_json::from_value(serde_json::json!({
            "eid": 1, "class_short": "View", "bounds": [1, 1, 5, 5], "center": [3, 3],
            "clickable": true, "scrollable": false, "editable": false,
            "enabled": true, "text": "支付"
        }))
        .unwrap();
        assert!(editor_risk(Some(&el), false, "test.app").is_err());
        el.editable = true;
        el.enabled = false;
        assert!(editor_risk(Some(&el), false, "test.app").is_err());
        el.enabled = true;
        assert!(editor_risk(Some(&el), false, "test.app").unwrap().is_some());
        el.text = None;
        assert!(editor_risk(Some(&el), false, "test.app").unwrap().is_none());
    }

    #[test]
    fn input_text_params_and_error_mapping_preserve_lockscreen_contracts() {
        let legacy: InputTextParams =
            serde_json::from_str(r#"{"text":"你好","submit":true}"#).unwrap();
        assert!(!legacy.clear_first);
        assert!(legacy.submit);

        let with_clear: InputTextParams =
            serde_json::from_str(r#"{"display_id":7,"text":"hello","clear_first":true}"#).unwrap();
        assert_eq!(with_clear.display_id, Some(7));
        assert!(with_clear.clear_first);
        assert!(!with_clear.submit);

        // Contract alignment with ShellHelper (#223): empty text allowed ONLY when clear_first=true; cap 4096 chars
        assert!(validate_input_text_args("", false).is_err());
        assert!(validate_input_text_args("", true).is_ok());
        assert!(validate_input_text_args(&"中".repeat(4_096), false).is_ok());
        assert!(validate_input_text_args(&"中".repeat(4_097), false).is_err());

        let locked_err = map_input_text_error(anyhow::anyhow!("DEVICE_LOCKED_CLIPBOARD_PROTECTED"));
        assert_eq!(locked_err.code, rmcp::model::ErrorCode::INVALID_REQUEST);
        assert!(
            locked_err
                .message
                .contains("DEVICE_LOCKED_CLIPBOARD_PROTECTED")
        );

        let io_err = map_input_text_error(anyhow::anyhow!("ShellHelper EOF"));
        assert_eq!(io_err.code, rmcp::model::ErrorCode::INTERNAL_ERROR);
    }

    #[test]
    fn tap_validates_long_press_ms_and_raw_xy_bounds() {
        // long_press_ms bounds: 50..=10_000
        assert!(validate_long_press_ms(None).is_ok());
        assert!(validate_long_press_ms(Some(50)).is_ok());
        assert!(validate_long_press_ms(Some(500)).is_ok());
        assert!(validate_long_press_ms(Some(10_000)).is_ok());

        for bad in [0, 49, 10_001, 60_000] {
            let err = validate_long_press_ms(Some(bad)).unwrap_err();
            assert_eq!(err.code, rmcp::model::ErrorCode::INVALID_PARAMS);
            assert!(
                err.message.contains("between 50 and 10000"),
                "got: {}",
                err.message
            );
        }

        // Raw (x, y) bounds check against display dimensions
        assert!(validate_raw_tap_bounds(0, 0, 0, 1080, 2340).is_ok());
        assert!(validate_raw_tap_bounds(0, 1079, 2339, 1080, 2340).is_ok());
        assert!(validate_raw_tap_bounds(7, 991, 1747, 992, 1748).is_ok());

        for (x, y) in [(1080, 100), (100, 2340), (1080, 2340), (9999, 9999)] {
            let err = validate_raw_tap_bounds(0, x, y, 1080, 2340).unwrap_err();
            assert_eq!(err.code, rmcp::model::ErrorCode::INVALID_PARAMS);
            assert!(
                err.message.contains("out of bounds"),
                "got: {}",
                err.message
            );
        }
    }

    #[test]
    fn maps_elicitation_timeout_unavailable_cancel_and_decline_causes() {
        // Wire -32001 from proxy -> ELICITATION_TIMED_OUT
        let wire_timeout = map_elicitation_error(ElicitationError::Service(
            ServiceError::McpError(McpError::new(
                ErrorCode(RPC_ERR_ELICITATION_TIMED_OUT),
                "ELICITATION_TIMED_OUT: Touch ID confirmation prompt timed out after 55s",
                None,
            )),
        ));
        assert_eq!(wire_timeout.code, ErrorCode::INVALID_REQUEST);
        assert!(
            wire_timeout.message.starts_with("ELICITATION_TIMED_OUT:")
                && wire_timeout
                    .message
                    .contains("notify the user before retrying"),
            "got: {}",
            wire_timeout.message
        );

        // rmcp's own 60s server timeout -> ELICITATION_TIMED_OUT
        let server_timeout =
            map_elicitation_error(ElicitationError::Service(ServiceError::Timeout {
                timeout: ELICITATION_TIMEOUT,
            }));
        assert!(
            server_timeout.message.starts_with("ELICITATION_TIMED_OUT:")
                && server_timeout
                    .message
                    .contains("notify the user before retrying"),
            "got: {}",
            server_timeout.message
        );

        // Wire -32002 from proxy -> ELICITATION_UNAVAILABLE
        let wire_unavail = map_elicitation_error(ElicitationError::Service(
            ServiceError::McpError(McpError::new(
                ErrorCode(RPC_ERR_ELICITATION_UNAVAILABLE),
                "ELICITATION_UNAVAILABLE: macOS LocalAuthentication unavailable",
                None,
            )),
        ));
        assert!(
            wire_unavail.message.starts_with("ELICITATION_UNAVAILABLE:")
                && wire_unavail.message.contains("fail-closed"),
            "got: {}",
            wire_unavail.message
        );

        // UserCancelled -> ELICITATION_CANCELLED with do-not-retry guidance
        let cancelled = map_elicitation_error(ElicitationError::UserCancelled);
        assert!(
            cancelled.message.starts_with("ELICITATION_CANCELLED:")
                && cancelled.message.contains("do NOT retry"),
            "got: {}",
            cancelled.message
        );

        // UserDeclined -> ELICITATION_DECLINED
        let declined = map_elicitation_error(ElicitationError::UserDeclined);
        assert!(
            declined.message.starts_with("ELICITATION_DECLINED:")
                && declined.message.contains("biometric verification failed"),
            "got: {}",
            declined.message
        );

        // CapabilityNotSupported -> ELICITATION_UNSUPPORTED
        let unsup = map_elicitation_error(ElicitationError::CapabilityNotSupported);
        assert!(
            unsup.message.starts_with("ELICITATION_UNSUPPORTED:"),
            "got: {}",
            unsup.message
        );

        // Unknown service error -> ELICITATION_FAILED (fail-closed)
        let other = map_elicitation_error(ElicitationError::Service(ServiceError::TransportClosed));
        assert!(
            other
                .message
                .starts_with("ELICITATION_FAILED (fail-closed):"),
            "got: {}",
            other.message
        );
    }
}
