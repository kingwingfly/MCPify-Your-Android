use std::collections::HashSet;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::process::Stdio;
use std::sync::Arc;
use std::time::Duration;

use bon::Builder;
use clap::ValueEnum;
use parking_lot::Mutex;
use tokio::process::Command;
use tokio::sync::oneshot;
use tracing::{info, warn};

/// Exit code emitted by `phone-mcp-view --auto-exit-when-empty` when all VDs close naturally.
/// Distinguished from manual user close (exit `0`) so `--pause-on-preview-close` never fires
/// a false emergency pause or silences future sessions during SSE race windows.
pub const VIEWER_EXIT_AUTO_EMPTY: i32 = 42;

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum PreviewMode {
    Native,
    Silent,
}

pub type PauseCallback =
    Arc<dyn Fn() -> Pin<Box<dyn Future<Output = anyhow::Result<()>> + Send>> + Send + Sync>;

/// Connection parameters forwarded to the sibling `phone-mcp-view` process so it connects
/// directly over CNSA 2.0 PQC mTLS (zero ADB, zero plaintext localhost HTTP, zero `scrcpy`).
#[derive(Debug, Clone, PartialEq, Eq, Builder)]
pub struct NativeViewerLaunchSpec {
    pub config_path: Option<PathBuf>,
    pub endpoint_url: String,
    pub pki_dir: PathBuf,
    pub ca_pin: String,
    pub server_name: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ActiveVdSpec {
    pub display_id: u32,
    pub label: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum VdSyncUpdate {
    /// Authoritative snapshot of all currently active VDs (from `phone_mcp.vd_state` SSE push
    /// or `manage_virtual_display`).
    /// - `existing_ids`: every active `display_id > 0` (including empty VDs).
    /// - `ready`: active VDs with a non-empty `foreground_pkg` eligible to trigger the viewer.
    /// - `preview_open_seq`: monotonic sequence incremented when the user clicks "桌面投屏" / "桌面" on the phone.
    /// - `preview_focus_display_id`: optional target VD requested by the phone trigger.
    FullSnapshot {
        existing_ids: HashSet<u32>,
        ready: Vec<ActiveVdSpec>,
        preview_open_seq: Option<u64>,
        preview_focus_display_id: Option<u32>,
    },
    /// Incremental notification that a specific VD has a ready foreground app (from `launch_app`
    /// or actuation targeting `display_id > 0` with a non-empty `foreground_pkg`).
    EnsureSingle(ActiveVdSpec),
}

struct RunningViewer {
    generation: u64,
    kill_tx: Option<oneshot::Sender<()>>,
}

#[cfg(target_os = "linux")]
struct GatewaySettings {
    automatic: Arc<std::sync::atomic::AtomicBool>,
    forward: Option<Arc<crate::adb::Forward>>,
    discovery: Option<Arc<crate::gateway::lan::Discovery>>,
}

#[derive(Default)]
struct ManagerState {
    #[cfg(target_os = "linux")]
    gateway: Option<GatewaySettings>,
    ready: bool,
    launching: bool,
    #[cfg(target_os = "linux")]
    desktop_unavailable: Option<std::time::Instant>,
    running: Option<RunningViewer>,
    known_active_ids: HashSet<u32>,
    /// Set if the user manually closes `phone-mcp-view` while VDs remain active; reset once all
    /// VDs are destroyed OR when the phone triggers `open_desktop_preview` (`preview_open_seq` advances).
    silenced: bool,
    /// Last observed `preview_open_seq` from `phone_mcp.vd_state` SSE snapshots.
    last_preview_open_seq: Option<u64>,
    next_gen: u64,
    warned_no_viewer: bool,
    shutting_down: bool,
}

impl ManagerState {
    fn may_open(&self, manual: bool) -> bool {
        if self.shutting_down
            || self.known_active_ids.is_empty()
            || self.running.is_some()
            || self.silenced
        {
            return false;
        }
        #[cfg(target_os = "linux")]
        if !manual && let Some(settings) = &self.gateway {
            return settings
                .automatic
                .load(std::sync::atomic::Ordering::Acquire)
                && self
                    .desktop_unavailable
                    .is_none_or(|t| t.elapsed() >= Duration::from_secs(10));
        }
        #[cfg(not(target_os = "linux"))]
        let _ = manual;
        true
    }
}

/// Manages a single multi-VD native `phone-mcp-view` child process spawned on demand when at
/// least one VirtualDisplay has a ready `foreground_pkg`. Keeps `phone-mcp-proxy` 100% headless.
pub struct NativePreviewManager {
    mode: PreviewMode,
    pause_on_preview_close: bool,
    launch_spec: NativeViewerLaunchSpec,
    viewer_bin: Option<PathBuf>,
    pause_cb: PauseCallback,
    state: Arc<Mutex<ManagerState>>,
}

impl NativePreviewManager {
    pub fn new(
        mode: PreviewMode,
        pause_on_preview_close: bool,
        launch_spec: NativeViewerLaunchSpec,
        pause_cb: PauseCallback,
    ) -> Arc<Self> {
        let viewer_bin = if mode == PreviewMode::Native {
            locate_viewer_binary()
        } else {
            None
        };
        if mode == PreviewMode::Native && viewer_bin.is_none() {
            warn!(
                "phone-mcp-view binary not found beside proxy or in PATH; degrading silently to no desktop preview"
            );
        }
        Arc::new(Self {
            mode,
            pause_on_preview_close,
            launch_spec,
            viewer_bin,
            pause_cb,
            state: Arc::new(Mutex::new(ManagerState::default())),
        })
    }

    #[cfg(test)]
    pub fn new_with_binary(
        viewer_bin: PathBuf,
        launch_spec: NativeViewerLaunchSpec,
        pause_on_preview_close: bool,
        pause_cb: PauseCallback,
    ) -> Arc<Self> {
        Arc::new(Self {
            mode: PreviewMode::Native,
            pause_on_preview_close,
            launch_spec,
            viewer_bin: Some(viewer_bin),
            pause_cb,
            state: Arc::new(Mutex::new(ManagerState::default())),
        })
    }

    #[cfg(any(test, target_os = "linux"))]
    pub async fn is_viewer_running(&self) -> bool {
        self.state.lock().running.is_some()
    }

    #[cfg(target_os = "linux")]
    pub(crate) fn attach_gateway(
        &self,
        automatic: Arc<std::sync::atomic::AtomicBool>,
        forward: Option<Arc<crate::adb::Forward>>,
        discovery: Option<Arc<crate::gateway::lan::Discovery>>,
    ) {
        self.state.lock().gateway = Some(GatewaySettings {
            automatic,
            forward,
            discovery,
        });
    }

    #[cfg(target_os = "linux")]
    pub(crate) async fn open_if_ready(self: &Arc<Self>) {
        {
            let mut state = self.state.lock();
            state.silenced = false;
            state.desktop_unavailable = None;
        }
        self.ensure_viewer(false).await;
    }

    #[cfg(target_os = "linux")]
    pub async fn open_from_panel(self: &Arc<Self>, display_id: u32) -> bool {
        if display_id == 0 {
            return false;
        }
        {
            let mut state = self.state.lock();
            state.silenced = false;
            state.known_active_ids.insert(display_id);
        }
        self.ensure_viewer(true).await;
        self.is_viewer_running().await
    }

    #[cfg(target_os = "linux")]
    pub fn close_from_panel(&self) {
        let mut state = self.state.lock();
        state.silenced = true;
        if let Some(tx) = state.running.take().and_then(|mut v| v.kill_tx.take()) {
            let _ = tx.send(());
        }
    }

    /// Synchronizes the native viewer from a real-time `phone_mcp.vd_state` SSE push payload
    /// (`{"active_displays": [...], "act_paused": bool}`).
    pub async fn sync_from_vd_state_json(self: &Arc<Self>, data: &serde_json::Value) {
        if self.mode != PreviewMode::Native {
            return;
        }
        if let Some(update) = parse_vd_state_push_value(data) {
            self.apply_update(update).await;
        }
    }

    pub async fn observe_mcp_json(self: &Arc<Self>, raw_json: &str) {
        if self.mode != PreviewMode::Native {
            return;
        }
        if let Some(update) = extract_vd_updates_from_mcp_json(raw_json) {
            self.apply_update(update).await;
        }
    }

    pub async fn apply_update(self: &Arc<Self>, update: VdSyncUpdate) {
        if self.mode != PreviewMode::Native {
            return;
        }
        let mut kill_tx_opt: Option<oneshot::Sender<()>> = None;

        {
            let mut st = self.state.lock();
            if st.shutting_down {
                return;
            }
            match update {
                VdSyncUpdate::FullSnapshot {
                    existing_ids,
                    ready,
                    preview_open_seq,
                    preview_focus_display_id,
                } => {
                    let phone_triggered = match preview_open_seq {
                        Some(seq) => {
                            let bumped = st.last_preview_open_seq.is_some_and(|prev| seq > prev);
                            st.last_preview_open_seq = Some(seq);
                            bumped
                        }
                        None => false,
                    };

                    st.ready = !ready.is_empty() || phone_triggered;
                    st.known_active_ids = existing_ids;
                    if st.known_active_ids.is_empty() {
                        st.ready = false;
                        st.silenced = false;
                        if let Some(mut running) = st.running.take() {
                            kill_tx_opt = running.kill_tx.take();
                        }
                    } else if phone_triggered {
                        info!(focus_display_id = ?preview_focus_display_id, "phone requested desktop preview");
                        st.silenced = false;
                    }
                }
                VdSyncUpdate::EnsureSingle(spec) => {
                    if spec.display_id > 0 {
                        st.known_active_ids.insert(spec.display_id);
                        st.ready = true;
                    }
                }
            }
        }

        if let Some(tx) = kill_tx_opt {
            info!("closing native phone-mcp-view because no active virtual displays remain");
            let _ = tx.send(());
        }

        self.ensure_viewer(false).await;
    }

    async fn ensure_viewer(self: &Arc<Self>, manual: bool) {
        if self.mode != PreviewMode::Native {
            return;
        }
        let Some(viewer_bin) = self.viewer_bin.clone() else {
            let mut st = self.state.lock();
            if !st.warned_no_viewer {
                st.warned_no_viewer = true;
                warn!("phone-mcp-view binary unavailable; skipping native desktop preview");
            }
            return;
        };

        let generation = {
            let mut st = self.state.lock();
            if (!manual && !st.ready) || st.launching || !st.may_open(manual) {
                return;
            }
            st.launching = true;
            st.next_gen = st.next_gen.wrapping_add(1);
            st.next_gen
        };
        // Never put desktop/session discovery on the MCP response path. A
        // headless SSH session may be serving requests before graphical login.
        #[cfg(target_os = "linux")]
        if !manual && crate::linux_auth::user_service() {
            let manager = self.clone();
            tokio::spawn(async move {
                manager.launch(viewer_bin, generation, false).await;
                manager.state.lock().launching = false;
            });
            return;
        }
        self.launch(viewer_bin, generation, manual).await;
        self.state.lock().launching = false;
    }

    async fn launch(&self, viewer_bin: PathBuf, generation: u64, manual: bool) {
        let launch = std::process::Command::new(&viewer_bin);
        #[cfg(target_os = "linux")]
        let launch = if crate::linux_auth::user_service() {
            let Ok(Ok(ready)) = tokio::task::spawn_blocking(move || {
                let mut launch = launch;
                crate::linux_auth::apply_desktop_env(&mut launch)?;
                Ok::<_, anyhow::Error>(launch)
            })
            .await
            else {
                self.state.lock().desktop_unavailable = Some(std::time::Instant::now());
                tracing::debug!("No owner desktop available to open the viewer");
                return;
            };
            ready
        } else {
            launch
        };
        // Resolve the live ADB mapping only after an authenticated response
        // or owner probe. Never use a profile's placeholder loopback port.
        #[cfg(target_os = "linux")]
        let (spec, targets) = {
            let mut st = self.state.lock();
            st.desktop_unavailable = None;
            if !st.may_open(manual) || (!manual && !st.ready) {
                return;
            }
            let mut spec = self.launch_spec.clone();
            let mut targets = None;
            if let Some(discovery) = st.gateway.as_ref().and_then(|g| g.discovery.as_ref()) {
                if discovery.active().is_none() {
                    return;
                }
                targets = Some(discovery.subscribe());
                spec.endpoint_url.clear();
            } else if let Some(forward) = st.gateway.as_ref().and_then(|g| g.forward.as_ref()) {
                let Ok(address) = forward.active_address() else {
                    return;
                };
                spec.endpoint_url = format!("https://{address}");
            }
            (spec, targets)
        };
        #[cfg(not(target_os = "linux"))]
        let (spec, targets) = (self.launch_spec.clone(), None);
        let args = build_native_viewer_args(&spec);
        let mut cmd = Command::from(launch);
        cmd.args(&args)
            .stdin(if targets.is_some() {
                Stdio::piped()
            } else {
                Stdio::null()
            })
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .kill_on_drop(true);

        match cmd.spawn() {
            Ok(mut child) => {
                let (kill_tx, kill_rx) = oneshot::channel::<()>();
                let inserted = {
                    let mut st = self.state.lock();
                    if !st.may_open(manual) || (!manual && !st.ready) {
                        false
                    } else {
                        st.running = Some(RunningViewer {
                            generation,
                            kill_tx: Some(kill_tx),
                        });
                        true
                    }
                };
                if !inserted {
                    let _ = child.kill().await;
                    let _ = child.wait().await;
                    return;
                }
                info!(
                    bin = %viewer_bin.display(),
                    "spawned native PQC phone-mcp-view window"
                );

                let state = self.state.clone();
                let pause_on_close = self.pause_on_preview_close;
                let pause_cb = self.pause_cb.clone();
                tokio::spawn(async move {
                    let updates = targets
                        .zip(child.stdin.take())
                        .map(|(rx, pipe)| tokio::spawn(send_targets(rx, pipe)));
                    let unexpected_exit = tokio::select! {
                        _ = kill_rx => {
                            let _ = child.kill().await;
                            let _ = child.wait().await;
                            None
                        }
                        res = child.wait() => Some(res),
                    };

                    if let Some(updates) = updates {
                        updates.abort();
                    }
                    if let Some(exit_res) = unexpected_exit {
                        let is_auto_empty = matches!(
                            &exit_res,
                            Ok(status) if status.code() == Some(VIEWER_EXIT_AUTO_EMPTY)
                        );
                        let (still_ours, had_active_vds) = {
                            let mut st = state.lock();
                            if st.shutting_down {
                                (false, false)
                            } else if st.running.as_ref().map(|r| r.generation) == Some(generation)
                            {
                                st.running = None;
                                let active = !st.known_active_ids.is_empty();
                                if active && !is_auto_empty {
                                    st.silenced = true;
                                }
                                (true, active)
                            } else {
                                (false, false)
                            }
                        };
                        if still_ours {
                            match exit_res {
                                Ok(_) if is_auto_empty => {
                                    info!(
                                        code = VIEWER_EXIT_AUTO_EMPTY,
                                        "native phone-mcp-view auto-exited on empty VD list"
                                    );
                                }
                                Ok(status) => {
                                    info!(
                                        code = ?status.code(),
                                        pause_on_close,
                                        had_active_vds,
                                        "native phone-mcp-view exited"
                                    );
                                    if pause_on_close
                                        && had_active_vds
                                        && status.success()
                                        && let Err(e) = (pause_cb)().await
                                    {
                                        warn!(
                                            error = %e,
                                            "failed to send POST /internal/vd/pause on viewer close"
                                        );
                                    }
                                }
                                Err(e) => {
                                    warn!(error = %e, "phone-mcp-view child wait error");
                                }
                            }
                        }
                    }
                });
            }
            Err(e) => {
                warn!(
                    bin = %viewer_bin.display(),
                    error = %e,
                    "failed to spawn phone-mcp-view; degrading silently"
                );
            }
        }
    }

    pub async fn shutdown_all(&self) {
        let kill_tx = {
            let mut st = self.state.lock();
            st.shutting_down = true;
            st.running.take().and_then(|mut r| r.kill_tx.take())
        };
        if let Some(tx) = kill_tx {
            let _ = tx.send(());
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }
}

pub fn build_native_viewer_args(spec: &NativeViewerLaunchSpec) -> Vec<String> {
    let mut args = Vec::new();
    if let Some(ref cfg) = spec.config_path
        && !cfg.as_os_str().is_empty()
    {
        args.push("--config".to_string());
        args.push(cfg.to_string_lossy().into_owned());
    }
    if spec.endpoint_url.is_empty() {
        args.push("--gateway-stdin".to_string());
    } else {
        args.push("--endpoint".to_string());
        args.push(spec.endpoint_url.clone());
    }
    args.push("--pki-dir".to_string());
    args.push(spec.pki_dir.to_string_lossy().into_owned());
    args.push("--ca-pin".to_string());
    args.push(spec.ca_pin.clone());
    if !spec.server_name.trim().is_empty() {
        args.push("--server-name".to_string());
        args.push(spec.server_name.clone());
    }
    args.push("--auto-exit-when-empty".to_string());
    args
}

// Only a sibling process inherits the pipe. A changed address is used on
// the next dial, without interrupting a healthy viewer or sharing its grant.
async fn send_targets(
    mut targets: tokio::sync::watch::Receiver<Option<std::net::SocketAddr>>,
    mut pipe: impl tokio::io::AsyncWrite + Unpin,
) {
    use tokio::io::AsyncWriteExt;
    loop {
        let Some(addr) = *targets.borrow_and_update() else {
            break;
        };
        if pipe
            .write_all(format!("{addr}\n").as_bytes())
            .await
            .is_err()
            || targets.changed().await.is_err()
        {
            break;
        }
    }
}

pub fn locate_viewer_binary() -> Option<PathBuf> {
    let bin_name = if cfg!(windows) {
        "phone-mcp-view.exe"
    } else {
        "phone-mcp-view"
    };
    if let Ok(exe) = std::env::current_exe()
        && let Some(dir) = exe.parent()
    {
        let sibling = dir.join(bin_name);
        if is_executable_file(&sibling) {
            return Some(sibling);
        }
    }
    find_in_path(bin_name)
}

fn is_executable_file(path: &Path) -> bool {
    if !path.is_file() {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        path.metadata()
            .map(|m| m.permissions().mode() & 0o111 != 0)
            .unwrap_or(false)
    }
    #[cfg(not(unix))]
    {
        true
    }
}

pub fn find_in_path(bin: &str) -> Option<PathBuf> {
    let path_var = std::env::var_os("PATH")?;
    for dir in std::env::split_paths(&path_var) {
        let candidate = dir.join(bin);
        if is_executable_file(&candidate) {
            return Some(candidate);
        }
    }
    None
}

fn has_ready_foreground_app(v: &serde_json::Value) -> bool {
    v.get("foreground_pkg")
        .and_then(|x| x.as_str())
        .map(str::trim)
        .is_some_and(|s| !s.is_empty())
}

fn label_from_vd_json(v: &serde_json::Value) -> String {
    for key in ["app_label", "foreground_pkg", "name"] {
        if let Some(s) = v.get(key).and_then(|x| x.as_str()) {
            let t = s.trim();
            if !t.is_empty() {
                return t.to_string();
            }
        }
    }
    "VirtualDisplay".to_string()
}

fn collect_vd_entry(
    item: &serde_json::Value,
    default_active: bool,
    existing_ids: &mut HashSet<u32>,
    ready: &mut Vec<ActiveVdSpec>,
) {
    if !item
        .get("active")
        .and_then(|b| b.as_bool())
        .unwrap_or(default_active)
    {
        return;
    }
    let Some(id) = item
        .get("display_id")
        .and_then(|d| d.as_u64())
        .and_then(|d| u32::try_from(d).ok())
        .filter(|&d| d > 0)
    else {
        return;
    };
    existing_ids.insert(id);
    if has_ready_foreground_app(item) {
        ready.push(ActiveVdSpec {
            display_id: id,
            label: label_from_vd_json(item),
        });
    }
}

/// Parses a `phone_mcp.vd_state` SSE `params.data` payload (`{"active_displays": [...], "act_paused": bool, "preview_open_seq": u64, "preview_focus_display_id": u32|null}`).
pub fn parse_vd_state_push_value(data: &serde_json::Value) -> Option<VdSyncUpdate> {
    let preview_open_seq = data.get("preview_open_seq").and_then(|v| v.as_u64());
    let preview_focus_display_id = data
        .get("preview_focus_display_id")
        .and_then(|v| v.as_u64())
        .and_then(|v| u32::try_from(v).ok())
        .filter(|&d| d > 0);

    if data.get("act_paused").and_then(|b| b.as_bool()) == Some(true) {
        return Some(VdSyncUpdate::FullSnapshot {
            existing_ids: HashSet::new(),
            ready: Vec::new(),
            preview_open_seq,
            preview_focus_display_id,
        });
    }
    let arr = data.get("active_displays")?.as_array()?;
    let mut existing_ids = HashSet::new();
    let mut ready = Vec::new();
    for item in arr {
        collect_vd_entry(item, true, &mut existing_ids, &mut ready);
    }
    Some(VdSyncUpdate::FullSnapshot {
        existing_ids,
        ready,
        preview_open_seq,
        preview_focus_display_id,
    })
}

fn parse_vd_payload_value(payload: &serde_json::Value) -> Option<VdSyncUpdate> {
    // 1. `McpManageVirtualDisplayResponse`
    if payload.get("virtual_displays").is_some() || payload.get("virtual_display").is_some() {
        let mut existing_ids = HashSet::new();
        let mut ready = Vec::new();
        if let Some(arr) = payload.get("virtual_displays").and_then(|x| x.as_array()) {
            for item in arr {
                collect_vd_entry(item, false, &mut existing_ids, &mut ready);
            }
        }
        if existing_ids.is_empty()
            && let Some(single) = payload.get("virtual_display")
        {
            collect_vd_entry(single, false, &mut existing_ids, &mut ready);
        }
        return Some(VdSyncUpdate::FullSnapshot {
            existing_ids,
            ready,
            preview_open_seq: None,
            preview_focus_display_id: None,
        });
    }

    // 2. `McpActExecResponse` (`launch_app` / actuation targeting `display_id > 0` with ready app)
    if payload.get("executed").and_then(|b| b.as_bool()) == Some(true)
        && has_ready_foreground_app(payload)
        && let Some(id) = payload
            .get("display_id")
            .and_then(|d| d.as_u64())
            .and_then(|d| u32::try_from(d).ok())
            .filter(|&d| d > 0)
    {
        return Some(VdSyncUpdate::EnsureSingle(ActiveVdSpec {
            display_id: id,
            label: label_from_vd_json(payload),
        }));
    }

    None
}

/// Extracts VirtualDisplay lifecycle updates from a JSON-RPC 2.0 MCP message (either a
/// `phone_mcp.vd_state` SSE `notifications/message` push or a tool response).
pub fn extract_vd_updates_from_mcp_json(raw_json: &str) -> Option<VdSyncUpdate> {
    let v: serde_json::Value = serde_json::from_str(raw_json).ok()?;
    if v.get("method").and_then(|m| m.as_str()) == Some("notifications/message") {
        let params = v.get("params")?;
        if params.get("logger").and_then(|l| l.as_str()) == Some("phone_mcp.vd_state") {
            return parse_vd_state_push_value(params.get("data")?);
        }
        return None;
    }
    let result = v.get("result")?;
    if result.get("isError").and_then(|b| b.as_bool()) == Some(true) {
        return None;
    }
    if let Some(structured) = result.get("structuredContent")
        && let Some(upd) = parse_vd_payload_value(structured)
    {
        return Some(upd);
    }
    if let Some(content) = result.get("content").and_then(|c| c.as_array()) {
        for block in content {
            if let Some(text) = block.get("text").and_then(|t| t.as_str())
                && let Ok(inner) = serde_json::from_str::<serde_json::Value>(text)
                && let Some(upd) = parse_vd_payload_value(&inner)
            {
                return Some(upd);
            }
        }
    }
    None
}

pub fn is_env_silent_preview() -> bool {
    matches!(
        std::env::var("PHONE_MCP_SILENT_PREVIEW")
            .ok()
            .as_deref()
            .map(str::trim),
        Some("1" | "true" | "TRUE" | "yes" | "YES")
    )
}

// Use a fixed, read-only fixture. Concurrent tests that exec freshly written
// scripts can race with inherited writable descriptors on Linux.
#[cfg(test)]
pub(crate) fn fake_viewer() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/fake-viewer.sh")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_spec() -> NativeViewerLaunchSpec {
        NativeViewerLaunchSpec::builder()
            .config_path(PathBuf::from("/tmp/proxy.toml"))
            .endpoint_url("https://127.0.0.1:8765".into())
            .pki_dir(PathBuf::from("/tmp/pki"))
            .ca_pin("ab".repeat(48))
            .server_name("cas.phone-mcp.internal".into())
            .build()
    }

    #[tokio::test]
    async fn viewer_reconnect_address_is_private_and_follows_the_route() {
        use tokio::io::{AsyncBufReadExt, BufReader};
        let mut spec = sample_spec();
        spec.endpoint_url.clear();
        let args = build_native_viewer_args(&spec);
        assert!(args.iter().any(|v| v == "--gateway-stdin"));
        assert!(
            !args
                .iter()
                .any(|v| v.contains("127.0.0.1") || v == "--endpoint")
        );
        let (tx, rx) = tokio::sync::watch::channel(Some("127.0.0.1:38761".parse().unwrap()));
        let (writer, reader) = tokio::io::duplex(64);
        let task = tokio::spawn(send_targets(rx, writer));
        let mut lines = BufReader::new(reader).lines();
        assert_eq!(lines.next_line().await.unwrap().unwrap(), "127.0.0.1:38761");
        tx.send_replace(Some("10.1.1.2:8765".parse().unwrap()));
        assert_eq!(lines.next_line().await.unwrap().unwrap(), "10.1.1.2:8765");
        drop(tx);
        task.await.unwrap();
    }

    #[test]
    fn builds_native_viewer_cli_args_without_adb_or_scrcpy() {
        let args = build_native_viewer_args(&sample_spec());
        assert_eq!(
            args,
            vec![
                "--config",
                "/tmp/proxy.toml",
                "--endpoint",
                "https://127.0.0.1:8765",
                "--pki-dir",
                "/tmp/pki",
                "--ca-pin",
                &"ab".repeat(48),
                "--server-name",
                "cas.phone-mcp.internal",
                "--auto-exit-when-empty",
            ]
        );
        assert!(
            !args
                .iter()
                .any(|a| a.contains("adb") || a.contains("scrcpy"))
        );
    }

    #[test]
    fn extracts_vd_updates_from_mcp_tool_responses_and_sse_pushes() {
        let create_resp = r#"{
            "jsonrpc": "2.0",
            "id": 3,
            "result": {
                "content": [
                    {
                        "type": "text",
                        "text": "{\"virtual_display\":{\"active\":true,\"name\":\"bili\",\"display_id\":7,\"foreground_pkg\":\"tv.danmaku.bili\",\"app_label\":\"哔哩哔哩\",\"idle_timeout_secs\":600},\"virtual_displays\":[{\"active\":true,\"name\":\"bili\",\"display_id\":7,\"foreground_pkg\":\"tv.danmaku.bili\",\"app_label\":\"哔哩哔哩\",\"idle_timeout_secs\":600},{\"active\":true,\"name\":\"blank\",\"display_id\":9,\"idle_timeout_secs\":600}],\"changed\":true}"
                    }
                ]
            }
        }"#;
        assert_eq!(
            extract_vd_updates_from_mcp_json(create_resp),
            Some(VdSyncUpdate::FullSnapshot {
                existing_ids: HashSet::from([7, 9]),
                ready: vec![ActiveVdSpec {
                    display_id: 7,
                    label: "哔哩哔哩".into(),
                }],
                preview_open_seq: None,
                preview_focus_display_id: None,
            })
        );

        let paused_push = serde_json::json!({
            "active_displays": [
                {"active": true, "display_id": 85, "foreground_pkg": "com.android.settings"}
            ],
            "act_paused": true,
            "preview_open_seq": 2,
            "preview_focus_display_id": 85
        });
        assert_eq!(
            parse_vd_state_push_value(&paused_push),
            Some(VdSyncUpdate::FullSnapshot {
                existing_ids: HashSet::new(),
                ready: vec![],
                preview_open_seq: Some(2),
                preview_focus_display_id: Some(85),
            })
        );

        let focus_push = serde_json::json!({
            "active_displays": [
                {"active": true, "display_id": 85, "foreground_pkg": "com.android.settings", "app_label": "设置"}
            ],
            "act_paused": false,
            "preview_open_seq": 3,
            "preview_focus_display_id": 85
        });
        assert_eq!(
            parse_vd_state_push_value(&focus_push),
            Some(VdSyncUpdate::FullSnapshot {
                existing_ids: HashSet::from([85]),
                ready: vec![ActiveVdSpec {
                    display_id: 85,
                    label: "设置".into(),
                }],
                preview_open_seq: Some(3),
                preview_focus_display_id: Some(85),
            })
        );
    }

    #[tokio::test]
    async fn silent_mode_degrades_cleanly_without_spawning() {
        let mgr = NativePreviewManager::new(
            PreviewMode::Silent,
            false,
            sample_spec(),
            Arc::new(|| Box::pin(async { Ok(()) })),
        );
        mgr.apply_update(VdSyncUpdate::FullSnapshot {
            existing_ids: HashSet::from([7]),
            ready: vec![ActiveVdSpec {
                display_id: 7,
                label: "Settings".into(),
            }],
            preview_open_seq: Some(1),
            preview_focus_display_id: Some(7),
        })
        .await;
        assert!(!mgr.is_viewer_running().await);
        mgr.shutdown_all().await;
    }

    #[tokio::test]
    #[cfg(target_os = "linux")]
    async fn panel_reopens_a_silenced_viewer_without_pausing_the_phone() {
        let mgr = NativePreviewManager::new_with_binary(
            fake_viewer(),
            sample_spec(),
            false,
            Arc::new(|| Box::pin(async { panic!("unexpected pause") })),
        );
        assert!(!mgr.open_from_panel(0).await);
        assert!(mgr.open_from_panel(45).await);
        mgr.close_from_panel();
        assert!(!mgr.is_viewer_running().await);
        assert!(mgr.state.lock().silenced);
        mgr.sync_from_vd_state_json(&serde_json::json!({
            "active_displays": [{"active":true,"display_id":45,"foreground_pkg":"org.example.app"}],
            "act_paused":false
        }))
        .await;
        assert!(!mgr.is_viewer_running().await);
        assert!(mgr.open_from_panel(45).await);
        mgr.shutdown_all().await;
    }

    #[tokio::test]
    #[cfg(target_os = "linux")]
    async fn live_auto_preview_change_respects_close_and_manual_open() {
        use std::sync::atomic::{AtomicBool, Ordering};
        let mgr = NativePreviewManager::new_with_binary(
            fake_viewer(),
            sample_spec(),
            false,
            Arc::new(|| Box::pin(async { panic!("unexpected pause") })),
        );
        let enabled = Arc::new(AtomicBool::new(false));
        mgr.attach_gateway(enabled.clone(), None, None);
        let ready = serde_json::json!({"active_displays":[
            {"active":true, "display_id":45, "foreground_pkg":"org.example.app"}
        ],"act_paused":false});
        let empty = serde_json::json!({"active_displays":[], "act_paused":false});
        mgr.sync_from_vd_state_json(&ready).await;
        assert!(!mgr.is_viewer_running().await);
        enabled.store(true, Ordering::Release);
        mgr.open_if_ready().await;
        assert!(mgr.is_viewer_running().await);
        mgr.close_from_panel();
        mgr.sync_from_vd_state_json(&ready).await;
        assert!(!mgr.is_viewer_running().await);
        mgr.sync_from_vd_state_json(&empty).await;
        mgr.sync_from_vd_state_json(&ready).await;
        assert!(mgr.is_viewer_running().await);
        enabled.store(false, Ordering::Release);
        assert!(mgr.is_viewer_running().await);
        mgr.sync_from_vd_state_json(&empty).await;
        mgr.sync_from_vd_state_json(&ready).await;
        assert!(!mgr.is_viewer_running().await);
        assert!(mgr.open_from_panel(45).await);
        mgr.shutdown_all().await;
    }

    #[tokio::test]
    async fn spawns_single_viewer_on_ready_vd_and_closes_when_empty() {
        let mgr = NativePreviewManager::new_with_binary(
            fake_viewer(),
            sample_spec(),
            false,
            Arc::new(|| Box::pin(async { Ok(()) })),
        );

        // 1) Empty VD (no foreground_pkg) MUST NOT spawn viewer
        mgr.sync_from_vd_state_json(&serde_json::json!({
            "active_displays": [
                {"active": true, "display_id": 84, "name": "work", "foreground_pkg": null}
            ],
            "act_paused": false
        }))
        .await;
        assert!(!mgr.is_viewer_running().await);

        // 2) Ready VD spawns ONE single viewer even across 2 VDs
        mgr.sync_from_vd_state_json(&serde_json::json!({
            "active_displays": [
                {"active": true, "display_id": 84, "foreground_pkg": "com.android.settings", "app_label": "设置"},
                {"active": true, "display_id": 85, "foreground_pkg": "tv.danmaku.bili", "app_label": "哔哩哔哩"}
            ],
            "act_paused": false
        }))
        .await;
        assert!(mgr.is_viewer_running().await);

        // 3) Empty active_displays tears down the viewer immediately
        mgr.sync_from_vd_state_json(&serde_json::json!({
            "active_displays": [],
            "act_paused": false
        }))
        .await;
        assert!(!mgr.is_viewer_running().await);

        mgr.shutdown_all().await;
    }

    #[tokio::test]
    async fn pause_on_preview_close_invokes_callback_and_silences_until_empty() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        let true_bin = PathBuf::from("/usr/bin/true");
        if !true_bin.exists() {
            return;
        }

        let pauses = Arc::new(AtomicUsize::new(0));
        let pauses_c = pauses.clone();
        let mgr = NativePreviewManager::new_with_binary(
            true_bin,
            sample_spec(),
            true,
            Arc::new(move || {
                let p = pauses_c.clone();
                Box::pin(async move {
                    p.fetch_add(1, Ordering::SeqCst);
                    Ok(())
                })
            }),
        );

        mgr.apply_update(VdSyncUpdate::FullSnapshot {
            existing_ids: HashSet::from([7]),
            ready: vec![ActiveVdSpec {
                display_id: 7,
                label: "Settings".into(),
            }],
            preview_open_seq: Some(0),
            preview_focus_display_id: None,
        })
        .await;

        tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                if pauses.load(Ordering::SeqCst) == 1 {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("pause callback must fire on clean viewer close");

        // Silenced while VDs remain active
        assert!(mgr.state.lock().silenced);
        mgr.apply_update(VdSyncUpdate::EnsureSingle(ActiveVdSpec {
            display_id: 7,
            label: "Settings".into(),
        }))
        .await;
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert_eq!(pauses.load(Ordering::SeqCst), 1);

        // Empty snapshot clears silence
        mgr.apply_update(VdSyncUpdate::FullSnapshot {
            existing_ids: HashSet::new(),
            ready: vec![],
            preview_open_seq: Some(0),
            preview_focus_display_id: None,
        })
        .await;
        assert!(!mgr.state.lock().silenced);
    }

    #[tokio::test]
    async fn auto_exit_code_42_does_not_trigger_pause_or_silence() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        let mut spec = sample_spec();
        spec.config_path = Some("empty-pool".into());

        let pauses = Arc::new(AtomicUsize::new(0));
        let pauses_c = pauses.clone();
        let mgr = NativePreviewManager::new_with_binary(
            fake_viewer(),
            spec,
            true,
            Arc::new(move || {
                let p = pauses_c.clone();
                Box::pin(async move {
                    p.fetch_add(1, Ordering::SeqCst);
                    Ok(())
                })
            }),
        );

        mgr.apply_update(VdSyncUpdate::FullSnapshot {
            existing_ids: HashSet::from([7]),
            ready: vec![ActiveVdSpec {
                display_id: 7,
                label: "Settings".into(),
            }],
            preview_open_seq: Some(0),
            preview_focus_display_id: None,
        })
        .await;

        // Wait until child exits with code 42 and state.running clears
        tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                if !mgr.is_viewer_running().await {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("viewer child did not exit with code 42");

        // MUST NOT fire emergency pause AND MUST NOT silence future spawns!
        assert_eq!(pauses.load(Ordering::SeqCst), 0);
        assert!(!mgr.state.lock().silenced);
    }

    #[tokio::test]
    async fn phone_triggered_preview_open_seq_clears_silence_and_respawns_viewer() {
        let mut spec = sample_spec();
        spec.config_path = Some("manual-close".into());
        let mut mgr = NativePreviewManager::new_with_binary(
            fake_viewer(),
            spec,
            false,
            Arc::new(|| Box::pin(async { Ok(()) })),
        );

        // 1) Initial snapshot initializes last_preview_open_seq = Some(0) and spawns viewer #1
        mgr.sync_from_vd_state_json(&serde_json::json!({
            "active_displays": [
                {"active": true, "display_id": 84, "foreground_pkg": "tv.danmaku.bili", "app_label": "哔哩哔哩"}
            ],
            "act_paused": false,
            "preview_open_seq": 0,
            "preview_focus_display_id": null
        }))
        .await;

        // Wait for viewer #1 to exit 0 (manual close) -> sets silenced = true
        tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                {
                    let st = mgr.state.lock();
                    if st.running.is_none() && st.silenced {
                        break;
                    }
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("manual viewer close must set silenced = true");

        // 2) Subsequent normal snapshot with unchanged preview_open_seq = 0 MUST stay silenced
        mgr.sync_from_vd_state_json(&serde_json::json!({
            "active_displays": [
                {"active": true, "display_id": 84, "foreground_pkg": "tv.danmaku.bili", "app_label": "哔哩哔哩"}
            ],
            "act_paused": false,
            "preview_open_seq": 0,
            "preview_focus_display_id": null
        }))
        .await;
        assert!(!mgr.is_viewer_running().await);
        assert!(mgr.state.lock().silenced);

        // Keep the second child alive so the test can observe it.
        Arc::get_mut(&mut mgr).unwrap().launch_spec = sample_spec();
        // 3) Phone triggers open_desktop_preview -> preview_open_seq bumps to 1 -> clears silenced & respawns!
        mgr.sync_from_vd_state_json(&serde_json::json!({
            "active_displays": [
                {"active": true, "display_id": 84, "foreground_pkg": "tv.danmaku.bili", "app_label": "哔哩哔哩"}
            ],
            "act_paused": false,
            "preview_open_seq": 1,
            "preview_focus_display_id": 84
        }))
        .await;
        assert!(mgr.is_viewer_running().await);
        assert!(!mgr.state.lock().silenced);

        mgr.shutdown_all().await;
    }
}
