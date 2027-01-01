//! Short, stateless action sequences and explicit recovery after a handoff.
//! Never store a continuation, the text being entered, or per-action results.
use super::{
    ActMcpServer, AndroidKey, CallToolResult, ConnectionPermit, DaemonState, ErrorCode,
    InputTextParams, McpError, Parameters, PressKeyParams, RequestContext, RoleServer, SwipeParams,
    TapParams, VdCloseReason, input_text_requires_elicitation, validate_input_text_args,
    validate_raw_tap_bounds,
};
use super::{Cap, Setting, Target};
use crate::act_auth::ActBudget;
use crate::actuation::{
    VdTarget, resolve_eid_from_snapshot, resolve_snapshot_for_action, vd_target,
};
use phone_mcp_core::types::VdHandoff;
use schemars::JsonSchema;
use serde::Deserialize;
use serde_json::json;
use std::{sync::Arc, time::Duration};

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(super) struct BatchParams {
    /// One managed display for every step. Physical display 0 is forbidden.
    #[schemars(range(min = 1))]
    display_id: u32,
    /// The foreground package must remain the same throughout the batch.
    expected_package: String,
    /// Each step takes the corresponding single action's arguments (no feedback).
    /// Use selector or an explicit snapshot_id with eid for element targets.
    #[schemars(length(min = 1, max = 8))]
    steps: Vec<Step>,
}

#[derive(Deserialize, JsonSchema)]
#[schemars(transform = describe_step)]
struct Step {
    /// Pause after this step, before checking the next one. Defaults to 180 ms.
    #[serde(default = "default_settle")]
    #[schemars(range(max = 1000))]
    settle_ms: u32,
    #[serde(flatten)]
    action: Action,
}

// Keep the individual tools' schemas in sync, without advertising physical
// display defaults, per-action feedback or phone-wide keys inside a batch.
fn describe_step(schema: &mut schemars::Schema) {
    let Some(variants) = schema.get_mut("oneOf").and_then(|v| v.as_array_mut()) else {
        return;
    };
    for variant in variants {
        if let Some(properties) = variant["properties"].as_object_mut() {
            for inherited in ["display_id", "expected_package", "feedback"] {
                properties.remove(inherited);
            }
            if let Some(key) = properties.get_mut("key") {
                *key = json!({"type":"string", "enum":["back","enter","delete"]});
            }
        }
    }
}

fn default_settle() -> u32 {
    180
}

#[derive(Deserialize, JsonSchema)]
#[serde(tag = "op", rename_all = "snake_case")]
enum Action {
    Tap(TapParams),
    Swipe(SwipeParams),
    InputText(InputTextParams),
    PressKey(PressKeyParams),
}

fn invalid(message: &'static str) -> McpError {
    McpError::invalid_params(message, None)
}

impl BatchParams {
    /// Validate the entire plan before dispatch. No unrelated phone action,
    /// display switch or package change may be hidden inside a later step.
    fn prepare(&mut self) -> Result<(), McpError> {
        if self.display_id == 0 {
            return Err(invalid(
                "INVALID_DISPLAY_ID: batch requires a virtual display",
            ));
        }
        if !(1..=8).contains(&self.steps.len()) {
            return Err(invalid("batch requires 1 to 8 steps"));
        }
        let package = self.expected_package.as_str();
        if package.trim().is_empty() || package != package.trim() {
            return Err(invalid("expected_package is required"));
        }
        for step in &mut self.steps {
            if step.settle_ms > 1000 {
                return Err(invalid("settle_ms exceeds 1000"));
            }
            let (display, expected, feedback) = match &mut step.action {
                Action::Tap(p) => {
                    p.validate_gesture()?;
                    let targeted = p.eid.is_some() || p.selector.is_some();
                    if targeted && p.layout_id.is_some()
                        || p.eid.is_some() != p.snapshot_id.is_some()
                        || (p.eid.is_some() && p.selector.is_some())
                        || p.x.is_some() != p.y.is_some()
                        || targeted == p.x.is_some()
                    {
                        return Err(invalid(
                            "tap requires one of selector, eid with snapshot_id, or x with y",
                        ));
                    }
                    if let Some(selector) = &p.selector {
                        selector
                            .validate()
                            .map_err(|_| invalid("Invalid selector"))?;
                    }
                    (&mut p.display_id, &mut p.expected_package, &p.feedback)
                }
                Action::InputText(p) => {
                    validate_input_text_args(&p.text, p.clear_first)?;
                    if p.eid.is_some() != p.snapshot_id.is_some()
                        || (p.eid.is_some() && p.selector.is_some())
                    {
                        return Err(invalid(
                            "input_text accepts selector or eid with snapshot_id",
                        ));
                    }
                    if let Some(selector) = &p.selector {
                        selector
                            .validate()
                            .map_err(|_| invalid("Invalid selector"))?;
                    }
                    (&mut p.display_id, &mut p.expected_package, &p.feedback)
                }
                Action::Swipe(p) => {
                    p.plan()?;
                    if p.duration_ms > 4500 {
                        return Err(invalid("swipe duration_ms exceeds 4500"));
                    }
                    (&mut p.display_id, &mut p.expected_package, &p.feedback)
                }
                Action::PressKey(p) => {
                    if p.key == AndroidKey::Enter
                        && input_text_requires_elicitation(true, package).is_some()
                    {
                        return Err(invalid(
                            "Use input_text with submit=true for an approved submission",
                        ));
                    }
                    (&mut p.display_id, &mut p.expected_package, &p.feedback)
                }
            };
            if feedback.is_some() {
                return Err(invalid(
                    "Request feedback on individual operations outside batch",
                ));
            }
            if display.is_some_and(|id| id != self.display_id) {
                return Err(invalid("DISPLAY_ID_MISMATCH"));
            }
            if expected.as_deref().is_some_and(|pkg| pkg != package) {
                return Err(invalid("TOCTOU_PACKAGE_MISMATCH"));
            }
            *display = Some(self.display_id);
            *expected = Some(package.to_owned());
        }
        Ok(())
    }
}

fn target(state: &DaemonState, id: u32) -> Result<VdTarget, &'static str> {
    let vd = vd_target(state, id).map_err(|e| reason(&e.to_string()))?;
    if vd.app_exited {
        return Err("VD_APP_EXITED");
    }
    Ok(vd)
}

impl Action {
    fn permission<'a>(&self, package: &'a str, display: u32, initial: &'a VdTarget) -> Target<'a> {
        match self {
            // Earlier steps can change what is under a coordinate. Require
            // permission for that possibility before the batch starts.
            Self::Tap(p)
                if p.x.is_some()
                    && crate::actuation::SENSITIVE_RAW_TAP_PACKAGES.contains(&package) =>
            {
                Target::UnidentifiedTap(package, display, initial)
            }
            Self::Tap(_) => Target::App(package, Cap::Tap, false),
            Self::Swipe(p) if p.may_tap(initial.dpi) => Target::Drag(package),
            Self::Swipe(_) => Target::App(package, Cap::Swipe, false),
            Self::InputText(p) => Target::App(package, Cap::Text, p.submit),
            Self::PressKey(p) => Target::App(package, Cap::Key, p.key == AndroidKey::Enter),
        }
    }

    fn validate_target(
        &self,
        state: &DaemonState,
        id: u32,
        package: &str,
        target: &VdTarget,
    ) -> Result<(), McpError> {
        let check = |x, y| validate_raw_tap_bounds(id, x, y, target.width, target.height);
        // An explicit snapshot already binds a step to one display. Reject
        // mixed plans before the first write, then resolve live again per step.
        let check_snapshot = |sid: &str, eid| {
            let (snap, _) = resolve_snapshot_for_action(state, Some(sid), Some(id))
                .map_err(|e| invalid(reason(&e.to_string())))?;
            let element = resolve_eid_from_snapshot(&snap, eid, package)
                .map_err(|e| invalid(reason(&e.to_string())))?;
            if (snap.display_w, snap.display_h) != (target.width, target.height) {
                return Err(invalid("TOCTOU_SNAPSHOT_STALE"));
            }
            if matches!(self, Self::Tap(_))
                && super::tap_requires_elicitation(Some(&element), package)
                    .is_some_and(|r| r.outbound)
                && state.identity_policy().is_ok_and(|p| {
                    p.rules(state.has_manager(), package).submit
                        == phone_mcp_core::permissions::Rule::Deny
                })
            {
                return Err(Setting::Submit.error(state, Some(package)));
            }
            if !element.enabled {
                return Err(invalid("ELEMENT_DISABLED"));
            }
            if matches!(self, Self::InputText(_)) && !element.editable {
                return Err(invalid("TARGET_NOT_EDITABLE"));
            }
            Ok(())
        };
        match self {
            Self::Tap(TapParams {
                eid: Some(eid),
                snapshot_id: Some(sid),
                ..
            })
            | Self::InputText(InputTextParams {
                eid: Some(eid),
                snapshot_id: Some(sid),
                ..
            }) => check_snapshot(sid, *eid),
            Self::Tap(TapParams {
                x: Some(x),
                y: Some(y),
                layout_id,
                ..
            }) => {
                target
                    .validate_layout(layout_id.as_deref())
                    .map_err(super::input_error)?;
                check(*x, *y)
            }
            Self::Swipe(p) => {
                target
                    .validate_layout(p.layout_id.as_deref())
                    .map_err(super::input_error)?;
                p.check_bounds(id, target.width, target.height)
            }
            _ => Ok(()),
        }
    }

    async fn execute(
        self,
        server: &ActMcpServer,
        ctx: &RequestContext<RoleServer>,
    ) -> Result<(), Stop> {
        // A stopped gesture or edit may already have changed the app.
        // Do not suggest replaying even its first part.
        let multi_stage = matches!(
            self,
            Self::InputText(_) | Self::Swipe(_) | Self::Tap(TapParams { count: 2, .. })
        );
        let result = match self {
            Self::Tap(p) => server.tap(Parameters(p), ctx.clone()).await,
            Self::InputText(p) => server.input_text(Parameters(p), ctx.clone()).await,
            Self::Swipe(p) => server.swipe(Parameters(p), ctx.clone()).await,
            Self::PressKey(p) => server.press_key(Parameters(p), ctx.clone()).await,
        };
        match result {
            Ok(reply) if reply.is_error != Some(true) => Ok(()),
            Ok(_) => Err(Stop {
                reason: "STEP_FAILED",
                uncertain: true,
                permission: None,
            }),
            Err(error) => Err(Stop::action_error(error, multi_stage)),
        }
    }
}

// Only fixed error codes can leave a step. Never forward raw Android errors,
// user-supplied text, snapshot IDs or application content into a batch report.
fn reason(message: &str) -> &'static str {
    const CODES: &[&str] = &[
        "ACT_PAUSED_BY_USER",
        "APP_NOT_ALLOWED",
        "AGENT_AUTHORIZATION_CHANGED",
        "ACTION_NOT_ALLOWED",
        "APPROVAL_EXPIRED",
        "APP_SWITCH_REQUIRES_NEW_DISPLAY",
        "AGENT_INACTIVE",
        "AGENT_POLICY_UNAVAILABLE",
        "AGENT_READ_ONLY",
        "CLIENT_DISCONNECTED",
        "OPERATION_CANCELLED",
        "BLOCKED_SENSITIVE_CONTEXT",
        "LOCKSCREEN_VD_DISABLED",
        "VD_HANDED_OFF_TO_USER",
        "VD_DISMISSED_BY_USER",
        "VD_POLICY_CHANGED",
        "VD_CLOSED_BY_PAUSE",
        "VD_IDLE_EXPIRED",
        "VD_HUMAN_LOCKED",
        "OWNER_ASSISTANCE",
        "SCREEN_REFRESH_REQUIRED",
        "HUMAN_ACTIVE_YIELD",
        "LAYOUT_CHANGED",
        "INPUT_BUSY",
        "DISPLAY_CHANGED",
        "DISPLAY_ID_MISMATCH",
        "INVALID_DISPLAY_ID",
        "TOCTOU_PACKAGE_MISMATCH",
        "TOCTOU_SNAPSHOT_STALE",
        "SNAPSHOT_EXPIRED_OR_NOT_FOUND",
        "SNAPSHOT_FOREGROUND_CHANGED",
        "SELECTOR_NOT_FOUND",
        "SELECTOR_AMBIGUOUS",
        "AMBIGUOUS_TARGET",
        "ELEMENT_DISABLED",
        "SCREEN_TREE_INCOMPLETE",
        "SCREEN_TREE_UNAVAILABLE",
        "SHELL_HELPER_TIMEOUT",
        "TARGET_NOT_EDITABLE",
        "EID_NOT_FOUND",
        "NO_FOCUSED_EDITOR",
        "EDITOR_TREE_UNAVAILABLE",
        "GESTURE_INTERRUPTED",
        "INVALID_EDIT_TARGET",
        "EDITOR_BUSY",
        "EDITOR_CHANGED",
        "EDITOR_FOCUS_FAILED",
        "EDITOR_WRITE_FAILED",
        "EDITOR_SUBMIT_FAILED",
        "EDITOR_CHECK_FAILED",
        "ELICITATION_DECLINED",
        "ELICITATION_TIMED_OUT",
        "ELICITATION_CANCELLED",
        "ELICITATION_UNAVAILABLE",
        "ELICITATION_UNSUPPORTED",
        "PHONE_APPROVAL_DECLINED",
        "PHONE_APPROVAL_CANCELLED",
        "PHONE_APPROVAL_PENDING",
        "PHONE_APPROVAL_TIMEOUT",
        "PHONE_APPROVAL_UNAVAILABLE",
        "PHONE_HELP_UNAVAILABLE",
        "HELP_EXPIRED",
        "HELP_ALREADY_REQUESTED",
        "HELP_TARGET_UNAVAILABLE",
        "FOREGROUND_CONFLICT",
        "HANDOFF_EXPIRED",
    ];
    let code = message.split(':').next().unwrap_or_default();
    CODES
        .iter()
        .copied()
        .find(|&candidate| candidate == code)
        .unwrap_or("STEP_FAILED")
}

// Advice is metadata only. Never return a continuation, user text, a
// notification identifier or a suggested write that might already have run.
fn suggest_help(data: &mut serde_json::Value, id: Option<u32>, state: Option<&DaemonState>) {
    use crate::state::assistance::Reason;
    let Some(display_id) = id.filter(|d| *d != 0) else {
        return;
    };
    if data["uncertain"] == true {
        return;
    }
    match data["reason"].as_str() {
        Some("EDITOR_TREE_UNAVAILABLE" | "NO_FOCUSED_EDITOR" | "EDITOR_FOCUS_FAILED") => {
            let Some(state) = state else { return };
            let missing = data["reason"] == "EDITOR_TREE_UNAVAILABLE";
            let reason = if missing {
                Reason::MainScreenInput
            } else {
                Reason::ManualInput
            };
            match state.input_help(display_id, None, reason) {
                Ok(arguments) => {
                    if missing {
                        data["next"] = "handoff_request_help".into();
                    }
                    data["handoff"] = arguments;
                }
                Err(next) => {
                    data["next"] = next.into();
                    data["can_resume"] = false.into();
                }
            }
        }
        Some("OWNER_ASSISTANCE" | "VD_HANDED_OFF_TO_USER" | "HELP_ALREADY_REQUESTED") => {
            data["handoff"] = json!({"op":"status", "display_id":display_id});
        }
        _ => {}
    }
}

pub(crate) fn observation_error(error: McpError, display_id: Option<u32>) -> McpError {
    let stop = Stop::before(reason(&error.message));
    stop.annotate(error, display_id, None)
}

pub(super) fn with_recovery(
    error: McpError,
    multi_stage: bool,
    help: Option<(&DaemonState, u32)>,
) -> McpError {
    let (state, id) = help.unzip();
    Stop::action_error(error.clone(), multi_stage).annotate(error, id, state)
}

struct Stop {
    reason: &'static str,
    uncertain: bool,
    permission: Option<Setting>,
}

impl Stop {
    fn annotate(
        &self,
        mut error: McpError,
        display: Option<u32>,
        state: Option<&DaemonState>,
    ) -> McpError {
        if error.data.is_none() && self.reason != "STEP_FAILED" {
            let (resume, next) = self.guidance();
            let mut data = json!({"reason":self.reason, "uncertain":self.uncertain,
                "next":next, "can_resume":resume, "auto_retry":false});
            suggest_help(&mut data, display, state);
            error.data = Some(data);
        }
        error
    }

    fn action_error(error: McpError, multi_stage: bool) -> Self {
        let reason = reason(&error.message);
        let permission = error
            .data
            .as_ref()
            .and_then(|v| v.get("permission"))
            .and_then(|v| serde_json::from_value::<Setting>(v.clone()).ok())
            .filter(|p| p.reason() == reason);
        // Even an internal tree-read failure is known to precede the first
        // write. Conversely an editor can fail *after* writing the text.
        let before_write = matches!(
            reason,
            "SCREEN_TREE_UNAVAILABLE"
                | "SCREEN_TREE_INCOMPLETE"
                | "SNAPSHOT_FOREGROUND_CHANGED"
                | "SNAPSHOT_EXPIRED_OR_NOT_FOUND"
                | "TOCTOU_SNAPSHOT_STALE"
                | "SELECTOR_NOT_FOUND"
                | "SELECTOR_AMBIGUOUS"
                | "AMBIGUOUS_TARGET"
                | "ELEMENT_DISABLED"
                | "EID_NOT_FOUND"
                | "TARGET_NOT_EDITABLE"
                | "NO_FOCUSED_EDITOR"
                | "EDITOR_TREE_UNAVAILABLE"
                | "EDITOR_FOCUS_FAILED"
                | "HUMAN_ACTIVE_YIELD"
                | "VD_HUMAN_LOCKED"
                | "OWNER_ASSISTANCE"
                | "SCREEN_REFRESH_REQUIRED"
                | "LAYOUT_CHANGED"
                | "INPUT_BUSY"
        ) || reason.starts_with("ELICITATION_")
            || reason.starts_with("PHONE_APPROVAL_");
        Self {
            reason,
            permission,
            uncertain: reason == "GESTURE_INTERRUPTED"
                || (permission.is_none()
                    && !before_write
                    && (multi_stage || error.code == ErrorCode::INTERNAL_ERROR)),
        }
    }

    fn before(reason: &'static str) -> Self {
        Self {
            reason,
            uncertain: false,
            permission: None,
        }
    }

    fn guidance(&self) -> (bool, &'static str) {
        match self.reason {
            _ if self.uncertain => (false, "inspect_result_do_not_replay"),
            "HUMAN_ACTIVE_YIELD" | "VD_HUMAN_LOCKED" => (true, "wait_for_user_then_refresh"),
            "VD_HANDED_OFF_TO_USER" | "OWNER_ASSISTANCE" | "HELP_ALREADY_REQUESTED" => {
                (false, "handoff_status")
            }
            "HELP_EXPIRED" => (false, "stop"),
            "PHONE_APPROVAL_TIMEOUT" => (false, "notify_owner_request_expired"),
            "PHONE_APPROVAL_PENDING" => (false, "wait_for_pending_approval"),
            "PHONE_APPROVAL_UNAVAILABLE" => (false, "ask_owner_to_check_manager"),
            "PHONE_HELP_UNAVAILABLE" => (false, "ask_owner_to_continue_on_phone"),
            "LOCKSCREEN_VD_DISABLED" => (false, "wait_for_unlock_then_refresh"),
            "FOREGROUND_CONFLICT" => (false, "wait_for_owner_to_leave_app"),
            "INVALID_DISPLAY_ID" | "HANDOFF_EXPIRED" => (false, "list_owned_displays"),
            "SCREEN_TREE_INCOMPLETE" | "SCREEN_TREE_UNAVAILABLE" => (true, "get_screen_image"),
            "SCREEN_REFRESH_REQUIRED"
            | "LAYOUT_CHANGED"
            | "INPUT_BUSY"
            | "DISPLAY_CHANGED"
            | "TOCTOU_PACKAGE_MISMATCH"
            | "TOCTOU_SNAPSHOT_STALE"
            | "SNAPSHOT_EXPIRED_OR_NOT_FOUND"
            | "SNAPSHOT_FOREGROUND_CHANGED"
            | "SELECTOR_NOT_FOUND"
            | "SELECTOR_AMBIGUOUS"
            | "AMBIGUOUS_TARGET"
            | "ELEMENT_DISABLED"
            | "EID_NOT_FOUND" => (true, "refresh_screen_before_continuing"),
            "RATE_LIMIT_EXCEEDED" => (true, "wait_for_rate_limit"),
            "EDITOR_TREE_UNAVAILABLE" => (false, "ask_user_to_enter_text"),
            "NO_FOCUSED_EDITOR" | "TARGET_NOT_EDITABLE" | "EDITOR_FOCUS_FAILED" => {
                (true, "inspect_and_focus_editable_field")
            }
            _ => (false, "stop"),
        }
    }

    fn report(self, display_id: u32, completed: usize) -> CallToolResult {
        self.report_for(display_id, completed, None)
    }

    fn report_for(
        self,
        display_id: u32,
        completed: usize,
        state: Option<&DaemonState>,
    ) -> CallToolResult {
        self.report_step(display_id, completed, completed + 1, state)
    }

    fn report_step(
        self,
        display_id: u32,
        completed: usize,
        stopped_at: usize,
        state: Option<&DaemonState>,
    ) -> CallToolResult {
        let (can_resume, next) = self.guidance();
        let mut report = json!({
            "display_id": display_id, "completed": completed, "stopped_at": stopped_at, "auto_retry": false,
            "reason": self.reason, "can_resume": can_resume, "uncertain": self.uncertain, "next": next
        });
        let can_help = state.is_some_and(DaemonState::supports_help);
        suggest_help(&mut report, can_help.then_some(display_id), state);
        if let Some(setting) = self.permission {
            setting.batch(&mut report, can_help);
        }
        CallToolResult::structured_error(report)
    }
}

/// Only a cursor is shared with the cancellation path. It disappears with
/// the request, including if the MCP transport goes away during a step.
#[derive(Clone, Default)]
pub(super) struct Progress(Arc<parking_lot::Mutex<Option<Cursor>>>);
struct Cursor {
    display_id: u32,
    completed: usize,
    dispatched: bool,
}

impl Progress {
    pub(super) fn paused(&self) -> Option<CallToolResult> {
        self.0.lock().as_ref().map(|current| {
            Stop {
                reason: "ACT_PAUSED_BY_USER",
                uncertain: current.dispatched,
                permission: None,
            }
            .report(current.display_id, current.completed)
        })
    }

    fn record(&self, display_id: u32, completed: usize, dispatched: bool) {
        *self.0.lock() = Some(Cursor {
            display_id,
            completed,
            dispatched,
        });
    }
}

pub(super) async fn batch(
    server: &ActMcpServer,
    mut p: BatchParams,
    ctx: &RequestContext<RoleServer>,
) -> Result<CallToolResult, McpError> {
    p.prepare()?;
    let state = &server.state;
    let id = p.display_id;
    let initial = match target(state, id) {
        Ok(target) => target,
        Err(code) => return Ok(Stop::before(code).report(id, 0)),
    };
    for step in &p.steps {
        step.action
            .validate_target(state, id, &p.expected_package, &initial)?;
    }
    let permit = ActMcpServer::commit_permit(ctx)?;
    let access = ctx
        .extensions
        .get::<ConnectionPermit>()
        .ok_or_else(|| invalid("Missing connection authorization"))?;
    let parts = ctx
        .extensions
        .get::<http::request::Parts>()
        .ok_or_else(|| invalid("Missing connection"))?;
    let budget = parts
        .extensions
        .get::<ActBudget>()
        .ok_or_else(|| invalid("Missing Act budget"))?;
    if !budget.reserve_batch(p.steps.len()) {
        return Ok(Stop::before("RATE_LIMIT_EXCEEDED").report(id, 0));
    }
    for (index, step) in p.steps.iter().enumerate() {
        let target = step.action.permission(&p.expected_package, id, &initial);
        if let Err(e) = access.rule(state, target) {
            let mut stop = Stop::before(reason(&e.to_string()));
            if stop.reason == "ACTION_NOT_ALLOWED"
                && !state.temporary_app(&p.expected_package)
                && let Some(client) = access.subscription_client()
            {
                stop.permission =
                    Some(Setting::denied(&client.policy, state.has_manager(), target));
            }
            return Ok(stop.report_step(id, 0, index + 1, Some(state)));
        }
    }
    let progress = ctx
        .extensions
        .get::<Progress>()
        .ok_or_else(|| invalid("Missing batch cursor"))?;
    let n = p.steps.len();
    progress.record(id, 0, false);
    for (i, step) in p.steps.into_iter().enumerate() {
        if let Err(error) = permit.run(|| access.check(state)) {
            return Ok(Stop::before(reason(&error.to_string())).report(id, i));
        }
        match target(state, id) {
            Ok(current) if current == initial => {}
            Ok(_) => return Ok(Stop::before("DISPLAY_CHANGED").report(id, i)),
            Err(code) => return Ok(Stop::before(code).report(id, i)),
        }
        // Each handler performs its usual live foreground and window preflight,
        // including the per-action sensitive confirmation where required.
        progress.record(id, i, true);
        if let Err(stop) = step.action.execute(server, ctx).await {
            return Ok(stop.report_for(id, i, Some(state)));
        }
        progress.record(id, i + 1, false);
        if i + 1 < n && step.settle_ms > 0 {
            tokio::time::sleep(Duration::from_millis(step.settle_ms.into())).await;
        }
    }
    Ok(CallToolResult::structured(json!({
        "display_id": id, "completed": n, "stopped_at": null, "uncertain": false,
        "can_resume": false, "next": "done"
    })))
}

#[derive(Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
enum HandoffOp {
    Status,
    Wait,
    Reopen,
    RequestHelp,
    CancelHelp,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(super) struct HandoffParams {
    op: HandoffOp,
    /// Your own live display for help, or the old display for reopen.
    #[schemars(range(min = 1))]
    display_id: u32,
    /// Only for reopen. Add tree_or_image to inspect what the owner completed in the same reply.
    observe: Option<super::Observe>,
    /// Required only for reopen. Copy the exact value from a recent status.
    closed_at_ms: Option<i64>,
    /// Required only for request_help. Never include credentials or message contents.
    reason: Option<crate::state::assistance::Reason>,
    /// Copy from handoff for wait. Required for cancel_help on the original connection.
    request_id: Option<String>,
    /// Only for wait. Default 20000 ms. A timeout ends this call, never the handoff.
    #[schemars(range(min = 1, max = 30000))]
    timeout_ms: Option<u32>,
}

fn handoff_status(state: &DaemonState, id: u32) -> Result<CallToolResult, McpError> {
    if let Some(vd) = state.active_vd(id) {
        if vd.input.help.is_some() {
            return Err(invalid("OWNER_ASSISTANCE"));
        }
        let blocked = state
            .check_vd_human_control(id)
            .err()
            .map(|e| reason(&e.to_string()));
        return Ok(CallToolResult::structured(json!({
            "status": if blocked.is_some() { "human_control" } else { "active" },
            "display_id": id, "reason": blocked, "can_reopen": false,
            "last_help": vd.input.help_result,
            "next": match vd.input.help_result {
                Some("declined"|"expired"|"cancelled")=>"stop",
                _ if blocked.is_some()=>"wait_for_owner",
                _=>"refresh_screen_before_continuing"
            }
        })));
    }
    let tomb = state
        .recent_vd_tombstone(id)
        .ok_or_else(|| invalid("INVALID_DISPLAY_ID"))?;
    let key = VdHandoff {
        display_id: id,
        closed_at_ms: tomb.closed_at_ms,
    };
    // The tombstone describes this agent's own display only. Never inspect or
    // expose the current main-screen app to determine availability.
    let moved = tomb.reason == VdCloseReason::HandedOffToUser;
    let available = moved && state.has_handoff(key);
    let mut status = json!({
        "status": if moved {"on_phone"} else {"closed"},
        "display_id": id, "closed_at_ms": available.then_some(key.closed_at_ms),
        "can_reopen": available
    });
    // Only an explicit handback authorizes suggesting a reopen. A normal
    // move to the phone can mean the owner still wants to use the app.
    if tomb.phone_help_returned() {
        status["last_help"] = "returned".into();
        status["next"] = if available { "handoff_reopen" } else { "stop" }.into();
        if available {
            status["verification"] = "Add observe=tree_or_image to reopen. Check the new screen for completed work before continuing.".into();
            status["handoff"] =
                json!({"op":"reopen", "display_id":id,"closed_at_ms":key.closed_at_ms});
        }
    }
    Ok(CallToolResult::structured(status))
}

fn reopened_result(previous: u32, current: u32, launch: super::Launch) -> CallToolResult {
    let next = if launch.status["ready"] != true {
        "wait_for"
    } else if launch.image.is_some()
        || launch.screen.as_ref().is_some_and(|v| {
            v["elements"]
                .as_array()
                .is_some_and(|items| !items.is_empty())
        })
    {
        "verify_owner_result"
    } else {
        "refresh_screen_before_continuing"
    };
    let mut result = json!({
        "status":"reopened", "display_id":current,
        "previous_display_id":previous, "next":next
    });
    if next == "verify_owner_result" {
        result["verification"] = "Inspect this screen. Do not repeat owner help. If already done or uncertain, stop. A draft alone is unsent. Only if the user requested sending and destination, draft and button all match, tap once with feedback={image:true} and verify the result.".into();
    }
    launch.finish(result, CallToolResult::structured)
}

pub(super) async fn handoff(
    server: &ActMcpServer,
    p: HandoffParams,
    ctx: &RequestContext<RoleServer>,
) -> Result<CallToolResult, McpError> {
    let state = &server.state;
    if p.display_id == 0 {
        return Err(invalid("INVALID_DISPLAY_ID"));
    }
    let access = ctx
        .extensions
        .get::<ConnectionPermit>()
        .ok_or_else(|| invalid("MISSING_CONNECTION"))?;
    if p.observe.is_some() && !matches!(p.op, HandoffOp::Reopen) {
        return Err(invalid("observe is only valid for reopen"));
    }
    if p.timeout_ms.is_some() && !matches!(p.op, HandoffOp::Wait) {
        return Err(invalid("timeout_ms is only valid for wait"));
    }
    let key = match (p.op, p.closed_at_ms, p.reason, p.request_id) {
        (HandoffOp::Wait, None, None, request) => {
            let timeout = p.timeout_ms.unwrap_or(20_000);
            if !(1..=30_000).contains(&timeout) {
                return Err(invalid("timeout_ms must be between 1 and 30000"));
            }
            if let Some(pending) = state
                .wait_for_help(
                    p.display_id,
                    access,
                    Duration::from_millis(timeout.into()),
                    request.as_deref(),
                )
                .await
                .map_err(super::input_error)?
            {
                return Ok(CallToolResult::structured(pending));
            }
            return handoff_status(state, p.display_id);
        }
        (HandoffOp::Status, None, None, None) => {
            if let Some(vd) = state.active_vd(p.display_id)
                && let Some(help) = vd.input.help
            {
                return Ok(CallToolResult::structured(
                    help.status(p.display_id, access),
                ));
            }
            if let Some(held) = state.phone_help_status(p.display_id, access) {
                return Ok(CallToolResult::structured(held));
            }
            return handoff_status(state, p.display_id);
        }
        (HandoffOp::RequestHelp, None, Some(reason), None) => {
            let before = state
                .active_vd(p.display_id)
                .ok_or_else(|| invalid("INVALID_DISPLAY_ID"))?;
            let package = before
                .foreground_pkg
                .as_deref()
                .ok_or_else(|| invalid("VD_APP_EXITED"))?;
            let intent = crate::actuation::InputIntent::observe(state, p.display_id)
                .map_err(super::input_error)?;
            server
                .authorize(ctx, "handoff", Target::Help(package), false)
                .await?;
            intent.verify(state).map_err(super::input_error)?;
            let result = state
                .request_help(
                    p.display_id,
                    reason,
                    access.clone(),
                    ActMcpServer::commit_permit(ctx)?,
                )
                .await
                .map_err(super::input_error)?;
            return Ok(CallToolResult::structured(result));
        }
        (HandoffOp::CancelHelp, None, None, Some(id)) => {
            state
                .cancel_help(p.display_id, &id, access)
                .await
                .map_err(super::input_error)?;
            return handoff_status(state, p.display_id);
        }
        (HandoffOp::Reopen, Some(closed_at_ms), None, None) => VdHandoff {
            display_id: p.display_id,
            closed_at_ms,
        },
        _ => {
            return Err(invalid(
                "Use reason only for request_help, request_id only for wait or cancel_help, closed_at_ms only for reopen",
            ));
        }
    };
    if !state.has_handoff(key) {
        return Err(McpError::invalid_request("HANDOFF_EXPIRED", None));
    }
    let pkg = state.handoff_package(key).map_err(super::input_error)?;
    server
        .authorize(ctx, "reopen", Target::App(&pkg, Cap::Launch, false), false)
        .await?;
    ActMcpServer::commit_permit(ctx)?
        .run(|| Ok(()))
        .map_err(|_| McpError::invalid_request("ACT_PAUSED_BY_USER", None))?;
    // Reuse the signed viewer path's launch lock, ownership, anti-steal and
    // stale-key checks. The MCP grant remains separate from the viewer grant.
    match state
        .reopen_authorized(key, Some(&ActMcpServer::commit_permit(ctx)?))
        .await
    {
        Ok((new_id, package)) => {
            // Android can acknowledge the launch before there is a visible
            // app window. A late frame never justifies another reopen.
            let launch = super::launch_status(state, ctx, new_id, &package, p.observe).await?;
            access.check(state).map_err(super::input_error)?;
            Ok(reopened_result(p.display_id, new_id, launch))
        }
        Err(error) => {
            let code = match error.to_string().split(':').next() {
                Some("HANDOFF_EXPIRED") => "HANDOFF_EXPIRED",
                Some("FOREGROUND_CONFLICT") => "FOREGROUND_CONFLICT",
                _ => "HANDOFF_UNAVAILABLE",
            };
            Err(McpError::invalid_request(code, None))
        }
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn a_slow_reopen_waits_on_the_new_display_without_relaunching() {
        for (ready, next) in [
            (false, "wait_for"),
            (true, "refresh_screen_before_continuing"),
        ] {
            let launch = if ready {
                json!({"ready":true,"package":"example.clock","source":"foreground"})
            } else {
                json!({"ready":false,"package":"example.clock","condition":"foreground","next":"wait_for","do_not_relaunch":true})
            };
            let result = reopened_result(
                7,
                11,
                super::super::Launch {
                    status: launch.clone(),
                    screen: None,
                    image: None,
                },
            )
            .structured_content
            .unwrap();
            assert_eq!(result["previous_display_id"], 7);
            assert_eq!(result["display_id"], 11);
            assert_eq!(result["next"], next);
            assert_eq!(result["launch"], launch);
            assert!(result.get("handoff").is_none());
        }
    }

    #[test]
    fn reopened_screen_requires_evidence_and_never_suggests_a_second_request() {
        for (elements, image, expected) in [
            (json!([]), false, "refresh_screen_before_continuing"),
            (json!([]), true, "verify_owner_result"),
            (json!([{"eid": 1}]), false, "verify_owner_result"),
        ] {
            let reply = reopened_result(
                7,
                11,
                super::super::Launch {
                    status: json!({"ready":true}),
                    screen: Some(json!({"display_id":11, "elements":elements})),
                    image: image.then(|| super::super::ContentBlock::image("AA==", "image/jpeg")),
                },
            );
            let data = reply.structured_content.unwrap();
            assert_eq!(data["next"], expected);
            assert_eq!(data["screen"]["display_id"], 11);
            assert!(data["screen"].get("if_text_input_needed").is_none());
            assert_eq!(
                data.get("verification").is_some(),
                expected == "verify_owner_result"
            );
            assert_eq!(reply.content.len(), 1 + usize::from(image));
        }
    }

    #[test]
    fn observation_is_opt_in_and_has_no_arbitrary_capture_mode() {
        let mut args = json!({"display_id":11,"op":"reopen","closed_at_ms":90});
        let parse = |value| serde_json::from_value::<HandoffParams>(value);
        assert!(parse(args.clone()).unwrap().observe.is_none());
        for mode in ["tree", "tree_or_image"] {
            args["observe"] = mode.into();
            assert!(parse(args.clone()).unwrap().observe.is_some());
        }
        args["observe"] = "main_screen".into();
        assert!(parse(args).is_err());
    }

    #[test]
    fn observations_and_actions_agree_on_recovery_and_keep_existing_details() {
        let (_dir, _owner, agent, _client) = crate::state::assistance::tests::phone();
        for (code, next) in [
            ("OWNER_ASSISTANCE", "handoff_status"),
            ("HELP_EXPIRED", "stop"),
            ("PHONE_APPROVAL_PENDING", "wait_for_pending_approval"),
            ("PHONE_APPROVAL_TIMEOUT", "notify_owner_request_expired"),
            ("PHONE_APPROVAL_DECLINED", "stop"),
            ("LAYOUT_CHANGED", "refresh_screen_before_continuing"),
        ] {
            let err = invalid(code);
            let read = observation_error(err.clone(), Some(7)).data.unwrap();
            let act = with_recovery(err, false, Some((&agent, 7))).data.unwrap();
            assert_eq!(read, act);
            assert_eq!(act["next"], next);
            assert_eq!(act["auto_retry"], false);
            if code == "OWNER_ASSISTANCE" {
                assert_eq!(act["handoff"], json!({"op":"status","display_id":7}));
            }
        }
        let known = McpError::invalid_request("OWNER_ASSISTANCE", Some(json!({"kept":true})));
        assert_eq!(
            observation_error(known, Some(7)).data.unwrap(),
            json!({"kept":true})
        );
        for id in [None, Some((&agent, 0))] {
            assert!(
                with_recovery(invalid("NO_FOCUSED_EDITOR"), true, id)
                    .data
                    .unwrap()
                    .get("handoff")
                    .is_none()
            );
        }
        let manual = with_recovery(invalid("NO_FOCUSED_EDITOR"), true, Some((&agent, 7)))
            .data
            .unwrap();
        assert_eq!(manual["handoff"]["reason"], "manual_input");
        let missing = || Stop::before("EDITOR_TREE_UNAVAILABLE");
        let report = missing()
            .report_for(7, 1, Some(&agent))
            .structured_content
            .unwrap();
        assert_eq!(report["handoff"]["reason"], "main_screen_input");
        assert_eq!(report["completed"], 1);
        assert_eq!(report["auto_retry"], false);
        assert!(
            missing()
                .report_for(7, 1, None)
                .structured_content
                .unwrap()
                .get("handoff")
                .is_none()
        );
        let batch = Stop::before("OWNER_ASSISTANCE")
            .report_for(7, 1, Some(&agent))
            .structured_content
            .unwrap();
        assert_eq!(batch["handoff"]["op"], "status");
        assert_eq!(batch["auto_retry"], false);
        let mut vd = agent.active_vd(7).unwrap();
        vd.input.after_handback = true;
        agent.insert_vd_entry(vd).unwrap();
        let report = missing()
            .report_for(7, 1, Some(&agent))
            .structured_content
            .unwrap();
        assert_eq!(report["next"], "verify_owner_result");
        assert!(report.get("handoff").is_none());
    }

    #[test]
    fn single_errors_keep_codes_and_never_suggest_replaying_a_write() {
        for (code, next, uncertain) in [
            (
                "NO_FOCUSED_EDITOR",
                "inspect_and_focus_editable_field",
                false,
            ),
            ("VD_HUMAN_LOCKED", "wait_for_user_then_refresh", false),
            ("EDITOR_TREE_UNAVAILABLE", "ask_user_to_enter_text", false),
            ("EDITOR_SUBMIT_FAILED", "inspect_result_do_not_replay", true),
            ("GESTURE_INTERRUPTED", "inspect_result_do_not_replay", true),
            ("OPERATION_CANCELLED", "inspect_result_do_not_replay", true),
            ("SCREEN_TREE_UNAVAILABLE", "get_screen_image", false),
        ] {
            let error = with_recovery(McpError::invalid_request(code, None), true, None);
            assert_eq!(error.message, code);
            let data = error.data.unwrap();
            assert_eq!(data["next"], next);
            assert_eq!(data["uncertain"], uncertain);
            assert_eq!(data["auto_retry"], false);
        }
    }

    use super::*;
    use crate::{android::ShellHelperEvent, state::ManagedVdEntry};
    use phone_mcp_core::{
        config::{DaemonConfig, ModePaths},
        types::RuntimeMode,
    };
    use serde_json::Value;
    use zeroize::Zeroizing;

    fn plan(steps: Value) -> BatchParams {
        serde_json::from_value(json!({
            "display_id": 7, "expected_package": "example.clock", "steps": steps
        }))
        .unwrap()
    }

    #[test]
    fn actions_inherit_the_display_and_package_without_cross_target_fallbacks() {
        let schema = serde_json::to_value(schemars::schema_for!(Step)).unwrap();
        let variants = schema["oneOf"].as_array().unwrap();
        assert_eq!(variants.len(), 4);
        for variant in variants {
            let fields = &variant["properties"];
            assert!(fields.get("feedback").is_none() && fields.get("display_id").is_none());
            if fields["op"]["const"] == "swipe" {
                assert_eq!(fields["via"]["maxItems"], 32);
                assert!(fields.get("hold_ms").is_some());
            }
            if fields["op"]["const"] == "press_key" {
                assert_eq!(fields["key"]["enum"], json!(["back", "enter", "delete"]));
            }
        }
        let mut args = plan(json!([
            {"op":"tap","selector":{"desc":"Start"},"settle_ms":0},
            {"op":"input_text","text":"example","selector":{"editable":true}},
            {"op":"swipe","x1":2,"y1":20,"x2":2,"y2":2},
            {"op":"press_key","key":"back"}
        ]));
        args.prepare().unwrap();
        assert_eq!(args.steps[0].settle_ms, 0);
        assert_eq!(args.steps[1].settle_ms, 180);
        for step in args.steps {
            let (id, expected) = match step.action {
                Action::Tap(p) => (p.display_id, p.expected_package),
                Action::InputText(p) => (p.display_id, p.expected_package),
                Action::Swipe(p) => (p.display_id, p.expected_package),
                Action::PressKey(p) => (p.display_id, p.expected_package),
            };
            assert_eq!(id, Some(7));
            assert_eq!(expected.as_deref(), Some("example.clock"));
        }
    }

    #[test]
    fn batch_preflights_unidentified_coordinates_separately_from_selectors() {
        let (_dir, _state, vd) = crate::actuation::tests::test_display();
        let initial = VdTarget::from(&vd);
        let batch = plan(json!([
            {"op":"tap","selector":{"desc":"Start"}},
            {"op":"tap","x":12,"y":34}
        ]));
        let permission =
            |i: usize, pkg: &'static str| batch.steps[i].action.permission(pkg, 7, &initial);
        let chat = "com.tencent.mobileqq";
        assert!(matches!(
            permission(0, chat),
            Target::App(_, Cap::Tap, false)
        ));
        assert!(matches!(
            permission(1, chat),
            Target::UnidentifiedTap(_, 7, _)
        ));
        assert!(matches!(
            permission(1, "org.example.clock"),
            Target::App(_, Cap::Tap, false)
        ));
        assert_eq!(
            reason("AMBIGUOUS_TARGET: use a unique control"),
            "AMBIGUOUS_TARGET"
        );
    }

    #[test]
    fn checks_android_utf16_limit_before_dispatching_an_earlier_action() {
        let edit = |text: &str| {
            plan(json!([
                {"op":"press_key","key":"back"},
                {"op":"input_text","text":text}
            ]))
        };
        let full = "🌱".repeat(2048);
        assert!(edit(&full).prepare().is_ok());
        assert!(edit(&format!("{full}种")).prepare().is_err());
    }

    #[test]
    fn malformed_later_steps_fail_before_dispatch() {
        for blocked in ["home", "recents", "wake", "volume_up", "volume_down"] {
            let key = json!({"op":"press_key", "key":blocked});
            assert!(serde_json::from_value::<Step>(key.clone()).is_err());
            assert!(serde_json::from_value::<AndroidKey>(json!(blocked)).is_err());
        }
        let key = json!({"op":"press_key","key":"back"});
        for invalid in [
            json!({"op":"tap","x":1,"y":2,"display_id":0}),
            json!({"op":"input_text","text":"a","display_id":8}),
            json!({"op":"press_key","key":"back","expected_package":"other"}),
            json!({"op":"tap","x":1,"y":2,"selector":{"text":"duplicate"}}),
            json!({"op":"tap","eid":7}),
            json!({"op":"tap","x":1,"y":2,"count":0}),
            json!({"op":"tap","x":1,"y":2,"count":3}),
            json!({"op":"tap","x":1,"y":2,"count":2,"long_press_ms":250}),
            json!({"op":"tap","selector":{}}),
            json!({"op":"input_text","text":"a","feedback":{}}),
            json!({"op":"press_key","key":"back","settle_ms":1001}),
        ] {
            assert!(plan(json!([key, invalid])).prepare().is_err());
        }
        assert!(plan(json!([])).prepare().is_err());
        assert!(plan(Value::Array(vec![key.clone(); 9])).prepare().is_err());
        let mut physical = plan(json!([key]));
        physical.display_id = 0;
        assert!(physical.prepare().is_err());
        let mut outbound = plan(json!([
            {"op":"input_text","text":"example"},
            {"op":"press_key","key":"enter"}
        ]));
        outbound.expected_package = "com.tencent.mm".into();
        assert!(outbound.prepare().is_err());
        assert!(serde_json::from_value::<Step>(json!({"op":"launch_app"})).is_err());
        assert!(serde_json::from_value::<Step>(json!({"op":"batch"})).is_err());
        assert!(
            serde_json::from_value::<Step>(json!({
                "op": "input_text", "text": "example", "seletor": {"editable": true}
            }))
            .is_err()
        );
        assert!(
            serde_json::from_value::<Step>(json!({
                "op": "input_text", "text": "example", "x": 1, "y": 2
            }))
            .is_err()
        );
    }

    #[test]
    fn distinguishes_read_failures_from_edits_with_uncertain_outcomes() {
        let tree = Stop::action_error(
            McpError::internal_error("SCREEN_TREE_UNAVAILABLE: use get_screen_image", None),
            true,
        );
        assert!(!tree.uncertain);
        assert_eq!(
            tree.report(3, 0).structured_content.unwrap()["next"],
            "get_screen_image"
        );
        let denied = Stop::action_error(invalid("PHONE_APPROVAL_DECLINED"), true);
        assert!(!denied.uncertain);
        assert_eq!(
            denied.report(3, 2).structured_content.unwrap()["can_resume"],
            false
        );
        let stale = Stop::action_error(invalid("SNAPSHOT_FOREGROUND_CHANGED"), true);
        assert!(!stale.uncertain);
        assert_eq!(
            stale.report(3, 1).structured_content.unwrap()["can_resume"],
            true
        );
        let edit = Stop::action_error(invalid("TOCTOU_PACKAGE_MISMATCH"), true);
        assert!(edit.uncertain);
        assert_eq!(
            edit.report(3, 1).structured_content.unwrap()["can_resume"],
            false
        );
    }

    #[test]
    fn cancellation_during_a_step_reports_uncertainty_without_replay_or_private_text() {
        let progress = Progress::default();
        assert!(progress.paused().is_none());
        progress.record(3, 2, true);
        let response = progress.paused().unwrap();
        assert_eq!(response.is_error, Some(true));
        let value = response.structured_content.unwrap();
        assert_eq!(value["completed"], 2);
        assert_eq!(value["stopped_at"], 3);
        assert_eq!(value["uncertain"], true);
        assert_eq!(value["can_resume"], false);
        let code = reason("HUMAN_ACTIVE_YIELD: synthetic private text");
        let report = Stop::before(code).report(3, 1);
        assert!(!serde_json::to_string(&report).unwrap().contains("private"));
        assert_eq!(report.structured_content.unwrap()["can_resume"], true);
        assert_eq!(reason("PRIVATE_CONTENT"), "STEP_FAILED");
    }

    #[tokio::test]
    async fn main_input_wait_follows_the_original_task_until_private_handback() {
        use crate::state::assistance::{
            Reason,
            tests::{main_screen, phone},
        };
        let (_tmp, owner, agent, client) = phone();
        let viewer = ConnectionPermit::new(
            tokio_util::sync::CancellationToken::new(),
            client.subscription_client().cloned(),
        );
        let (sid, _, _) = agent.register_vd_stream(7);
        agent.attach_viewer(7, sid, &viewer);
        let req = agent
            .request_help(
                7,
                Reason::MainScreenInput,
                client.clone(),
                agent.act_commit(client.stop.clone()).unwrap(),
            )
            .await
            .unwrap();
        let ticket = req["request_id"].as_str();
        let params: HandoffParams = serde_json::from_value(req["handoff"].clone()).unwrap();
        assert_eq!(params.request_id.as_deref(), ticket);
        assert!(ticket.is_some());
        let decision = |card: &serde_json::Value, action: &str| {
            serde_json::from_value(json!({
                "request":card["request"], "sha384":card["sha384"], "help_action":action
            }))
            .unwrap()
        };
        let pending = owner.approval_list().pop().unwrap();
        assert!(pending["operation"]["viewer_check"].is_null());
        assert_eq!(pending["operation"]["reason"], "main_screen_input");
        assert!(
            owner
                .decide_help(decision(&pending, "take_with_viewer"))
                .await
                .is_err()
        );
        let short = Duration::from_millis(10);
        let wait = agent.wait_for_help(7, &client, Duration::from_secs(30), ticket);
        tokio::pin!(wait);
        assert!(tokio::time::timeout(short, &mut wait).await.is_err());
        owner.decide_help(decision(&pending, "take")).await.unwrap();
        let live = owner.approval_list().pop().unwrap();
        let app = "org.example.calculator";
        main_screen(&owner, app, false);
        assert_eq!(
            owner
                .decide_help(decision(&live, "return"))
                .await
                .unwrap_err()
                .to_string(),
            "FOREGROUND_CONFLICT"
        );
        owner
            .handle_shell_event(ShellHelperEvent::VdTaskHandoff {
                display_id: 7,
                task_id: 11,
                new_display_id: 0,
            })
            .await;
        assert!(agent.active_vds().is_empty());
        let moved = owner.approval_list().pop().unwrap();
        assert_ne!(live["request"], moved["request"]);
        assert_eq!(moved["operation"]["on_phone"], true);
        assert_eq!(moved["operation"]["view_only"], false);
        assert!(owner.decide_help(decision(&live, "return")).await.is_err());
        let mut bad = moved.clone();
        bad["sha384"] = "00".repeat(48).into();
        assert!(owner.decide_help(decision(&bad, "return")).await.is_err());
        assert!(owner.decide_help(decision(&moved, "take")).await.is_err());
        let other = owner.for_identity(Some("other".into()));
        assert!(other.phone_help_status(7, &client).is_none());
        assert!(other.check_tracked_vd_app_conflict(app, None).is_err());
        assert!(agent.check_app(app).is_err());
        let old_key = VdHandoff {
            display_id: 7,
            closed_at_ms: agent.recent_vd_tombstone(7).unwrap().closed_at_ms,
        };
        assert!(!agent.has_handoff(old_key));
        assert!(agent.reopen_handoff(old_key).await.is_err());
        assert!(
            agent
                .wait_for_help(7, &client, short, Some(&"00".repeat(32)))
                .await
                .is_err()
        );
        assert!(
            agent
                .wait_for_help(7, &viewer, short, ticket)
                .await
                .is_err()
        );
        let held = agent
            .wait_for_help(7, &client, short, ticket)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(held["status"], "owner_assisting");
        assert_eq!(held["on_phone"], true);
        assert_eq!(held["can_reopen"], false);
        assert_eq!(held["handoff"], req["handoff"]);
        assert!(!held.to_string().contains(app));
        assert!(agent.phone_help_status(7, &viewer).unwrap()["handoff"]["request_id"].is_null());
        for (pkg, locked, err) in [
            (app, false, "FOREGROUND_CONFLICT"),
            ("example.home", true, "PHONE_LOCKED"),
        ] {
            main_screen(&owner, pkg, locked);
            assert_eq!(
                owner
                    .decide_help(decision(&moved, "return"))
                    .await
                    .unwrap_err()
                    .to_string(),
                err
            );
            assert!(tokio::time::timeout(short, &mut wait).await.is_err());
        }
        main_screen(&owner, "example.home", false);
        owner.decide_help(decision(&moved, "return")).await.unwrap();
        assert!(
            tokio::time::timeout(short, wait)
                .await
                .unwrap()
                .unwrap()
                .is_none()
        );
        assert!(owner.approval_list().is_empty());
        assert!(owner.decide_help(decision(&moved, "return")).await.is_err());
        assert!(agent.active_vds().is_empty());
        let returned = handoff_status(&agent, 7)
            .unwrap()
            .structured_content
            .unwrap();
        assert_eq!(returned["last_help"], "returned");
        assert_eq!(returned["next"], "handoff_reopen");
        assert_eq!(
            returned["handoff"],
            json!({"op":"reopen","display_id":7,"closed_at_ms":old_key.closed_at_ms})
        );
        assert!(agent.has_handoff(old_key));
        assert!(!other.has_handoff(old_key));
        assert!(agent.check_app(app).is_ok());
        assert!(
            agent
                .wait_for_help(7, &client, short, ticket)
                .await
                .unwrap()
                .is_none()
        );
        assert!(!returned.to_string().contains("example.home"));
    }

    #[tokio::test]
    async fn scoped_batch_and_handoff_reject_foreign_or_stale_targets() {
        let dir = tempfile::tempdir().unwrap();
        let paths = ModePaths::for_mode(RuntimeMode::Shell, Some(dir.path()));
        paths.ensure_dirs().unwrap();
        let phone = DaemonState::new(
            RuntimeMode::Shell,
            paths,
            DaemonConfig::default(),
            Zeroizing::new([0x55; 32]),
            vec![],
        )
        .unwrap();
        let a = phone.for_identity(Some("a".into()));
        let b = phone.for_identity(Some("b".into()));
        a.insert_vd_entry(ManagedVdEntry {
            owner: Some("a".into()),
            display_id: 7,
            name: "private".into(),
            width: 600,
            height: 960,
            dpi: 280,
            allow_lockscreen_vd: false,
            foreground_pkg: Some("example.clock".into()),
            app_label: None,
            icon_sha256: None,
            icon_png_b64: None,
            input: Default::default(),
            human_yield_until_ms: 0,
            human_locked: false,
            app_exited: false,
            app_epoch: 1,
            last_used_ms: 0,
            worker_gen: phone.android.worker_generation(),
            created_seq: 0,
        })
        .unwrap();
        let original = target(&a, 7).unwrap();
        phone.snapshots.insert(crate::screen_tree::make_snapshot(
            "test_primary".into(),
            0,
            0,
            "example.clock".into(),
            600,
            960,
            vec![],
        ));
        let mixed = plan(json!([
            {"op":"press_key","key":"back"},
            {"op":"tap","snapshot_id":"test_primary","eid":1}
        ]));
        let last = &mixed.steps[1].action;
        let rejected = last
            .validate_target(&a, 7, "example.clock", &original)
            .unwrap_err();
        assert_eq!(rejected.message, "SNAPSHOT_EXPIRED_OR_NOT_FOUND");
        let rejected = last
            .validate_target(&phone, 7, "example.clock", &original)
            .unwrap_err();
        assert_eq!(rejected.message, "DISPLAY_ID_MISMATCH");
        assert_eq!(target(&b, 7), Err("INVALID_DISPLAY_ID"));
        assert!(handoff_status(&b, 7).is_err());
        a.set_vd_human_lock(7, true).unwrap();
        assert_eq!(target(&a, 7), Err("VD_HUMAN_LOCKED"));
        let status = handoff_status(&a, 7).unwrap().structured_content.unwrap();
        assert_eq!(status["status"], "human_control");
        a.set_vd_human_lock(7, false).unwrap();
        phone.vds.write().get_mut(&7).unwrap().app_epoch += 1;
        assert_ne!(target(&a, 7).unwrap(), original);
        phone
            .handle_shell_event(ShellHelperEvent::VdTaskHandoff {
                display_id: 7,
                task_id: 1,
                new_display_id: 0,
            })
            .await;
        let status = handoff_status(&a, 7).unwrap().structured_content.unwrap();
        assert!(!status.to_string().contains("example.clock"));
        assert_eq!(status["can_reopen"], true);
        assert_eq!(target(&a, 7), Err("VD_HANDED_OFF_TO_USER"));
        assert_eq!(target(&b, 7), Err("INVALID_DISPLAY_ID"));
        assert!(handoff_status(&b, 7).is_err());
        let key = VdHandoff {
            display_id: 7,
            closed_at_ms: status["closed_at_ms"].as_i64().unwrap(),
        };
        assert!(a.has_handoff(key));
        assert!(!b.has_handoff(key));
        assert!(!a.has_handoff(VdHandoff {
            closed_at_ms: key.closed_at_ms - 1,
            ..key
        }));
        phone.store.shutdown();
    }
}
