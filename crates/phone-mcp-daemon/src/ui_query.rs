//! Scoped screen observation for read-only queries and Act target resolution.
use std::time::Duration;

use anyhow::{Result, ensure};
use phone_mcp_core::{
    config::{AllowedClients, IdentityPolicy},
    pqc::{hex_encode, random_bytes},
    safety,
    types::{TlsSessionAuth, UiElement},
};
use rmcp::ErrorData as McpError;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

use crate::{
    actuation::resolve_display_dimensions,
    gate::{self, DeviceWindowState},
    screen_tree::{CachedSnapshot, PruneOptions, make_snapshot},
    state::{DaemonState, ManagedVdEntry, now_epoch_ms},
};

const MAX_NODES: usize = 1000;
const POLL_INTERVAL: Duration = Duration::from_millis(200);
pub(crate) const TREE_UNAVAILABLE: &str =
    "SCREEN_TREE_UNAVAILABLE: use get_screen_image with som_overlay=false";

/// Match all supplied attributes on one visible element. Strings are case-sensitive.
#[derive(Debug, Default, Clone, PartialEq, Eq, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct Selector {
    pub text: Option<String>,
    pub text_contains: Option<String>,
    pub desc: Option<String>,
    pub desc_contains: Option<String>,
    /// Short resource ID as returned in the tree, e.g. "start".
    pub res_id: Option<String>,
    pub class_short: Option<String>,
    pub clickable: Option<bool>,
    pub scrollable: Option<bool>,
    pub editable: Option<bool>,
    pub enabled: Option<bool>,
    pub checked: Option<bool>,
}

impl Selector {
    pub(crate) fn validate(&self) -> Result<()> {
        ensure!(self != &Self::default(), "EMPTY_SELECTOR");
        for value in [
            &self.text,
            &self.text_contains,
            &self.desc,
            &self.desc_contains,
            &self.res_id,
            &self.class_short,
        ]
        .into_iter()
        .flatten()
        {
            ensure!(
                !value.trim().is_empty() && value.len() <= 1024,
                "INVALID_SELECTOR: use nonblank strings up to 1024 bytes"
            );
        }
        Ok(())
    }

    pub(crate) fn matches(&self, el: &UiElement) -> bool {
        let exact = |query: Option<&str>, value: Option<&str>| query.is_none() || query == value;
        let contains = |query: Option<&str>, value: Option<&str>| {
            query.is_none_or(|q| value.is_some_and(|v| v.contains(q)))
        };
        exact(self.text.as_deref(), el.text.as_deref())
            && contains(self.text_contains.as_deref(), el.text.as_deref())
            && exact(self.desc.as_deref(), el.desc.as_deref())
            && contains(self.desc_contains.as_deref(), el.desc.as_deref())
            && exact(self.res_id.as_deref(), el.res_id.as_deref())
            && exact(self.class_short.as_deref(), Some(&el.class_short))
            && self.clickable.is_none_or(|v| el.clickable == v)
            && self.scrollable.is_none_or(|v| el.scrollable == v)
            && self.editable.is_none_or(|v| el.editable == v)
            && self.enabled.is_none_or(|v| el.enabled == v)
            && self.checked.is_none_or(|v| el.checked == Some(v))
    }
}

pub(crate) fn changed(before: &CachedSnapshot, after: &CachedSnapshot) -> bool {
    before.display_id != after.display_id
        || before.foreground_pkg != after.foreground_pkg
        || before.layout_id != after.layout_id
        || before.display_w != after.display_w
        || before.display_h != after.display_h
        || before.elements != after.elements
}

#[derive(PartialEq, Eq)]
pub(crate) struct DisplayInstance {
    owner: Option<String>,
    created_seq: u64,
    worker_gen: u64,
    app_epoch: u64,
    dimensions: (u32, u32),
    layout_id: Option<String>,
}

fn instance(state: &DaemonState, display_id: u32) -> Result<Option<DisplayInstance>, McpError> {
    if display_id == 0 && !state.is_identity_scoped() {
        return Ok(None);
    }
    let Some(vd) = state.active_vd(display_id) else {
        if state.is_identity_scoped() && state.recent_vd_tombstone(display_id).is_none() {
            return Err(McpError::invalid_request(
                "INVALID_DISPLAY_ID: select your own virtual display",
                None,
            ));
        }
        return Err(McpError::invalid_request(
            state.format_inactive_vd_error(display_id),
            None,
        ));
    };
    if vd.input.help.is_some() {
        return Err(McpError::invalid_request("OWNER_ASSISTANCE", None));
    }
    Ok(Some(DisplayInstance::from(&vd)))
}

impl From<&ManagedVdEntry> for DisplayInstance {
    fn from(vd: &ManagedVdEntry) -> Self {
        Self {
            owner: vd.owner.clone(),
            created_seq: vd.created_seq,
            worker_gen: vd.worker_gen,
            app_epoch: vd.app_epoch,
            dimensions: (vd.width, vd.height),
            layout_id: vd.input.layout_id.clone(),
        }
    }
}

/// Hold the identity of a display and its foreground across an Android read.
pub(crate) struct CaptureContext {
    generation: Option<DisplayInstance>,
    pub(crate) window: DeviceWindowState,
}

impl CaptureContext {
    pub(crate) fn dimensions(&self) -> Option<(u32, u32)> {
        self.generation.as_ref().map(|vd| vd.dimensions)
    }

    pub(crate) fn layout_id(&self) -> Option<&str> {
        self.generation.as_ref()?.layout_id.as_deref()
    }

    pub(crate) fn observed(&self, state: &DaemonState) -> Result<(), McpError> {
        if let Some(expected) = &self.generation {
            state.observed_screen(self.window.display_id, expected)?;
        }
        Ok(())
    }

    pub(crate) async fn recheck(&self, state: &DaemonState) -> Result<(), McpError> {
        let latest = begin_capture(state, self.window.display_id).await?;
        self.verify(&latest)
    }

    fn verify(&self, latest: &Self) -> Result<(), McpError> {
        if self.generation != latest.generation
            || self.window.display_id != latest.window.display_id
        {
            return Err(McpError::invalid_request("DISPLAY_CHANGED", None));
        }
        if self.window.foreground_pkg != latest.window.foreground_pkg
            || self.window.foreground_activity != latest.window.foreground_activity
        {
            return Err(McpError::invalid_request(
                "SNAPSHOT_FOREGROUND_CHANGED",
                None,
            ));
        }
        Ok(())
    }
}

pub(crate) async fn begin_capture(
    state: &DaemonState,
    display_id: u32,
) -> Result<CaptureContext, McpError> {
    let _layout = state.read_layout(display_id).await;
    let before = instance(state, display_id)?;
    if display_id > 0 {
        state.touch_vd(display_id);
    }
    let window = gate::check_display_context(
        display_id,
        before.as_ref().map(|_| display_id),
        state.effective_vd_allow_lockscreen(display_id),
    )
    .await
    .map_err(|e| {
        let reason = e.to_string();
        if state.is_identity_scoped() && reason.starts_with("BLOCKED_SENSITIVE_CONTEXT") {
            // The gate may include an activity title outside this agent's app list.
            McpError::invalid_request("BLOCKED_SENSITIVE_CONTEXT", None)
        } else {
            McpError::invalid_request(reason, None)
        }
    })?;
    if instance(state, display_id)? != before {
        return Err(McpError::invalid_request("DISPLAY_CHANGED", None));
    }
    if safety::is_self_package(&window.foreground_pkg)
        || window
            .visible_windows
            .iter()
            .any(|w| w.is_on_screen && safety::is_self_package(&w.package))
    {
        return Err(McpError::invalid_request("BLOCKED_SENSITIVE_CONTEXT", None));
    }
    state
        .check_window_apps(&window)
        .map_err(|e| McpError::invalid_request(e.to_string(), None))?;
    Ok(CaptureContext {
        generation: before,
        window,
    })
}

/// No cache mutation here. Only publish a snapshot when the caller is ready
/// to return its ID, so polling does not evict other agents' snapshots.
pub(crate) async fn capture_with_options(
    state: &DaemonState,
    display_id: u32,
    options: PruneOptions,
) -> Result<(CachedSnapshot, &'static str), McpError> {
    let before = begin_capture(state, display_id).await?;
    capture_tree(state, &before, options)
        .await?
        .ok_or_else(|| McpError::invalid_request(TREE_UNAVAILABLE, None))
}

/// Keep the original display instance and foreground for an optional frame.
pub(crate) async fn capture_tree(
    state: &DaemonState,
    before: &CaptureContext,
    options: PruneOptions,
) -> Result<Option<(CachedSnapshot, &'static str)>, McpError> {
    let display_id = before.window.display_id;
    let (width, height) = match before.dimensions() {
        Some(dimensions) => dimensions,
        None => resolve_display_dimensions(state, display_id).await,
    };
    let dump = state
        .android
        .dump_screen_tree(display_id, options)
        .await
        .map_err(|e| {
            // Never forward a partial Android response in a parse error.
            let reason = if e.to_string().starts_with("SHELL_HELPER_TIMEOUT:") {
                "SHELL_HELPER_TIMEOUT: screen tree unavailable"
            } else {
                TREE_UNAVAILABLE
            };
            McpError::internal_error(reason, None)
        })?;
    before.recheck(state).await?;
    if dump.package.is_empty() {
        // No application root on this display. Only the explicit image
        // option can use the separately gated frame. Never mint a snapshot.
        if dump.elements.is_empty() && !dump.truncated {
            return Ok(None);
        }
        return Err(McpError::invalid_request(TREE_UNAVAILABLE, None));
    }
    if safety::is_hard_denied_package(&dump.package) {
        return Err(McpError::invalid_request("BLOCKED_SENSITIVE_CONTEXT", None));
    }
    if dump.package != before.window.foreground_pkg {
        return Err(McpError::invalid_request(
            "SNAPSHOT_FOREGROUND_CHANGED",
            None,
        ));
    }
    let rnd = random_bytes::<6>().map_err(|e| McpError::internal_error(e.to_string(), None))?;
    let mut snapshot = make_snapshot(
        format!("snap_{}", hex_encode(rnd.as_ref())),
        now_epoch_ms(),
        display_id,
        dump.package,
        width,
        height,
        dump.elements,
    );
    snapshot.layout_id = before.layout_id().map(str::to_owned);
    snapshot.options = options;
    snapshot.truncated = dump.truncated;
    Ok(Some((snapshot, dump.source)))
}

/// Use the largest visible tree for matching. An incomplete search cannot
/// establish either uniqueness or absence.
pub(crate) async fn capture(
    state: &DaemonState,
    display_id: u32,
) -> Result<CachedSnapshot, McpError> {
    let (snapshot, _) = capture_with_options(
        state,
        display_id,
        PruneOptions {
            max_nodes: MAX_NODES,
            ..Default::default()
        },
    )
    .await?;
    if snapshot.truncated || snapshot.elements.len() >= MAX_NODES {
        return Err(McpError::invalid_request("SCREEN_TREE_INCOMPLETE", None));
    }
    Ok(snapshot)
}

#[derive(Clone, Copy, Debug, Default, Deserialize, JsonSchema, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
enum Condition {
    #[default]
    Present,
    Unique,
    Gone,
    Changed,
    Foreground,
    Editor,
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct WaitForParams {
    /// Managed display ID. Provide this unless using a baseline snapshot.
    display_id: Option<u32>,
    /// present/unique/gone for a selector, changed since a snapshot, foreground for an app,
    /// or editor to check for a focused non-password field without tapping or typing.
    #[serde(default)]
    condition: Condition,
    /// Required for present, unique and gone. All fields must match the same visible element.
    selector: Option<Selector>,
    /// Exact target foreground package. Required for foreground and editor.
    package: Option<String>,
    /// Baseline for changed. The original tree filters and node limit are preserved.
    snapshot_id: Option<String>,
    /// Polling budget in milliseconds (default 3000, max 15000). Zero samples once.
    #[serde(default = "default_timeout")]
    timeout_ms: u32,
    /// Require the same matching controls and bounds across samples for this many ms.
    /// For tree conditions only. Zero accepts the first match. Cannot exceed timeout_ms.
    #[serde(default)]
    stable_ms: u32,
    /// Return 1..50 matching elements (default 10). count includes all matches.
    #[serde(default = "default_limit")]
    limit: usize,
}

fn default_timeout() -> u32 {
    3000
}
fn default_limit() -> usize {
    10
}

impl WaitForParams {
    fn validate(&self) -> Result<()> {
        ensure!((1..=50).contains(&self.limit), "limit must be 1..50");
        ensure!(self.timeout_ms <= 15000, "timeout_ms must be 0..15000");
        ensure!(
            self.stable_ms <= self.timeout_ms,
            "stable_ms exceeds timeout_ms"
        );
        ensure!(
            self.selector.is_some()
                == matches!(
                    self.condition,
                    Condition::Present | Condition::Unique | Condition::Gone
                ),
            "selector is required only for present, unique and gone"
        );
        ensure!(
            self.snapshot_id.is_some() == (self.condition == Condition::Changed),
            "snapshot_id is required only for changed"
        );
        ensure!(
            !matches!(self.condition, Condition::Foreground | Condition::Editor)
                || self.package.is_some(),
            "foreground and editor require package"
        );
        ensure!(
            self.stable_ms == 0
                || !matches!(self.condition, Condition::Foreground | Condition::Editor),
            "stable_ms requires a tree condition"
        );
        if let Some(selector) = &self.selector {
            selector.validate()?;
        }
        if let Some(package) = &self.package {
            ensure!(
                !package.trim().is_empty() && package.len() <= 255,
                "invalid package"
            );
            ensure!(
                !safety::is_hard_denied_package(package) && !safety::is_self_package(package),
                "BLOCKED_SENSITIVE_CONTEXT"
            );
        }
        Ok(())
    }

    fn evaluate<'a>(
        &self,
        snapshot: &'a CachedSnapshot,
        baseline: Option<&CachedSnapshot>,
        elapsed: Duration,
    ) -> Result<Observation<'a>, McpError> {
        let package_matches = self
            .package
            .as_ref()
            .is_none_or(|pkg| pkg == &snapshot.foreground_pkg);
        // Losing the tree during a transition is not evidence that the
        // previous screen changed or that a particular control disappeared.
        if snapshot.truncated || baseline.is_some_and(|s| s.truncated) {
            return Err(McpError::invalid_request("SCREEN_TREE_INCOMPLETE", None));
        }
        if snapshot.elements.is_empty() || baseline.is_some_and(|s| s.elements.is_empty()) {
            return Err(McpError::invalid_request(TREE_UNAVAILABLE, None));
        }
        let mut count = 0;
        let mut elements = Vec::new();
        if package_matches {
            for el in &snapshot.elements {
                if self
                    .selector
                    .as_ref()
                    .is_none_or(|selector| selector.matches(el))
                {
                    count += 1;
                    if elements.len() < self.limit {
                        elements.push(el);
                    }
                }
            }
        }
        let matched = package_matches
            && match self.condition {
                Condition::Present => count > 0,
                Condition::Unique => count == 1,
                Condition::Gone => count == 0,
                Condition::Changed => baseline.is_some_and(|before| changed(before, snapshot)),
                Condition::Foreground | Condition::Editor => unreachable!("not a tree observation"),
            };
        Ok(Observation {
            matched,
            editor: None,
            timed_out: !matched,
            display_id: snapshot.display_id,
            foreground_pkg: &snapshot.foreground_pkg,
            snapshot_id: Some(&snapshot.snapshot_id),
            layout_id: snapshot.layout_id.as_deref(),
            elements,
            count,
            elapsed_ms: elapsed.as_millis(),
        })
    }

    fn foreground<'a>(&self, window: &'a DeviceWindowState, elapsed: Duration) -> Observation<'a> {
        let matched = self.package.as_ref() == Some(&window.foreground_pkg);
        Observation {
            matched,
            editor: None,
            timed_out: !matched,
            display_id: window.display_id,
            foreground_pkg: &window.foreground_pkg,
            snapshot_id: None,
            layout_id: None,
            elements: Vec::new(),
            count: 0,
            elapsed_ms: elapsed.as_millis(),
        }
    }
}

#[derive(Serialize)]
struct Observation<'a> {
    matched: bool,
    timed_out: bool,
    #[serde(flatten)]
    editor: Option<serde_json::Value>,
    display_id: u32,
    foreground_pkg: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    snapshot_id: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    layout_id: Option<&'a str>,
    elements: Vec<&'a UiElement>,
    count: usize,
    elapsed_ms: u128,
}

/// Compare every match, even beyond the response limit. EIDs are allocated
/// per snapshot and can shift when an unrelated control changes.
#[derive(PartialEq)]
struct MatchFrame {
    package: String,
    layout: Option<String>,
    size: (u32, u32),
    elements: Vec<UiElement>,
}

impl MatchFrame {
    fn from_tree(tree: &CachedSnapshot, selector: Option<&Selector>) -> Self {
        let elements = tree
            .elements
            .iter()
            .filter(|el| selector.is_none_or(|s| s.matches(el)))
            .cloned()
            .map(|mut el| {
                el.eid = 0;
                el
            })
            .collect();
        Self {
            package: tree.foreground_pkg.clone(),
            layout: tree.layout_id.clone(),
            size: (tree.display_w, tree.display_h),
            elements,
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum EditorState {
    Focused,
    Unverified,
    TreeUnavailable,
    Busy,
    WrongForeground,
}

impl EditorState {
    // A suggestion is never a grant or a continuation. Only an explicit
    // observation or a single tap can lead to a request for typing help.
    pub(crate) fn report(
        self,
        state: &DaemonState,
        display: u32,
        pkg: &str,
        suggest: bool,
    ) -> serde_json::Value {
        use serde_json::json;
        let mut report = json!({"editor_state": self});
        if suggest && self == Self::TreeUnavailable {
            report["auto_retry"] = false.into();
            match state.input_help(
                display,
                Some(pkg),
                crate::state::assistance::Reason::MainScreenInput,
            ) {
                Ok(arguments) => {
                    report["next"] = "handoff_request_help".into();
                    report["handoff"] = arguments;
                }
                Err(next) => report["next"] = next.into(),
            }
        }
        report
    }
}

pub(crate) async fn check_editor(
    state: &DaemonState,
    capture: &CaptureContext,
) -> Result<EditorState, McpError> {
    let window = &capture.window;
    let result = state.android.edit_focused_node(serde_json::json!({
        "cmd":"agent-edit", "op":"check", "display_id":window.display_id, "package":window.foreground_pkg
    })).await;
    capture.recheck(state).await?;
    editor_result(result)
}

fn editor_result(result: Result<serde_json::Value>) -> Result<EditorState, McpError> {
    // Never accept an edit token or a generic success from a mismatched helper.
    match result {
        Ok(v) if v == serde_json::json!({"ok":true, "focused":true}) => Ok(EditorState::Focused),
        Err(e) => match e.to_string().as_str() {
            "EDITOR_TREE_UNAVAILABLE" => Ok(EditorState::TreeUnavailable),
            "NO_FOCUSED_EDITOR" => Ok(EditorState::Unverified),
            "EDITOR_BUSY" => Ok(EditorState::Busy),
            "EDITOR_CHANGED" => Err(McpError::invalid_request("EDITOR_CHANGED", None)),
            _ => Err(McpError::invalid_request("EDITOR_CHECK_FAILED", None)),
        },
        _ => Err(McpError::invalid_request("EDITOR_CHECK_FAILED", None)),
    }
}

pub(crate) fn lookup_snapshot(
    state: &DaemonState,
    id: &str,
    display_id: Option<u32>,
) -> Result<CachedSnapshot, McpError> {
    let snapshot = state
        .snapshots
        .get(id)
        .filter(|s| state.can_access_display(s.display_id))
        .ok_or_else(|| McpError::invalid_params("SNAPSHOT_EXPIRED_OR_NOT_FOUND", None))?;
    if display_id.is_some_and(|d| d != snapshot.display_id) {
        return Err(McpError::invalid_params("DISPLAY_ID_MISMATCH", None));
    }
    Ok(snapshot)
}

// A wait spans multiple independent observations. Recheck the exact leaf,
// including its role, expiry and policy, even if connection teardown is delayed.
fn current_policy(state: &DaemonState, auth: &TlsSessionAuth) -> Result<IdentityPolicy, McpError> {
    let denied = || McpError::invalid_request("AGENT_AUTHORIZATION_CHANGED", None);
    let allowed = AllowedClients::load(&state.paths.allowed_clients_path).map_err(|_| denied())?;
    allowed
        .find_by_sha384(&auth.cert_sha384)
        .filter(|entry| {
            entry.role == auth.role
                && entry.scope() == auth.identity_scope
                && state.identity_scope() == Some(entry.scope())
                && entry.policy.display() != phone_mcp_core::config::DisplayAccess::Off
        })
        .map(|entry| entry.policy.clone())
        .ok_or_else(denied)
}

pub(crate) async fn wait_for(
    state: &DaemonState,
    params: WaitForParams,
    auth: &TlsSessionAuth,
    cancel: &CancellationToken,
) -> Result<String, McpError> {
    poll(
        state,
        params,
        auth,
        cancel,
        |display_id, options| async move {
            if let Some(options) = options {
                Ok(capture_with_options(state, display_id, options).await?.0)
            } else {
                capture(state, display_id).await
            }
        },
    )
    .await
}

async fn poll<F: Future<Output = Result<CachedSnapshot, McpError>>>(
    state: &DaemonState,
    params: WaitForParams,
    auth: &TlsSessionAuth,
    cancel: &CancellationToken,
    mut observe: impl FnMut(u32, Option<PruneOptions>) -> F,
) -> Result<String, McpError> {
    params
        .validate()
        .map_err(|e| McpError::invalid_params(e.to_string(), None))?;
    let policy = current_policy(state, auth)?;
    if let Some(pkg) = &params.package
        && !policy.allows(pkg)
    {
        if phone_mcp_core::safety::is_capture_denied_package(pkg) {
            return Err(McpError::invalid_request("APP_NOT_ALLOWED", None));
        }
        return Err(crate::mcp_access::Setting::Apps.error(state, None));
    }
    let baseline = params
        .snapshot_id
        .as_deref()
        .map(|sid| lookup_snapshot(state, sid, params.display_id))
        .transpose()?;
    let display_id = params
        .display_id
        .or_else(|| baseline.as_ref().map(|s| s.display_id))
        .unwrap_or(0);
    // App changes between samples are expected. A recycled display ID must
    // never move an outstanding wait onto a different display.
    let identity = || -> Result<_, McpError> {
        let vd = instance(state, display_id)?;
        if vd
            .as_ref()
            .is_none_or(|v| v.owner.as_deref() != Some(&auth.identity_scope))
        {
            return Err(McpError::invalid_request("INVALID_DISPLAY_ID", None));
        }
        Ok(vd.map(|v| (v.created_seq, v.worker_gen)))
    };
    let expected = identity()?;
    let check = || {
        if cancel.is_cancelled() {
            return Err(McpError::invalid_request("OPERATION_CANCELLED", None));
        }
        if current_policy(state, auth)? != policy {
            return Err(McpError::invalid_request(
                "AGENT_AUTHORIZATION_CHANGED",
                None,
            ));
        }
        if identity()? != expected {
            return Err(McpError::invalid_request("DISPLAY_CHANGED", None));
        }
        if baseline
            .as_ref()
            .is_some_and(|s| state.snapshots.get(&s.snapshot_id).is_none())
        {
            return Err(McpError::invalid_params(
                "SNAPSHOT_EXPIRED_OR_NOT_FOUND",
                None,
            ));
        }
        Ok(())
    };
    let start = Instant::now();
    let deadline = start + Duration::from_millis(params.timeout_ms.into());
    let mut stable: Option<(MatchFrame, Instant)> = None;
    loop {
        check()?;
        // Let each bounded ShellHelper read finish. Cancelling a worker
        // transaction mid-frame would invalidate unrelated virtual displays.
        let snapshot = if matches!(params.condition, Condition::Foreground | Condition::Editor) {
            None
        } else {
            match observe(display_id, baseline.as_ref().map(|s| s.options)).await {
                Ok(tree) => Some(tree),
                // Animated transitions can expose a partial subtree. Only a
                // complete subsequent read can establish a match or absence.
                Err(e)
                    if e.message == "SCREEN_TREE_INCOMPLETE"
                        && Instant::now() + POLL_INTERVAL < deadline =>
                {
                    stable = None;
                    check()?;
                    tokio::select! {
                        _ = cancel.cancelled() => return Err(McpError::invalid_request("OPERATION_CANCELLED",None)),
                        _ = tokio::time::sleep(POLL_INTERVAL) => continue,
                    }
                }
                Err(e) => return Err(e),
            }
        };
        let capture;
        let mut editor = None;
        let mut observation = if let Some(tree) = &snapshot {
            let mut result = params.evaluate(tree, baseline.as_ref(), start.elapsed())?;
            if !result.matched {
                stable = None;
            } else if params.stable_ms > 0 {
                let current = MatchFrame::from_tree(tree, params.selector.as_ref());
                result.matched = match &stable {
                    Some((last, since)) if *last == current => {
                        since.elapsed() >= Duration::from_millis(params.stable_ms.into())
                    }
                    _ => {
                        stable = Some((current, Instant::now()));
                        false
                    }
                };
                result.timed_out = !result.matched;
            }
            result
        } else {
            // Neither the foreground package nor a verified editor proves
            // a complete tree. Never synthesize a snapshot for these checks.
            capture = begin_capture(state, display_id).await?;
            let mut result = params.foreground(&capture.window, start.elapsed());
            if params.condition == Condition::Editor {
                let status = if result.matched {
                    check()?;
                    check_editor(state, &capture).await?
                } else {
                    EditorState::WrongForeground
                };
                editor = Some(status);
                result.matched = status == EditorState::Focused;
                result.timed_out = !result.matched;
                result.elapsed_ms = start.elapsed().as_millis();
            }
            result
        };
        check()?;
        if observation.matched || Instant::now() >= deadline {
            observation.editor = editor
                .map(|status| status.report(state, display_id, observation.foreground_pkg, true));
            let json = serde_json::to_string(&observation)
                .map_err(|_| McpError::internal_error("invalid observation", None))?;
            if let Some(snapshot) = snapshot {
                state.publish_snapshot(snapshot)?;
            }
            return Ok(json);
        }
        tokio::select! {
            _ = cancel.cancelled() => return Err(McpError::invalid_request("OPERATION_CANCELLED", None)),
            _ = tokio::time::sleep_until(deadline.min(Instant::now() + POLL_INTERVAL)) => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use phone_mcp_core::types::ClientRole;
    use serde_json::{Value, json};
    use std::future::ready;
    use tempfile::TempDir;
    use zeroize::Zeroizing;

    fn setup() -> (TempDir, DaemonState, TlsSessionAuth) {
        let (dir, state, mut display) = crate::actuation::tests::test_display();
        let auth = TlsSessionAuth {
            identity_scope: "08".repeat(48),
            cert_sha384: [7; 48],
            cert_sha384_hex: "07".repeat(48),
            client_cert_der: vec![],
            client_label: "test".into(),
            role: ClientRole::Readonly,
            exporter_key: Zeroizing::new([0; 32]),
        };
        let mut clients = AllowedClients::default();
        clients.add_pair(
            "test",
            &auth.cert_sha384_hex,
            &auth.identity_scope,
            Default::default(),
            None,
            None,
        );
        clients.save(&state.paths.allowed_clients_path).unwrap();
        let state = state.for_identity(Some(auth.identity_scope.clone()));
        display.owner = Some(auth.identity_scope.clone());
        display.width = 720;
        display.height = 1280;
        state.insert_vd_entry(display).unwrap();
        (dir, state, auth)
    }

    fn sample(id: &str, labels: &[&str]) -> CachedSnapshot {
        let elements = labels
            .iter()
            .enumerate()
            .map(|(i, label)| UiElement {
                eid: i as u32 + 1,
                class_short: "Button".into(),
                text: Some((*label).into()),
                desc: Some("Start timer".into()),
                res_id: Some("start".into()),
                bounds: [0, 0, 100, 200],
                center: [50, 100],
                clickable: true,
                scrollable: false,
                editable: false,
                checked: None,
                enabled: true,
            })
            .collect();
        make_snapshot(
            id.into(),
            now_epoch_ms(),
            7,
            "test.clock".into(),
            720,
            1280,
            elements,
        )
    }

    fn params(value: Value) -> WaitForParams {
        serde_json::from_value(value).unwrap()
    }

    #[test]
    fn selector_requires_a_nonempty_unambiguous_schema_and_matches_conjunctively() {
        assert!(
            serde_json::from_value::<Selector>(json!({"clickable":true,"label":"start"})).is_err()
        );
        for invalid in [
            json!({}),
            json!({"text":"   "}),
            json!({"desc_contains":""}),
            json!({"res_id": "x".repeat(1025)}),
        ] {
            assert!(
                serde_json::from_value::<Selector>(invalid)
                    .unwrap()
                    .validate()
                    .is_err()
            );
        }
        let selector: Selector = serde_json::from_value(json!({
            "text_contains":"计时", "desc":"Start timer", "desc_contains":"Start",
            "res_id":"start", "class_short":"Button", "enabled":true, "editable":false, "clickable":true
        })).unwrap();
        selector.validate().unwrap();
        let mut after = sample("a", &["新计时器", "秒表"]);
        assert!(selector.matches(&after.elements[0]));
        assert!(!selector.matches(&after.elements[1]));
        after.elements[0].enabled = false;
        assert!(!selector.matches(&after.elements[0]));
        let unchecked = Selector {
            checked: Some(false),
            ..Default::default()
        };
        assert!(!unchecked.matches(&after.elements[0]));
        after.elements[0].checked = Some(false);
        assert!(unchecked.matches(&after.elements[0]));
    }

    #[test]
    fn wait_validates_combinations_and_budgets() {
        for invalid in [
            json!({}),
            json!({"condition":"foreground"}),
            json!({"condition":"editor"}),
            json!({"condition":"editor","package":"test.clock","selector":{"editable":true}}),
            json!({"condition":"editor","package":"test.clock","stable_ms":1}),
            json!({"condition":"unique"}),
            json!({"condition":"unique","selector":{"enabled":true},"timeout_ms":100,"stable_ms":101}),
            json!({"condition":"foreground","package":" "}),
            json!({"condition":"gone","selector":{}}),
            json!({"condition":"changed","selector":{"enabled":false}}),
            json!({"selector":{"enabled":true},"timeout_ms":15001}),
            json!({"selector":{"enabled":true},"limit":0}),
            json!({"selector":{"enabled":true},"limit":51}),
            json!({"condition":"foreground","package":"io.local.phonebridge"}),
        ] {
            assert!(params(invalid).validate().is_err());
        }
        assert!(serde_json::from_value::<WaitForParams>(json!({"condition":"absent"})).is_err());
    }

    #[test]
    fn an_unavailable_tree_cannot_prove_a_transition() {
        let before = sample("old", &["Field"]);
        let mut after = sample("new", &[]);
        let q = params(json!({"condition":"changed","snapshot_id":"old"}));
        assert!(q.evaluate(&after, Some(&before), Duration::ZERO).is_err());
        assert!(q.evaluate(&before, Some(&after), Duration::ZERO).is_err());
        after = sample("short", &["Other"]);
        after.truncated = true;
        assert!(q.evaluate(&after, Some(&before), Duration::ZERO).is_err());
    }

    #[test]
    fn gone_requires_a_visible_tree_and_the_requested_foreground() {
        let query =
            params(json!({"condition":"gone","selector":{"text":"Cancel"},"package":"test.clock"}));
        let mut tree = sample("a", &["Start"]);
        assert!(query.evaluate(&tree, None, Duration::ZERO).unwrap().matched);
        tree.foreground_pkg = "test.home".into();
        assert!(!query.evaluate(&tree, None, Duration::ZERO).unwrap().matched);
        assert!(
            query
                .evaluate(&sample("b", &[]), None, Duration::ZERO)
                .is_err()
        );
    }

    fn clock_window() -> DeviceWindowState {
        DeviceWindowState {
            display_id: 2,
            screen_on: true,
            locked: false,
            ce_unlocked: true,
            foreground_pkg: "test.clock".into(),
            foreground_activity: "test.clock.Main".into(),
            visible_windows: vec![],
            flag_secure: false,
        }
    }

    #[test]
    fn images_and_trees_must_keep_the_same_display_and_foreground() {
        let context = || CaptureContext {
            generation: Some(DisplayInstance {
                owner: Some("test".into()),
                created_seq: 3,
                worker_gen: 1,
                app_epoch: 2,
                dimensions: (720, 1280),
                layout_id: None,
            }),
            window: clock_window(),
        };
        let original = context();
        assert!(original.verify(&context()).is_ok());
        let mut switched = context();
        switched.window.foreground_activity = "test.clock.Dialog".into();
        assert!(original.verify(&switched).is_err());
        let mut recreated = context();
        recreated.generation.as_mut().unwrap().created_seq += 1;
        assert!(original.verify(&recreated).is_err());
        let mut reassigned = context();
        reassigned.generation.as_mut().unwrap().owner = Some("other".into());
        assert!(original.verify(&reassigned).is_err());
    }

    #[test]
    fn foreground_uses_only_the_package_and_never_fabricates_a_snapshot() {
        let query = params(json!({"condition":"foreground","package":"test.clock"}));
        let mut window = clock_window();
        let observed = serde_json::to_value(query.foreground(&window, Duration::ZERO)).unwrap();
        assert_eq!(observed["matched"], true);
        assert_eq!(observed["display_id"], 2);
        assert_eq!(observed["elements"], json!([]));
        assert!(observed.get("snapshot_id").is_none());
        window.foreground_pkg = "test.home".into();
        assert!(!query.foreground(&window, Duration::ZERO).matched);
        window.foreground_pkg.clear();
        assert!(!query.foreground(&window, Duration::ZERO).matched);
    }

    #[tokio::test]
    async fn agent_cannot_probe_the_owner_or_read_a_foreign_snapshot() {
        let (_dir, owner, _) = setup();
        owner.snapshots.insert(sample("owner", &["Start"]));
        let agent = owner.for_identity(Some("example".into()));
        let error = begin_capture(&agent, 0).await.err().unwrap();
        assert!(error.message.starts_with("INVALID_DISPLAY_ID"));
        let error = lookup_snapshot(&agent, "owner", None).unwrap_err();
        assert_eq!(error.message, "SNAPSHOT_EXPIRED_OR_NOT_FOUND");
        assert_eq!(
            lookup_snapshot(&owner, "owner", Some(8))
                .unwrap_err()
                .message,
            "DISPLAY_ID_MISMATCH"
        );
        owner.store.shutdown();
    }

    #[tokio::test(start_paused = true)]
    async fn unique_stability_ignores_eids_but_resets_on_motion_and_missing_samples() {
        let (_dir, state, auth) = setup();
        let query = params(
            json!({"display_id":7,"condition":"unique","selector":{"text":"Start"},
            "stable_ms":300,"limit":1}),
        );
        let mut probes = 0;
        let reply = poll(&state, query, &auth, &CancellationToken::new(), |_, _| {
            probes += 1;
            let tree = match probes {
                1 => sample("dup", &["Start", "Start"]),
                2 => {
                    let mut moving = sample("moving", &["Start"]);
                    moving.elements[0].bounds[1] += 10;
                    moving
                }
                3 => sample("stopped", &["Start"]),
                4 => {
                    return ready(Err(McpError::invalid_request(
                        "SCREEN_TREE_INCOMPLETE",
                        None,
                    )));
                }
                5 => sample("recover", &["Start"]),
                6 => sample("redraw", &["clock 10", "Start"]),
                _ => sample("done", &["clock 11", "Start"]),
            };
            ready(Ok(tree))
        })
        .await
        .unwrap();
        let data: Value = serde_json::from_str(&reply).unwrap();
        assert_eq!(probes, 7);
        assert_eq!(data["matched"], true);
        assert_eq!(data["elapsed_ms"], 1200);
        assert_eq!(data["snapshot_id"], "done");
        assert_eq!(data["elements"][0]["eid"], 2);
        assert!(state.snapshots.get("moving").is_none());
        assert!(state.snapshots.get("done").is_some());
        state.store.shutdown();
    }

    #[tokio::test(start_paused = true)]
    async fn response_limit_never_proves_uniqueness_or_stability() {
        let (_dir, state, auth) = setup();
        for condition in ["unique", "present"] {
            let query = params(
                json!({"display_id":7,"condition":condition,"selector":{"text":"Search"},
                "timeout_ms":600, "stable_ms":300, "limit":1}),
            );
            let mut probes = 0;
            let reply = poll(&state, query, &auth, &CancellationToken::new(), |_, _| {
                probes += 1;
                let mut sample = sample("dup", &["Search", "Search"]);
                sample.elements[1].bounds[1] += probes;
                ready(Ok(sample))
            })
            .await
            .unwrap();
            let data: Value = serde_json::from_str(&reply).unwrap();
            assert_eq!(data["count"], 2);
            assert_eq!(data["elements"].as_array().unwrap().len(), 1);
            assert_eq!(data["matched"], false);
            assert_eq!(data["timed_out"], true);
        }
        state.store.shutdown();
    }

    #[test]
    fn editor_assistance_respects_current_access_and_previous_handback() {
        let (_dir, mut state, _) = setup();
        let missing = editor_result(Err(anyhow::anyhow!("EDITOR_TREE_UNAVAILABLE"))).unwrap();
        assert_eq!(
            missing.report(&state, 7, "example.clock", true),
            json!({
                "editor_state": "tree_unavailable",
                "next":"ask_user_to_enter_text", "auto_retry":false
            })
        );
        state.mode = phone_mcp_core::types::RuntimeMode::Root;
        let result = missing.report(&state, 7, "example.clock", true);
        assert_eq!(result["next"], "handoff_request_help");
        assert_eq!(
            result["handoff"],
            json!({"op":"request_help","display_id":7,"reason":"main_screen_input"})
        );
        for (id, pkg, suggest) in [
            (0, "example.clock", true),
            (7, "other.app", true),
            (7, "example.clock", false),
        ] {
            assert!(
                missing
                    .report(&state, id, pkg, suggest)
                    .get("handoff")
                    .is_none()
            );
        }
        for s in [
            EditorState::Focused,
            EditorState::Busy,
            EditorState::Unverified,
            EditorState::WrongForeground,
        ] {
            let result = s.report(&state, 7, "example.clock", true);
            assert_eq!(result, json!({"editor_state":s}));
        }
        for (last, restored, next) in [
            (Some("declined"), false, "stop"),
            (Some("returned"), false, "verify_owner_result"),
            (None, true, "verify_owner_result"),
        ] {
            let mut vd = state.active_vd(7).unwrap();
            vd.input.help_result = last;
            vd.input.after_handback = restored;
            state.insert_vd_entry(vd).unwrap();
            let result = missing.report(&state, 7, "example.clock", true);
            assert!(result.get("handoff").is_none());
            assert_eq!(result["next"], next);
        }
        state.store.shutdown();
    }

    #[test]
    fn only_the_explicit_read_only_editor_reply_reports_focus() {
        assert!(
            editor_result(Ok(json!({"ok":true,"focused":true}))).unwrap() == EditorState::Focused
        );
        for bad in [
            json!({"ok":true}),
            json!({"ok":true,"editor":"token","focused":true}),
        ] {
            assert!(editor_result(Ok(bad)).is_err());
        }
        for (code, expected) in [
            ("NO_FOCUSED_EDITOR", EditorState::Unverified),
            ("EDITOR_TREE_UNAVAILABLE", EditorState::TreeUnavailable),
            ("EDITOR_BUSY", EditorState::Busy),
        ] {
            assert!(editor_result(Err(anyhow::anyhow!(code))).unwrap() == expected);
        }
        assert!(editor_result(Err(anyhow::anyhow!("EDITOR_CHANGED"))).is_err());
    }

    #[test]
    fn layout_revision_alone_interrupts_stability_and_marks_change() {
        let first = sample("old", &["Timer"]);
        let mut second = first.clone();
        second.layout_id = Some("later".to_string());
        assert!(changed(&first, &second));
        assert!(MatchFrame::from_tree(&first, None) != MatchFrame::from_tree(&second, None));
    }

    #[tokio::test(start_paused = true)]
    async fn wait_throttles_reads_returns_compact_hits_and_caches_only_the_final_tree() {
        let (_dir, state, auth) = setup();
        state.snapshots.insert(sample("keep", &["older"]));
        let query = params(json!({"display_id":7,"selector":{"text":"Start"},"limit":1}));
        let mut probes = 0;
        let reply = poll(&state, query, &auth, &CancellationToken::new(), |_, _| {
            probes += 1;
            if probes == 1 {
                return ready(Err(McpError::invalid_request(
                    "SCREEN_TREE_INCOMPLETE",
                    None,
                )));
            }
            ready(Ok(if probes < 10 {
                sample("temp", &["idle"])
            } else {
                sample("last", &["idle", "Start", "Start"])
            }))
        })
        .await
        .unwrap();
        let data: Value = serde_json::from_str(&reply).unwrap();
        assert_eq!(data["matched"], true);
        assert_eq!(data["elapsed_ms"], 1800);
        assert_eq!(data["count"], 2);
        assert_eq!(data["elements"].as_array().unwrap().len(), 1);
        assert_eq!(data["elements"][0]["eid"], 2);
        assert!(!reply.contains("idle"));
        assert!(state.snapshots.get("temp").is_none());
        assert!(state.snapshots.get("keep").is_some());
        assert_eq!(state.snapshots.get("last").unwrap().elements.len(), 3);
        state.store.shutdown();
    }

    #[tokio::test(start_paused = true)]
    async fn wait_once_preserves_baseline_projection_and_detects_only_actual_changes() {
        let (_dir, state, auth) = setup();
        let mut baseline = sample("ref", &["Start"]);
        baseline.options.max_nodes = 1;
        baseline.options.interactive_only = true;
        state.snapshots.insert(baseline.clone());
        let mut current = sample("new", &["Start"]);
        assert!(!changed(&baseline, &current));
        current.elements[0].bounds[2] += 1;
        assert!(changed(&baseline, &current));
        let mut calls = 0;
        let query = params(
            json!({"display_id":7,"condition":"changed","snapshot_id":"ref","timeout_ms":0}),
        );
        let reply = poll(
            &state,
            query,
            &auth,
            &CancellationToken::new(),
            |display, options| {
                calls += 1;
                assert_eq!(display, 7);
                let options = options.unwrap();
                assert!(options.interactive_only);
                assert_eq!(options.max_nodes, 1);
                ready(Ok(sample("fresh", &["Start"])))
            },
        )
        .await
        .unwrap();
        assert_eq!(calls, 1);
        let data: Value = serde_json::from_str(&reply).unwrap();
        assert_eq!(data["timed_out"], true);
        assert_eq!(data["matched"], false);
        assert_eq!(data["snapshot_id"], "fresh");
        state.store.shutdown();
    }

    #[tokio::test(start_paused = true)]
    async fn wait_fails_closed_on_read_error_cancellation_or_mid_read_revocation() {
        let (_dir, state, auth) = setup();
        let request =
            || params(json!({"display_id":7,"condition":"gone","selector":{"text":"Cancel"}}));
        let token = CancellationToken::new();
        let error = poll(&state, request(), &auth, &token, |_, _| {
            ready(Err(McpError::invalid_request("blocked", None)))
        })
        .await
        .unwrap_err();
        assert_eq!(error.message, "blocked");
        let error = poll(&state, request(), &auth, &token, |_, _| {
            token.cancel();
            ready(Ok(sample("cancelled", &["Start"])))
        })
        .await
        .unwrap_err();
        assert_eq!(error.message, "OPERATION_CANCELLED");
        let error = poll(
            &state,
            request(),
            &auth,
            &CancellationToken::new(),
            |_, _| {
                AllowedClients::default()
                    .save(&state.paths.allowed_clients_path)
                    .unwrap();
                ready(Ok(sample("revoked", &["Start"])))
            },
        )
        .await
        .unwrap_err();
        assert_eq!(error.message, "AGENT_AUTHORIZATION_CHANGED");
        assert!(state.snapshots.latest().is_none());
        state.store.shutdown();
    }
}
