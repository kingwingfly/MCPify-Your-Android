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
    /// Authoritative snapshot of all currently active VDs (from `manage_virtual_display`).
    FullList(Vec<ActiveVdSpec>),
    /// Incremental notification that a specific VD is active (from `launch_app`/actuation with `display_id > 0`).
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
                VdSyncUpdate::FullList(active) => {
                    let active_ids: HashSet<u32> = active.iter().map(|v| v.display_id).collect();
                    // Tear down any running scrcpy whose VD was destroyed.
                    let stale_ids: Vec<u32> = st
                        .running
                        .keys()
                        .copied()
                        .filter(|id| !active_ids.contains(id))
                        .collect();
                    for id in stale_ids {
                        if let Some(mut entry) = st.running.remove(&id) {
                            if let Some(tx) = entry.kill_tx.take() {
                                to_kill.push((id, tx));
                            }
                        }
                    }
                    // Clear silenced status for VDs that no longer exist.
                    st.silenced_ids.retain(|id| active_ids.contains(id));

                    for spec in active {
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
                    if spec.display_id > 0
                        && !st.running.contains_key(&spec.display_id)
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

fn parse_vd_payload_value(payload: &serde_json::Value) -> Option<VdSyncUpdate> {
    // 1. `McpManageVirtualDisplayResponse` (has `virtual_displays` and/or `virtual_display`)
    if payload.get("virtual_displays").is_some() || payload.get("virtual_display").is_some() {
        let mut active = Vec::new();
        if let Some(arr) = payload.get("virtual_displays").and_then(|x| x.as_array()) {
            for item in arr {
                if item.get("active").and_then(|b| b.as_bool()) == Some(true) {
                    if let Some(id) = item
                        .get("display_id")
                        .and_then(|d| d.as_u64())
                        .and_then(|d| u32::try_from(d).ok())
                        .filter(|&d| d > 0)
                    {
                        active.push(ActiveVdSpec {
                            display_id: id,
                            label: label_from_vd_json(item),
                        });
                    }
                }
            }
        }
        if active.is_empty() {
            if let Some(single) = payload.get("virtual_display") {
                if single.get("active").and_then(|b| b.as_bool()) == Some(true) {
                    if let Some(id) = single
                        .get("display_id")
                        .and_then(|d| d.as_u64())
                        .and_then(|d| u32::try_from(d).ok())
                        .filter(|&d| d > 0)
                    {
                        active.push(ActiveVdSpec {
                            display_id: id,
                            label: label_from_vd_json(single),
                        });
                    }
                }
            }
        }
        return Some(VdSyncUpdate::FullList(active));
    }

    // 2. `McpActExecResponse` (`launch_app` / actuation targeting `display_id > 0`)
    if payload.get("executed").and_then(|b| b.as_bool()) == Some(true) {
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

/// Extracts VirtualDisplay lifecycle updates from a JSON-RPC 2.0 MCP tool response.
pub fn extract_vd_updates_from_mcp_json(raw_json: &str) -> Option<VdSyncUpdate> {
    let v: serde_json::Value = serde_json::from_str(raw_json).ok()?;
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
        let create_resp = r#"{
            "jsonrpc": "2.0",
            "id": 3,
            "result": {
                "content": [
                    {
                        "type": "text",
                        "text": "{\"virtual_display\":{\"active\":true,\"name\":\"bili\",\"display_id\":7,\"app_label\":\"哔哩哔哩\",\"idle_timeout_secs\":600},\"virtual_displays\":[{\"active\":true,\"name\":\"bili\",\"display_id\":7,\"app_label\":\"哔哩哔哩\",\"idle_timeout_secs\":600},{\"active\":true,\"name\":\"set\",\"display_id\":8,\"foreground_pkg\":\"com.android.settings\",\"idle_timeout_secs\":600}],\"changed\":true}"
                    }
                ]
            }
        }"#;
        assert_eq!(
            extract_vd_updates_from_mcp_json(create_resp),
            Some(VdSyncUpdate::FullList(vec![
                ActiveVdSpec {
                    display_id: 7,
                    label: "哔哩哔哩".into()
                },
                ActiveVdSpec {
                    display_id: 8,
                    label: "com.android.settings".into()
                }
            ]))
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
            Some(VdSyncUpdate::FullList(vec![]))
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
    }

    #[tokio::test]
    async fn silent_mode_and_missing_binary_degrade_cleanly_without_error() {
        let mgr = ScrcpyPreviewManager::new(
            PreviewMode::Silent,
            false,
            Some("127.0.0.1:5555".into()),
            Arc::new(|| Box::pin(async { Ok(()) })),
        );
        mgr.apply_update(VdSyncUpdate::FullList(vec![ActiveVdSpec {
            display_id: 7,
            label: "Test".into(),
        }]))
        .await;
        assert!(mgr.state.lock().await.running.is_empty());
        mgr.shutdown_all().await;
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

        mgr.apply_update(VdSyncUpdate::FullList(vec![ActiveVdSpec {
            display_id: 7,
            label: "Settings".into(),
        }]))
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

        // FullList without 7 clears silence!
        mgr.apply_update(VdSyncUpdate::FullList(vec![])).await;
        assert!(!mgr.state.lock().await.silenced_ids.contains(&7));
    }
}
