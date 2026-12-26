use std::collections::{HashMap, HashSet};
use std::future::Future;
use std::path::PathBuf;
use std::pin::Pin;
use std::process::Stdio;
use std::sync::Arc;
use std::time::Duration;

use clap::ValueEnum;
use tokio::process::Command;
use tokio::sync::{Mutex, oneshot};
use tracing::{info, warn};

const MAX_SLOTS: usize = 3;
const WINDOW_HEIGHT: u32 = 680;
const WINDOW_BASE_X: u32 = 60;
const WINDOW_STAGGER_X: u32 = 360;
const WINDOW_Y: u32 = 80;

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum PreviewMode {
    Scrcpy,
    Silent,
}

pub type PauseCallback =
    Arc<dyn Fn() -> Pin<Box<dyn Future<Output = anyhow::Result<()>> + Send>> + Send + Sync>;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ActiveVdSpec {
    pub display_id: u32,
    pub label: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum VdSyncUpdate {
    /// Authoritative snapshot of all currently active VDs (from `phone_mcp.vd_state` SSE push
    /// or `manage_virtual_display`).
    /// - `existing_ids`: every active `display_id > 0` (including empty VDs); any running
    ///   `scrcpy` not in this set is killed immediately, and `silenced_ids` is pruned to it.
    /// - `ready`: active VDs with a non-empty `foreground_pkg` eligible to spawn `scrcpy`
    ///   (deferring launch until an app is actually rendering eliminates the 5s black screen).
    FullSnapshot {
        existing_ids: HashSet<u32>,
        ready: Vec<ActiveVdSpec>,
    },
    /// Incremental notification that a specific VD has a ready foreground app (from `launch_app`
    /// or actuation targeting `display_id > 0` with a non-empty `foreground_pkg`).
    EnsureSingle(ActiveVdSpec),
}

struct RunningScrcpy {
    generation: u64,
    slot: usize,
    kill_tx: Option<oneshot::Sender<()>>,
}

#[derive(Default)]
struct ManagerState {
    running: HashMap<u32, RunningScrcpy>,
    known_active_ids: HashSet<u32>,
    silenced_ids: HashSet<u32>,
    next_gen: u64,
    warned_no_scrcpy: bool,
    warned_no_serial: bool,
    shutting_down: bool,
}

/// Manages host `scrcpy --display-id=<vid>` preview windows dynamically across USB & wireless ADB.
pub struct ScrcpyPreviewManager {
    mode: PreviewMode,
    pause_on_preview_close: bool,
    configured_serial: Option<String>,
    scrcpy_bin: Option<PathBuf>,
    pause_cb: PauseCallback,
    state: Arc<Mutex<ManagerState>>,
}

impl ScrcpyPreviewManager {
    pub fn new(
        mode: PreviewMode,
        pause_on_preview_close: bool,
        configured_serial: Option<String>,
        pause_cb: PauseCallback,
    ) -> Arc<Self> {
        let scrcpy_bin = if mode == PreviewMode::Scrcpy {
            find_in_path("scrcpy")
        } else {
            None
        };
        if mode == PreviewMode::Scrcpy && scrcpy_bin.is_none() {
            warn!("scrcpy not found in PATH; degrading silently to no Mac preview");
        }
        Arc::new(Self {
            mode,
            pause_on_preview_close,
            configured_serial: configured_serial.filter(|s| !s.trim().is_empty()),
            scrcpy_bin,
            pause_cb,
            state: Arc::new(Mutex::new(ManagerState::default())),
        })
    }

    #[cfg(test)]
    pub fn new_with_binary(
        scrcpy_bin: PathBuf,
        configured_serial: String,
        pause_on_preview_close: bool,
        pause_cb: PauseCallback,
    ) -> Arc<Self> {
        Arc::new(Self {
            mode: PreviewMode::Scrcpy,
            pause_on_preview_close,
            configured_serial: Some(configured_serial),
            scrcpy_bin: Some(scrcpy_bin),
            pause_cb,
            state: Arc::new(Mutex::new(ManagerState::default())),
        })
    }

    #[cfg(test)]
    pub async fn running_display_ids(&self) -> Vec<u32> {
        let mut ids: Vec<u32> = self.state.lock().await.running.keys().copied().collect();
        ids.sort_unstable();
        ids
    }

    /// Synchronizes host `scrcpy` windows from a real-time `phone_mcp.vd_state` SSE push payload
    /// (`{"active_displays": [...], "act_paused": bool}`).
    pub async fn sync_from_vd_state_json(self: &Arc<Self>, data: &serde_json::Value) {
        if self.mode != PreviewMode::Scrcpy {
            return;
        }
        if let Some(update) = parse_vd_state_push_value(data) {
            self.apply_update(update).await;
        }
    }

    pub async fn observe_mcp_json(self: &Arc<Self>, raw_json: &str) {
        if self.mode != PreviewMode::Scrcpy {
            return;
        }
        if let Some(update) = extract_vd_updates_from_mcp_json(raw_json) {
            self.apply_update(update).await;
        }
    }

    pub async fn apply_update(self: &Arc<Self>, update: VdSyncUpdate) {
        if self.mode != PreviewMode::Scrcpy {
            return;
        }
        let Some(scrcpy_bin) = self.scrcpy_bin.clone() else {
            let mut st = self.state.lock().await;
            if !st.warned_no_scrcpy {
                st.warned_no_scrcpy = true;
                warn!("scrcpy binary unavailable in PATH; skipping VirtualDisplay preview");
            }
            return;
        };

        let mut to_spawn: Vec<(ActiveVdSpec, usize, u64)> = Vec::new();
        let mut to_kill: Vec<(u32, oneshot::Sender<()>)> = Vec::new();

        {
            let mut st = self.state.lock().await;
            if st.shutting_down {
                return;
            }
            match update {
                VdSyncUpdate::FullSnapshot {
                    existing_ids,
                    ready,
                } => {
                    st.known_active_ids = existing_ids.clone();
                    // Tear down any running scrcpy whose VD was destroyed or paused.
                    let stale_ids: Vec<u32> = st
                        .running
                        .keys()
                        .copied()
                        .filter(|id| !existing_ids.contains(id))
                        .collect();
                    for id in stale_ids {
                        if let Some(mut entry) = st.running.remove(&id) {
                            if let Some(tx) = entry.kill_tx.take() {
                                to_kill.push((id, tx));
                            }
                        }
                    }
                    // Clear silenced status for VDs that no longer exist.
                    st.silenced_ids.retain(|id| existing_ids.contains(id));

                    for spec in ready {
                        if spec.display_id == 0
                            || st.running.contains_key(&spec.display_id)
                            || st.silenced_ids.contains(&spec.display_id)
                        {
                            continue;
                        }
                        let slot = allocate_slot(&st.running);
                        st.next_gen = st.next_gen.wrapping_add(1);
                        let generation = st.next_gen;
                        to_spawn.push((spec, slot, generation));
                    }
                }
                VdSyncUpdate::EnsureSingle(spec) => {
                    if spec.display_id > 0 {
                        st.known_active_ids.insert(spec.display_id);
                        if !st.running.contains_key(&spec.display_id)
                            && !st.silenced_ids.contains(&spec.display_id)
                        {
                            let slot = allocate_slot(&st.running);
                            st.next_gen = st.next_gen.wrapping_add(1);
                            let generation = st.next_gen;
                            to_spawn.push((spec, slot, generation));
                        }
                    }
                }
            }
        }

        for (id, tx) in to_kill {
            info!(display_id = id, "closing scrcpy preview for destroyed virtual display");
            let _ = tx.send(());
        }

        if to_spawn.is_empty() {
            return;
        }

        let serial = match self.resolve_adb_serial().await {
            Some(s) => s,
            None => {
                let mut st = self.state.lock().await;
                if !st.warned_no_serial {
                    st.warned_no_serial = true;
                    warn!(
                        "could not resolve unique adb serial for scrcpy preview (set --adb-serial or adb_serial in proxy.toml); degrading silently"
                    );
                }
                return;
            }
        };

        for (spec, slot, generation) in to_spawn {
            // Re-check before spawning in case a concurrent destroy/pause arrived while resolving ADB serial.
            {
                let st = self.state.lock().await;
                if st.shutting_down
                    || !st.known_active_ids.contains(&spec.display_id)
                    || st.running.contains_key(&spec.display_id)
                    || st.silenced_ids.contains(&spec.display_id)
                {
                    continue;
                }
            }

            let args = build_scrcpy_args(&serial, spec.display_id, &spec.label, slot);
            let mut cmd = Command::new(&scrcpy_bin);
            cmd.args(&args)
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .kill_on_drop(true);

            match cmd.spawn() {
                Ok(mut child) => {
                    let (kill_tx, kill_rx) = oneshot::channel::<()>();
                    let inserted = {
                        let mut st = self.state.lock().await;
                        if st.shutting_down
                            || !st.known_active_ids.contains(&spec.display_id)
                            || st.running.contains_key(&spec.display_id)
                            || st.silenced_ids.contains(&spec.display_id)
                        {
                            false
                        } else {
                            st.running.insert(
                                spec.display_id,
                                RunningScrcpy {
                                    generation,
                                    slot,
                                    kill_tx: Some(kill_tx),
                                },
                            );
                            true
                        }
                    };
                    if !inserted {
                        let _ = child.kill().await;
                        let _ = child.wait().await;
                        continue;
                    }
                    info!(
                        display_id = spec.display_id,
                        serial = %serial,
                        slot,
                        title = %format_window_title(&spec.label, spec.display_id),
                        "spawned scrcpy preview window"
                    );

                    let state = self.state.clone();
                    let pause_on_close = self.pause_on_preview_close;
                    let pause_cb = self.pause_cb.clone();
                    let vid = spec.display_id;
                    tokio::spawn(async move {
                        let unexpected_exit = tokio::select! {
                            _ = kill_rx => {
                                let _ = child.kill().await;
                                let _ = child.wait().await;
                                None
                            }
                            res = child.wait() => Some(res),
                        };

                        if let Some(exit_res) = unexpected_exit {
                            let still_ours = {
                                let mut st = state.lock().await;
                                if st.shutting_down {
                                    false
                                } else if st.running.get(&vid).map(|r| r.generation) == Some(generation) {
                                    st.running.remove(&vid);
                                    st.silenced_ids.insert(vid);
                                    true
                                } else {
                                    false
                                }
                            };
                            if still_ours {
                                match exit_res {
                                    Ok(status) => {
                                        info!(
                                            display_id = vid,
                                            code = ?status.code(),
                                            pause_on_close,
                                            "scrcpy preview window closed"
                                        );
                                        if pause_on_close && status.success() {
                                            if let Err(e) = (pause_cb)().await {
                                                warn!(
                                                    display_id = vid,
                                                    error = %e,
                                                    "failed to send POST /internal/vd/pause on preview close"
                                                );
                                            }
                                        }
                                    }
                                    Err(e) => {
                                        warn!(display_id = vid, error = %e, "scrcpy child wait error");
                                    }
                                }
                            }
                        }
                    });
                }
                Err(e) => {
                    warn!(
                        display_id = spec.display_id,
                        error = %e,
                        "failed to spawn scrcpy preview; degrading silently"
                    );
                }
            }
        }
    }

    pub async fn shutdown_all(&self) {
        let killers: Vec<oneshot::Sender<()>> = {
            let mut st = self.state.lock().await;
            st.shutting_down = true;
            st.running
                .drain()
                .filter_map(|(_, mut r)| r.kill_tx.take())
                .collect()
        };
        let had_killers = !killers.is_empty();
        for tx in killers {
            let _ = tx.send(());
        }
        if had_killers {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }

    async fn resolve_adb_serial(&self) -> Option<String> {
        if let Some(ref s) = self.configured_serial {
            let trimmed = s.trim();
            if is_valid_adb_serial(trimmed) {
                return Some(trimmed.to_string());
            }
            warn!(serial = %trimmed, "ignoring invalid configured adb serial");
            return None;
        }
        if let Ok(env_s) = std::env::var("ANDROID_SERIAL") {
            let trimmed = env_s.trim();
            if !trimmed.is_empty() {
                if is_valid_adb_serial(trimmed) {
                    return Some(trimmed.to_string());
                }
                warn!(serial = %trimmed, "ignoring invalid ANDROID_SERIAL env var");
                return None;
            }
        }
        let out = Command::new("adb")
            .arg("devices")
            .stdin(Stdio::null())
            .output()
            .await
            .ok()?;
        if !out.status.success() {
            return None;
        }
        let devices = parse_adb_devices_output(&String::from_utf8_lossy(&out.stdout));
        if devices.len() == 1 {
            Some(devices[0].clone())
        } else {
            None
        }
    }
}

const MAX_WINDOW_LABEL_CHARS: usize = 64;

/// Validates an ADB serial (USB, wireless `ip:port`, or mDNS) so untrusted strings can never be
/// parsed as a `scrcpy` CLI flag or carry control/whitespace characters.
pub fn is_valid_adb_serial(serial: &str) -> bool {
    let len = serial.len();
    if len == 0 || len > 128 || serial.starts_with('-') {
        return false;
    }
    serial
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b':' | b'_' | b'-'))
}

pub fn format_window_title(label: &str, display_id: u32) -> String {
    let sanitized: String = label
        .chars()
        .filter(|c| !c.is_control())
        .collect::<String>();
    let clean: String = sanitized
        .trim()
        .chars()
        .take(MAX_WINDOW_LABEL_CHARS)
        .collect();
    let clean = clean.trim();
    if clean.is_empty() {
        format!("VD #{display_id}")
    } else {
        format!("{clean} · VD #{display_id}")
    }
}

pub fn build_scrcpy_args(serial: &str, display_id: u32, label: &str, slot: usize) -> Vec<String> {
    let x = WINDOW_BASE_X + ((slot % MAX_SLOTS) as u32) * WINDOW_STAGGER_X;
    let title = format_window_title(label, display_id);
    vec![
        "-s".to_string(),
        serial.to_string(),
        format!("--display-id={display_id}"),
        "--no-audio".to_string(),
        "--always-on-top".to_string(),
        format!("--window-height={WINDOW_HEIGHT}"),
        format!("--window-x={x}"),
        format!("--window-y={WINDOW_Y}"),
        format!("--window-title={title}"),
    ]
}

fn allocate_slot(running: &HashMap<u32, RunningScrcpy>) -> usize {
    let used: HashSet<usize> = running.values().map(|r| r.slot).collect();
    (0..MAX_SLOTS)
        .find(|s| !used.contains(s))
        .unwrap_or(running.len() % MAX_SLOTS)
}

pub fn parse_adb_devices_output(stdout: &str) -> Vec<String> {
    stdout
        .lines()
        .filter_map(|line| {
            let trimmed = line.trim();
            if trimmed.is_empty() || trimmed.starts_with("List of devices") || trimmed.starts_with('*') {
                return None;
            }
            let mut parts = trimmed.split_whitespace();
            let serial = parts.next()?;
            let status = parts.next()?;
            if status == "device" && is_valid_adb_serial(serial) {
                Some(serial.to_string())
            } else {
                None
            }
        })
        .collect()
}

pub fn find_in_path(bin: &str) -> Option<PathBuf> {
    let path_var = std::env::var_os("PATH")?;
    for dir in std::env::split_paths(&path_var) {
        let candidate = dir.join(bin);
        if candidate.is_file() {
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                if let Ok(meta) = candidate.metadata() {
                    if meta.permissions().mode() & 0o111 != 0 {
                        return Some(candidate);
                    }
                }
            }
            #[cfg(not(unix))]
            {
                return Some(candidate);
            }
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

/// Parses a `phone_mcp.vd_state` SSE `params.data` payload (`{"active_displays": [...], "act_paused": bool}`).
pub fn parse_vd_state_push_value(data: &serde_json::Value) -> Option<VdSyncUpdate> {
    if data.get("act_paused").and_then(|b| b.as_bool()) == Some(true) {
        return Some(VdSyncUpdate::FullSnapshot {
            existing_ids: HashSet::new(),
            ready: Vec::new(),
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
    })
}

fn parse_vd_payload_value(payload: &serde_json::Value) -> Option<VdSyncUpdate> {
    // 1. `McpManageVirtualDisplayResponse` (has `virtual_displays` and/or `virtual_display`)
    if payload.get("virtual_displays").is_some() || payload.get("virtual_display").is_some() {
        let mut existing_ids = HashSet::new();
        let mut ready = Vec::new();
        if let Some(arr) = payload.get("virtual_displays").and_then(|x| x.as_array()) {
            for item in arr {
                collect_vd_entry(item, false, &mut existing_ids, &mut ready);
            }
        }
        if existing_ids.is_empty() {
            if let Some(single) = payload.get("virtual_display") {
                collect_vd_entry(single, false, &mut existing_ids, &mut ready);
            }
        }
        return Some(VdSyncUpdate::FullSnapshot {
            existing_ids,
            ready,
        });
    }

    // 2. `McpActExecResponse` (`launch_app` / actuation targeting `display_id > 0` with ready app)
    if payload.get("executed").and_then(|b| b.as_bool()) == Some(true)
        && has_ready_foreground_app(payload)
    {
        if let Some(id) = payload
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
    if let Some(structured) = result.get("structuredContent") {
        if let Some(upd) = parse_vd_payload_value(structured) {
            return Some(upd);
        }
    }
    if let Some(content) = result.get("content").and_then(|c| c.as_array()) {
        for block in content {
            if let Some(text) = block.get("text").and_then(|t| t.as_str()) {
                if let Ok(inner) = serde_json::from_str::<serde_json::Value>(text) {
                    if let Some(upd) = parse_vd_payload_value(&inner) {
                        return Some(upd);
                    }
                }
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_usb_and_wireless_adb_devices() {
        let out = "\
* daemon not running; starting now at tcp:5037
* daemon started successfully
List of devices attached
192.168.1.50:5555\tdevice
offline_dev\toffline
unauth_dev\tunauthorized
";
        assert_eq!(parse_adb_devices_output(out), vec!["192.168.1.50:5555"]);

        let usb = "List of devices attached\nABC12345\tdevice usb:1-1\n";
        assert_eq!(parse_adb_devices_output(usb), vec!["ABC12345"]);
    }

    #[test]
    fn builds_staggered_scrcpy_args_with_title() {
        let args0 = build_scrcpy_args("192.168.1.50:5555", 7, "哔哩哔哩", 0);
        assert_eq!(
            args0,
            vec![
                "-s",
                "192.168.1.50:5555",
                "--display-id=7",
                "--no-audio",
                "--always-on-top",
                "--window-height=680",
                "--window-x=60",
                "--window-y=80",
                "--window-title=哔哩哔哩 · VD #7",
            ]
        );
        let args1 = build_scrcpy_args("ABC", 8, "设置", 1);
        assert!(args1.contains(&"--window-x=420".to_string()));
        let args2 = build_scrcpy_args("ABC", 9, "", 2);
        assert!(args2.contains(&"--window-x=780".to_string()));
        assert!(args2.contains(&"--window-title=VD #9".to_string()));

        // Control chars stripped & untrusted labels capped to 64 chars
        let dirty = format!("App\r\n\x1b[31mName\t{}", "字".repeat(80));
        let title = format_window_title(&dirty, 10);
        assert!(!title.chars().any(|c| c.is_control()));
        let prefix = title.strip_suffix(" · VD #10").unwrap();
        assert_eq!(prefix.chars().count(), MAX_WINDOW_LABEL_CHARS);

        // Serial validation accepts USB, wireless ip:port, mDNS; rejects flags/injection/overlong
        assert!(is_valid_adb_serial("ABC12345"));
        assert!(is_valid_adb_serial("192.168.1.50:5555"));
        assert!(is_valid_adb_serial("adb-1234-xyz._adb-tls-connect._tcp"));
        assert!(!is_valid_adb_serial(""));
        assert!(!is_valid_adb_serial("--option-inject"));
        assert!(!is_valid_adb_serial("-s"));
        assert!(!is_valid_adb_serial("dev;rm -rf /"));
        assert!(!is_valid_adb_serial(&"a".repeat(129)));
    }

    #[test]
    fn extracts_vd_updates_from_mcp_tool_responses() {
        // VD #7 has foreground_pkg + app_label (ready); VD #8 has foreground_pkg (ready);
        // VD #9 is empty (foreground_pkg omitted -> tracked in existing_ids, NOT in ready!).
        let create_resp = r#"{
            "jsonrpc": "2.0",
            "id": 3,
            "result": {
                "content": [
                    {
                        "type": "text",
                        "text": "{\"virtual_display\":{\"active\":true,\"name\":\"bili\",\"display_id\":7,\"foreground_pkg\":\"tv.danmaku.bili\",\"app_label\":\"哔哩哔哩\",\"idle_timeout_secs\":600},\"virtual_displays\":[{\"active\":true,\"name\":\"bili\",\"display_id\":7,\"foreground_pkg\":\"tv.danmaku.bili\",\"app_label\":\"哔哩哔哩\",\"idle_timeout_secs\":600},{\"active\":true,\"name\":\"set\",\"display_id\":8,\"foreground_pkg\":\"com.android.settings\",\"idle_timeout_secs\":600},{\"active\":true,\"name\":\"blank\",\"display_id\":9,\"idle_timeout_secs\":600}],\"changed\":true}"
                    }
                ]
            }
        }"#;
        assert_eq!(
            extract_vd_updates_from_mcp_json(create_resp),
            Some(VdSyncUpdate::FullSnapshot {
                existing_ids: HashSet::from([7, 8, 9]),
                ready: vec![
                    ActiveVdSpec {
                        display_id: 7,
                        label: "哔哩哔哩".into()
                    },
                    ActiveVdSpec {
                        display_id: 8,
                        label: "com.android.settings".into()
                    }
                ],
            })
        );

        let destroy_all_resp = r#"{
            "jsonrpc": "2.0",
            "id": 4,
            "result": {
                "content": [
                    {
                        "type": "text",
                        "text": "{\"virtual_display\":{\"active\":false,\"idle_timeout_secs\":600},\"virtual_displays\":[],\"changed\":true}"
                    }
                ]
            }
        }"#;
        assert_eq!(
            extract_vd_updates_from_mcp_json(destroy_all_resp),
            Some(VdSyncUpdate::FullSnapshot {
                existing_ids: HashSet::new(),
                ready: vec![],
            })
        );

        let launch_resp = r#"{
            "jsonrpc": "2.0",
            "id": 5,
            "result": {
                "content": [
                    {
                        "type": "text",
                        "text": "{\"executed\":true,\"action\":\"launch_app\",\"foreground_pkg\":\"tv.danmaku.bili\",\"display_id\":7}"
                    }
                ]
            }
        }"#;
        assert_eq!(
            extract_vd_updates_from_mcp_json(launch_resp),
            Some(VdSyncUpdate::EnsureSingle(ActiveVdSpec {
                display_id: 7,
                label: "tv.danmaku.bili".into()
            }))
        );

        // Actuation response with empty foreground_pkg must NOT spawn a blank scrcpy window
        let blank_exec = r#"{
            "jsonrpc": "2.0",
            "id": 51,
            "result": {
                "content": [
                    {
                        "type": "text",
                        "text": "{\"executed\":true,\"action\":\"press_key\",\"foreground_pkg\":\"\",\"display_id\":7}"
                    }
                ]
            }
        }"#;
        assert_eq!(extract_vd_updates_from_mcp_json(blank_exec), None);

        // Primary display 0 launch must NOT spawn scrcpy
        let main_launch = r#"{
            "jsonrpc": "2.0",
            "id": 6,
            "result": {
                "content": [
                    {
                        "type": "text",
                        "text": "{\"executed\":true,\"action\":\"launch_app\",\"foreground_pkg\":\"tv.danmaku.bili\",\"display_id\":0}"
                    }
                ]
            }
        }"#;
        assert_eq!(extract_vd_updates_from_mcp_json(main_launch), None);

        // Real-time `phone_mcp.vd_state` SSE push parsing (including act_paused teardown)
        let vd_push = serde_json::json!({
            "active_displays": [
                {"active": true, "display_id": 84, "name": "work"},
                {"active": true, "display_id": 85, "name": "set", "foreground_pkg": "com.android.settings", "app_label": "设置"}
            ],
            "act_paused": false
        });
        assert_eq!(
            parse_vd_state_push_value(&vd_push),
            Some(VdSyncUpdate::FullSnapshot {
                existing_ids: HashSet::from([84, 85]),
                ready: vec![ActiveVdSpec {
                    display_id: 85,
                    label: "设置".into(),
                }],
            })
        );
        let paused_push = serde_json::json!({
            "active_displays": [
                {"active": true, "display_id": 85, "foreground_pkg": "com.android.settings"}
            ],
            "act_paused": true
        });
        assert_eq!(
            parse_vd_state_push_value(&paused_push),
            Some(VdSyncUpdate::FullSnapshot {
                existing_ids: HashSet::new(),
                ready: vec![],
            })
        );
    }

    #[tokio::test]
    async fn silent_mode_and_missing_binary_degrade_cleanly_without_error() {
        let mgr = ScrcpyPreviewManager::new(
            PreviewMode::Silent,
            false,
            Some("127.0.0.1:5555".into()),
            Arc::new(|| Box::pin(async { Ok(()) })),
        );
        mgr.apply_update(VdSyncUpdate::FullSnapshot {
            existing_ids: HashSet::from([7]),
            ready: vec![ActiveVdSpec {
                display_id: 7,
                label: "Test".into(),
            }],
        })
        .await;
        assert!(mgr.state.lock().await.running.is_empty());
        mgr.shutdown_all().await;
    }

    #[tokio::test]
    async fn defers_scrcpy_until_foreground_pkg_ready_and_kills_instantly_on_dismiss() {
        let script_path = std::env::temp_dir().join(format!(
            "pmcp_fake_scrcpy_{}_{}.sh",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
        ));
        std::fs::write(&script_path, "#!/bin/sh\nexec sleep 30\n").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&script_path, std::fs::Permissions::from_mode(0o755)).unwrap();
        }

        let mgr = ScrcpyPreviewManager::new_with_binary(
            script_path.clone(),
            "fake-serial".into(),
            false,
            Arc::new(|| Box::pin(async { Ok(()) })),
        );

        // 1) Empty VD (no foreground_pkg) MUST NOT spawn scrcpy (zero 5s black screen!)
        mgr.sync_from_vd_state_json(&serde_json::json!({
            "active_displays": [
                {"active": true, "display_id": 84, "name": "work", "foreground_pkg": null}
            ],
            "act_paused": false
        }))
        .await;
        assert!(mgr.running_display_ids().await.is_empty());

        // 2) App becomes ready (foreground_pkg populated) -> spawns scrcpy immediately!
        mgr.sync_from_vd_state_json(&serde_json::json!({
            "active_displays": [
                {"active": true, "display_id": 84, "name": "work", "foreground_pkg": "com.android.settings", "app_label": "设置"}
            ],
            "act_paused": false
        }))
        .await;
        assert_eq!(mgr.running_display_ids().await, vec![84]);

        // 3) Phone-side dismiss / handoff pushes empty active_displays -> kills scrcpy immediately!
        mgr.sync_from_vd_state_json(&serde_json::json!({
            "active_displays": [],
            "act_paused": false
        }))
        .await;
        assert!(mgr.running_display_ids().await.is_empty());

        mgr.shutdown_all().await;
        let _ = std::fs::remove_file(&script_path);
    }

    #[tokio::test]
    async fn pause_on_preview_close_invokes_callback_only_when_enabled() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        // Use `/usr/bin/true` (exits immediately with status 0) as a fake scrcpy window close!
        let true_bin = PathBuf::from("/usr/bin/true");
        if !true_bin.exists() {
            return;
        }

        let pauses = Arc::new(AtomicUsize::new(0));
        let pauses_c = pauses.clone();
        let mgr = Arc::new(ScrcpyPreviewManager {
            mode: PreviewMode::Scrcpy,
            pause_on_preview_close: true,
            configured_serial: Some("fake-serial".into()),
            scrcpy_bin: Some(true_bin),
            pause_cb: Arc::new(move || {
                let p = pauses_c.clone();
                Box::pin(async move {
                    p.fetch_add(1, Ordering::SeqCst);
                    Ok(())
                })
            }),
            state: Arc::new(Mutex::new(ManagerState::default())),
        });

        mgr.apply_update(VdSyncUpdate::FullSnapshot {
            existing_ids: HashSet::from([7]),
            ready: vec![ActiveVdSpec {
                display_id: 7,
                label: "Settings".into(),
            }],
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
        .expect("pause callback must fire on clean preview close");

        // Display 7 should now be silenced for this session so re-ensuring doesn't re-spawn!
        assert!(mgr.state.lock().await.silenced_ids.contains(&7));
        mgr.apply_update(VdSyncUpdate::EnsureSingle(ActiveVdSpec {
            display_id: 7,
            label: "Settings".into(),
        }))
        .await;
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert_eq!(pauses.load(Ordering::SeqCst), 1);

        // FullSnapshot without 7 clears silence!
        mgr.apply_update(VdSyncUpdate::FullSnapshot {
            existing_ids: HashSet::new(),
            ready: vec![],
        })
        .await;
        assert!(!mgr.state.lock().await.silenced_ids.contains(&7));
    }
}
