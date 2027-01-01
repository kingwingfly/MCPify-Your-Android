use crate::mcp_access::Setting;
use crate::state::approval::{ConnectionPermit, Operation, Target};
use phone_mcp_core::permissions::Action as Cap;
use std::time::Duration;

use phone_mcp_core::types::{
    AndroidKey, McpActExecResponse, McpManageVirtualDisplayResponse, ScrollDirection,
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
use crate::storage::shared::subscriptions;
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

/// Optional observation after the requested app reaches a stable foreground.
#[derive(Debug, Clone, Copy, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Observe {
    /// Only a pruned UI tree, with no image.
    Tree,
    /// A pruned UI tree and, only if sparse, a JPEG up to 720px on the long edge.
    TreeOrImage,
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct RequestAppAccessParams {
    /// Exact Android package for the user-requested task.
    package: String,
    /// Include launch (includes screen observation). Request only the actions needed.
    #[schemars(length(min = 1, max = 7))]
    actions: Vec<Cap>,
    /// Short plain-language purpose shown to the phone owner. No message text or secrets.
    #[schemars(length(min = 1, max = 120))]
    reason: String,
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
    /// For create with package or temporary app status with package and display_id. Use tree_or_image to inspect.
    pub(crate) observe: Option<Observe>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct ReadScrollFeedParams {
    /// ID of your own virtual display.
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
    /// ID of your own virtual display. May be inherited from the snapshot.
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
    /// ID of your own virtual display.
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
    /// ID of your own virtual display. May be inherited from the snapshot.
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
    /// ID of your own virtual display.
    #[serde(default)]
    pub display_id: Option<u32>,
    /// Strictly allowlisted Android key.
    pub key: AndroidKey,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct LaunchAppParams {
    /// ID of your own virtual display.
    #[serde(default)]
    pub display_id: Option<u32>,
    /// Target Android package name (Layer 1 bank/sensitive packages are hard-blocked).
    pub package: String,
    /// Optional activity component name.
    #[serde(default)]
    pub activity: Option<String>,
    /// Use tree_or_image for the first screen in this reply. Omit to skip reading.
    pub(crate) observe: Option<Observe>,
}

/// A launch acknowledgement is not a rendered window. Require the same
/// gated foreground twice, even when Android already had the package open.
/// Never turn a late observation into a request to launch the app again.
async fn ready_window(
    state: &DaemonState,
    display_id: u32,
    package: &str,
) -> Option<crate::ui_query::CaptureContext> {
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
                    return Some(context);
                }
            }
            tokio::time::sleep(Duration::from_millis(130)).await;
        }
    };
    tokio::time::timeout(VD_APP_READY_TIMEOUT, check)
        .await
        .ok()
        .flatten()
}

struct Launch {
    status: serde_json::Value,
    screen: Option<serde_json::Value>,
    image: Option<ContentBlock>,
}

impl Launch {
    // Suggest help only on an initial, unfiltered observation. A sparse
    // post-handback frame can already show the completed task or a draft.
    fn initial(mut self, state: &DaemonState, result: serde_json::Value) -> CallToolResult {
        if self.image.is_some()
            && let Some(screen) = self.screen.as_mut()
            && matches!(
                screen["tree_status"].as_str(),
                Some("empty" | "unavailable")
            )
            && let Some(id) = screen["display_id"]
                .as_u64()
                .and_then(|id| u32::try_from(id).ok())
            && let Some(pkg) = screen["foreground_pkg"].as_str()
            && !state.temporary_app(pkg)
            && let Ok(arguments) = state.input_help(
                id,
                Some(pkg),
                crate::state::assistance::Reason::MainScreenInput,
            )
        {
            screen["if_text_input_needed"] =
                serde_json::json!({"tool":"handoff", "arguments":arguments});
        }
        self.finish(result, |v| {
            CallToolResult::success(vec![ContentBlock::text(v.to_string())])
        })
    }

    fn finish(
        self,
        mut result: serde_json::Value,
        reply: impl FnOnce(serde_json::Value) -> CallToolResult,
    ) -> CallToolResult {
        result["launch"] = self.status;
        if let Some(screen) = self.screen {
            result["screen"] = screen;
        }
        let mut reply = reply(result);
        reply.content.extend(self.image);
        reply
    }
}

// Observing is optional and occurs after the launch locks are released.
// A late or blocked read must not turn an executed launch into a retry.
async fn launch_status(
    state: &DaemonState,
    ctx: &RequestContext<RoleServer>,
    display_id: u32,
    package: &str,
    observe: Option<Observe>,
) -> Result<Launch, McpError> {
    use serde_json::json;
    let window = ready_window(state, display_id, package).await;
    let mut reply = Launch {
        status: match &window {
            Some(c) => {
                json!({"ready":true,"source":"foreground","package":package,"layout_id":c.layout_id()})
            }
            None => {
                json!({"ready":false,"next":"wait_for","condition":"foreground","package":package,"do_not_relaunch":true})
            }
        },
        screen: None,
        image: None,
    };
    if window.is_none() && state.temporary_app(package) {
        reply.status["next"] = "manage_virtual_display".into();
        reply.status["arguments"] = serde_json::json!({"op":"status","package":package,"display_id":display_id,"observe":"tree_or_image"});
    }
    if let (Some(mode), Some(capture)) = (observe, window) {
        let permit = ctx
            .extensions
            .get::<ConnectionPermit>()
            .ok_or_else(|| McpError::invalid_request("MISSING_CONNECTION", None))?;
        permit.check(state).map_err(input_error)?;
        let read = crate::mcp_readonly::observe_tree(
            state,
            &capture,
            crate::screen_tree::PruneOptions::default(),
            matches!(mode, Observe::TreeOrImage),
            720,
        )
        .await;
        permit.check(state).map_err(input_error)?;
        if let Ok(screen) = read
            && state.check_vd_human_control(display_id).is_ok()
            && let Ok((value, image)) = screen.publish(state, &capture)
        {
            reply.screen = Some(value);
            reply.image = image;
        } else {
            reply.status["observation_unavailable"] = true.into();
            reply.status["do_not_relaunch"] = true.into();
        }
    }
    Ok(reply)
}

fn input_error(error: anyhow::Error) -> McpError {
    McpError::invalid_request(error.to_string(), None)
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
        let policy = state.identity_policy().ok();
        let control =
            state.is_identity_scoped() && policy.as_ref().is_some_and(|p| p.can_control());
        let ask = state.is_identity_scoped()
            && policy
                .as_ref()
                .is_some_and(|p| p.can_request_app(state.has_manager()));
        let ack_allowed = state.is_identity_scoped()
            && state.has_manager()
            && policy.as_ref().is_some_and(|p| p.can_ack());
        if !ack_allowed {
            tool_router.remove_route("ack_shared_messages");
            tool_router.remove_route("claim_shared_messages");
        }
        for tool in tool_router.list_all() {
            let can = |action| {
                ask || policy
                    .as_ref()
                    .is_some_and(|p| p.may_use(state.has_manager(), action))
            };
            let enabled = match tool.name.as_ref() {
                "request_app_access" => ask,
                "handoff" => control,
                "tap" => can(Cap::Tap),
                "swipe" | "read_scroll_feed" => can(Cap::Swipe),
                "press_key" => can(Cap::Key),
                "input_text" => can(Cap::Text),
                "launch_app" => can(Cap::Launch),
                "batch" => [Cap::Tap, Cap::Swipe, Cap::Key, Cap::Text]
                    .into_iter()
                    .any(can),
                _ => true,
            };
            if !enabled
                || !matches!(
                    tool.name.as_ref(),
                    "ack_shared_messages" | "claim_shared_messages" | "request_app_access"
                ) && !((control || ask)
                    && matches!(
                        tool.name.as_ref(),
                        "manage_virtual_display"
                            | "read_scroll_feed"
                            | "tap"
                            | "swipe"
                            | "press_key"
                            | "input_text"
                            | "launch_app"
                            | "batch"
                            | "handoff"
                    ))
            {
                tool_router.remove_route(&tool.name);
            }
        }
        Self { state, tool_router }
    }

    fn consumer(ctx: &RequestContext<RoleServer>) -> Result<subscriptions::Consumer, McpError> {
        let transport = ctx
            .extensions
            .get::<ConnectionPermit>()
            .and_then(ConnectionPermit::subscription_transport)
            .ok_or_else(|| McpError::invalid_request("AGENT_REQUIRED", None))?;
        let session = ctx
            .extensions
            .get::<http::request::Parts>()
            .and_then(|p| p.headers.get("mcp-session-id"))
            .map(|v| v.as_bytes())
            .filter(|s| !s.is_empty())
            .ok_or_else(|| McpError::invalid_request("MISSING_MCP_SESSION", None))?;
        Ok(subscriptions::Consumer::new(transport, session))
    }

    fn commit_permit(ctx: &RequestContext<RoleServer>) -> Result<ActCommit, McpError> {
        ctx.extensions
            .get::<ActCommit>()
            .cloned()
            .ok_or_else(|| McpError::invalid_request("missing Act permit", None))
    }

    async fn authorize(
        &self,
        ctx: &RequestContext<RoleServer>,
        tool: &str,
        target: Target<'_>,
        sensitive: bool,
    ) -> Result<bool, McpError> {
        let access = ctx
            .extensions
            .get::<ConnectionPermit>()
            .ok_or_else(|| McpError::invalid_request("AGENT_REQUIRED", None))?;
        let commit = Self::commit_permit(ctx)?;
        let explain = |e: anyhow::Error| {
            if matches!(
                e.to_string().as_str(),
                "ACTION_NOT_ALLOWED" | "ACK_NOT_ALLOWED"
            ) && let Some(client) = access.subscription_client()
            {
                let pkg = match target {
                    Target::App(pkg, ..)
                    | Target::Drag(pkg)
                    | Target::Help(pkg)
                    | Target::UnidentifiedTap(pkg, ..) => Some(pkg),
                    _ => None,
                };
                if pkg.is_some_and(|pkg| self.state.temporary_app(pkg)) {
                    return McpError::invalid_request(
                        "ACTION_NOT_ALLOWED: outside the temporary grant. Stop without requesting additional actions.",
                        Some(
                            serde_json::json!({"reason":"ACTION_NOT_ALLOWED","next":"stop","auto_retry":false,"uncertain":false}),
                        ),
                    );
                }
                return Setting::denied(&client.policy, self.state.has_manager(), target)
                    .error(&self.state, pkg);
            }
            input_error(e)
        };
        // An operation-specific prompt replaces the ordinary session prompt.
        // It neither grants a session nor overrides a forbidden capability.
        if sensitive {
            access.rule(&self.state, target).map_err(explain)?;
            self.check_access(ctx)?;
            return Ok(true);
        }
        let session = ctx
            .extensions
            .get::<http::request::Parts>()
            .and_then(|p| p.headers.get("mcp-session-id"))
            .map(|h| h.as_bytes());
        access
            .authorize(&self.state, session, &commit, tool, target)
            .await
            .map_err(explain)
    }

    fn dispatch_check(&self, ctx: &RequestContext<RoleServer>) -> Result<(), McpError> {
        Self::commit_permit(ctx)?
            .run(|| Ok(()))
            .map_err(input_error)?;
        self.check_access(ctx)
    }

    fn check_launch_app(&self, pkg: &str) -> Result<(), McpError> {
        self.state.check_app(pkg).map_err(|error| {
            // A held app can also fail this check. Never suggest changing its scope.
            if !phone_mcp_core::safety::is_capture_denied_package(pkg)
                && self.state.identity_policy().is_ok_and(|p| !p.allows(pkg))
            {
                if phone_mcp_core::permissions::valid_package(pkg) && self.state.identity_policy()
                    .is_ok_and(|p| p.can_request_app(self.state.has_manager())) {
                    return McpError::invalid_request("APP_NOT_ALLOWED: use request_app_access for temporary access to this app",
                        Some(serde_json::json!({"next":"request_app_access","package":pkg,"auto_retry":false})));
                }
                Setting::Apps.error(&self.state, None)
            } else {
                input_error(error)
            }
        })
    }

    fn require_switch(&self, ctx: &RequestContext<RoleServer>, old: &str) -> Result<(), McpError> {
        let p = self.state.identity_policy().map_err(input_error)?;
        self.check_access(ctx)?;
        if p.permissions.is_some()
            && p.rules(self.state.has_manager(), old).launch
                != phone_mcp_core::permissions::Rule::Auto
        {
            return Err(McpError::invalid_request(
                "APP_SWITCH_REQUIRES_NEW_DISPLAY",
                None,
            ));
        }
        Ok(())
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
        if permit.approval(&self.state).uses_phone() {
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
            "ELICITATION_TIMED_OUT: MCP confirmation timed out; notify the user before retrying",
            None,
        ),
        ElicitationError::Service(ServiceError::McpError(mcp_err)) => {
            if mcp_err.code == ErrorCode(RPC_ERR_ELICITATION_TIMED_OUT)
                || mcp_err.message.contains("ELICITATION_TIMED_OUT")
            {
                McpError::invalid_request(
                    "ELICITATION_TIMED_OUT: MCP confirmation timed out; notify the user before retrying",
                    None,
                )
            } else if mcp_err.code == ErrorCode(RPC_ERR_ELICITATION_UNAVAILABLE)
                || mcp_err.message.contains("ELICITATION_UNAVAILABLE")
            {
                McpError::invalid_request(
                    "ELICITATION_UNAVAILABLE: MCP client confirmation unavailable in current session (fail-closed)",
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
        ElicitationError::UserDeclined => {
            McpError::invalid_request("ELICITATION_DECLINED: MCP client declined", None)
        }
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
        name = "claim_shared_messages",
        description = "To advance progress, start with ONLY subscription (the binding_id). Omit other fields. On choose_conversation add conversation_ids. On claimed copy pull_arguments verbatim as the Readonly pull_shared_messages arguments. After a successful summary use its ack_arguments on this Act session. On busy or failure stop. Never substitute history. For renew, status or release supply action, subscription and lease only. Never retry ambiguous writes.",
        annotations(
            read_only_hint = false,
            destructive_hint = false,
            idempotent_hint = false,
            open_world_hint = false
        )
    )]
    async fn claim_shared_messages(
        &self,
        Parameters(mut p): Parameters<subscriptions::Claim>,
        ctx: RequestContext<RoleServer>,
    ) -> Result<CallToolResult, McpError> {
        self.check_access(&ctx)?;
        let client = ctx
            .extensions
            .get::<ConnectionPermit>()
            .and_then(ConnectionPermit::subscription_client)
            .ok_or_else(|| McpError::invalid_request("AGENT_REQUIRED", None))?;
        let owner = Self::consumer(&ctx)?;
        let explain = |e: anyhow::Error| match e.to_string().as_str() {
            "ACK_NOT_ALLOWED" => Setting::Binding.error(&self.state, None),
            "EARLIER_ACCESS_REQUIRED" => McpError::invalid_request(
                "EARLIER_ACCESS_REQUIRED: earlier work requires an authorized member or an owner skip",
                None,
            ),
            "LEASE_UNAVAILABLE" => McpError::invalid_request("LEASE_UNAVAILABLE", None),
            "SUBSCRIPTION_CHANGED" => McpError::invalid_request(
                "SUBSCRIPTION_CHANGED: review progress before trying again",
                None,
            ),
            _ => McpError::invalid_request(
                "CLAIM_UNAVAILABLE: check membership and batch selection",
                None,
            ),
        };
        if p.needs_review() {
            let query = subscriptions::Request::claim(
                &self.state.paths,
                client,
                owner.clone(),
                Self::commit_permit(&ctx)?,
                p.clone(),
            )
            .map_err(input_error)?;
            let resolved = self
                .state
                .store
                .subscriptions(query)
                .await
                .map_err(explain)?;
            self.check_access(&ctx)?;
            if let Some(reply) = p.prepare(resolved).map_err(input_error)? {
                return Ok(CallToolResult::success(vec![ContentBlock::text(
                    reply.to_string(),
                )]));
            }
            self.authorize(
                &ctx,
                "claim_shared_messages",
                Target::Progress(&p.subscription),
                false,
            )
            .await?;
        }
        let req = subscriptions::Request::claim(
            &self.state.paths,
            client,
            owner,
            Self::commit_permit(&ctx)?,
            p,
        )
        .map_err(input_error)?;
        let result = self.state.store.subscriptions(req).await.map_err(explain)?;
        self.check_access(&ctx)?;
        Ok(CallToolResult::success(vec![ContentBlock::text(
            result.to_string(),
        )]))
    }

    #[tool(
        name = "ack_shared_messages",
        description = "After successful processing only, copy the entire top-level ack_arguments object from the leased pull verbatim as this tool's arguments, without a wrapper. Keep the original Act session. Never combine single and multi-chat fields. Advances progress for all members. On failure report unconfirmed progress. Never repeat an uncertain write.",
        annotations(
            read_only_hint = false,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = false
        )
    )]
    async fn ack_shared_messages(
        &self,
        Parameters(mut p): Parameters<subscriptions::Ack>,
        ctx: RequestContext<RoleServer>,
    ) -> Result<CallToolResult, McpError> {
        self.check_access(&ctx)?;
        let client = ctx
            .extensions
            .get::<ConnectionPermit>()
            .and_then(ConnectionPermit::subscription_client)
            .ok_or_else(|| McpError::invalid_request("AGENT_REQUIRED", None))?;
        // Resolve aliases once in the storage actor. An intervening rename
        // or replacement must never redirect a pending decision.
        let query = subscriptions::Request::resolve_ack(&self.state.paths, client, p.subscription)
            .map_err(input_error)?;
        let resolved = self.state.store.subscriptions(query).await.map_err(|e| {
            if e.to_string() == "ACK_NOT_ALLOWED" {
                Setting::Binding.error(&self.state, None)
            } else {
                McpError::invalid_request("ACK_UNAVAILABLE", None)
            }
        })?;
        p.subscription = resolved["binding_id"]
            .as_str()
            .ok_or_else(|| McpError::invalid_request("ACK_UNAVAILABLE", None))?
            .to_owned();
        // Only the original, still-live claim can authorize this exact commit.
        let request = subscriptions::Request::ack(
            &self.state.paths,
            client,
            Self::consumer(&ctx)?,
            Self::commit_permit(&ctx)?,
            p,
        )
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
        name = "request_app_access",
        description = "Ask the phone owner once for an unlisted app needed for an explicit screen task. Include launch and minimum actions. Never request listed, protected or denied apps. This does not launch. Check approved actions before proceeding. Grant works only in this Act session. Stop on refusal or timeout.",
        annotations(
            title = "Request temporary app access",
            read_only_hint = false,
            destructive_hint = false,
            idempotent_hint = false,
            open_world_hint = false
        )
    )]
    async fn request_app_access(
        &self,
        Parameters(p): Parameters<RequestAppAccessParams>,
        ctx: RequestContext<RoleServer>,
    ) -> Result<CallToolResult, McpError> {
        let access = ctx
            .extensions
            .get::<ConnectionPermit>()
            .ok_or_else(|| McpError::invalid_request("AGENT_REQUIRED", None))?;
        let session = ctx
            .extensions
            .get::<http::request::Parts>()
            .and_then(|p| p.headers.get("mcp-session-id"))
            .map(|v| v.as_bytes());
        let approved = access
            .request_app(
                &self.state,
                session,
                &Self::commit_permit(&ctx)?,
                p.package,
                p.actions,
                p.reason,
            )
            .await
            .map_err(input_error)?;
        Ok(CallToolResult::success(vec![ContentBlock::text(
            approved.to_string(),
        )]))
    }

    #[tool(
        name = "manage_virtual_display",
        description = "For screen tasks start with op=create, package and observe=tree_or_image to launch and inspect in ONE call. Use the returned screen and attached image before requesting another read. Omit observe to launch only. Check launch.ready, never repeat an uncertain launch. For temporary app access, read again with op=status, package, display_id and observe=tree_or_image in this Act session. List or destroy only your displays. Limit 3, idle timeout 600s. Pause or lock policy changes may retire IDs.",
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
        ctx: RequestContext<RoleServer>,
    ) -> Result<CallToolResult, McpError> {
        if p.op == VirtualDisplayOp::Status && p.observe.is_some() {
            let package = p
                .package
                .as_deref()
                .filter(|pkg| self.state.temporary_app(pkg))
                .ok_or_else(|| McpError::invalid_request("TEMPORARY_APP_ACCESS_REQUIRED", None))?;
            let id = p
                .display_id
                .filter(|id| *id > 0 && self.state.is_active_vd(*id))
                .ok_or_else(|| McpError::invalid_params("DISPLAY_ID_REQUIRED", None))?;
            self.state.check_app(package).map_err(input_error)?;
            let launch = launch_status(&self.state, &ctx, id, package, p.observe).await?;
            return Ok(launch.initial(
                &self.state,
                serde_json::json!({"display_id":id,"changed":false}),
            ));
        }
        if p.observe.is_some()
            && (p.op != VirtualDisplayOp::Create
                || p.package.as_deref().is_none_or(|p| p.trim().is_empty()))
        {
            return Err(McpError::invalid_params(
                "observe requires create with package",
                None,
            ));
        }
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

                let target = match clean_pkg {
                    Some(pkg) => {
                        validate_launch_target(ks.act_paused, pkg, clean_activity)
                            .map_err(input_error)?;
                        self.check_launch_app(pkg)?;
                        Target::App(pkg, Cap::Launch, false)
                    }
                    None if self
                        .state
                        .identity_policy()
                        .map_err(input_error)?
                        .permissions
                        .is_some() =>
                    {
                        return Err(McpError::invalid_params("PACKAGE_REQUIRED", None));
                    }
                    None => Target::Pool,
                };
                let existing = || {
                    self.state
                        .active_vds()
                        .into_iter()
                        .find(|v| v.name == sanitize_vd_name(p.name.as_deref()))
                };
                let before = existing();
                let change = before
                    .as_ref()
                    .map(|vd| vd.prepare_change())
                    .transpose()
                    .map_err(input_error)?;
                self.authorize(&ctx, "create", target, false).await?;
                let _launch = self.state.launch_lock.lock().await;
                match (before.as_ref(), existing()) {
                    (None, None) => (),
                    (Some(old), Some(now)) => {
                        now.check_viewer_target(old).map_err(input_error)?;
                        if now.foreground_pkg.as_deref() != clean_pkg
                            && let Some(old) = now.foreground_pkg.as_deref()
                        {
                            self.require_switch(&ctx, old)?;
                        }
                    }
                    _ => return Err(McpError::invalid_request("DISPLAY_CHANGED", None)),
                }

                // Fail-closed pre-create validation when `package` is requested (zero orphan VDs!)
                if let Some(pkg) = clean_pkg {
                    self.check_launch_app(pkg)?;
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
                self.dispatch_check(&ctx)?;
                let (mut target, mut all, mut changed) = self
                    .state
                    .create_authorized(
                        p.name.as_deref(),
                        p.width,
                        p.height,
                        p.dpi,
                        Some((&Self::commit_permit(&ctx)?, change)),
                    )
                    .await
                    .map_err(|e| {
                        let msg = e.to_string();
                        if msg.contains("MAX_VIRTUAL_DISPLAYS_REACHED")
                            || msg.contains("VD_HUMAN_LOCKED")
                            || msg.contains("HUMAN_ACTIVE_YIELD")
                            || msg == "DISPLAY_CHANGED"
                            || msg == "INPUT_BUSY"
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
                    self.dispatch_check(&ctx)?;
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
                    if !changed || crate::android::TOP_INSET_PACKAGES.contains(&pkg) {
                        let _ = self.state.sync_task_top(display_id).await;
                    }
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
                self.authorize(&ctx, "manage_virtual_display", Target::Pool, false)
                    .await?;
                let list = self.state.sync_vd_list().await;
                let first = list
                    .first()
                    .cloned()
                    .unwrap_or_else(|| self.state.inactive_vd_info());
                (first, list, false)
            }
            VirtualDisplayOp::Destroy | VirtualDisplayOp::DestroyAll => {
                let mut targets = self.state.active_vds();
                if p.op == VirtualDisplayOp::Destroy {
                    if let Some(id) = p.display_id {
                        targets.retain(|vd| vd.display_id == id && id > 0);
                        if targets.is_empty() {
                            return Err(McpError::invalid_request(
                                self.state.format_inactive_vd_error(id),
                                None,
                            ));
                        }
                    } else if targets.len() > 1 {
                        return Err(McpError::invalid_params(
                            "MULTIPLE_VIRTUAL_DISPLAYS_ACTIVE",
                            None,
                        ));
                    }
                }
                let scoped = self
                    .state
                    .identity_policy()
                    .map_err(input_error)?
                    .permissions
                    .is_some();
                // Freeze the set before prompting. Never destroy a replacement
                // or a display that was created while the owner was deciding.
                let changes = targets
                    .iter()
                    .map(|vd| vd.prepare_change())
                    .collect::<anyhow::Result<Vec<_>>>()
                    .map_err(input_error)?;
                for vd in &targets {
                    self.state
                        .check_vd_human_control(vd.display_id)
                        .map_err(input_error)?;
                    let app = match vd.foreground_pkg.as_deref() {
                        Some(pkg) => Target::App(pkg, Cap::Destroy, false),
                        None if !scoped => Target::Pool,
                        None => return Err(McpError::invalid_request("APP_NOT_ALLOWED", None)),
                    };
                    self.authorize(&ctx, "destroy", app, false).await?;
                }
                let mut remaining = Vec::new();
                for change in changes {
                    self.dispatch_check(&ctx)?;
                    (_, remaining) = self
                        .state
                        .destroy_authorized(
                            change,
                            VdCloseReason::ExplicitDestroy,
                            &Self::commit_permit(&ctx)?,
                        )
                        .await
                        .map_err(input_error)?;
                }
                let first = remaining
                    .first()
                    .cloned()
                    .unwrap_or_else(|| self.state.inactive_vd_info());
                (first, remaining, !targets.is_empty())
            }
        };

        let resp = McpManageVirtualDisplayResponse {
            virtual_display,
            virtual_displays,
            changed,
        };
        let value = serde_json::to_value(resp)
            .map_err(|e| McpError::internal_error(e.to_string(), None))?;
        if let Some((display_id, pkg)) = launched {
            let launch = launch_status(&self.state, &ctx, display_id, pkg, p.observe).await?;
            return Ok(launch.initial(&self.state, value));
        }
        Ok(CallToolResult::success(vec![ContentBlock::text(format!(
            "{value:#}"
        ))]))
    }

    #[tool(
        name = "read_scroll_feed",
        description = "Scroll and read deduplicated text items across up to 8 pages (25s budget) on your own virtual display with per-swipe Layer 2 sensitive-screen checks and MCP progress notifications.",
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

        let id = p.display_id.unwrap_or(0);
        let intent = InputIntent::observe(&self.state, id).map_err(input_error)?;
        let w = preflight_act_on_display(&self.state, id, p.expected_package.as_deref())
            .await
            .map_err(input_error)?;
        self.authorize(
            &ctx,
            "read_scroll_feed",
            Target::App(&w.foreground_pkg, Cap::Swipe, false),
            false,
        )
        .await?;
        intent.verify(&self.state).map_err(input_error)?;
        let resp = run_read_scroll_feed(
            &self.state,
            ScrollFeedParamsInternal {
                display_id: p.display_id.unwrap_or(0),
                max_pages: p.max_pages,
                direction: p.direction,
                settle_ms: p.settle_ms,
                stop_on_duplicate_ratio: p.stop_on_duplicate_ratio,
                expected_package: Some(w.foreground_pkg),
            },
            Self::commit_permit(&ctx)?,
            ctx.extensions
                .get::<ConnectionPermit>()
                .cloned()
                .ok_or_else(|| McpError::invalid_request("AGENT_REQUIRED", None))?,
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
        description = "Tap a unique selector, (eid,snapshot_id) or a clear visual target using original display pixels and layout_id. Divide image coordinates by scale. Use feedback with condition=appeared, selector and wait_ms=1200 to verify a new control. When tapping an input, include feedback={condition:editor,wait_ms:700}. Only focused confirms an editable field. For tree_unavailable stop tapping. If typing is needed call handoff once with feedback.handoff when present. For visual results use feedback={image:true}. Use count=2 for a double tap. Sensitive actions require approval. Never repeat an uncertain tap.",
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
        let win_state =
            preflight_act_on_display(&self.state, display_id, p.expected_package.as_deref())
                .await
                .map_err(|e| McpError::invalid_request(e.to_string(), None))?;

        let pkg = win_state.foreground_pkg.as_str();
        let protected = p.x.zip(p.y).filter(|_| {
            self.state.has_manager() && actuation::SENSITIVE_RAW_TAP_PACKAGES.contains(&pkg)
        });
        let mut observation = if let Some((x, y)) = protected {
            ActionScreen::coordinate(&self.state, &win_state, x, y, p.feedback.as_ref()).await?
        } else {
            ActionScreen::prepare(
                &self.state,
                display_id,
                pkg,
                resolved_snap.as_ref().zip(p.eid),
                p.selector.as_ref(),
                p.feedback.as_ref(),
            )
            .await?
        };
        let resolved_el = observation.target.as_ref();
        let (rx, ry) = if let (Some(x), Some(y)) = (p.x, p.y) {
            let (disp_w, disp_h) = resolve_display_dimensions(&self.state, display_id).await;
            validate_raw_tap_bounds(display_id, x, y, disp_w, disp_h)?;
            (x, y)
        } else if let Some(el) = resolved_el {
            let (w, h) = resolve_display_dimensions(&self.state, display_id).await;
            let [x, y] = el.center;
            validate_raw_tap_bounds(display_id, x as u32, y as u32, w, h)?;
            (x as u32, y as u32)
        } else {
            return Err(McpError::invalid_params(
                "tap requires a selector, eid or both x and y",
                None,
            ));
        };

        let mut risk = tap_requires_elicitation(resolved_el, pkg);
        let simple = p.count == 1 && p.long_press_ms.is_none();
        let target = if protected.is_some() && resolved_el.is_none() {
            let before = intent
                .target()
                .ok_or_else(|| McpError::invalid_request("INVALID_DISPLAY_ID", None))?;
            let target = Target::UnidentifiedTap(pkg, display_id, before);
            // Only an explicit, protected-app policy may authorize an
            // unlabelled single tap. Never reuse an ordinary app grant.
            if simple
                && ctx
                    .extensions
                    .get::<ConnectionPermit>()
                    .is_some_and(|access| {
                        use phone_mcp_core::permissions::Rule;
                        matches!(
                            access.rule(&self.state, target),
                            Ok(Rule::Auto | Rule::Session)
                        )
                    })
            {
                risk = None;
            }
            target
        } else {
            if protected.is_some() && !simple && risk.is_none() {
                risk = tap_requires_elicitation(None, pkg);
            }
            Target::App(pkg, Cap::Tap, risk.as_ref().is_some_and(|r| r.outbound))
        };
        intent.verify(&self.state).map_err(input_error)?;
        // The request owns its extensions, including each step of a batch.
        // Never install tap details on the long-lived connection or a grant.
        let mut ctx = ctx;
        if self.state.has_manager()
            && let Some(permit) = ctx.extensions.get_mut::<ConnectionPermit>()
        {
            permit.describe_tap(&intent, &win_state, [rx, ry], target, risk.is_some());
        }
        let waited = self.authorize(&ctx, "tap", target, risk.is_some()).await?;
        if let Some(risk) = risk {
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
        }
        if waited {
            intent.verify(&self.state).map_err(input_error)?;
            if let Some((x, y)) = protected {
                let fresh =
                    ActionScreen::coordinate(&self.state, &win_state, x, y, p.feedback.as_ref())
                        .await?;
                if !observation.same_point(&fresh) {
                    return Err(McpError::invalid_request("TOCTOU_SNAPSHOT_STALE", None));
                }
                observation = fresh;
            } else {
                observation
                    .recheck(&self.state, p.selector.as_ref())
                    .await?;
            }
            if resolved_snap
                .as_ref()
                .is_some_and(|s| self.state.snapshots.get(&s.snapshot_id).is_none())
            {
                return Err(McpError::invalid_request(
                    "SNAPSHOT_EXPIRED_OR_NOT_FOUND",
                    None,
                ));
            }
        }
        if waited || protected.is_some() {
            let current = preflight_act_on_display(&self.state, display_id, Some(pkg))
                .await
                .map_err(|e| McpError::invalid_request(e.to_string(), None))?;
            if protected.is_some() {
                crate::ui_action::verify_tap_window(&win_state, &current)?;
            }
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
            self.dispatch_check(&ctx)?;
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
            detail: observation
                .target
                .as_ref()
                .map(|e| format!("eid={}", e.eid)),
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
        let win_state =
            preflight_act_on_display(&self.state, display_id, p.expected_package.as_deref())
                .await
                .map_err(|e| McpError::invalid_request(e.to_string(), None))?;
        let mut observation = ActionScreen::prepare(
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
        let dpi = self.state.active_vd(display_id).map_or(160, |v| v.dpi);
        let tap_like = p.may_tap(dpi);
        let sensitive = (plan.is_some() || tap_like)
            && tap_requires_elicitation(None, &win_state.foreground_pkg).is_some();
        let waited = self
            .authorize(
                &ctx,
                "swipe",
                if tap_like {
                    Target::Drag(&win_state.foreground_pkg)
                } else {
                    Target::App(&win_state.foreground_pkg, Cap::Swipe, false)
                },
                sensitive,
            )
            .await?;
        if sensitive {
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
        }
        if waited {
            intent.verify(&self.state).map_err(input_error)?;
            observation.recheck(&self.state, None).await?;
            preflight_act_on_display(&self.state, display_id, Some(&win_state.foreground_pkg))
                .await
                .map_err(input_error)?;
        }
        let (end, detail) = if let Some(plan) = plan {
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
            self.dispatch_check(&ctx)?;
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
        description = "Edit a verified, enabled, non-password field via ACTION_SET_TEXT. Use focused from tap feedback directly. If you already tapped without feedback, use Readonly wait_for condition=editor with package. A unique live selector or eid uses ACTION_FOCUS. The active display, app and editor are checked again before writing and before optional submission. On NO_FOCUSED_EDITOR, only focus a verified field. If none is exposed, use handoff for manual input. On EDITOR_TREE_UNAVAILABLE stop tapping. Use the returned handoff arguments once to request private main-screen input when available. Otherwise ask the user. High-risk targets and outbound submissions require confirmation.",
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
        let win_state =
            preflight_act_on_display(&self.state, display_id, p.expected_package.as_deref())
                .await
                .map_err(|e| McpError::invalid_request(e.to_string(), None))?;

        let mut observation = ActionScreen::prepare(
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
        let waited = self
            .authorize(
                &ctx,
                "input_text",
                Target::App(&win_state.foreground_pkg, Cap::Text, p.submit),
                risk.is_some(),
            )
            .await?;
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
        }
        if waited {
            observation
                .recheck(&self.state, p.selector.as_ref())
                .await?;
        }

        let recheck = async || -> Result<(), McpError> {
            preflight_act_on_display(&self.state, display_id, Some(&win_state.foreground_pkg))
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
        let focus_el = observation.target.as_ref();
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
        self.dispatch_check(&ctx)?;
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
        self.dispatch_check(&ctx)?;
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
            self.dispatch_check(&ctx).map_err(|_| submit_failed())?;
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
        description = "Send back, enter or delete on your own virtual display.",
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
        ctx: RequestContext<RoleServer>,
    ) -> Result<CallToolResult, McpError> {
        let display_id = p.display_id.unwrap_or(0);
        let mut intent = InputIntent::observe(&self.state, display_id).map_err(input_error)?;
        let win_state =
            preflight_act_on_display(&self.state, display_id, p.expected_package.as_deref())
                .await
                .map_err(|e| McpError::invalid_request(e.to_string(), None))?;
        if p.key == AndroidKey::Enter
            && input_text_requires_elicitation(true, &win_state.foreground_pkg).is_some()
        {
            return Err(McpError::invalid_request(
                "Use input_text with submit=true for an approved submission",
                None,
            ));
        }
        if self
            .authorize(
                &ctx,
                "press_key",
                Target::App(
                    &win_state.foreground_pkg,
                    Cap::Key,
                    p.key == AndroidKey::Enter,
                ),
                false,
            )
            .await?
        {
            preflight_act_on_display(&self.state, display_id, Some(&win_state.foreground_pkg))
                .await
                .map_err(input_error)?;
        }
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
        self.dispatch_check(&ctx)?;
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
        description = "Launch by package on your existing virtual display. Set observe=tree_or_image to inspect the result in this call. Cannot take an app in use on the phone.",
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
        ctx: RequestContext<RoleServer>,
    ) -> Result<CallToolResult, McpError> {
        let display_id = p.display_id.unwrap_or(0);
        self.check_launch_app(p.package.trim())?;
        validate_launch_target(
            self.state.kill_switch().act_paused,
            &p.package,
            p.activity.as_deref(),
        )
        .map_err(|e| McpError::invalid_request(e.to_string(), None))?;

        let mut intent = InputIntent::observe(&self.state, display_id).map_err(input_error)?;
        let current = preflight_act_on_display(&self.state, display_id, None)
            .await
            .map_err(input_error)?;
        if current.foreground_pkg != p.package.trim() {
            self.require_switch(&ctx, &current.foreground_pkg)?;
        }
        self.authorize(
            &ctx,
            "launch_app",
            Target::App(p.package.trim(), Cap::Launch, false),
            false,
        )
        .await?;
        let _launch = self.state.launch_lock.lock().await;
        preflight_act_on_display(&self.state, display_id, Some(&current.foreground_pkg))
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
        self.dispatch_check(&ctx)?;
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
            if crate::android::TOP_INSET_PACKAGES.contains(&pkg_trimmed)
                || prev_fg
                    .as_deref()
                    .is_some_and(|pkg| crate::android::TOP_INSET_PACKAGES.contains(&pkg))
            {
                let _ = self.state.sync_task_top(display_id).await;
            }
            if !ready || meta_changed || prev_fg.as_deref() == Some(pkg_trimmed) {
                let _ = self.state.write_health_file().await;
                self.state.notify_vd_state_changed().await;
            }
        }

        drop(_launch);
        let launch =
            launch_status(&self.state, &ctx, display_id, p.package.trim(), p.observe).await?;
        let resp = McpActExecResponse {
            executed: true,
            display_id,
            action: "launch_app".into(),
            foreground_pkg: if launch.status["ready"] == true {
                p.package.trim().to_owned()
            } else {
                String::new()
            },
            resolved_xy: None,
            detail: Some(format!("launched={launched}")),
        };
        let value = serde_json::to_value(resp)
            .map_err(|e| McpError::internal_error(e.to_string(), None))?;
        Ok(launch.initial(&self.state, value))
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
        description = "Request owner help once on a phone with a paired Manager. Use main_screen_input when the editor tree is unavailable. The owner opens the app on the phone, finishes input, goes Home and hands back. Use manual_input, login or verification for Bubble help. Never supply text or recipients. Call handoff with the returned wait arguments while help_requested or owner_assisting, including after wait_timed_out. No chat reply is needed. Use status for an immediate check. Only cancel pending requests with cancel_help and the original request_id. Stop on decline, expiry or cancellation. After last_help=returned follow the exact reopen arguments once if provided. Add observe=tree_or_image to reopen to check the new screen in that reply. If launch.ready is false, use wait_for foreground on the new display without relaunching. Inspect the returned screen or read the new display. Verify what the owner completed before continuing. Never repeat an uncertain write.",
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

        if !self
            .tool_router
            .list_all()
            .iter()
            .any(|tool| tool.name == request.name)
        {
            access.check(&self.state).map_err(input_error)?;
            if let Some(setting) = access
                .subscription_client()
                .and_then(|client| Setting::hidden(request.name.as_ref(), &client.policy))
            {
                return Err(setting.error(&self.state, None));
            }
            return Err(McpError::invalid_request("unknown tool", None));
        }
        let permit = access
            .commit(&self.state)
            .map_err(|e| McpError::invalid_request(e.to_string(), None))?;
        let session = parts.headers.get("mcp-session-id").cloned();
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
                access.check(&self.state).map_err(input_error)?;
                let feedback = request.arguments.as_ref().is_some_and(|args| args.contains_key("feedback"));
                let project_access = display_tool && request.name != "handoff"
                    && access.subscription_client().is_some_and(|c| c.policy.can_request_app(self.state.has_manager()));
                let mut scoped;
                let server = if project_access {
                    scoped = self.clone();
                    access.scope_apps(&mut scoped.state, session.as_ref().map(|v|v.as_bytes()), &permit);
                    &scoped
                } else {self};
                let call=rmcp::handler::server::tool::ToolCallContext::new(server,request,context);
                let result = self.tool_router.call(call).await?;
                if project_access {
                    permit.run(|| access.check(&server.state)).map_err(input_error)?;
                } else if feedback {
                    access.check(&self.state).map_err(|_|McpError::invalid_request(
                        "AGENT_AUTHORIZATION_CHANGED: action may have executed, verify before continuing", None
                    ))?;
                }
                Ok(result)
            } => result,
        }.map_err(|error| {
            if display_tool {
                let help = target.filter(|_| self.state.supports_help()).map(|id| (&self.state, id));
                flow::with_recovery(error, multi_stage, help)
            } else {
                error
            }
        })
    }

    #[allow(deprecated)]
    fn get_info(&self) -> McpServerConfig {
        McpServerConfig::new(ServerCapabilities::builder().enable_tools().enable_logging().build())
                .with_instructions("For chat summaries use the Readonly shared conversation tools. If unavailable, explain that the owner must select chats when binding this identity to a subscription in Prism Manager. Do not create displays, open apps or search local files as a fallback. For explicit screen tasks create your own display with package and observe=tree_or_image. If error.data.next is request_app_access, ask once for the minimum actions and check the result. Check launch.ready before acting. If false follow launch.next. Otherwise inspect the returned screen when present. Pass display_id and the latest layout_id for coordinates when present. Use feedback for compact changes or feedback={image:true} for visual verification. Check editor focus with the same tap using feedback={condition:editor,wait_ms:700}. If typing is needed but the editor tree is unavailable, stop tapping. Use the returned main_screen_input handoff once. Do not ask again after handback. While help_requested or owner_assisting, stop input and follow the returned handoff wait arguments. After last_help=returned use the returned reopen arguments once if provided, adding observe=tree_or_image. Verify completed work on the new screen. Follow error.data.next. On review_access explain the missing permission and manager_path to the owner. For a missing tool check Readonly phone://status for this identity. Never repeat confirmed or uncertain writes. Stop on denied, unavailable or expired approval. Do not ask for help to bypass a denial. Phone-wide actions are reserved for the owner.")
    }

    async fn on_initialized(&self, context: NotificationContext<RoleServer>) {
        if !self.state.identity_policy().is_ok_and(|p| p.can_control()) {
            return;
        }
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
        let (_dir, _owner, agent, _client) = crate::state::assistance::tests::phone();
        let error = flow::with_recovery(error, true, Some((&agent, 7)));
        let data = error.data.unwrap();
        assert_eq!(
            data["handoff"],
            serde_json::json!({"op":"request_help","display_id":7,"reason":"main_screen_input"})
        );
        assert_eq!(data["reason"], "EDITOR_TREE_UNAVAILABLE");
        assert_eq!(data["uncertain"], false);
        assert_eq!(data["auto_retry"], false);
        assert_eq!(data["next"], "handoff_request_help");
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
                "ELICITATION_TIMED_OUT: MCP confirmation prompt timed out after 55s",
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
                "ELICITATION_UNAVAILABLE: MCP client unavailable",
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
                && declined.message.contains("client declined"),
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
