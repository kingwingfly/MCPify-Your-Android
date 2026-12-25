use std::path::Path;
use std::process::Stdio;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail};
use serde::{Deserialize, Serialize};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, ChildStdin, ChildStdout, Command};
use tokio::sync::Mutex;

use phone_mcp_core::types::UiElement;

use crate::screen_tree::{PruneOptions, RawShellNode, parse_uiautomator_xml, prune_shell_nodes};

pub const BRIDGE_PACKAGE: &str = "io.local.phonebridge";
const SHELL_HELPER_CLASS: &str = "io.local.phonebridge.ShellHelper";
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
const WORKER_CMD_TIMEOUT: Duration = Duration::from_secs(5);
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

struct WorkerProcess {
    child: Child,
    stdin: ChildStdin,
    stdout: BufReader<ChildStdout>,
}

impl WorkerProcess {
    async fn kill_quietly(&mut self) {
        let _ = self.stdin.write_all(b"quit\n").await;
        let _ = self.stdin.flush().await;
        let _ = tokio::time::timeout(Duration::from_millis(300), self.child.wait()).await;
        let _ = self.child.start_kill();
        let _ = self.child.wait().await;
    }
}

#[derive(Clone)]
pub struct AndroidBridge {
    is_root: bool,
    worker: Arc<Mutex<Option<WorkerProcess>>>,
}

impl AndroidBridge {
    pub fn new(is_root: bool) -> Self {
        Self {
            is_root,
            worker: Arc::new(Mutex::new(None)),
        }
    }

    /// Resolve installed `io.local.phonebridge` APK path via `/system/bin/pm path`.
    pub async fn resolve_bridge_apk_path() -> Result<String> {
        let out = tokio::time::timeout(
            Duration::from_secs(3),
            Command::new("/system/bin/pm")
                .args(["path", BRIDGE_PACKAGE])
                .output(),
        )
        .await
        .context("pm path timeout")?
        .context("exec /system/bin/pm path")?;

        if !out.status.success() {
            bail!(
                "pm path {BRIDGE_PACKAGE} failed ({}): {}",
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
        bail!("package {BRIDGE_PACKAGE} not installed (pm path returned empty)");
    }

    async fn spawn_worker(&self) -> Result<WorkerProcess> {
        let apk_path = Self::resolve_bridge_apk_path().await?;
        let mut cmd = if self.is_root {
            // Verified in Phase 0 Spike 3 (#26): direct UID 0 fails IClipboard.getPrimaryClip();
            // mandatory downgrade to UID 2000 + u:r:shell:s0 with dropped caps via Magisk/KSU/APatch su.
            let su_bin = resolve_su_binary();
            let mut c = Command::new(su_bin);
            let quoted_apk = sh_single_quote(&apk_path);
            let shell_cmd = format!(
                "CLASSPATH={quoted_apk} /system/bin/app_process64 /system/bin {SHELL_HELPER_CLASS} worker"
            );
            c.args(["-Z", "u:r:shell:s0", "-d", "2000", "-c", &shell_cmd]);
            c
        } else {
            let mut c = Command::new("/system/bin/app_process64");
            c.env("CLASSPATH", &apk_path);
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

    /// Capture pruned UI tree using warm ShellHelper (`dump --compressed`), falling back
    /// to 10s-timeout `/system/bin/uiautomator dump --compressed /dev/stdout` validating `<?xml`.
    pub async fn dump_screen_tree(&self, opts: PruneOptions) -> Result<ScreenDumpResult> {
        match self.send_worker_line("dump --compressed").await {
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
                tracing::warn!(
                    error = ?resp.error,
                    "ShellHelper dump returned ok=false; falling back to uiautomator"
                );
            }
            Err(e) => {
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
    pub async fn read_clipboard(&self) -> Result<ClipboardSnapshot> {
        let line = self.send_worker_line("clip-get").await?;
        let snap: ClipboardSnapshot = serde_json::from_str(line.trim())
            .with_context(|| format!("parse ShellHelper clip-get JSON: {}", line.trim()))?;
        Ok(snap)
    }

    /// Atomically paste UTF-8/CJK text via warm ShellHelper `clip-paste`
    /// (saves original clipboard, sets clip, sends KEYCODE_PASTE, waits settle, restores/clears).
    pub async fn clip_paste(&self, text: &str) -> Result<()> {
        let req = serde_json::json!({
            "cmd": "clip-paste",
            "text": text,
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

    pub async fn input_tap(&self, x: u32, y: u32, long_press_ms: Option<u32>) -> Result<()> {
        let out = match long_press_ms {
            Some(dur) if dur > 0 => {
                let d = dur.clamp(250, 5_000).to_string();
                let xs = x.to_string();
                let ys = y.to_string();
                tokio::time::timeout(
                    Duration::from_secs(8),
                    Command::new("/system/bin/input")
                        .args(["swipe", &xs, &ys, &xs, &ys, &d])
                        .output(),
                )
                .await
                .context("input long-press timeout")?
                .context("exec /system/bin/input swipe (long press)")?
            }
            _ => {
                let xs = x.to_string();
                let ys = y.to_string();
                tokio::time::timeout(
                    Duration::from_secs(5),
                    Command::new("/system/bin/input")
                        .args(["tap", &xs, &ys])
                        .output(),
                )
                .await
                .context("input tap timeout")?
                .context("exec /system/bin/input tap")?
            }
        };
        if !out.status.success() {
            bail!(
                "input tap failed ({}): {}",
                out.status,
                String::from_utf8_lossy(&out.stderr).trim()
            );
        }
        Ok(())
    }

    pub async fn input_swipe(
        &self,
        x1: u32,
        y1: u32,
        x2: u32,
        y2: u32,
        duration_ms: u32,
    ) -> Result<()> {
        let d = duration_ms.clamp(50, 5_000);
        let out = tokio::time::timeout(
            Duration::from_secs(8),
            Command::new("/system/bin/input")
                .args([
                    "swipe",
                    &x1.to_string(),
                    &y1.to_string(),
                    &x2.to_string(),
                    &y2.to_string(),
                    &d.to_string(),
                ])
                .output(),
        )
        .await
        .context("input swipe timeout")?
        .context("exec /system/bin/input swipe")?;
        if !out.status.success() {
            bail!(
                "input swipe failed ({}): {}",
                out.status,
                String::from_utf8_lossy(&out.stderr).trim()
            );
        }
        Ok(())
    }

    pub async fn input_keyevent(&self, keycode: u32) -> Result<()> {
        let out = tokio::time::timeout(
            Duration::from_secs(5),
            Command::new("/system/bin/input")
                .args(["keyevent", &keycode.to_string()])
                .output(),
        )
        .await
        .context("input keyevent timeout")?
        .context("exec /system/bin/input keyevent")?;
        if !out.status.success() {
            bail!(
                "input keyevent {keycode} failed ({}): {}",
                out.status,
                String::from_utf8_lossy(&out.stderr).trim()
            );
        }
        Ok(())
    }

    pub async fn launch_app(&self, package: &str, activity: Option<&str>) -> Result<()> {
        let package = package.trim();
        if !is_safe_android_identifier(package) || package.contains('/') {
            bail!("invalid Android package name '{package}'");
        }
        if phone_mcp_core::safety::is_hard_denied_package(package) {
            bail!("BLOCKED_SENSITIVE_CONTEXT: cannot launch deny-listed package '{package}'");
        }
        let out = if let Some(act) = activity.map(str::trim).filter(|s| !s.is_empty()) {
            if !is_safe_android_identifier(act) {
                bail!("invalid Android activity name '{act}'");
            }
            let component = if let Some((comp_pkg, comp_cls)) = act.split_once('/') {
                if comp_cls.is_empty() || comp_cls.contains('/') {
                    bail!("invalid Android activity component '{act}'");
                }
                if phone_mcp_core::safety::is_hard_denied_package(comp_pkg) || comp_pkg != package {
                    bail!(
                        "BLOCKED_SENSITIVE_CONTEXT: cross-package activity '{act}' rejected for package '{package}'"
                    );
                }
                format!("{package}/{comp_cls}")
            } else {
                format!("{package}/{act}")
            };
            tokio::time::timeout(
                Duration::from_secs(8),
                Command::new("/system/bin/am")
                    .args(["start", "-n", &component])
                    .output(),
            )
            .await
            .context("am start timeout")?
            .context("exec /system/bin/am start")?
        } else {
            tokio::time::timeout(
                Duration::from_secs(8),
                Command::new("/system/bin/monkey")
                    .args(["-p", package, "-c", "android.intent.category.LAUNCHER", "1"])
                    .output(),
            )
            .await
            .context("monkey launch timeout")?
            .context("exec /system/bin/monkey")?
        };
        if !out.status.success() {
            bail!(
                "launch_app '{package}' failed ({}): {}",
                out.status,
                String::from_utf8_lossy(&out.stderr).trim()
            );
        }
        Ok(())
    }

    /// Capture raw PNG bytes via `/system/bin/screencap -p`.
    pub async fn capture_screenshot_png(&self) -> Result<Vec<u8>> {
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
            sh_single_quote("/data/app/~~abc/io.local.phonebridge/base.apk"),
            "'/data/app/~~abc/io.local.phonebridge/base.apk'"
        );
        assert_eq!(sh_single_quote("a'b"), "'a'\\''b'");
        assert!(!resolve_su_binary().is_empty());
    }
}
