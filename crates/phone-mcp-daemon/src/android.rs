use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail};
use base64::Engine as _;
use serde::{Deserialize, Serialize};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, ChildStdin, ChildStdout, Command};
use tokio::sync::Mutex;

use phone_mcp_core::config::DEFAULT_VDHOST_PACKAGE;
use phone_mcp_core::safety;
use phone_mcp_core::types::{UiElement, VdTouchAction};

use crate::screen_tree::{PruneOptions, RawShellNode, parse_uiautomator_xml, prune_shell_nodes};
use crate::sys_unix;

pub const VDHOST_PACKAGE: &str = DEFAULT_VDHOST_PACKAGE;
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
    #[allow(dead_code)]
    display_id: Option<u32>,
    #[serde(default)]
    nodes: Vec<RawShellNode>,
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
struct ShellClipPasteResponse {
    ok: bool,
    #[serde(default)]
    restored: bool,
    #[serde(default)]
    error: Option<String>,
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
    pub created: bool,
    #[serde(default)]
    pub error: Option<String>,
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
    pub error: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
struct ShellVdGrabResponse {
    pub ok: bool,
    #[serde(default)]
    pub display_id: Option<u32>,
    #[serde(default)]
    #[allow(dead_code)]
    pub width: Option<u32>,
    #[serde(default)]
    #[allow(dead_code)]
    pub height: Option<u32>,
    #[serde(default)]
    pub unchanged: bool,
    #[serde(default)]
    pub frame_hash: Option<String>,
    #[serde(default)]
    pub jpeg_base64: Option<String>,
    #[serde(default)]
    pub png_base64: Option<String>,
    #[serde(default)]
    #[allow(dead_code)]
    pub ms: Option<u64>,
    #[serde(default)]
    pub error: Option<String>,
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

#[derive(Debug, Clone)]
pub enum ShellVdGrabPreview {
    Unchanged {
        frame_hash: String,
    },
    Jpeg {
        jpeg_base64: String,
        frame_hash: Option<String>,
    },
    Png {
        png_bytes: Vec<u8>,
        frame_hash: Option<String>,
    },
}

#[derive(Debug, Clone, Copy, Serialize)]
pub struct BatteryStatus {
    pub battery_pct: Option<u8>,
    pub charging: bool,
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
        if line.is_empty()
            || line.starts_with("priority=")
            || line.starts_with("No activity found")
        {
            continue;
        }
        if let Some((comp_pkg, comp_cls)) = line.split_once('/') {
            if !is_safe_android_identifier(line)
                || comp_cls.is_empty()
                || comp_cls.contains('/')
            {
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

struct WorkerProcess {
    child: Child,
    stdin: ChildStdin,
    stdout: BufReader<ChildStdout>,
}

impl WorkerProcess {
    async fn kill_quietly(&mut self) {
        let _ = self.stdin.write_all(b"quit\n").await;
        let _ = self.stdin.flush().await;
        let _ = tokio::time::timeout(Duration::from_millis(400), self.child.wait()).await;
        let _ = self.child.start_kill();
        let _ = self.child.wait().await;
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
            clip_mutex: Arc::new(Mutex::new(())),
        }
    }

    pub fn worker_generation(&self) -> u64 {
        self.worker_gen.load(Ordering::Acquire)
    }

    pub async fn is_worker_running(&self) -> bool {
        let mut guard = self.worker.lock().await;
        if let Some(proc) = guard.as_mut() {
            match proc.child.try_wait() {
                Ok(None) => return true,
                _ => {
                    *guard = None;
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
        if let Ok(apk_path) = Self::resolve_vdhost_apk_path(&self.vdhost_package).await {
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
        if !candidates.iter().any(|p| p == &self.shell_helper_dex_fallback) {
            candidates.push(self.shell_helper_dex_fallback.clone());
        }
        let expected_uid = self.is_root.then_some(0u32);
        let dex = resolve_fallback_dex_from_candidates(&candidates, expected_uid).with_context(
            || {
                format!(
                    "neither {} APK nor valid read-only {} is available",
                    self.vdhost_package, SHELL_HELPER_DEX_FILENAME
                )
            },
        )?;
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

        cmd.stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());

        let mut child = cmd.spawn().context("spawn ShellHelper worker")?;
        let stdin = child.stdin.take().ok_or_else(|| anyhow!("missing worker stdin"))?;
        let stdout = child.stdout.take().ok_or_else(|| anyhow!("missing worker stdout"))?;
        let mut reader = BufReader::new(stdout);

        let mut ready_line = String::new();
        let n = tokio::time::timeout(WORKER_STARTUP_TIMEOUT, reader.read_line(&mut ready_line))
            .await
            .context("ShellHelper startup timeout")?
            .context("read ShellHelper ready line")?;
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

        self.worker_gen.fetch_add(1, Ordering::Release);
        Ok(WorkerProcess {
            child,
            stdin,
            stdout: reader,
        })
    }

    async fn send_worker_line(&self, line: &str) -> Result<String> {
        let mut guard = self.worker.lock().await;
        for attempt in 0..2 {
            if guard.is_none() {
                *guard = Some(self.spawn_worker().await?);
            }
            let proc = guard.as_mut().unwrap();
            let res: Result<String> = async {
                proc.stdin.write_all(line.as_bytes()).await?;
                proc.stdin.write_all(b"\n").await?;
                proc.stdin.flush().await?;
                let mut resp = String::new();
                let n = tokio::time::timeout(WORKER_CMD_TIMEOUT, proc.stdout.read_line(&mut resp))
                    .await
                    .context("ShellHelper command timeout")??;
                if n == 0 {
                    bail!("ShellHelper EOF");
                }
                Ok(resp)
            }
            .await;

            match res {
                Ok(r) => return Ok(r),
                Err(e) => {
                    tracing::warn!(attempt, error = %e, "ShellHelper worker call failed; restarting");
                    if let Some(mut old) = guard.take() {
                        old.kill_quietly().await;
                    }
                    if attempt == 1 {
                        return Err(e);
                    }
                }
            }
        }
        unreachable!()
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
        Ok(resp)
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
    pub async fn vd_destroy_one(&self, display_id: u32) -> Result<bool> {
        if !self.is_worker_running().await {
            return Ok(false);
        }
        let req = serde_json::json!({
            "cmd": "vd-destroy",
            "display_id": display_id,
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
        Ok(resp.destroyed || resp.destroyed_count.unwrap_or(0) > 0)
    }

    /// Destroy ALL active VirtualDisplays inside `ShellHelper` (no-op if worker is not running).
    pub async fn vd_destroy_all(&self) -> Result<usize> {
        if !self.is_worker_running().await {
            return Ok(0);
        }
        let req = serde_json::json!({
            "cmd": "vd-destroy",
            "all": true,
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
        Ok(resp
            .destroyed_count
            .unwrap_or(usize::from(resp.destroyed)))
    }

    /// Capture raw PNG bytes directly from the target VirtualDisplay's `ImageReader` via `ShellHelper`
    /// (preserves full-resolution `get_screen_image` + SoM).
    pub async fn vd_grab_png(&self, display_id: u32) -> Result<Vec<u8>> {
        let req = serde_json::json!({
            "cmd": "vd-grab",
            "display_id": display_id,
            "format": "png",
        })
        .to_string();
        let line = self.send_worker_line(&req).await?;
        let resp: ShellVdGrabResponse = serde_json::from_str(line.trim())
            .with_context(|| format!("parse ShellHelper vd-grab JSON: {}", line.trim()))?;
        if !resp.ok {
            bail!(
                "ShellHelper vd-grab failed: {}",
                resp.error.unwrap_or_else(|| "unknown".into())
            );
        }
        if let Some(actual_id) = resp.display_id
            && actual_id != display_id
        {
            bail!(
                "ShellHelper vd-grab returned display_id={actual_id}, expected {display_id}"
            );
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
            bail!("ShellHelper vd-grab returned invalid PNG payload ({} bytes)", png.len());
        }
        Ok(png)
    }

    /// Grab a preview frame from the target VirtualDisplay via `ShellHelper` with fast in-worker
    /// RGBA frame-hash dedup (`if_none_match_hash` -> `unchanged: true`) and direct JPEG output.
    pub async fn vd_grab_preview(
        &self,
        display_id: u32,
        quality: u8,
        max_width: u32,
        if_none_match_hash: Option<&str>,
    ) -> Result<ShellVdGrabPreview> {
        let mut obj = serde_json::json!({
            "cmd": "vd-grab",
            "display_id": display_id,
            "format": "jpeg",
            "quality": quality.clamp(30, 85),
            "max_width": max_width.clamp(160, 720),
        });
        if let Some(h) = if_none_match_hash.map(str::trim).filter(|s| !s.is_empty()) {
            obj["if_none_match_hash"] = serde_json::Value::String(h.to_string());
        }
        let line = self.send_worker_line(&obj.to_string()).await?;
        let resp: ShellVdGrabResponse = serde_json::from_str(line.trim())
            .with_context(|| format!("parse ShellHelper vd-grab preview JSON: {}", line.trim()))?;
        if !resp.ok {
            bail!(
                "ShellHelper vd-grab preview failed: {}",
                resp.error.unwrap_or_else(|| "unknown".into())
            );
        }
        if let Some(actual_id) = resp.display_id
            && actual_id != display_id
        {
            bail!(
                "ShellHelper vd-grab returned display_id={actual_id}, expected {display_id}"
            );
        }
        let frame_hash = resp.frame_hash.filter(|s| !s.trim().is_empty());
        if resp.unchanged {
            return Ok(ShellVdGrabPreview::Unchanged {
                frame_hash: frame_hash
                    .or_else(|| if_none_match_hash.map(ToOwned::to_owned))
                    .unwrap_or_default(),
            });
        }
        if let Some(jpeg_b64) = resp.jpeg_base64.filter(|s| !s.is_empty()) {
            return Ok(ShellVdGrabPreview::Jpeg {
                jpeg_base64: jpeg_b64,
                frame_hash,
            });
        }
        if let Some(png_b64) = resp.png_base64.filter(|s| !s.is_empty()) {
            let png_bytes = base64::engine::general_purpose::STANDARD
                .decode(&png_b64)
                .context("decode vd-grab fallback png_base64")?;
            return Ok(ShellVdGrabPreview::Png {
                png_bytes,
                frame_hash,
            });
        }
        bail!("ShellHelper vd-grab preview returned neither unchanged nor image payload")
    }

    /// 0.2ms direct `InputManagerGlobal.injectInputEvent` touch injection on `display_id`.
    pub async fn inject_touch(
        &self,
        display_id: u32,
        action: VdTouchAction,
        x: f32,
        y: f32,
    ) -> Result<()> {
        if !x.is_finite() || !y.is_finite() {
            bail!("inject_touch received non-finite coordinates ({x}, {y})");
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
        let line = self.send_worker_line(&req).await?;
        let resp: ShellSimpleOkResponse = serde_json::from_str(line.trim())
            .with_context(|| format!("parse ShellHelper inject-touch JSON: {}", line.trim()))?;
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
                    .with_context(|| format!("parse ShellHelper dump JSON: {}", line.trim()))?;
                if resp.ok {
                    let elements = prune_shell_nodes(&resp.nodes, opts);
                    return Ok(ScreenDumpResult {
                        package: resp.pkg,
                        source: "shell_helper",
                        elements,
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
                    return Err(e.context(format!(
                        "ShellHelper dump on virtual display {display_id} failed"
                    )));
                }
                tracing::warn!(error = %e, "ShellHelper unavailable; falling back to uiautomator");
            }
        }

        let (package, elements) = self.fallback_uiautomator_dump(opts).await?;
        Ok(ScreenDumpResult {
            package,
            source: "uiautomator",
            elements,
        })
    }

    async fn fallback_uiautomator_dump(&self, opts: PruneOptions) -> Result<(String, Vec<UiElement>)> {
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

    /// Read clipboard via warm ShellHelper `clip-get` (UID 2000 `com.android.shell`).
    /// Never requests `EXTRA_IS_SENSITIVE` clipboard contents for MCP endpoints.
    pub async fn read_clipboard(&self) -> Result<ClipboardSnapshot> {
        self.read_clipboard_raw(false).await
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
            .with_context(|| format!("parse ShellHelper clip-get JSON: {}", line.trim()))?;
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
            .with_context(|| format!("parse ShellHelper clip-set fallback JSON: {}", line2.trim()))?;
        if !resp2.ok {
            bail!(
                "ShellHelper clear_clipboard failed: {}",
                resp2.error.unwrap_or_else(|| "unknown".into())
            );
        }
        Ok(())
    }

    /// Atomically paste UTF-8/CJK text via warm ShellHelper `clip-paste`
    /// targeting `display_id` (0 = primary display, >0 = managed VirtualDisplay).
    /// Serialized by a global clipboard mutex so concurrent VDs never race on `IClipboard`.
    pub async fn clip_paste(&self, text: &str, display_id: u32) -> Result<()> {
        let _clip_guard = self.clip_mutex.lock().await;
        let req = serde_json::json!({
            "cmd": "clip-paste",
            "text": text,
            "display_id": display_id,
        })
        .to_string();
        let line = self.send_worker_line(&req).await?;
        let resp: ShellClipPasteResponse = serde_json::from_str(line.trim())
            .with_context(|| format!("parse ShellHelper clip-paste JSON: {}", line.trim()))?;
        if !resp.ok {
            bail!(
                "ShellHelper clip-paste failed (restored={}): {}",
                resp.restored,
                resp.error.unwrap_or_else(|| "unknown".into())
            );
        }
        Ok(())
    }

    pub async fn input_tap(
        &self,
        display_id: u32,
        x: u32,
        y: u32,
        long_press_ms: Option<u32>,
    ) -> Result<()> {
        let out = match long_press_ms {
            Some(dur) if dur > 0 => {
                let d = dur.clamp(250, 5_000).to_string();
                let xs = x.to_string();
                let ys = y.to_string();
                let args = build_input_args(display_id, &["swipe", &xs, &ys, &xs, &ys, &d]);
                tokio::time::timeout(
                    Duration::from_secs(8),
                    Command::new("/system/bin/input").args(&args).output(),
                )
                .await
                .context("input long-press timeout")?
                .context("exec /system/bin/input swipe (long press)")?
            }
            _ => {
                let xs = x.to_string();
                let ys = y.to_string();
                let args = build_input_args(display_id, &["tap", &xs, &ys]);
                tokio::time::timeout(
                    Duration::from_secs(5),
                    Command::new("/system/bin/input").args(&args).output(),
                )
                .await
                .context("input tap timeout")?
                .context("exec /system/bin/input tap")?
            }
        };
        if !out.status.success() {
            bail!(
                "input tap on display {display_id} failed ({}): {}",
                out.status,
                String::from_utf8_lossy(&out.stderr).trim()
            );
        }
        Ok(())
    }

    pub async fn input_swipe(
        &self,
        display_id: u32,
        x1: u32,
        y1: u32,
        x2: u32,
        y2: u32,
        duration_ms: u32,
    ) -> Result<()> {
        let d = duration_ms.clamp(50, 5_000).to_string();
        let x1s = x1.to_string();
        let y1s = y1.to_string();
        let x2s = x2.to_string();
        let y2s = y2.to_string();
        let args = build_input_args(display_id, &["swipe", &x1s, &y1s, &x2s, &y2s, &d]);
        let out = tokio::time::timeout(
            Duration::from_secs(8),
            Command::new("/system/bin/input").args(&args).output(),
        )
        .await
        .context("input swipe timeout")?
        .context("exec /system/bin/input swipe")?;
        if !out.status.success() {
            bail!(
                "input swipe on display {display_id} failed ({}): {}",
                out.status,
                String::from_utf8_lossy(&out.stderr).trim()
            );
        }
        Ok(())
    }

    pub async fn input_keyevent(&self, display_id: u32, keycode: u32) -> Result<()> {
        let kc = keycode.to_string();
        let args = build_input_args(display_id, &["keyevent", &kc]);
        let out = tokio::time::timeout(
            Duration::from_secs(5),
            Command::new("/system/bin/input").args(&args).output(),
        )
        .await
        .context("input keyevent timeout")?
        .context("exec /system/bin/input keyevent")?;
        if !out.status.success() {
            bail!(
                "input keyevent {keycode} on display {display_id} failed ({}): {}",
                out.status,
                String::from_utf8_lossy(&out.stderr).trim()
            );
        }
        Ok(())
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
        if safety::is_hard_denied_package(package) {
            bail!("BLOCKED_SENSITIVE_CONTEXT: cannot launch deny-listed package '{package}'");
        }

        let explicit_component = if let Some(act) = activity.map(str::trim).filter(|s| !s.is_empty())
        {
            if !is_safe_android_identifier(act) {
                bail!("invalid Android activity name '{act}'");
            }
            let component = if let Some((comp_pkg, comp_cls)) = act.split_once('/') {
                if comp_cls.is_empty() || comp_cls.contains('/') {
                    bail!("invalid Android activity component '{act}'");
                }
                if safety::is_hard_denied_package(comp_pkg) || comp_pkg != package {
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

        let (out, launched_label) = if let Some(component) = explicit_component {
            let mut args = vec!["start".to_string()];
            if display_id > 0 {
                args.push("--display".to_string());
                args.push(display_id.to_string());
            }
            args.push("-n".to_string());
            args.push(component.clone());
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

    pub async fn read_battery(&self) -> BatteryStatus {
        let Ok(Ok(out)) = tokio::time::timeout(
            Duration::from_secs(2),
            Command::new("/system/bin/dumpsys").arg("battery").output(),
        )
        .await
        else {
            return BatteryStatus {
                battery_pct: None,
                charging: false,
            };
        };
        parse_battery_dumpsys(&String::from_utf8_lossy(&out.stdout))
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

pub fn parse_battery_dumpsys(text: &str) -> BatteryStatus {
    let mut level: Option<u8> = None;
    let mut charging = false;
    for line in text.lines() {
        let l = line.trim();
        if let Some(v) = l.strip_prefix("level:") {
            level = v.trim().parse::<u8>().ok();
        } else if let Some(v) = l.strip_prefix("AC powered:")
            && v.trim() == "true"
        {
            charging = true;
        } else if let Some(v) = l.strip_prefix("USB powered:")
            && v.trim() == "true"
        {
            charging = true;
        } else if let Some(v) = l.strip_prefix("Wireless powered:")
            && v.trim() == "true"
        {
            charging = true;
        }
    }
    BatteryStatus {
        battery_pct: level,
        charging,
    }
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_battery_and_wm_outputs() {
        let bat = parse_battery_dumpsys(
            "Current Battery Service state:\n  AC powered: false\n  USB powered: true\n  level: 87\n",
        );
        assert_eq!(bat.battery_pct, Some(87));
        assert!(bat.charging);

        assert_eq!(parse_wm_size("Physical size: 1080x2340\n"), Some((1080, 2340)));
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
        assert!(resolve_fallback_dex_from_candidates(&[dex_path.clone()], None).is_err());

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
            resolve_fallback_dex_from_candidates(&[dex_path.clone()], Some(cur_uid)).unwrap(),
            dex_path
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
        assert!(parse_resolved_launcher_component("No activity found\n", "com.example.none").is_err());
    }
}
