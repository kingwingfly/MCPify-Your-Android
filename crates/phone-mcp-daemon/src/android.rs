use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail};
use base64::Engine as _;
use parking_lot::Mutex as SyncMutex;
use serde::{Deserialize, Serialize};
use tokio::io::{AsyncBufRead, AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, ChildStdin, Command};
use tokio::sync::{Mutex, mpsc::UnboundedSender, oneshot};
use tokio::task::JoinHandle;

use phone_mcp_core::config::DEFAULT_VDHOST_PACKAGE;
use phone_mcp_core::safety;
use phone_mcp_core::types::{UiElement, VdTouchAction};

use crate::screen_tree::{PruneOptions, RawShellNode, parse_uiautomator_xml, prune_shell_nodes};
use crate::sys_unix;

// Only the verified Android test runner can opt in to the fixture's worker
// pipes and the sibling administration binary. Production builds omit both.
#[cfg(all(test, target_arch = "x86_64", target_env = "musl"))]
pub(crate) static CHAT_GUEST_BIN: std::sync::OnceLock<PathBuf> = std::sync::OnceLock::new();

pub const VDHOST_PACKAGE: &str = DEFAULT_VDHOST_PACKAGE;
// Exact Android package names. Weixin draws two headers with a zero status
// bar inset. Keep this task-local exception out of the IME and touch paths.
pub(crate) const TOP_INSET_PACKAGES: &[&str] = &["com.tencent.mm"];
const SHELL_HELPER_CLASS: &str = "io.local.vdhost.ShellHelper";
const SHELL_HELPER_DEX_FILENAME: &str = "shell_helper.dex";
const VDHOST_WAKE_SERVICE_SUFFIX: &str = "/.VdHostService";
const SU_CANDIDATES: &[&str] = &[
    "/debug_ramdisk/su",
    "/product/bin/su",
    "/system/bin/su",
    "/sbin/su",
    "/data/adb/ksu/bin/su",
    "/data/adb/ap/bin/su",
    "/system/xbin/su",
];
const WORKER_STARTUP_TIMEOUT: Duration = Duration::from_secs(6);
const WORKER_CMD_TIMEOUT: Duration = Duration::from_secs(8);
const UIAUTOMATOR_FALLBACK_TIMEOUT: Duration = Duration::from_secs(10);
const SCREENCAP_TIMEOUT: Duration = Duration::from_secs(5);

#[derive(Debug, Clone, Deserialize)]
struct ShellReadyLine {
    ready: bool,
    #[allow(dead_code)]
    uid: Option<u32>,
    #[allow(dead_code)]
    pid: Option<u32>,
}

#[derive(Debug, Clone, Deserialize)]
struct ShellDumpResponse {
    ok: bool,
    #[serde(default)]
    pkg: String,
    #[serde(default)]
    display_id: Option<u32>,
    #[serde(default)]
    nodes: Vec<RawShellNode>,
    #[serde(default)]
    truncated: Option<bool>,
    #[serde(default)]
    error: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ClipboardSnapshot {
    pub ok: bool,
    #[serde(default)]
    pub locked: bool,
    #[serde(default)]
    pub has_clip: bool,
    #[serde(default)]
    pub sensitive: bool,
    #[serde(default)]
    pub source: Option<String>,
    #[serde(default)]
    pub mime_types: Vec<String>,
    #[serde(default)]
    pub text: Option<String>,
    #[serde(default)]
    pub error: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
struct ShellInputTextResponse {
    pub ok: bool,
    #[serde(default)]
    pub method: Option<String>,
    #[serde(default)]
    pub error: Option<String>,
}

/// Text injection tier actually executed by `ShellHelper`'s unified 3-tier `input-text` engine.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum InputTextMethod {
    KeyEvents,
    ActionSetText,
    ClipPasteFallback,
    Other(String),
}

impl InputTextMethod {
    pub fn from_wire(raw: Option<&str>) -> Self {
        match raw.map(str::trim) {
            Some("key_events") => Self::KeyEvents,
            Some("action_set_text") => Self::ActionSetText,
            Some("clip_paste_fallback") => Self::ClipPasteFallback,
            Some(other) if !other.is_empty() => Self::Other(other.to_string()),
            _ => Self::Other("unknown".to_string()),
        }
    }

    #[cfg(test)]
    pub fn as_str(&self) -> &str {
        match self {
            Self::KeyEvents => "key_events",
            Self::ActionSetText => "action_set_text",
            Self::ClipPasteFallback => "clip_paste_fallback",
            Self::Other(s) => s.as_str(),
        }
    }
}

/// Parse `ShellHelper` `input-text` reply, preserving structured lockscreen/clipboard error codes verbatim.
pub fn parse_input_text_response(line: &str) -> Result<InputTextMethod> {
    let resp: ShellInputTextResponse = serde_json::from_str(line.trim())
        .with_context(|| format!("parse ShellHelper input-text JSON: {}", line.trim()))?;
    if !resp.ok {
        let err = resp.error.unwrap_or_else(|| "unknown".into());
        if err.starts_with("DEVICE_LOCKED")
            || err.starts_with("LOCKSCREEN_VD_DISABLED")
            || err.starts_with("ORIGINAL_CLIPBOARD_")
            || err.starts_with("BLOCKED_")
        {
            bail!("{err}");
        }
        bail!("ShellHelper input-text failed: {err}");
    }
    Ok(InputTextMethod::from_wire(resp.method.as_deref()))
}

#[derive(Debug, Clone, Deserialize)]
pub struct ShellVdCreateResponse {
    pub ok: bool,
    #[serde(default)]
    pub display_id: Option<u32>,
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub width: Option<u32>,
    #[serde(default)]
    pub height: Option<u32>,
    #[serde(default)]
    pub dpi: Option<u32>,
    #[serde(default)]
    pub allow_lockscreen: bool,
    #[serde(default)]
    vdm: bool,
    #[serde(default)]
    display_group_id: i32,
    #[serde(default)]
    pub created: bool,
    #[serde(default)]
    pub error: Option<String>,
}

impl ShellVdCreateResponse {
    fn matches_lockscreen_policy(&self, requested: bool) -> bool {
        self.allow_lockscreen == requested
            && (!requested || (self.vdm && self.display_group_id > 0))
    }
}

#[derive(Debug, Clone, Deserialize)]
pub struct ShellVdListEntry {
    pub display_id: u32,
    #[serde(default)]
    pub name: String,
    pub width: u32,
    pub height: u32,
    pub dpi: u32,
    #[serde(default)]
    pub allow_lockscreen: bool,
}

#[derive(Debug, Clone, Deserialize)]
pub struct ShellVdInfoResponse {
    pub ok: bool,
    #[serde(default)]
    pub active: bool,
    #[serde(default)]
    pub displays: Vec<ShellVdListEntry>,
    #[serde(default)]
    pub display_id: Option<u32>,
    #[serde(default)]
    pub width: Option<u32>,
    #[serde(default)]
    pub height: Option<u32>,
    #[serde(default)]
    pub dpi: Option<u32>,
    #[serde(default)]
    pub allow_lockscreen: bool,
    #[serde(default)]
    #[allow(dead_code)]
    pub error: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
struct ShellVdDestroyResponse {
    pub ok: bool,
    #[serde(default)]
    pub destroyed: bool,
    #[serde(default)]
    pub destroyed_count: Option<usize>,
    #[serde(default)]
    pub removed_tasks: Option<usize>,
    #[serde(default)]
    pub error: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
struct ShellVdGrabResponse {
    pub ok: bool,
    #[serde(default)]
    pub secure: bool,
    #[serde(default)]
    pub display_id: Option<u32>,
    #[serde(default)]
    #[allow(dead_code)]
    pub width: Option<u32>,
    #[serde(default)]
    #[allow(dead_code)]
    pub height: Option<u32>,
    #[serde(default, alias = "data_b64")]
    pub png_base64: Option<String>,
    #[serde(default)]
    #[allow(dead_code)]
    pub ms: Option<u64>,
    #[serde(default)]
    pub error: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
struct ShellRegisterSurfaceResponse {
    pub ok: bool,
    #[serde(default)]
    pub registered: bool,
    #[serde(default)]
    pub vdhost_uid: Option<u32>,
    #[serde(default)]
    pub error: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct ShellVdStreamInfo {
    pub socket_path: String,
    pub codec: String,
    pub width: u32,
    pub height: u32,
}

#[derive(Debug, Clone, Deserialize)]
struct ShellVdStreamStartResponse {
    pub ok: bool,
    #[serde(default)]
    pub socket_path: Option<String>,
    #[serde(default)]
    pub codec: Option<String>,
    #[serde(default)]
    pub width: Option<u32>,
    #[serde(default)]
    pub height: Option<u32>,
    #[serde(default)]
    pub error: Option<String>,
}

fn is_valid_vd_stream_socket_path(path: &str) -> bool {
    if let Some(name) = path.strip_prefix('@') {
        name.starts_with("pmcp_stream_")
            && name.len() > "pmcp_stream_".len()
            && name.len() <= 100
            && name
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
    } else {
        path.starts_with("/data/local/tmp/pmcp_stream_")
            && path.len() > "/data/local/tmp/pmcp_stream_".len()
            && !path.contains("..")
    }
}

/// Parse & validate `ShellHelper` `vd-stream-start` reply (fail-closed on unexpected socket path or 0 dims).
pub fn parse_vd_stream_start_response(line: &str) -> Result<ShellVdStreamInfo> {
    let resp: ShellVdStreamStartResponse = serde_json::from_str(line.trim())
        .with_context(|| format!("parse ShellHelper vd-stream-start JSON: {}", line.trim()))?;
    if !resp.ok {
        bail!(
            "ShellHelper vd-stream-start failed: {}",
            resp.error.unwrap_or_else(|| "unknown".into())
        );
    }
    let socket_path = resp
        .socket_path
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| anyhow!("ShellHelper vd-stream-start returned empty socket_path"))?
        .to_string();
    if !is_valid_vd_stream_socket_path(&socket_path) {
        bail!("SECURITY_REJECTED: unexpected ShellHelper stream socket_path '{socket_path}'");
    }
    let codec = resp
        .codec
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("h264")
        .to_string();
    let width = resp.width.filter(|&w| w > 0).unwrap_or(0);
    let height = resp.height.filter(|&h| h > 0).unwrap_or(0);
    if width == 0 || height == 0 {
        bail!("ShellHelper vd-stream-start returned invalid dimensions {width}x{height}");
    }
    Ok(ShellVdStreamInfo {
        socket_path,
        codec,
        width,
        height,
    })
}

/// Unsolicited async events pushed by `ShellHelper` on stdout (plus internal `WorkerStarted`
/// signal on worker spawn/respawn).
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(tag = "event", rename_all = "snake_case")]
pub enum ShellHelperEvent {
    VdTaskHandoff {
        display_id: u32,
        task_id: i32,
        new_display_id: u32,
    },
    VdHumanInput {
        display_id: u32,
    },
    VdInsetDetached {
        display_id: u32,
        attach_token: i64,
    },
    VdTopInsetNeeded {
        display_id: u32,
    },
    VdResized {
        display_id: u32,
        width: u32,
        height: u32,
        dpi: u32,
    },
    VdAppReady {
        display_id: u32,
        package: String,
    },
    VdAppExited {
        display_id: u32,
    },
    #[serde(skip)]
    WorkerStarted {
        worker_gen: u64,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum WorkerStdoutLine {
    Event(ShellHelperEvent),
    UnknownEvent(String),
    Reply(String),
}

#[derive(Debug, Deserialize)]
struct TopLevelEventTag<'a> {
    #[serde(borrow)]
    event: Option<&'a str>,
}

/// Classify a trimmed `ShellHelper` stdout JSON line:
/// - Unsolicited async events ALWAYS carry a top-level string `"event"` key.
/// - Command replies NEVER carry a top-level `"event"` key.
/// - Large lines (> 8 KiB, e.g. PNG base64 dumps) bypass event probing in O(1).
fn classify_worker_stdout_line(trimmed: &str) -> WorkerStdoutLine {
    if trimmed.len() <= 8_192
        && trimmed.contains("\"event\"")
        && let Ok(probe) = serde_json::from_str::<TopLevelEventTag<'_>>(trimmed)
        && let Some(ev_name) = probe.event
    {
        return match serde_json::from_str::<ShellHelperEvent>(trimmed) {
            Ok(ev) => WorkerStdoutLine::Event(ev),
            Err(_) => WorkerStdoutLine::UnknownEvent(ev_name.to_string()),
        };
    }
    WorkerStdoutLine::Reply(trimmed.to_string())
}

/// Parse `ShellHelper` `vd-grab` PNG response with fail-closed `FLAG_SECURE` enforcement.
pub fn parse_vd_grab_png_response(line: &str, expected_display_id: u32) -> Result<Vec<u8>> {
    let resp: ShellVdGrabResponse =
        serde_json::from_str(line.trim()).context("invalid ShellHelper vd-grab response")?;
    if resp.secure {
        bail!(
            "BLOCKED_SENSITIVE_CONTEXT: FLAG_SECURE layer detected on display {expected_display_id}"
        );
    }
    if !resp.ok {
        let err = resp.error.unwrap_or_else(|| "unknown".into());
        if err.contains("FLAG_SECURE") {
            bail!(
                "BLOCKED_SENSITIVE_CONTEXT: FLAG_SECURE on display {expected_display_id} ({err})"
            );
        }
        bail!("ShellHelper vd-grab failed: {err}");
    }
    if expected_display_id == 0 || resp.display_id != Some(expected_display_id) {
        bail!("ShellHelper vd-grab display mismatch");
    }
    let b64 = resp
        .png_base64
        .as_deref()
        .filter(|s| !s.is_empty())
        .ok_or_else(|| anyhow!("ShellHelper vd-grab returned empty png_base64"))?;
    let png = base64::engine::general_purpose::STANDARD
        .decode(b64)
        .context("decode vd-grab png_base64")?;
    if png.len() < 24 || &png[..8] != b"\x89PNG\r\n\x1a\n" {
        bail!(
            "ShellHelper vd-grab returned invalid PNG payload ({} bytes)",
            png.len()
        );
    }
    Ok(png)
}

#[derive(Debug, Clone, Deserialize)]
struct ShellSimpleOkResponse {
    pub ok: bool,
    #[serde(default)]
    pub error: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
struct ShellAppIconResponse {
    pub ok: bool,
    #[serde(default)]
    pub package: String,
    #[serde(default)]
    pub label: String,
    #[serde(default)]
    pub icon_sha256: String,
    #[serde(default)]
    pub icon_png_b64: String,
    #[serde(default)]
    pub error: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AppIconData {
    pub package: String,
    pub label: String,
    pub icon_sha256: String,
    pub icon_png_b64: String,
}

#[derive(Debug, Clone, Copy, Serialize)]
pub struct DisplayMetrics {
    pub width_px: u32,
    pub height_px: u32,
    pub density_dpi: u32,
    pub rotation: u32,
}

#[derive(Debug, Clone)]
pub struct ScreenDumpResult {
    pub package: String,
    pub source: &'static str,
    pub elements: Vec<UiElement>,
    /// The helper omitted a subtree before client-side pruning.
    pub truncated: bool,
}

pub fn resolve_su_binary() -> &'static str {
    for &path in SU_CANDIDATES {
        if Path::new(path).exists() {
            return path;
        }
    }
    "su"
}

fn sh_single_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', "'\\''"))
}

// Submit synchronously while the caller still owns the turn. If a client
// disconnects, the child can outlive its request. Keep the display locked
// until the OS command exits so a resize cannot split a swipe or long press.
async fn dispatch_input(
    turn: tokio::sync::OwnedMutexGuard<u64>,
    args: Vec<String>,
    timeout: Duration,
) -> Result<()> {
    let child = Command::new("/system/bin/input")
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .context("exec /system/bin/input")?;
    wait_for_input(turn, child, timeout)
        .await
        .context("input task failed")?
}

fn wait_for_input(
    turn: tokio::sync::OwnedMutexGuard<u64>,
    mut child: Child,
    timeout: Duration,
) -> JoinHandle<Result<()>> {
    tokio::spawn(async move {
        let _turn = turn;
        let Ok(status) = tokio::time::timeout(timeout, child.wait()).await else {
            let _ = child.kill().await;
            bail!("input command timeout");
        };
        let status = status?;
        if !status.success() {
            bail!("input command failed ({status})");
        }
        Ok(())
    })
}

pub fn build_input_args(display_id: u32, subargs: &[&str]) -> Vec<String> {
    let mut args = Vec::with_capacity(subargs.len() + 2);
    if display_id > 0 {
        args.push("-d".to_string());
        args.push(display_id.to_string());
    }
    for s in subargs {
        args.push((*s).to_string());
    }
    args
}

fn build_activity_start_args(display_id: u32, component: &str, launcher: bool) -> Vec<String> {
    let mut args = vec!["start".to_owned()];
    if display_id > 0 {
        args.extend(["--display".to_owned(), display_id.to_string()]);
        if launcher {
            // Match the task's launcher intent when moving it from the background.
            // A component-only intent can push another copy of the activity.
            args.extend(
                [
                    "-a",
                    "android.intent.action.MAIN",
                    "-c",
                    "android.intent.category.LAUNCHER",
                ]
                .map(String::from),
            );
        }
    }
    args.extend(["-n".to_owned(), component.to_owned()]);
    args
}

/// Parse `/system/bin/cmd package resolve-activity --brief <package>` stdout and verify
/// cross-package & Layer 1 safety invariants.
pub fn parse_resolved_launcher_component(stdout: &str, expected_package: &str) -> Result<String> {
    let expected = expected_package.trim();
    if expected.is_empty() || expected.contains('/') || !is_safe_android_identifier(expected) {
        bail!("invalid Android package name '{expected}'");
    }
    if safety::is_hard_denied_package(expected) {
        bail!("BLOCKED_SENSITIVE_CONTEXT: cannot resolve deny-listed package '{expected}'");
    }

    for raw_line in stdout.lines() {
        let line = raw_line.trim();
        if line.is_empty() || line.starts_with("priority=") || line.starts_with("No activity found")
        {
            continue;
        }
        if let Some((comp_pkg, comp_cls)) = line.split_once('/') {
            if !is_safe_android_identifier(line) || comp_cls.is_empty() || comp_cls.contains('/') {
                bail!("invalid resolved activity component '{line}'");
            }
            if safety::is_hard_denied_package(comp_pkg) {
                bail!(
                    "BLOCKED_SENSITIVE_CONTEXT: resolved activity '{line}' targets deny-listed package '{comp_pkg}'"
                );
            }
            if comp_pkg != expected {
                bail!(
                    "BLOCKED_SENSITIVE_CONTEXT: resolved activity '{line}' does not match requested package '{expected}'"
                );
            }
            let component = format!("{expected}/{comp_cls}");
            if safety::is_sensitive_activity(&component) {
                bail!(
                    "BLOCKED_SENSITIVE_CONTEXT: resolved launcher activity '{component}' matches sensitive guard"
                );
            }
            return Ok(component);
        }
    }
    bail!("no launchable activity resolved for package '{expected}'");
}

/// Extract a concise command identifier from a `ShellHelper` stdin line (JSON `{"cmd":"..."}` or plain token).
pub(crate) fn extract_worker_cmd_name(line: &str) -> String {
    let trimmed = line.trim();
    if trimmed.starts_with('{')
        && let Ok(val) = serde_json::from_str::<serde_json::Value>(trimmed)
        && let Some(cmd) = val.get("cmd").and_then(|v| v.as_str()).map(str::trim)
        && !cmd.is_empty()
    {
        return cmd.to_string();
    }
    trimmed
        .split_whitespace()
        .next()
        .filter(|s| !s.is_empty())
        .unwrap_or("unknown")
        .to_string()
}

/// Format structured timeout error surfaced to MCP agents when a `ShellHelper` worker command expires.
pub(crate) fn format_shell_helper_timeout(cmd: &str, timeout: Duration) -> String {
    format!(
        "SHELL_HELPER_TIMEOUT: command '{cmd}' timed out after {}s",
        timeout.as_secs()
    )
}

async fn await_worker_reply_with_timeout(
    cmd_name: &str,
    timeout: Duration,
    rx: oneshot::Receiver<Result<String>>,
    pending_reply: &PendingReplySlot,
) -> Result<String> {
    match tokio::time::timeout(timeout, rx).await {
        Ok(Ok(reply_res)) => reply_res,
        Ok(Err(_)) => bail!("ShellHelper reply channel dropped"),
        Err(_) => {
            let _ = pending_reply.lock().take();
            bail!("{}", format_shell_helper_timeout(cmd_name, timeout))
        }
    }
}

type PendingReplySlot = Arc<SyncMutex<Option<oneshot::Sender<Result<String>>>>>;

struct WorkerProcess {
    child: Child,
    stdin: ChildStdin,
    pending_reply: PendingReplySlot,
    reader_handle: JoinHandle<()>,
}

impl WorkerProcess {
    async fn kill_quietly(&mut self) {
        let _ = self.stdin.write_all(b"quit\n").await;
        let _ = self.stdin.flush().await;
        let _ = tokio::time::timeout(Duration::from_millis(400), self.child.wait()).await;
        let _ = self.child.start_kill();
        let _ = self.child.wait().await;
        self.reader_handle.abort();
        if let Some(tx) = self.pending_reply.lock().take() {
            let _ = tx.send(Err(anyhow!("ShellHelper worker terminated")));
        }
    }
}

/// Dedicated background stdout demux loop for `ShellHelper`:
/// - Unsolicited `"event"` lines are pushed immediately to `event_tx` without blocking command replies.
/// - Normal command reply lines fulfill the currently pending FIFO `oneshot::Sender`.
async fn run_worker_stdout_loop<R: AsyncBufRead + Unpin>(
    mut reader: R,
    pending_reply: PendingReplySlot,
    event_tx: Arc<SyncMutex<Option<UnboundedSender<ShellHelperEvent>>>>,
) {
    let mut line = String::new();
    loop {
        line.clear();
        match reader.read_line(&mut line).await {
            Ok(0) => {
                if let Some(tx) = pending_reply.lock().take() {
                    let _ = tx.send(Err(anyhow!("ShellHelper EOF")));
                }
                break;
            }
            Ok(_) => {
                let trimmed = line.trim();
                if trimmed.is_empty() {
                    continue;
                }
                match classify_worker_stdout_line(trimmed) {
                    WorkerStdoutLine::Event(ev) => {
                        let tx_opt = event_tx.lock().clone();
                        if let Some(tx) = tx_opt {
                            let _ = tx.send(ev);
                        }
                    }
                    WorkerStdoutLine::UnknownEvent(name) => {
                        tracing::debug!(event = %name, "ignoring unknown ShellHelper async event");
                    }
                    WorkerStdoutLine::Reply(reply) => {
                        let tx_opt = pending_reply.lock().take();
                        if let Some(tx) = tx_opt {
                            let _ = tx.send(Ok(reply));
                        } else {
                            tracing::debug!(
                                line_len = reply.len(),
                                "ignoring unexpected ShellHelper stdout line with no pending request"
                            );
                        }
                    }
                }
            }
            Err(e) => {
                if let Some(tx) = pending_reply.lock().take() {
                    let _ = tx.send(Err(anyhow!("ShellHelper stdout read error: {e}")));
                }
                break;
            }
        }
    }
}

/// Fail-closed validation for headless fallback `shell_helper.dex`:
/// MUST be a non-empty regular file (not a symlink), MUST NOT be group- or world-writable
/// (`(mode & 0o022) == 0`), and when `expected_uid` is `Some(uid)`, owner UID MUST match.
pub fn validate_readonly_dex_path(path: &Path, expected_uid: Option<u32>) -> Result<()> {
    sys_unix::validate_readonly_dex_file(path, expected_uid)
}

/// Resolve the read-only headless fallback `shell_helper.dex` from candidate paths.
/// If a candidate path exists on disk with unsafe permissions or wrong owner, fails closed immediately.
pub fn resolve_fallback_dex_from_candidates(
    candidates: &[PathBuf],
    expected_uid: Option<u32>,
) -> Result<PathBuf> {
    for cand in candidates {
        if std::fs::symlink_metadata(cand).is_ok() {
            validate_readonly_dex_path(cand, expected_uid)?;
            return Ok(cand.clone());
        }
    }
    bail!(
        "headless shell_helper.dex fallback not found in {:?}",
        candidates
    )
}

#[derive(Clone)]
pub struct AndroidBridge {
    is_root: bool,
    vdhost_package: String,
    shell_helper_dex_fallback: PathBuf,
    worker: Arc<Mutex<Option<WorkerProcess>>>,
    worker_gen: Arc<AtomicU64>,
    event_tx: Arc<SyncMutex<Option<UnboundedSender<ShellHelperEvent>>>>,
    /// Global clipboard paste lock so concurrent VirtualDisplays never clobber
    /// each other's save/set/paste/restore clipboard sequence.
    clip_mutex: Arc<Mutex<()>>,
}

impl AndroidBridge {
    #[allow(dead_code)]
    pub fn new(is_root: bool) -> Self {
        let fallback = std::env::current_exe()
            .ok()
            .and_then(|p| p.parent().map(|d| d.join(SHELL_HELPER_DEX_FILENAME)))
            .unwrap_or_else(|| PathBuf::from(SHELL_HELPER_DEX_FILENAME));
        Self::with_paths(is_root, VDHOST_PACKAGE.to_string(), fallback)
    }

    pub fn with_paths(
        is_root: bool,
        vdhost_package: String,
        shell_helper_dex_fallback: PathBuf,
    ) -> Self {
        Self {
            is_root,
            vdhost_package,
            shell_helper_dex_fallback,
            worker: Arc::new(Mutex::new(None)),
            worker_gen: Arc::new(AtomicU64::new(0)),
            event_tx: Arc::new(SyncMutex::new(None)),
            clip_mutex: Arc::new(Mutex::new(())),
        }
    }

    /// Attach or detach the unsolicited `ShellHelperEvent` receiver channel.
    pub fn set_event_sender(&self, tx: Option<UnboundedSender<ShellHelperEvent>>) {
        *self.event_tx.lock() = tx;
    }

    pub fn worker_generation(&self) -> u64 {
        self.worker_gen.load(Ordering::Acquire)
    }

    pub async fn is_worker_running(&self) -> bool {
        let mut guard = self.worker.lock().await;
        if let Some(proc) = guard.as_mut() {
            if proc.reader_handle.is_finished() {
                if let Some(mut dead) = guard.take() {
                    dead.kill_quietly().await;
                }
                return false;
            }
            match proc.child.try_wait() {
                Ok(None) => return true,
                _ => {
                    if let Some(mut dead) = guard.take() {
                        dead.kill_quietly().await;
                    }
                    return false;
                }
            }
        }
        false
    }

    /// Resolve installed `io.local.vdhost` APK path via `/system/bin/pm path`.
    pub async fn resolve_vdhost_apk_path(vdhost_package: &str) -> Result<String> {
        let out = tokio::time::timeout(
            Duration::from_secs(3),
            Command::new("/system/bin/pm")
                .args(["path", vdhost_package])
                .output(),
        )
        .await
        .context("pm path timeout")?
        .context("exec /system/bin/pm path")?;

        if !out.status.success() {
            bail!(
                "pm path {vdhost_package} failed ({}): {}",
                out.status,
                String::from_utf8_lossy(&out.stderr).trim()
            );
        }
        let stdout = String::from_utf8_lossy(&out.stdout);
        for line in stdout.lines() {
            if let Some(path) = line.trim().strip_prefix("package:")
                && !path.is_empty()
            {
                return Ok(path.to_string());
            }
        }
        bail!("package {vdhost_package} not installed (pm path returned empty)");
    }

    /// Headless dual-tier `ShellHelper` classpath resolution (zero dependency on `io.local.phonebridge`):
    /// 1. Installed `io.local.vdhost` read-only `base.apk` via `/system/bin/pm path` (zero `/data/local/tmp` DEX files).
    /// 2. Sibling read-only `<daemon_bin_dir>/shell_helper.dex` (verified regular file, `(mode & 0o022) == 0`,
    ///    and `uid == 0` in root mode). In `--mode=root`, atomically stages a `0444 root:root` `shell_data_file`
    ///    mirror at `/data/local/tmp/phone_mcpd_ro/shell_helper.dex` so UID 2000 (`u:r:shell:s0`) can load it
    ///    without traversing `/data/adb` (`0700 root:root`).
    pub async fn resolve_shell_helper_classpath(&self) -> Result<String> {
        let mirror_dir = Path::new(sys_unix::HEADLESS_ROOT_DEX_MIRROR_DIR);
        let apk_path = if self.is_root {
            crate::peer_cert::verified(
                &self.shell_helper_dex_fallback,
                phone_mcp_core::types::PeerRole::VdHost,
                &self.vdhost_package,
            )
            .await
            .map(|id| id.apk)
        } else {
            Self::resolve_vdhost_apk_path(&self.vdhost_package).await
        };
        if let Ok(apk_path) = apk_path {
            if self.is_root {
                sys_unix::cleanup_readonly_dex_mirror(mirror_dir);
            }
            return Ok(apk_path);
        }
        let mut candidates = Vec::new();
        if let Ok(exe) = std::env::current_exe()
            && let Some(parent) = exe.parent()
        {
            candidates.push(parent.join(SHELL_HELPER_DEX_FILENAME));
        }
        if !candidates
            .iter()
            .any(|p| p == &self.shell_helper_dex_fallback)
        {
            candidates.push(self.shell_helper_dex_fallback.clone());
        }
        let expected_uid = self.is_root.then_some(0u32);
        let dex =
            resolve_fallback_dex_from_candidates(&candidates, expected_uid).with_context(|| {
                format!(
                    "neither {} APK nor valid read-only {} is available",
                    self.vdhost_package, SHELL_HELPER_DEX_FILENAME
                )
            })?;
        let load_path = if self.is_root {
            sys_unix::stage_readonly_dex_mirror(&dex, mirror_dir, expected_uid).with_context(
                || {
                    format!(
                        "stage UID-2000 readable headless DEX mirror from {}",
                        dex.display()
                    )
                },
            )?
        } else {
            dex
        };
        tracing::info!(
            dex = %load_path.display(),
            is_root = self.is_root,
            "using headless read-only shell_helper.dex fallback"
        );
        Ok(load_path.to_string_lossy().into_owned())
    }

    /// Best-effort wakeup for headless `io.local.vdhost/.VdHostService` (no launcher icon / no FGS).
    pub async fn wake_vdhost_service(&self) -> Result<()> {
        if !is_safe_android_identifier(&self.vdhost_package) || self.vdhost_package.contains('/') {
            bail!("invalid vdhost package '{}'", self.vdhost_package);
        }
        let component = format!("{}{}", self.vdhost_package, VDHOST_WAKE_SERVICE_SUFFIX);
        let out = tokio::time::timeout(
            Duration::from_secs(3),
            Command::new("/system/bin/am")
                .args(["start-service", "-n", &component])
                .output(),
        )
        .await
        .context("am start-service vdhost timeout")?
        .context("exec /system/bin/am start-service vdhost")?;
        if !out.status.success() {
            bail!(
                "am start-service {component} failed ({}): {}",
                out.status,
                String::from_utf8_lossy(&out.stderr).trim()
            );
        }
        Ok(())
    }

    async fn spawn_worker(&self) -> Result<WorkerProcess> {
        let classpath = self.resolve_shell_helper_classpath().await?;
        let mut cmd = if self.is_root {
            // Verified in Phase 0 Spike 3 (#26) & Phase 3A Spike (#83):
            // mandatory downgrade to UID 2000 + u:r:shell:s0 with dropped caps via Magisk/KSU/APatch su.
            let su_bin = resolve_su_binary();
            let mut c = Command::new(su_bin);
            let quoted_cp = sh_single_quote(&classpath);
            let shell_cmd = format!(
                "CLASSPATH={quoted_cp} /system/bin/app_process64 /system/bin {SHELL_HELPER_CLASS} worker"
            );
            c.args(["-Z", "u:r:shell:s0", "-d", "2000", "-c", &shell_cmd]);
            c
        } else {
            let mut c = Command::new("/system/bin/app_process64");
            c.env("CLASSPATH", &classpath);
            c.args(["/system/bin", SHELL_HELPER_CLASS, "worker"]);
            c
        };

        #[cfg(all(test, target_arch = "x86_64", target_env = "musl"))]
        if self.is_root && CHAT_GUEST_BIN.get().is_some() {
            // The disposable userdebug guest has no Magisk-style su. Its test
            // runner starts the worker as Android shell on two inherited pipes.
            cmd = Command::new("/system/bin/sh");
            cmd.args(["-c", "cat <&3 & exec cat >&4"]);
        }
        cmd.stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());

        let mut child = cmd.spawn().context("spawn ShellHelper worker")?;
        let stdin = child
            .stdin
            .take()
            .ok_or_else(|| anyhow!("missing worker stdin"))?;
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| anyhow!("missing worker stdout"))?;
        let mut reader = BufReader::new(stdout);

        let mut ready_line = String::new();
        let n =
            match tokio::time::timeout(WORKER_STARTUP_TIMEOUT, reader.read_line(&mut ready_line))
                .await
            {
                Ok(res) => res.context("read ShellHelper ready line")?,
                Err(_) => {
                    let _ = child.start_kill();
                    bail!(
                        "{}",
                        format_shell_helper_timeout("startup", WORKER_STARTUP_TIMEOUT)
                    );
                }
            };
        if n == 0 {
            let _ = child.start_kill();
            bail!("ShellHelper exited before ready handshake");
        }
        let parsed: ShellReadyLine = serde_json::from_str(ready_line.trim())
            .with_context(|| format!("invalid ShellHelper ready line: {:?}", ready_line.trim()))?;
        if !parsed.ready {
            let _ = child.start_kill();
            bail!("ShellHelper reported ready=false");
        }

        let new_gen = self.worker_gen.fetch_add(1, Ordering::Release) + 1;
        let pending_reply: PendingReplySlot = Arc::new(SyncMutex::new(None));
        let reader_handle = tokio::spawn(run_worker_stdout_loop(
            reader,
            pending_reply.clone(),
            self.event_tx.clone(),
        ));

        let tx_opt = self.event_tx.lock().clone();
        if let Some(tx) = tx_opt {
            let _ = tx.send(ShellHelperEvent::WorkerStarted {
                worker_gen: new_gen,
            });
        }

        Ok(WorkerProcess {
            child,
            stdin,
            pending_reply,
            reader_handle,
        })
    }

    async fn send_worker_line(&self, line: &str) -> Result<String> {
        self.send_worker_line_checked(line, || Ok(())).await
    }

    async fn send_worker_line_checked(
        &self,
        line: &str,
        mut check: impl FnMut() -> Result<()>,
    ) -> Result<String> {
        let cmd_name = extract_worker_cmd_name(line);
        let mut guard = self.worker.lock().await;
        for attempt in 0..2 {
            if guard.as_ref().is_some_and(|p| {
                p.reader_handle.is_finished()
                    || p.pending_reply
                        .lock()
                        .as_ref()
                        .is_some_and(|tx| tx.is_closed())
            }) && let Some(mut dead) = guard.take()
            {
                dead.kill_quietly().await;
            }
            if guard.is_none() {
                *guard = Some(self.spawn_worker().await?);
            }
            // The FIFO may have been busy with a different display. Recheck
            // before writing any bytes. A rejected check keeps the worker alive.
            check()?;
            let proc = guard.as_mut().unwrap();
            let res: Result<String> = async {
                let (tx, rx) = oneshot::channel();
                {
                    let mut slot = proc.pending_reply.lock();
                    *slot = Some(tx);
                }
                if let Err(e) = async {
                    proc.stdin.write_all(line.as_bytes()).await?;
                    proc.stdin.write_all(b"\n").await?;
                    proc.stdin.flush().await?;
                    Ok::<(), std::io::Error>(())
                }
                .await
                {
                    let _ = proc.pending_reply.lock().take();
                    return Err(e.into());
                }
                await_worker_reply_with_timeout(
                    &cmd_name,
                    WORKER_CMD_TIMEOUT,
                    rx,
                    &proc.pending_reply,
                )
                .await
            }
            .await;

            match res {
                Ok(r) => return Ok(r),
                Err(e) => {
                    tracing::warn!(attempt, error = %e, "ShellHelper worker call failed; restarting");
                    if let Some(mut old) = guard.take() {
                        old.kill_quietly().await;
                    }
                    if !matches!(
                        cmd_name.as_str(),
                        "dump" | "vd-list" | "vd-info" | "vd-grab" | "clip-get"
                    ) {
                        return Err(e)
                            .context("ShellHelper outcome unknown; command was not replayed");
                    }
                    if attempt == 1 {
                        return Err(e);
                    }
                }
            }
        }
        unreachable!()
    }

    /// Ask `ShellHelper` (UID 2000) to push its live `IVdSurface` `IBinder` to `io.local.vdhost`'s
    /// `VdSurfaceProvider` (`content://io.local.vdhost.surface`) for 60 FPS zero-copy GPU SurfaceView.
    pub async fn register_surface_host(&self) -> Result<()> {
        let authority = format!("{}.surface", self.vdhost_package);
        let req = serde_json::json!({
            "cmd": "register-surface-host",
            "authority": authority,
            "package": self.vdhost_package,
        })
        .to_string();
        let line = self.send_worker_line(&req).await?;
        let resp: ShellRegisterSurfaceResponse =
            serde_json::from_str(line.trim()).with_context(|| {
                format!(
                    "parse ShellHelper register-surface-host JSON: {}",
                    line.trim()
                )
            })?;
        if !resp.ok {
            bail!(
                "ShellHelper register-surface-host failed: {}",
                resp.error.unwrap_or_else(|| "unknown".into())
            );
        }
        tracing::info!(
            registered = resp.registered,
            vdhost_uid = ?resp.vdhost_uid,
            "registered live IVdSurface IBinder with io.local.vdhost"
        );
        Ok(())
    }

    /// Create or reuse a named VirtualDisplay in the 3-VD pool via warm `ShellHelper`.
    /// Passes `allow_lockscreen` explicitly so Android omits `VIRTUAL_DISPLAY_FLAG_ALWAYS_UNLOCKED (0x1000)`
    /// unless the user explicitly enabled lockscreen VD on the phone.
    pub async fn vd_create(
        &self,
        name: &str,
        width: u32,
        height: u32,
        dpi: u32,
        allow_lockscreen: bool,
    ) -> Result<ShellVdCreateResponse> {
        let req = serde_json::json!({
            "cmd": "vd-create",
            "name": name,
            "width": width,
            "height": height,
            "dpi": dpi,
            "allow_lockscreen": allow_lockscreen,
            "top_inset_packages": TOP_INSET_PACKAGES,
        })
        .to_string();
        let line = self.send_worker_line(&req).await?;
        let resp: ShellVdCreateResponse = serde_json::from_str(line.trim())
            .with_context(|| format!("parse ShellHelper vd-create JSON: {}", line.trim()))?;
        if !resp.ok {
            bail!(
                "ShellHelper vd-create failed: {}",
                resp.error.unwrap_or_else(|| "unknown".into())
            );
        }
        if !resp.matches_lockscreen_policy(allow_lockscreen) {
            if let Some(id) = resp.display_id.filter(|&id| id > 0) {
                let _ = self.vd_destroy_one(id, true).await;
            }
            bail!("LOCKSCREEN_VD_ISOLATION_UNAVAILABLE");
        }
        Ok(resp)
    }

    pub(crate) async fn vd_resize(
        &self,
        p: phone_mcp_core::ipc::VdResizePayload,
        foreground: Option<&str>,
        detached_only: bool,
        check: impl FnMut() -> Result<()>,
    ) -> Result<bool> {
        // An older helper must never interpret an inset as a physical resize.
        let mut req = serde_json::to_value(p)?;
        if p.ime_bottom.is_some() {
            req["cmd"] = "vd-inset".into();
            req["package"] = foreground.into();
            req["detached_only"] = detached_only.into();
        } else {
            req["cmd"] = "vd-resize".into();
        }
        self.vd_layout(req, check).await
    }

    pub(crate) async fn vd_sync_top(
        &self,
        display_id: u32,
        check: impl FnMut() -> Result<()>,
    ) -> Result<bool> {
        self.vd_layout(
            serde_json::json!({"cmd": "vd-sync-top", "display_id": display_id}),
            check,
        )
        .await
    }

    async fn vd_layout(
        &self,
        req: serde_json::Value,
        check: impl FnMut() -> Result<()>,
    ) -> Result<bool> {
        let line = self
            .send_worker_line_checked(&req.to_string(), check)
            .await?;
        #[derive(Deserialize)]
        struct Reply {
            ok: bool,
            changed: Option<bool>,
        }
        let resp: Reply =
            serde_json::from_str(line.trim()).context("parse ShellHelper layout response")?;
        if !resp.ok {
            bail!("VD_RESIZE_REJECTED");
        }
        Ok(resp.changed.unwrap_or(true))
    }

    /// Query all active VirtualDisplays from the currently running `ShellHelper` worker.
    /// Does not spawn a new worker if none is running.
    pub async fn vd_list_if_running(&self) -> Result<Option<ShellVdInfoResponse>> {
        if !self.is_worker_running().await {
            return Ok(None);
        }
        let req = serde_json::json!({ "cmd": "vd-list" }).to_string();
        let line = self.send_worker_line(&req).await?;
        let resp: ShellVdInfoResponse = serde_json::from_str(line.trim())
            .with_context(|| format!("parse ShellHelper vd-list JSON: {}", line.trim()))?;
        Ok(Some(resp))
    }

    /// Destroy a specific VirtualDisplay inside `ShellHelper` (no-op if worker is not running).
    /// When `remove_task == true`, `ShellHelper` removes root tasks currently on `display_id`
    /// BEFORE releasing the VD (never touching tasks on Display 0).
    pub async fn vd_destroy_one(&self, display_id: u32, remove_task: bool) -> Result<bool> {
        if !self.is_worker_running().await {
            return Ok(false);
        }
        let req = serde_json::json!({
            "cmd": "vd-destroy",
            "display_id": display_id,
            "all": false,
            "remove_task": remove_task,
        })
        .to_string();
        let line = self.send_worker_line(&req).await?;
        let resp: ShellVdDestroyResponse = serde_json::from_str(line.trim())
            .with_context(|| format!("parse ShellHelper vd-destroy JSON: {}", line.trim()))?;
        if !resp.ok {
            bail!(
                "ShellHelper vd-destroy failed: {}",
                resp.error.unwrap_or_else(|| "unknown".into())
            );
        }
        if let Some(removed) = resp.removed_tasks
            && removed > 0
        {
            tracing::debug!(
                display_id,
                removed_tasks = removed,
                "vd-destroy removed VD tasks"
            );
        }
        Ok(resp.destroyed || resp.destroyed_count.unwrap_or(0) > 0)
    }

    /// Destroy ALL active VirtualDisplays inside `ShellHelper` (no-op if worker is not running).
    pub async fn vd_destroy_all(&self, remove_task: bool) -> Result<usize> {
        if !self.is_worker_running().await {
            return Ok(0);
        }
        let req = serde_json::json!({
            "cmd": "vd-destroy",
            "all": true,
            "remove_task": remove_task,
        })
        .to_string();
        let line = self.send_worker_line(&req).await?;
        let resp: ShellVdDestroyResponse = serde_json::from_str(line.trim())
            .with_context(|| format!("parse ShellHelper vd-destroy(all) JSON: {}", line.trim()))?;
        if !resp.ok {
            bail!(
                "ShellHelper vd-destroy(all) failed: {}",
                resp.error.unwrap_or_else(|| "unknown".into())
            );
        }
        if let Some(removed) = resp.removed_tasks
            && removed > 0
        {
            tracing::debug!(removed_tasks = removed, "vd-destroy(all) removed VD tasks");
        }
        Ok(resp.destroyed_count.unwrap_or(usize::from(resp.destroyed)))
    }

    /// Capture raw PNG bytes directly from the target VirtualDisplay via `ShellHelper`
    /// (`IWindowManager.captureDisplay` / `ScreenCaptureInternal` with fail-closed `secure: true` handling)
    /// for full-resolution `get_screen_image` + SoM.
    pub async fn vd_grab_png(&self, display_id: u32) -> Result<Vec<u8>> {
        let req = serde_json::json!({
            "cmd": "vd-grab",
            "display_id": display_id,
            "format": "png",
        })
        .to_string();
        let line = self.send_worker_line(&req).await?;
        parse_vd_grab_png_response(&line, display_id)
    }

    /// 0.2ms direct `InputManagerGlobal.injectInputEvent` touch injection on `display_id`.
    pub async fn inject_touch(
        &self,
        display_id: u32,
        action: VdTouchAction,
        x: f32,
        y: f32,
    ) -> Result<()> {
        self.inject_touch_checked(display_id, action, x, y, || Ok(()))
            .await
    }

    pub(crate) async fn inject_touch_checked(
        &self,
        display_id: u32,
        action: VdTouchAction,
        x: f32,
        y: f32,
        check: impl FnMut() -> Result<()>,
    ) -> Result<()> {
        if !x.is_finite() || !y.is_finite() {
            bail!("inject_touch received non-finite coordinates");
        }
        let action_str = match action {
            VdTouchAction::Down => "down",
            VdTouchAction::Move => "move",
            VdTouchAction::Up => "up",
            VdTouchAction::Cancel => "cancel",
        };
        let req = serde_json::json!({
            "cmd": "inject-touch",
            "display_id": display_id,
            "action": action_str,
            "x": x,
            "y": y,
        })
        .to_string();
        let line = self.send_worker_line_checked(&req, check).await?;
        let resp: ShellSimpleOkResponse =
            serde_json::from_str(line.trim()).context("parse ShellHelper inject-touch response")?;
        if !resp.ok {
            bail!(
                "ShellHelper inject-touch failed: {}",
                resp.error.unwrap_or_else(|| "unknown".into())
            );
        }
        Ok(())
    }

    /// 0.2ms direct `InputManagerGlobal.injectInputEvent` key injection on `display_id`.
    pub async fn inject_key(&self, display_id: u32, keycode: i32) -> Result<()> {
        if keycode <= 0 {
            bail!("inject_key received invalid keycode {keycode}");
        }
        let req = serde_json::json!({
            "cmd": "inject-key",
            "display_id": display_id,
            "keycode": keycode,
        })
        .to_string();
        let line = self.send_worker_line(&req).await?;
        let resp: ShellSimpleOkResponse = serde_json::from_str(line.trim())
            .with_context(|| format!("parse ShellHelper inject-key JSON: {}", line.trim()))?;
        if !resp.ok {
            bail!(
                "ShellHelper inject-key failed: {}",
                resp.error.unwrap_or_else(|| "unknown".into())
            );
        }
        Ok(())
    }

    /// Mouse-wheel scroll (`ACTION_SCROLL` + `SOURCE_MOUSE`) injection on an active managed VirtualDisplay.
    pub async fn inject_vd_scroll(
        &self,
        display_id: u32,
        x: f32,
        y: f32,
        dx: f32,
        dy: f32,
    ) -> Result<()> {
        if display_id == 0 {
            bail!("INVALID_DISPLAY_ID: inject-scroll requires display_id > 0");
        }
        if !x.is_finite() || !y.is_finite() || !dx.is_finite() || !dy.is_finite() {
            bail!("inject_vd_scroll received non-finite values");
        }
        let req = serde_json::json!({
            "cmd": "inject-scroll",
            "display_id": display_id,
            "x": x,
            "y": y,
            "dx": dx,
            "dy": dy,
        })
        .to_string();
        let line = self.send_worker_line(&req).await?;
        let resp: ShellSimpleOkResponse = serde_json::from_str(line.trim())
            .with_context(|| format!("parse ShellHelper inject-scroll JSON: {}", line.trim()))?;
        if !resp.ok {
            bail!(
                "ShellHelper inject-scroll failed: {}",
                resp.error.unwrap_or_else(|| "unknown".into())
            );
        }
        Ok(())
    }

    /// Start hardware `MediaCodec` `PMV1` UDS video stream for an active managed VirtualDisplay.
    pub async fn vd_stream_start(
        &self,
        display_id: u32,
        codec: &str,
        bitrate: u32,
        fps: u32,
        token_hex: &str,
    ) -> Result<ShellVdStreamInfo> {
        if display_id == 0 {
            bail!("INVALID_DISPLAY_ID: vd-stream-start requires display_id > 0");
        }
        let codec_norm = codec.trim().to_ascii_lowercase();
        if codec_norm != "h264" && codec_norm != "hevc" {
            bail!("unsupported stream codec '{codec}' (expected 'h264' or 'hevc')");
        }
        if token_hex.len() != 64 || !token_hex.bytes().all(|b| b.is_ascii_hexdigit()) {
            bail!("vd-stream-start token must be 64 hex chars (32 bytes)");
        }
        let req = serde_json::json!({
            "cmd": "vd-stream-start",
            "display_id": display_id,
            "codec": codec_norm,
            "bitrate": bitrate.clamp(500_000, 20_000_000),
            "fps": fps.clamp(10, 60),
            "token": token_hex,
        })
        .to_string();
        let line = self.send_worker_line(&req).await?;
        parse_vd_stream_start_response(&line)
    }

    /// Stop hardware `MediaCodec` `PMV1` stream on `display_id` (no-op if worker isn't running).
    pub async fn vd_stream_stop(&self, display_id: u32) -> Result<()> {
        if display_id == 0 || !self.is_worker_running().await {
            return Ok(());
        }
        let req = serde_json::json!({
            "cmd": "vd-stream-stop",
            "display_id": display_id,
        })
        .to_string();
        let line = self.send_worker_line(&req).await?;
        let resp: ShellSimpleOkResponse = serde_json::from_str(line.trim())
            .with_context(|| format!("parse ShellHelper vd-stream-stop JSON: {}", line.trim()))?;
        if !resp.ok {
            bail!(
                "ShellHelper vd-stream-stop failed: {}",
                resp.error.unwrap_or_else(|| "unknown".into())
            );
        }
        Ok(())
    }

    /// Request an immediate IDR keyframe on an active `MediaCodec` stream for `display_id`.
    #[allow(dead_code)]
    pub async fn vd_stream_sync(&self, display_id: u32) -> Result<()> {
        if display_id == 0 {
            bail!("INVALID_DISPLAY_ID: vd-stream-sync requires display_id > 0");
        }
        if !self.is_worker_running().await {
            bail!("ShellHelper worker not running");
        }
        let req = serde_json::json!({
            "cmd": "vd-stream-sync",
            "display_id": display_id,
        })
        .to_string();
        let line = self.send_worker_line(&req).await?;
        let resp: ShellSimpleOkResponse = serde_json::from_str(line.trim())
            .with_context(|| format!("parse ShellHelper vd-stream-sync JSON: {}", line.trim()))?;
        if !resp.ok {
            bail!(
                "ShellHelper vd-stream-sync failed: {}",
                resp.error.unwrap_or_else(|| "unknown".into())
            );
        }
        Ok(())
    }

    /// Fetch target app localized label + uncropped adaptive icon PNG via `ShellHelper` (`app-icon`).
    pub async fn fetch_app_icon(&self, package: &str) -> Result<AppIconData> {
        let pkg = package.trim();
        if !is_safe_android_identifier(pkg) || pkg.contains('/') {
            bail!("invalid package name for app-icon '{pkg}'");
        }
        let req = serde_json::json!({
            "cmd": "app-icon",
            "package": pkg,
        })
        .to_string();
        let line = self.send_worker_line(&req).await?;
        let resp: ShellAppIconResponse = serde_json::from_str(line.trim())
            .with_context(|| format!("parse ShellHelper app-icon JSON: {}", line.trim()))?;
        if !resp.ok {
            bail!(
                "ShellHelper app-icon failed for '{pkg}': {}",
                resp.error.unwrap_or_else(|| "unknown".into())
            );
        }
        if resp.icon_sha256.trim().is_empty() || resp.icon_png_b64.trim().is_empty() {
            bail!("ShellHelper app-icon returned empty icon payload for '{pkg}'");
        }
        Ok(AppIconData {
            package: if resp.package.trim().is_empty() {
                pkg.to_string()
            } else {
                resp.package
            },
            label: if resp.label.trim().is_empty() {
                pkg.to_string()
            } else {
                resp.label
            },
            icon_sha256: resp.icon_sha256.trim().to_ascii_lowercase(),
            icon_png_b64: resp.icon_png_b64,
        })
    }

    /// Capture pruned UI tree using warm ShellHelper (`dump`).
    /// For `display_id == 0`, retains the 10s-timeout `/system/bin/uiautomator` XML fallback.
    /// For `display_id > 0`, never falls back to stock `uiautomator` (which ignores virtual displays).
    pub async fn dump_screen_tree(
        &self,
        display_id: u32,
        opts: PruneOptions,
    ) -> Result<ScreenDumpResult> {
        let req = serde_json::json!({
            "cmd": "dump",
            "compressed": true,
            "display_id": display_id,
        })
        .to_string();

        match self.send_worker_line(&req).await {
            Ok(line) => {
                let resp: ShellDumpResponse = serde_json::from_str(line.trim())
                    .context("invalid ShellHelper dump response")?;
                if resp.ok {
                    anyhow::ensure!(resp.display_id == Some(display_id), "DISPLAY_CHANGED");
                    // Older helpers could concatenate multiple app windows on a VD.
                    // They cannot prove that only the top application was read.
                    anyhow::ensure!(
                        display_id == 0 || resp.truncated.is_some(),
                        "SCREEN_TREE_UNAVAILABLE: update ShellHelper"
                    );
                    let (elements, clipped) = prune_shell_nodes(&resp.nodes, opts);
                    let truncated = resp.truncated.unwrap_or(true) || clipped;
                    return Ok(ScreenDumpResult {
                        package: resp.pkg,
                        source: "shell_helper",
                        elements,
                        truncated,
                    });
                }
                let err_msg = resp.error.unwrap_or_else(|| "unknown".into());
                if display_id > 0 {
                    bail!("ShellHelper dump on virtual display {display_id} failed: {err_msg}");
                }
                tracing::warn!(
                    error = %err_msg,
                    "ShellHelper dump returned ok=false; falling back to uiautomator"
                );
            }
            Err(e) => {
                if display_id > 0 {
                    let msg = e.to_string();
                    if msg.starts_with("SHELL_HELPER_TIMEOUT:") {
                        bail!("{msg} (display_id={display_id})");
                    }
                    return Err(e.context(format!(
                        "ShellHelper dump on virtual display {display_id} failed"
                    )));
                }
                tracing::warn!(error = %e, "ShellHelper unavailable; falling back to uiautomator");
            }
        }

        let (package, elements, truncated) = self.fallback_uiautomator_dump(opts).await?;
        Ok(ScreenDumpResult {
            package,
            source: "uiautomator",
            elements,
            truncated,
        })
    }

    async fn fallback_uiautomator_dump(
        &self,
        opts: PruneOptions,
    ) -> Result<(String, Vec<UiElement>, bool)> {
        let out = tokio::time::timeout(
            UIAUTOMATOR_FALLBACK_TIMEOUT,
            Command::new("/system/bin/uiautomator")
                .args(["dump", "--compressed", "/dev/stdout"])
                .output(),
        )
        .await
        .context("uiautomator fallback timeout (10s)")?
        .context("exec /system/bin/uiautomator")?;

        let stdout = String::from_utf8_lossy(&out.stdout);
        parse_uiautomator_xml(&stdout, opts)
    }

    /// Read clipboard via warm ShellHelper `clip-get`, optionally allowing sensitive entries
    /// (strictly for local CLI `import-noroot-key --from-clipboard` pairing, NEVER exposed to MCP).
    pub async fn read_clipboard_raw(&self, include_sensitive: bool) -> Result<ClipboardSnapshot> {
        let req = if include_sensitive {
            serde_json::json!({
                "cmd": "clip-get",
                "include_sensitive": true,
            })
            .to_string()
        } else {
            "clip-get".to_string()
        };
        let line = self.send_worker_line(&req).await?;
        let snap: ClipboardSnapshot = serde_json::from_str(line.trim())
            .map_err(|_| anyhow!("invalid ShellHelper clipboard response"))?;
        Ok(snap)
    }

    /// Clear Android primary clipboard via warm ShellHelper (`clip-clear`, with `clip-set ""` fallback).
    pub async fn clear_clipboard(&self) -> Result<()> {
        let _clip_guard = self.clip_mutex.lock().await;
        let line = self
            .send_worker_line(&serde_json::json!({ "cmd": "clip-clear" }).to_string())
            .await?;
        if let Ok(resp) = serde_json::from_str::<ShellSimpleOkResponse>(line.trim())
            && resp.ok
        {
            return Ok(());
        }
        // Fallback for older ShellHelper without clip-clear
        let line2 = self
            .send_worker_line(
                &serde_json::json!({ "cmd": "clip-set", "text": "", "sensitive": false })
                    .to_string(),
            )
            .await?;
        let resp2: ShellSimpleOkResponse = serde_json::from_str(line2.trim())
            .map_err(|_| anyhow!("invalid ShellHelper clipboard clear response"))?;
        if !resp2.ok {
            bail!(
                "ShellHelper clear_clipboard failed: {}",
                resp2.error.unwrap_or_else(|| "unknown".into())
            );
        }
        Ok(())
    }

    /// Inject UTF-8/CJK text via `ShellHelper`'s unified 3-tier zero-clipboard engine:
    /// - Tier 1 (`key_events`): printable ASCII via `KeyCharacterMap` (zero clipboard, lockscreen-safe)
    /// - Tier 2 (`action_set_text`): CJK/Unicode/Emoji & atomic `clear_first` via transient `UiAutomation` (zero clipboard, lockscreen-safe)
    /// - Tier 3 (`clip_paste_fallback`): sensitive-flagged atomic paste+restore fallback (fails closed with `DEVICE_LOCKED_CLIPBOARD_PROTECTED` when locked).
    ///
    /// Serialized by `clip_mutex` so concurrent VirtualDisplays never race if Tier 3 runs.
    pub async fn input_text_unified(
        &self,
        display_id: u32,
        text: &str,
        clear_first: bool,
    ) -> Result<InputTextMethod> {
        let _clip_guard = self.clip_mutex.lock().await;
        let req = serde_json::json!({
            "cmd": "input-text",
            "display_id": display_id,
            "text": text,
            "clear_first": clear_first,
        })
        .to_string();
        let line = self.send_worker_line(&req).await?;
        parse_input_text_response(&line)
    }

    pub async fn edit_focused_node(&self, request: serde_json::Value) -> Result<serde_json::Value> {
        let line = self.send_worker_line(&request.to_string()).await?;
        let result: serde_json::Value = serde_json::from_str(&line)?;
        if result["ok"] != true {
            bail!(
                "{}",
                result["error"].as_str().unwrap_or("EDITOR_CHECK_FAILED")
            );
        }
        Ok(result)
    }

    pub async fn input_tap(
        &self,
        turn: tokio::sync::OwnedMutexGuard<u64>,
        display_id: u32,
        x: u32,
        y: u32,
        long_press_ms: Option<u32>,
    ) -> Result<()> {
        let x = x.to_string();
        let y = y.to_string();
        if let Some(ms) = long_press_ms.filter(|ms| *ms > 0) {
            let ms = ms.clamp(50, 10_000);
            let args = build_input_args(display_id, &["swipe", &x, &y, &x, &y, &ms.to_string()]);
            dispatch_input(turn, args, Duration::from_millis(u64::from(ms) + 5_000)).await
        } else {
            let args = build_input_args(display_id, &["tap", &x, &y]);
            dispatch_input(turn, args, Duration::from_secs(5)).await
        }
    }

    pub async fn input_swipe(
        &self,
        turn: tokio::sync::OwnedMutexGuard<u64>,
        display_id: u32,
        start: (u32, u32),
        end: (u32, u32),
        duration_ms: u32,
    ) -> Result<()> {
        let args = build_input_args(
            display_id,
            &[
                "swipe",
                &start.0.to_string(),
                &start.1.to_string(),
                &end.0.to_string(),
                &end.1.to_string(),
                &duration_ms.clamp(50, 5_000).to_string(),
            ],
        );
        dispatch_input(turn, args, Duration::from_secs(8)).await
    }

    pub async fn input_keyevent(
        &self,
        turn: tokio::sync::OwnedMutexGuard<u64>,
        display_id: u32,
        keycode: u32,
    ) -> Result<()> {
        let args = build_input_args(display_id, &["keyevent", &keycode.to_string()]);
        dispatch_input(turn, args, Duration::from_secs(5)).await
    }

    /// Resolve a package's default LAUNCHER component via `/system/bin/cmd package resolve-activity --brief`.
    pub async fn resolve_launcher_component(&self, package: &str) -> Result<String> {
        let out = tokio::time::timeout(
            Duration::from_secs(5),
            Command::new("/system/bin/cmd")
                .args(["package", "resolve-activity", "--brief", package])
                .output(),
        )
        .await
        .context("cmd package resolve-activity timeout")?
        .context("exec /system/bin/cmd package resolve-activity")?;
        if !out.status.success() {
            bail!(
                "cmd package resolve-activity '{package}' failed ({}): {}",
                out.status,
                String::from_utf8_lossy(&out.stderr).trim()
            );
        }
        let stdout = String::from_utf8_lossy(&out.stdout);
        parse_resolved_launcher_component(&stdout, package)
    }

    pub async fn launch_app(
        &self,
        package: &str,
        activity: Option<&str>,
        display_id: u32,
    ) -> Result<String> {
        let package = package.trim();
        if !is_safe_android_identifier(package) || package.contains('/') {
            bail!("invalid Android package name '{package}'");
        }
        if safety::is_hard_denied_package(package) || package == VDHOST_PACKAGE {
            bail!("BLOCKED_SENSITIVE_CONTEXT: cannot launch deny-listed package '{package}'");
        }

        let activity = activity.map(str::trim).filter(|s| !s.is_empty());
        let component = if let Some(act) = activity {
            if !is_safe_android_identifier(act) {
                bail!("invalid Android activity name '{act}'");
            }
            let component = if let Some((comp_pkg, comp_cls)) = act.split_once('/') {
                if comp_cls.is_empty() || comp_cls.contains('/') {
                    bail!("invalid Android activity component '{act}'");
                }
                if safety::is_hard_denied_package(comp_pkg)
                    || comp_pkg == VDHOST_PACKAGE
                    || comp_pkg != package
                {
                    bail!(
                        "BLOCKED_SENSITIVE_CONTEXT: cross-package activity '{act}' rejected for package '{package}'"
                    );
                }
                format!("{package}/{comp_cls}")
            } else {
                format!("{package}/{act}")
            };
            if safety::is_sensitive_activity(&component) {
                bail!("BLOCKED_SENSITIVE_CONTEXT: cannot launch sensitive activity '{component}'");
            }
            Some(component)
        } else if display_id > 0 {
            // /system/bin/monkey does not support --display; resolve main launcher component and use am start --display <vid>
            Some(self.resolve_launcher_component(package).await?)
        } else {
            None
        };

        let (out, launched_label) = if let Some(component) = component {
            let args = build_activity_start_args(display_id, &component, activity.is_none());
            let out = tokio::time::timeout(
                Duration::from_secs(8),
                Command::new("/system/bin/am").args(&args).output(),
            )
            .await
            .context("am start timeout")?
            .context("exec /system/bin/am start")?;
            (out, component)
        } else {
            let out = tokio::time::timeout(
                Duration::from_secs(8),
                Command::new("/system/bin/monkey")
                    .args(["-p", package, "-c", "android.intent.category.LAUNCHER", "1"])
                    .output(),
            )
            .await
            .context("monkey launch timeout")?
            .context("exec /system/bin/monkey")?;
            (out, package.to_string())
        };

        let stderr = String::from_utf8_lossy(&out.stderr);
        if !out.status.success() || stderr.contains("Error:") {
            bail!(
                "launch_app '{launched_label}' on display {display_id} failed ({}): {}",
                out.status,
                stderr.trim()
            );
        }
        Ok(launched_label)
    }

    /// Capture raw PNG bytes:
    /// - `display_id == 0`: `/system/bin/screencap -p`
    /// - `display_id > 0`: `ShellHelper` `vd-grab` (ImageReader / UiAutomation.takeScreenshot(vid))
    pub async fn capture_screenshot_png(&self, display_id: u32) -> Result<Vec<u8>> {
        if display_id > 0 {
            return self.vd_grab_png(display_id).await;
        }
        let out = tokio::time::timeout(
            SCREENCAP_TIMEOUT,
            Command::new("/system/bin/screencap").arg("-p").output(),
        )
        .await
        .context("screencap timeout")?
        .context("exec /system/bin/screencap")?;

        if !out.status.success() || out.stdout.len() < 8 {
            bail!(
                "screencap failed ({}): {} bytes",
                out.status,
                out.stdout.len()
            );
        }
        Ok(out.stdout)
    }

    pub async fn read_display_metrics(&self) -> DisplayMetrics {
        let size_out = tokio::time::timeout(
            Duration::from_secs(2),
            Command::new("/system/bin/wm").arg("size").output(),
        )
        .await;
        let density_out = tokio::time::timeout(
            Duration::from_secs(2),
            Command::new("/system/bin/wm").arg("density").output(),
        )
        .await;

        let mut width_px = 1080u32;
        let mut height_px = 2340u32;
        if let Ok(Ok(out)) = size_out {
            let s = String::from_utf8_lossy(&out.stdout);
            if let Some((w, h)) = parse_wm_size(&s) {
                width_px = w;
                height_px = h;
            }
        }
        let mut density_dpi = 440u32;
        if let Ok(Ok(out)) = density_out {
            let s = String::from_utf8_lossy(&out.stdout);
            if let Some(d) = parse_wm_density(&s) {
                density_dpi = d;
            }
        }
        DisplayMetrics {
            width_px,
            height_px,
            density_dpi,
            rotation: 0,
        }
    }

    pub async fn shutdown(&self) {
        let mut guard = self.worker.lock().await;
        if let Some(mut w) = guard.take() {
            w.kill_quietly().await;
        }
    }
}

pub fn is_safe_android_identifier(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 200
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'/' | b'$'))
}

pub fn parse_wm_size(text: &str) -> Option<(u32, u32)> {
    // Prefer Override size over Physical size if present
    let mut found = None;
    for line in text.lines() {
        if let Some((_, rhs)) = line.split_once(':')
            && let Some((w, h)) = rhs.trim().split_once('x')
            && let (Ok(w), Ok(h)) = (w.trim().parse::<u32>(), h.trim().parse::<u32>())
        {
            found = Some((w, h));
        }
    }
    found
}

pub fn parse_wm_density(text: &str) -> Option<u32> {
    let mut found = None;
    for line in text.lines() {
        if let Some((_, rhs)) = line.split_once(':')
            && let Ok(d) = rhs.trim().parse::<u32>()
        {
            found = Some(d);
        }
    }
    found
}

#[cfg(all(test, target_arch = "x86_64", target_env = "musl"))]
pub(crate) use tests::guest_paths;

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(all(target_arch = "x86_64", target_env = "musl"))]
    pub(crate) fn guest_paths() -> phone_mcp_core::config::ModePaths {
        use phone_mcp_core::config::ModePaths;
        assert_eq!(
            std::process::Command::new("/system/bin/getprop")
                .arg("ro.boot.qemu")
                .output()
                .unwrap()
                .stdout,
            b"1\n"
        );
        let dir = std::env::current_dir().unwrap();
        assert!(
            dir.parent() == Some(Path::new("/data/local/tmp"))
                && dir
                    .file_name()
                    .unwrap()
                    .to_string_lossy()
                    .starts_with("prism_")
        );
        let paths = ModePaths::for_mode(guest_mode(), Some(&dir));
        assert_eq!(std::env::current_exe().unwrap(), paths.bin_dir.join("chat"));
        paths
    }

    #[cfg(all(target_arch = "x86_64", target_env = "musl"))]
    fn guest_mode() -> phone_mcp_core::types::RuntimeMode {
        use phone_mcp_core::types::RuntimeMode;
        // SAFETY: geteuid takes no arguments and is always available on Linux.
        match unsafe { libc::geteuid() } {
            0 => RuntimeMode::Root,
            2000 => RuntimeMode::Shell,
            _ => panic!("unexpected Android test UID"),
        }
    }

    #[cfg(all(target_arch = "x86_64", target_env = "musl"))]
    #[tokio::test]
    #[ignore = "only the disposable Android guest runs the synthetic chat package"]
    async fn chat_guest() {
        let paths = guest_paths();
        CHAT_GUEST_BIN.set(paths.bin_dir.clone()).unwrap();
        crate::init_tracing();
        crate::cmd_serve(guest_mode(), paths).await.unwrap();
    }

    #[test]
    fn parses_wm_outputs() {
        assert_eq!(
            parse_wm_size("Physical size: 1080x2340\n"),
            Some((1080, 2340))
        );
        assert_eq!(
            parse_wm_size("Physical size: 1080x2340\nOverride size: 720x1560\n"),
            Some((720, 1560))
        );
        assert_eq!(parse_wm_density("Physical density: 440\n"), Some(440));
        assert_eq!(
            sh_single_quote("/data/app/~~abc/io.local.vdhost/base.apk"),
            "'/data/app/~~abc/io.local.vdhost/base.apk'"
        );
        assert_eq!(sh_single_quote("a'b"), "'a'\\''b'");
        assert!(!resolve_su_binary().is_empty());
    }

    #[cfg(unix)]
    #[test]
    fn validates_headless_shell_helper_dex_permissions_fail_closed() {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};
        let dir = tempfile::tempdir().unwrap();
        let dex_path = dir.path().join("shell_helper.dex");

        // Missing file -> error
        assert!(
            resolve_fallback_dex_from_candidates(std::slice::from_ref(&dex_path), None).is_err()
        );

        // Empty file -> rejected
        std::fs::write(&dex_path, b"").unwrap();
        std::fs::set_permissions(&dex_path, std::fs::Permissions::from_mode(0o444)).unwrap();
        assert!(validate_readonly_dex_path(&dex_path, None).is_err());

        // World-writable (0o666) -> rejected fail-closed
        std::fs::set_permissions(&dex_path, std::fs::Permissions::from_mode(0o644)).unwrap();
        std::fs::write(&dex_path, b"dex\n039\0").unwrap();
        std::fs::set_permissions(&dex_path, std::fs::Permissions::from_mode(0o666)).unwrap();
        let err_world = validate_readonly_dex_path(&dex_path, None)
            .unwrap_err()
            .to_string();
        assert!(err_world.contains("SECURITY_REJECTED"), "got: {err_world}");

        // Group-writable (0o664) -> rejected fail-closed
        std::fs::set_permissions(&dex_path, std::fs::Permissions::from_mode(0o664)).unwrap();
        assert!(validate_readonly_dex_path(&dex_path, None).is_err());

        // Symlink -> rejected fail-closed
        let link_path = dir.path().join("link.dex");
        std::os::unix::fs::symlink(&dex_path, &link_path).unwrap();
        assert!(validate_readonly_dex_path(&link_path, None).is_err());

        // Read-only 0o444 -> accepted when owner matches, rejected when expected_uid mismatches!
        std::fs::set_permissions(&dex_path, std::fs::Permissions::from_mode(0o444)).unwrap();
        let cur_uid = std::fs::symlink_metadata(&dex_path).unwrap().uid();
        assert!(validate_readonly_dex_path(&dex_path, Some(cur_uid)).is_ok());
        assert!(validate_readonly_dex_path(&dex_path, Some(cur_uid.wrapping_add(1))).is_err());
        assert_eq!(
            resolve_fallback_dex_from_candidates(std::slice::from_ref(&dex_path), Some(cur_uid))
                .unwrap(),
            dex_path
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn cancelled_client_keeps_input_turn_until_child_exits() {
        let turn = Arc::new(Mutex::new(0));
        let mut child = Command::new("cat")
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .kill_on_drop(true)
            .spawn()
            .unwrap();
        let pipe = child.stdin.take().unwrap();
        drop(wait_for_input(
            turn.clone().lock_owned().await,
            child,
            Duration::from_secs(5),
        ));
        tokio::task::yield_now().await;
        assert!(turn.try_lock().is_err());
        drop(pipe);
        drop(
            tokio::time::timeout(Duration::from_secs(2), turn.lock())
                .await
                .unwrap(),
        );
    }

    #[test]
    fn builds_display_aware_input_args() {
        assert_eq!(
            build_input_args(0, &["tap", "100", "200"]),
            vec!["tap", "100", "200"]
        );
        assert_eq!(
            build_input_args(3, &["tap", "100", "200"]),
            vec!["-d", "3", "tap", "100", "200"]
        );
        assert_eq!(
            build_input_args(4, &["keyevent", "4"]),
            vec!["-d", "4", "keyevent", "4"]
        );
    }

    #[test]
    fn virtual_launcher_matches_home_intent_without_changing_explicit_launches() {
        let component = "com.example/.Main";
        assert_eq!(
            build_activity_start_args(3, component, true),
            [
                "start",
                "--display",
                "3",
                "-a",
                "android.intent.action.MAIN",
                "-c",
                "android.intent.category.LAUNCHER",
                "-n",
                component
            ]
        );
        assert_eq!(
            build_activity_start_args(3, component, false),
            ["start", "--display", "3", "-n", component]
        );
        assert_eq!(
            build_activity_start_args(0, component, false),
            ["start", "-n", component]
        );
    }

    #[test]
    fn parses_resolved_launcher_component_and_enforces_safety() {
        let bili_out = "priority=0 preferredOrder=0 match=0x108000 specificIndex=-1 isDefault=false\ntv.danmaku.bili/.MainActivityV2\n";
        assert_eq!(
            parse_resolved_launcher_component(bili_out, "tv.danmaku.bili").unwrap(),
            "tv.danmaku.bili/.MainActivityV2"
        );

        let qq_out = "priority=0 preferredOrder=0 match=0x108000\ncom.tencent.mobileqq/.activity.SplashActivity\n";
        assert_eq!(
            parse_resolved_launcher_component(qq_out, "com.tencent.mobileqq").unwrap(),
            "com.tencent.mobileqq/.activity.SplashActivity"
        );

        // Cross-package spoofing rejected
        let spoof = "priority=0\ncom.chinamworld.bocmbci/.MainActivity\n";
        assert!(
            parse_resolved_launcher_component(spoof, "com.android.settings")
                .unwrap_err()
                .to_string()
                .contains("BLOCKED_SENSITIVE_CONTEXT")
        );

        let mismatch = "priority=0\ncom.other.app/.MainActivity\n";
        assert!(
            parse_resolved_launcher_component(mismatch, "com.android.settings")
                .unwrap_err()
                .to_string()
                .contains("BLOCKED_SENSITIVE_CONTEXT")
        );

        // Hard-denied package rejected directly
        assert!(
            parse_resolved_launcher_component(spoof, "com.chinamworld.bocmbci")
                .unwrap_err()
                .to_string()
                .contains("BLOCKED_SENSITIVE_CONTEXT")
        );

        // Sensitive activity component rejected
        let pay_out = "priority=0\ncom.tencent.mm/.plugin.wallet.ui.PayUI\n";
        assert!(
            parse_resolved_launcher_component(pay_out, "com.tencent.mm")
                .unwrap_err()
                .to_string()
                .contains("BLOCKED_SENSITIVE_CONTEXT")
        );

        // Empty / not found
        assert!(
            parse_resolved_launcher_component("No activity found\n", "com.example.none").is_err()
        );
    }

    #[test]
    fn classifies_shell_helper_events_and_replies_and_rejects_secure_vd_grab() {
        assert_eq!(
            classify_worker_stdout_line(
                r#"{"event":"vd_task_handoff","display_id":7,"task_id":1784,"new_display_id":0}"#
            ),
            WorkerStdoutLine::Event(ShellHelperEvent::VdTaskHandoff {
                display_id: 7,
                task_id: 1784,
                new_display_id: 0,
            })
        );
        assert_eq!(
            classify_worker_stdout_line(r#"{"event":"vd_human_input","display_id":7}"#),
            WorkerStdoutLine::Event(ShellHelperEvent::VdHumanInput { display_id: 7 })
        );
        assert_eq!(
            classify_worker_stdout_line(r#"{"event":"vd_top_inset_needed","display_id":7}"#),
            WorkerStdoutLine::Event(ShellHelperEvent::VdTopInsetNeeded { display_id: 7 })
        );
        assert_eq!(
            classify_worker_stdout_line(
                r#"{"event":"vd_inset_detached","display_id":7,"attach_token":123}"#
            ),
            WorkerStdoutLine::Event(ShellHelperEvent::VdInsetDetached {
                display_id: 7,
                attach_token: 123
            })
        );
        assert_eq!(
            classify_worker_stdout_line(
                r#"{"event":"vd_resized","display_id":7,"width":992,"height":1748,"dpi":440}"#
            ),
            WorkerStdoutLine::Event(ShellHelperEvent::VdResized {
                display_id: 7,
                width: 992,
                height: 1748,
                dpi: 440,
            })
        );
        assert_eq!(
            classify_worker_stdout_line(
                r#"{"event":"vd_app_ready","display_id":84,"package":"tv.danmaku.bili"}"#
            ),
            WorkerStdoutLine::Event(ShellHelperEvent::VdAppReady {
                display_id: 84,
                package: "tv.danmaku.bili".into(),
            })
        );
        assert_eq!(
            classify_worker_stdout_line(r#"{"event":"vd_app_exited","display_id":84}"#),
            WorkerStdoutLine::Event(ShellHelperEvent::VdAppExited { display_id: 84 })
        );
        assert_eq!(
            classify_worker_stdout_line(r#"{"event":"future_unknown","x":1}"#),
            WorkerStdoutLine::UnknownEvent("future_unknown".into())
        );

        // UI dump reply containing the literal substring `"event"` inside a nested node MUST stay Reply!
        let dump_reply =
            r#"{"ok":true,"pkg":"com.example","nodes":[{"t":"handle \"event\" now"}]}"#;
        assert_eq!(
            classify_worker_stdout_line(dump_reply),
            WorkerStdoutLine::Reply(dump_reply.to_string())
        );

        // vd-grab secure=true fails closed with BLOCKED_SENSITIVE_CONTEXT: FLAG_SECURE
        let sec_err =
            parse_vd_grab_png_response(r#"{"ok":false,"secure":true,"error":"FLAG_SECURE"}"#, 7)
                .unwrap_err()
                .to_string();
        assert!(
            sec_err.contains("BLOCKED_SENSITIVE_CONTEXT") && sec_err.contains("FLAG_SECURE"),
            "got: {sec_err}"
        );

        // Accepts both png_base64 and data_b64 alias for valid PNG payload
        let mut sample_png = Vec::new();
        image::DynamicImage::ImageRgba8(image::RgbaImage::from_pixel(
            8,
            8,
            image::Rgba([10, 20, 30, 255]),
        ))
        .write_to(
            &mut std::io::Cursor::new(&mut sample_png),
            image::ImageFormat::Png,
        )
        .unwrap();
        let b64 = base64::engine::general_purpose::STANDARD.encode(&sample_png);
        let resp1 = format!(r#"{{"ok":true,"display_id":7,"png_base64":"{b64}"}}"#);
        let resp2 = format!(r#"{{"ok":true,"display_id":7,"data_b64":"{b64}"}}"#);
        assert_eq!(parse_vd_grab_png_response(&resp1, 7).unwrap(), sample_png);
        assert_eq!(parse_vd_grab_png_response(&resp2, 7).unwrap(), sample_png);
        assert!(parse_vd_grab_png_response(&resp1, 8).is_err());
        let no_id = format!(r#"{{"ok":true,"png_base64":"{b64}"}}"#);
        assert!(parse_vd_grab_png_response(&no_id, 7).is_err());
        let error = parse_vd_grab_png_response("synthetic-invalid-image", 7).unwrap_err();
        assert!(!error.to_string().contains("synthetic-invalid-image"));
    }

    #[tokio::test]
    async fn stdout_demux_loop_interleaves_async_events_and_fifo_command_replies() {
        let (mut writer, reader) = tokio::io::duplex(4096);
        let pending_reply: PendingReplySlot = Arc::new(SyncMutex::new(None));
        let (ev_tx, mut ev_rx) = tokio::sync::mpsc::unbounded_channel();
        let event_slot = Arc::new(SyncMutex::new(Some(ev_tx)));

        let task = tokio::spawn(run_worker_stdout_loop(
            BufReader::new(reader),
            pending_reply.clone(),
            event_slot,
        ));

        // 1. Unsolicited event BEFORE any pending command
        writer
            .write_all(b"{\"event\":\"vd_human_input\",\"display_id\":5}\n")
            .await
            .unwrap();
        assert_eq!(
            ev_rx.recv().await.unwrap(),
            ShellHelperEvent::VdHumanInput { display_id: 5 }
        );

        // 2. Interleaved events DURING a pending command never hijack the oneshot reply
        let (tx1, rx1) = oneshot::channel();
        *pending_reply.lock() = Some(tx1);
        writer
            .write_all(
                b"{\"event\":\"vd_resized\",\"display_id\":5,\"width\":992,\"height\":1748,\"dpi\":440}\n\
                  {\"event\":\"vd_app_ready\",\"display_id\":5,\"package\":\"tv.danmaku.bili\"}\n\
                  {\"event\":\"vd_task_handoff\",\"display_id\":5,\"task_id\":99,\"new_display_id\":0}\n\
                  {\"ok\":true,\"registered\":true,\"vdhost_uid\":10235}\n",
            )
            .await
            .unwrap();

        let reply1 = rx1.await.unwrap().unwrap();
        assert!(reply1.contains("\"registered\":true"));
        assert_eq!(
            ev_rx.recv().await.unwrap(),
            ShellHelperEvent::VdResized {
                display_id: 5,
                width: 992,
                height: 1748,
                dpi: 440,
            }
        );
        assert_eq!(
            ev_rx.recv().await.unwrap(),
            ShellHelperEvent::VdAppReady {
                display_id: 5,
                package: "tv.danmaku.bili".into(),
            }
        );
        assert_eq!(
            ev_rx.recv().await.unwrap(),
            ShellHelperEvent::VdTaskHandoff {
                display_id: 5,
                task_id: 99,
                new_display_id: 0,
            }
        );

        // 3. EOF cleanly fails any in-flight pending reply
        let (tx2, rx2) = oneshot::channel();
        *pending_reply.lock() = Some(tx2);
        drop(writer);
        assert!(rx2.await.unwrap().is_err());
        let _ = task.await;
    }

    #[test]
    fn lockscreen_requires_verified_independent_group() {
        let mut reply: ShellVdCreateResponse =
            serde_json::from_str(r#"{"ok":true,"allow_lockscreen":true}"#).unwrap();
        assert!(!reply.matches_lockscreen_policy(true));
        reply.display_group_id = 2;
        assert!(!reply.matches_lockscreen_policy(true));
        reply.vdm = true;
        assert!(reply.matches_lockscreen_policy(true));
        assert!(!reply.matches_lockscreen_policy(false));
        reply.display_group_id = 0;
        assert!(!reply.matches_lockscreen_policy(true));
        reply.allow_lockscreen = false;
        assert!(reply.matches_lockscreen_policy(false));
    }

    #[test]
    fn parses_unified_input_text_methods_and_lockscreen_clipboard_error() {
        assert_eq!(
            parse_input_text_response(r#"{"ok":true,"method":"key_events"}"#).unwrap(),
            InputTextMethod::KeyEvents
        );
        assert_eq!(
            parse_input_text_response(r#"{"ok":true,"method":"action_set_text"}"#).unwrap(),
            InputTextMethod::ActionSetText
        );
        assert_eq!(
            parse_input_text_response(r#"{"ok":true,"method":"clip_paste_fallback"}"#).unwrap(),
            InputTextMethod::ClipPasteFallback
        );
        assert_eq!(
            parse_input_text_response(r#"{"ok":true,"method":"key_events"}"#)
                .unwrap()
                .as_str(),
            "key_events"
        );

        let locked_err = parse_input_text_response(
            r#"{"ok":false,"error":"DEVICE_LOCKED_CLIPBOARD_PROTECTED"}"#,
        )
        .unwrap_err()
        .to_string();
        assert_eq!(locked_err, "DEVICE_LOCKED_CLIPBOARD_PROTECTED");

        let vd_disabled_err =
            parse_input_text_response(r#"{"ok":false,"error":"LOCKSCREEN_VD_DISABLED"}"#)
                .unwrap_err()
                .to_string();
        assert_eq!(vd_disabled_err, "LOCKSCREEN_VD_DISABLED");

        let generic_err =
            parse_input_text_response(r#"{"ok":false,"error":"no_focused_editable"}"#)
                .unwrap_err()
                .to_string();
        assert!(
            generic_err.contains("no_focused_editable"),
            "got: {generic_err}"
        );
    }

    #[tokio::test]
    async fn extracts_worker_cmd_name_and_emits_structured_shell_helper_timeout() {
        assert_eq!(
            extract_worker_cmd_name(r#"{"cmd":"vd-grab","display_id":3,"format":"png"}"#),
            "vd-grab"
        );
        assert_eq!(
            extract_worker_cmd_name(r#"{"cmd":"input-text","text":"你好"}"#),
            "input-text"
        );
        assert_eq!(extract_worker_cmd_name("clip-get"), "clip-get");
        assert_eq!(extract_worker_cmd_name("   "), "unknown");
        assert_eq!(
            format_shell_helper_timeout("dump", WORKER_CMD_TIMEOUT),
            "SHELL_HELPER_TIMEOUT: command 'dump' timed out after 8s"
        );
        assert_eq!(
            format_shell_helper_timeout("startup", WORKER_STARTUP_TIMEOUT),
            "SHELL_HELPER_TIMEOUT: command 'startup' timed out after 6s"
        );

        // Live async timeout clears pending_reply slot and returns exact SHELL_HELPER_TIMEOUT prefix
        let pending_reply: PendingReplySlot = Arc::new(SyncMutex::new(None));
        let (tx, rx) = oneshot::channel();
        *pending_reply.lock() = Some(tx);
        let err =
            await_worker_reply_with_timeout("dump", Duration::from_millis(20), rx, &pending_reply)
                .await
                .unwrap_err()
                .to_string();
        assert_eq!(
            err,
            "SHELL_HELPER_TIMEOUT: command 'dump' timed out after 0s"
        );
        assert!(pending_reply.lock().is_none());
    }

    #[test]
    fn parses_vd_stream_start_response_and_rejects_unsafe_socket_path() {
        // Linux/Android abstract-namespace Unix socket (@pmcp_stream_<pid>_<seq>)
        let ok_abs = parse_vd_stream_start_response(
            r#"{"ok":true,"socket_path":"@pmcp_stream_1234_1","codec":"h264","width":1080,"height":2340}"#,
        )
        .unwrap();
        assert_eq!(ok_abs.socket_path, "@pmcp_stream_1234_1");
        assert_eq!(ok_abs.codec, "h264");
        assert_eq!((ok_abs.width, ok_abs.height), (1080, 2340));

        // Filesystem UDS path (host/macOS test compatibility)
        let ok_fs = parse_vd_stream_start_response(
            r#"{"ok":true,"socket_path":"/data/local/tmp/pmcp_stream_1234_1.sock","codec":"h264","width":1080,"height":2340}"#,
        )
        .unwrap();
        assert_eq!(ok_fs.socket_path, "/data/local/tmp/pmcp_stream_1234_1.sock");

        // Unsafe abstract names, path traversal, and unexpected directories fail closed
        for bad in [
            "@evil",
            "@pmcp_stream_",
            "@pmcp_stream_../x",
            "@pmcp_stream_1/2",
            "@pmcp_stream_1 2",
            "",
            "/data/adb/evil.sock",
            "/data/local/tmp/pmcp_stream_../x.sock",
        ] {
            let line = serde_json::json!({
                "ok": true,
                "socket_path": bad,
                "codec": "h264",
                "width": 1080,
                "height": 2340
            })
            .to_string();
            let err = parse_vd_stream_start_response(&line)
                .unwrap_err()
                .to_string();
            assert!(
                err.contains("SECURITY_REJECTED") || err.contains("empty socket_path"),
                "expected rejection for '{bad}', got: {err}"
            );
        }

        // Abstract name exceeding 100 chars rejected
        let long_abs = format!("@pmcp_stream_{}", "a".repeat(95));
        let long_line = serde_json::json!({
            "ok": true,
            "socket_path": long_abs,
            "codec": "h264",
            "width": 1080,
            "height": 2340
        })
        .to_string();
        assert!(
            parse_vd_stream_start_response(&long_line)
                .unwrap_err()
                .to_string()
                .contains("SECURITY_REJECTED")
        );

        // Zero dimensions rejected
        assert!(
            parse_vd_stream_start_response(
                r#"{"ok":true,"socket_path":"@pmcp_stream_1_1","codec":"hevc","width":0,"height":2340}"#
            )
            .is_err()
        );
    }
}
