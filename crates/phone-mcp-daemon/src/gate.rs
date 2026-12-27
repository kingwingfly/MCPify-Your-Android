use std::time::Duration;

use anyhow::{Result, bail};
use regex::Regex;
use serde::Serialize;
use tokio::process::Command;

const DUMPSYS_TIMEOUT: Duration = Duration::from_secs(3);

pub const LOCKSCREEN_VD_DISABLED_MSG: &str = "LOCKSCREEN_VD_DISABLED: Phone is currently locked and lockscreen VirtualDisplay is disabled by default (allow_lockscreen_vd=false). Please ask the user to unlock the phone, or open \"棱镜\" (Prism) -> \"总览\" -> enable \"允许锁屏后台副屏\".";

#[derive(Debug, Clone, Serialize)]
pub struct DeviceWindowState {
    pub display_id: u32,
    pub screen_on: bool,
    pub locked: bool,
    pub ce_unlocked: bool,
    pub foreground_pkg: String,
    pub foreground_activity: String,
    pub visible_windows: Vec<VisibleWindow>,
    pub flag_secure: bool,
}

#[derive(Debug, Clone, Serialize)]
pub struct VisibleWindow {
    pub display_id: u32,
    pub title: String,
    pub package: String,
    pub is_on_screen: bool,
    pub flag_secure: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GateDecision {
    Allow,
    Block { reason: String },
}

/// Evaluate Layer 1 + Layer 2 safety barrier on primary display 0.
/// Kept as a direct wrapper for backward compatibility with Phase 1/2 callers and tests.
#[allow(dead_code)]
pub fn evaluate_gate<FP, FC>(
    state: &DeviceWindowState,
    is_sensitive_pkg: FP,
    is_sensitive_component: FC,
) -> GateDecision
where
    FP: Fn(&str) -> bool,
    FC: Fn(&str) -> bool,
{
    evaluate_display_gate(state, None, false, is_sensitive_pkg, is_sensitive_component)
}

/// Evaluate per-display Layer 1 + Layer 2 safety barrier.
/// - `display_id == 0`: enforces screen-ON, Keyguard unlocked, Layer 1 pkg/activity, and `FLAG_SECURE`.
/// - `display_id > 0`: requires `active_vd == Some(display_id)` (`INVALID_DISPLAY_ID`), requires
///   `!locked || allow_lockscreen_vd` (otherwise returns `LOCKSCREEN_VD_DISABLED`), requires
///   post-first-unlock FBE (`ce_unlocked == true`), and enforces Layer 1 pkg/activity & `FLAG_SECURE`
///   scoped strictly to `display_id`.
pub fn evaluate_display_gate<FP, FC>(
    state: &DeviceWindowState,
    active_vd: Option<u32>,
    allow_lockscreen_vd: bool,
    is_sensitive_pkg: FP,
    is_sensitive_component: FC,
) -> GateDecision
where
    FP: Fn(&str) -> bool,
    FC: Fn(&str) -> bool,
{
    if state.display_id == 0 {
        if !state.screen_on {
            return GateDecision::Block {
                reason: "BLOCKED_SENSITIVE_CONTEXT: screen is OFF".into(),
            };
        }
        if state.locked {
            return GateDecision::Block {
                reason: "BLOCKED_SENSITIVE_CONTEXT: keyguard is showing".into(),
            };
        }
    } else {
        if active_vd != Some(state.display_id) {
            return GateDecision::Block {
                reason: format!(
                    "INVALID_DISPLAY_ID: display_id {} is not the active managed VirtualDisplay (active={:?})",
                    state.display_id, active_vd
                ),
            };
        }
        if state.locked && !allow_lockscreen_vd {
            return GateDecision::Block {
                reason: LOCKSCREEN_VD_DISABLED_MSG.to_string(),
            };
        }
        if !state.ce_unlocked {
            return GateDecision::Block {
                reason: "BLOCKED_SENSITIVE_CONTEXT: device is pre-first-unlock (FBE CE locked)"
                    .into(),
            };
        }
    }

    if state.display_id == 0
        && (!state.ce_unlocked
            || state.foreground_pkg.is_empty()
            || !state
                .visible_windows
                .iter()
                .any(|w| w.display_id == 0 && w.is_on_screen))
    {
        return GateDecision::Block {
            reason: "BLOCKED_SENSITIVE_CONTEXT: missing display 0 window or CE evidence".into(),
        };
    }
    if state.flag_secure {
        return GateDecision::Block {
            reason: format!(
                "BLOCKED_SENSITIVE_CONTEXT: FLAG_SECURE window is on display {}",
                state.display_id
            ),
        };
    }
    if is_sensitive_pkg(&state.foreground_pkg) {
        return GateDecision::Block {
            reason: format!(
                "BLOCKED_SENSITIVE_CONTEXT: foreground package '{}' on display {} is deny-listed",
                state.foreground_pkg, state.display_id
            ),
        };
    }
    if is_sensitive_component(&state.foreground_activity) {
        return GateDecision::Block {
            reason: format!(
                "BLOCKED_SENSITIVE_CONTEXT: foreground activity '{}' on display {} matches sensitive guard",
                state.foreground_activity, state.display_id
            ),
        };
    }
    for win in &state.visible_windows {
        if !win.is_on_screen || win.display_id != state.display_id {
            continue;
        }
        if win.flag_secure {
            return GateDecision::Block {
                reason: format!(
                    "BLOCKED_SENSITIVE_CONTEXT: on-screen window '{}' on display {} has FLAG_SECURE",
                    win.title, state.display_id
                ),
            };
        }
        if is_sensitive_pkg(&win.package) || is_sensitive_component(&win.title) {
            return GateDecision::Block {
                reason: format!(
                    "BLOCKED_SENSITIVE_CONTEXT: on-screen window '{}' ({}) on display {} is sensitive",
                    win.title, win.package, state.display_id
                ),
            };
        }
    }
    GateDecision::Allow
}

/// Foreground Anti-Steal Guard: prevent launching a package on VirtualDisplay if the user
/// is actively viewing that same package on an unlocked, screen-ON primary display 0.
pub fn check_main_display_foreground_conflict(
    main_state: &DeviceWindowState,
    target_pkg: &str,
) -> Result<()> {
    let pkg = target_pkg.trim();
    if pkg.is_empty() || !main_state.screen_on || main_state.locked {
        return Ok(());
    }
    let in_foreground = main_state.foreground_pkg == pkg
        || main_state
            .visible_windows
            .iter()
            .any(|w| w.display_id == 0 && w.is_on_screen && w.package == pkg);
    if in_foreground {
        bail!("FOREGROUND_CONFLICT: package '{pkg}' is currently active on main display 0");
    }
    Ok(())
}

/// Cross-VD Single-Instance App Collision Guard (pure, unit-testable):
/// Rejects launching `target_pkg` on `target_display_id` if `target_pkg` is already active
/// on any OTHER active VirtualDisplay `other_id != target_display_id`.
pub fn check_cross_vd_app_conflict(
    dumpsys_window_displays: &str,
    windows: &[VisibleWindow],
    target_pkg: &str,
    target_display_id: u32,
    other_vd_ids: &[u32],
) -> Result<()> {
    let pkg = target_pkg.trim();
    if pkg.is_empty() {
        return Ok(());
    }
    for &other_id in other_vd_ids {
        if other_id == 0 || other_id == target_display_id {
            continue;
        }
        let (other_fg, _) = parse_foreground_for_display(dumpsys_window_displays, other_id);
        let in_other_vd = other_fg == pkg
            || windows
                .iter()
                .any(|w| w.display_id == other_id && w.is_on_screen && w.package == pkg);
        if in_other_vd {
            bail!(
                "VD_APP_CONFLICT: package '{pkg}' is already active on virtual display {other_id}"
            );
        }
    }
    Ok(())
}

/// Live probe + BOTH Foreground Anti-Steal Guard (display 0) AND Cross-VD Collision Guard
/// (all other active VDs) before `launch_app(..., display_id > 0)`.
pub async fn probe_and_check_launch_conflicts(
    target_pkg: &str,
    target_display_id: u32,
    other_vd_ids: &[u32],
) -> Result<()> {
    let (disp, wdisp, wpolicy, wwins) = tokio::join!(
        run_dumpsys(&["display"]),
        run_dumpsys(&["window", "displays"]),
        run_dumpsys(&["window", "policy"]),
        run_dumpsys(&["window", "windows"]),
    );
    let (disp, wdisp, wpolicy, wwins) = (disp?, wdisp?, wpolicy?, wwins?);
    let screen_on = parse_screen_on(&disp, &wpolicy);
    let locked = parse_keyguard_showing(&wpolicy);
    let (fg0, act0) = parse_foreground_for_display(&wdisp, 0);
    let all_windows = checked_windows(&wdisp, &wpolicy, &wwins, 0)?;
    for &other in other_vd_ids {
        validate_display(&wdisp, &all_windows, other)?;
    }
    let d0_windows: Vec<VisibleWindow> = all_windows
        .iter()
        .filter(|w| w.display_id == 0)
        .cloned()
        .collect();
    let main_state = DeviceWindowState {
        display_id: 0,
        screen_on,
        locked,
        ce_unlocked: true,
        foreground_pkg: fg0,
        foreground_activity: act0,
        flag_secure: d0_windows.iter().any(|w| w.is_on_screen && w.flag_secure),
        visible_windows: d0_windows,
    };
    check_main_display_foreground_conflict(&main_state, target_pkg)?;
    check_cross_vd_app_conflict(
        &wdisp,
        &all_windows,
        target_pkg,
        target_display_id,
        other_vd_ids,
    )?;
    Ok(())
}

/// Live per-display pre-flight safety check for `/mcp/readonly` and `/mcp/act`.
pub async fn check_display_context(
    display_id: u32,
    active_vd: Option<u32>,
    allow_lockscreen_vd: bool,
) -> Result<DeviceWindowState> {
    if display_id > 0 && active_vd != Some(display_id) {
        bail!(
            "INVALID_DISPLAY_ID: display_id {display_id} is not the active managed VirtualDisplay (active={active_vd:?})"
        );
    }
    let win_state = probe_display_window_state(display_id).await?;
    match evaluate_display_gate(
        &win_state,
        active_vd,
        allow_lockscreen_vd,
        phone_mcp_core::safety::is_hard_denied_package,
        phone_mcp_core::safety::is_sensitive_activity,
    ) {
        GateDecision::Allow => Ok(win_state),
        GateDecision::Block { reason } => bail!("{reason}"),
    }
}

/// Probe primary Keyguard lock state (fail-closed `true` if `dumpsys window policy` is unavailable).
pub async fn probe_keyguard_locked() -> bool {
    let wpolicy = run_dumpsys(&["window", "policy"]).await.unwrap_or_default();
    parse_keyguard_showing(&wpolicy)
}

/// Lightweight probe for physical Display 0 `(screen_on, locked)` state (used by `/internal/vd/events`).
pub async fn probe_screen_and_lock_state() -> (bool, bool) {
    let (disp, wpolicy) = tokio::join!(
        run_dumpsys(&["display"]),
        run_dumpsys(&["window", "policy"]),
    );
    let (Ok(disp), Ok(wpolicy)) = (disp, wpolicy) else {
        return (false, true);
    };
    (
        parse_screen_on(&disp, &wpolicy),
        parse_keyguard_showing(&wpolicy),
    )
}

pub async fn probe_window_state() -> Result<DeviceWindowState> {
    probe_display_window_state(0).await
}

pub async fn probe_display_window_state(display_id: u32) -> Result<DeviceWindowState> {
    let (disp, wdisp, wpolicy, wwins, ce_unlocked) = tokio::join!(
        run_dumpsys(&["display"]),
        run_dumpsys(&["window", "displays"]),
        run_dumpsys(&["window", "policy"]),
        run_dumpsys(&["window", "windows"]),
        probe_ce_unlocked(),
    );

    let (disp, wdisp, wpolicy, wwins) = (disp?, wdisp?, wpolicy?, wwins?);
    let screen_on = parse_screen_on(&disp, &wpolicy);
    let locked = parse_keyguard_showing(&wpolicy);
    let (foreground_pkg, foreground_activity) = parse_foreground_for_display(&wdisp, display_id);
    let visible_windows: Vec<VisibleWindow> =
        checked_windows(&wdisp, &wpolicy, &wwins, display_id)?
            .into_iter()
            .filter(|w| w.display_id == display_id)
            .collect();
    let flag_secure = visible_windows
        .iter()
        .any(|w| w.is_on_screen && w.flag_secure);

    Ok(DeviceWindowState {
        display_id,
        screen_on,
        locked,
        ce_unlocked,
        foreground_pkg,
        foreground_activity,
        visible_windows,
        flag_secure,
    })
}

/// Lightweight probe for current foreground package on a specific display (for status reporting).
#[allow(dead_code)]
pub async fn probe_display_foreground_pkg(display_id: u32) -> Option<String> {
    let wdisp = run_dumpsys(&["window", "displays"])
        .await
        .unwrap_or_default();
    let (pkg, _) = parse_foreground_for_display(&wdisp, display_id);
    let trimmed = pkg.trim();
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed.to_string())
    }
}

/// Probe current foreground package for multiple displays with a single `dumpsys window displays` call.
pub async fn probe_foreground_pkgs_for_displays(
    display_ids: &[u32],
) -> std::collections::HashMap<u32, String> {
    let mut out = std::collections::HashMap::new();
    if display_ids.is_empty() {
        return out;
    }
    let wdisp = run_dumpsys(&["window", "displays"])
        .await
        .unwrap_or_default();
    for &did in display_ids {
        let (pkg, _) = parse_foreground_for_display(&wdisp, did);
        let trimmed = pkg.trim();
        if !trimmed.is_empty() {
            out.insert(did, trimmed.to_string());
        }
    }
    out
}

/// Verify post-first-unlock FBE Credential-Encrypted storage availability (`sys.user.0.ce_available == "true"`).
pub async fn probe_ce_unlocked() -> bool {
    let Ok(Ok(out)) = tokio::time::timeout(
        DUMPSYS_TIMEOUT,
        Command::new("/system/bin/getprop")
            .arg("sys.user.0.ce_available")
            .kill_on_drop(true)
            .output(),
    )
    .await
    else {
        return false;
    };
    out.status.success() && parse_ce_available(&String::from_utf8_lossy(&out.stdout))
}

pub fn parse_ce_available(getprop_out: &str) -> bool {
    getprop_out.trim() == "true"
}

async fn run_dumpsys(args: &[&str]) -> Result<String> {
    let out = tokio::time::timeout(
        DUMPSYS_TIMEOUT,
        Command::new("/system/bin/dumpsys")
            .args(args)
            .kill_on_drop(true)
            .output(),
    )
    .await
    .map_err(|_| anyhow::anyhow!("dumpsys {args:?} timed out"))??;
    let dump = String::from_utf8_lossy(&out.stdout);
    if !out.status.success()
        || dump.trim().is_empty()
        || dump.contains("DUMP TIMEOUT")
        || dump.contains("Permission Denial:")
    {
        bail!("BLOCKED_SENSITIVE_CONTEXT: dumpsys {args:?} failed");
    }
    Ok(dump.into_owned())
}

fn checked_windows(
    displays: &str,
    policy: &str,
    windows: &str,
    id: u32,
) -> Result<Vec<VisibleWindow>> {
    if keyguard_status(policy).is_none() {
        bail!("BLOCKED_SENSITIVE_CONTEXT: unknown keyguard state");
    }
    let parsed = parse_windows(windows)?;
    if parsed.is_empty() {
        bail!("BLOCKED_SENSITIVE_CONTEXT: unrecognized window dump");
    }
    validate_display(displays, &parsed, id)?;
    Ok(parsed)
}

fn validate_display(displays: &str, windows: &[VisibleWindow], id: u32) -> Result<()> {
    let header = Regex::new(r"Display:\s*mDisplayId=(\d+)\b").unwrap();
    let mut found = false;
    let mut empty = false;
    for line in displays.lines() {
        if let Some(caps) = header.captures(line) {
            if found {
                break;
            }
            found = caps[1].parse::<u32>().ok() == Some(id);
        } else if found && line.trim() == "mCurrentFocus=null" {
            empty = true;
        }
    }
    let (pkg, _) = parse_foreground_for_display(displays, id);
    let visible = windows.iter().any(|w| w.display_id == id && w.is_on_screen);
    // A freshly-created private VD can have explicit null focus and no app yet.
    let blank_vd = id != 0 && empty && pkg.is_empty() && !visible;
    if !found || (!blank_vd && (pkg.is_empty() || !windows.iter().any(|w| w.display_id == id))) {
        bail!("BLOCKED_SENSITIVE_CONTEXT: missing window evidence for display {id}");
    }
    Ok(())
}

/// Determine primary physical display 0 screen-ON state.
/// Prefers `dumpsys window policy` (`screenState=SCREEN_STATE_ON` / `SCREEN_STATE_OFF`),
/// which strictly tracks primary display 0 and is immune to a second `mScreenState=ON`
/// emitted by a `VIRTUAL_DISPLAY_FLAG_OWN_DISPLAY_GROUP` VirtualDisplay in `dumpsys display`.
/// Falls back to the FIRST `mScreenState=` (Display Power Controller 0) only if policy output lacks `screenState=`.
pub fn parse_screen_on(dumpsys_display: &str, dumpsys_policy: &str) -> bool {
    for line in dumpsys_policy.lines() {
        let l = line.trim();
        if let Some(val) = l.strip_prefix("screenState=") {
            return val.trim() == "SCREEN_STATE_ON";
        }
    }
    for line in dumpsys_display.lines() {
        let l = line.trim();
        if let Some(val) = l.strip_prefix("mScreenState=") {
            return val.trim() == "ON";
        }
    }
    false
}

fn keyguard_status(policy: &str) -> Option<bool> {
    policy.lines().find_map(|line| {
        let line = line.trim();
        line.strip_prefix("showing=")
            .or_else(|| line.strip_prefix("mShowingLockscreen="))?
            .trim()
            .parse()
            .ok()
    })
}

pub fn parse_keyguard_showing(dumpsys_policy: &str) -> bool {
    keyguard_status(dumpsys_policy).unwrap_or(true)
}

#[allow(dead_code)]
pub fn parse_foreground(dumpsys_window_displays: &str) -> (String, String) {
    parse_foreground_for_display(dumpsys_window_displays, 0)
}

/// Parse `(foreground_pkg, foreground_activity)` strictly within `Display: mDisplayId=<target_display_id>`.
/// Note: on Android 17, virtual displays often appear BEFORE display 0 in `dumpsys window displays`,
/// so explicit per-display scoping is mandatory even for display 0.
pub fn parse_foreground_for_display(
    dumpsys_window_displays: &str,
    target_display_id: u32,
) -> (String, String) {
    let re_disp = Regex::new(r"Display:\s*mDisplayId=(\d+)").unwrap();
    let re_focus = Regex::new(r"mCurrentFocus=Window\{[^\s]+\s+u\d+\s+([^\}]+)\}").unwrap();
    let re_app = Regex::new(r"mFocusedApp=ActivityRecord\{[^\s]+\s+u\d+\s+([^\s\}]+)").unwrap();

    let has_display_headers = dumpsys_window_displays.lines().any(|l| re_disp.is_match(l));

    if !has_display_headers && target_display_id != 0 {
        return (String::new(), String::new());
    }

    let mut cur_display: Option<u32> = if has_display_headers { None } else { Some(0) };
    let mut focus_str = String::new();
    let mut app_str = String::new();

    for line in dumpsys_window_displays.lines() {
        if let Some(caps) = re_disp.captures(line) {
            cur_display = caps[1].parse::<u32>().ok();
            continue;
        }
        if cur_display != Some(target_display_id) {
            continue;
        }
        if focus_str.is_empty()
            && let Some(caps) = re_focus.captures(line)
        {
            focus_str = caps[1].trim().to_string();
        }
        if app_str.is_empty()
            && let Some(caps) = re_app.captures(line)
        {
            app_str = caps[1].trim().to_string();
        }
    }

    let component = if focus_str.contains('/') {
        focus_str.clone()
    } else if !app_str.is_empty() {
        app_str.clone()
    } else {
        focus_str.clone()
    };

    let pkg = component.split('/').next().unwrap_or("").trim().to_string();

    (pkg, component)
}

pub fn parse_windows(dump: &str) -> Result<Vec<VisibleWindow>> {
    let header = Regex::new(r"^Window #\d+\s+Window\{[^\s]+\s+u\d+\s+([^\}]+)\}:").unwrap();
    let display = Regex::new(r"\bmDisplayId=(\d+)\b").unwrap();
    let package = Regex::new(r"\bpackage=([^\s\}]+)").unwrap();
    let flags = Regex::new(r"\bfl=\S+").unwrap();
    let visibility = Regex::new(r"\bisOnScreen=(true|false)\b").unwrap();

    let mut windows = Vec::new();
    let mut lines = dump.lines().peekable();
    while let Some(line) = lines.next() {
        let trimmed = line.trim_start();
        if !trimmed.starts_with("Window #") {
            continue;
        }
        let Some(caps) = header.captures(trimmed) else {
            bail!("BLOCKED_SENSITIVE_CONTEXT: unrecognized window header");
        };
        let title = caps[1].trim().to_owned();
        let mut pkg = title.split('/').next().unwrap_or("").to_owned();
        let mut display_id = None;
        let mut on_screen = None;
        let mut has_flags = false;
        let mut flag_secure = false;

        // Android 17 appends a sibling "Hiding System Alert Windows:" section on
        // lock. Its unnumbered window details must never fill or replace fields
        // in the last numbered window. Also accept flat, unindented dumps.
        let indent = line.len() - trimmed.len();
        while let Some(field) = lines.next_if(|line| {
            let text = line.trim_start();
            text.is_empty()
                || (!text.starts_with("Window #")
                    && !text.starts_with("Hiding System Alert Windows:")
                    && !text.starts_with('#')
                    && (indent == 0 || line.len() - text.len() > indent))
        }) {
            for caps in display.captures_iter(field) {
                if display_id.is_some() {
                    bail!("BLOCKED_SENSITIVE_CONTEXT: ambiguous window display");
                }
                display_id = Some(caps[1].parse::<u32>()?);
            }
            if let Some(caps) = package.captures(field) {
                pkg = caps[1].to_owned();
            }
            for caps in visibility.captures_iter(field) {
                if on_screen.is_some() {
                    bail!("BLOCKED_SENSITIVE_CONTEXT: ambiguous window visibility");
                }
                on_screen = Some(&caps[1] == "true");
            }
            has_flags |= flags.is_match(field);
            flag_secure |= line_has_flag_secure(field);
        }
        let (Some(display_id), Some(is_on_screen), true) = (display_id, on_screen, has_flags)
        else {
            bail!("BLOCKED_SENSITIVE_CONTEXT: incomplete window flags");
        };
        windows.push(VisibleWindow {
            display_id,
            title,
            package: pkg,
            is_on_screen,
            flag_secure,
        });
    }
    Ok(windows)
}

fn line_has_flag_secure(line: &str) -> bool {
    if let Some(idx) = line.find("fl=") {
        let rest = &line[idx + 3..];
        let fl_section = rest.split(['}', ')']).next().unwrap_or(rest);
        // Symbolic token "SECURE" (word boundary) or hex flag containing 0x2000
        for tok in fl_section.split_whitespace() {
            if tok == "SECURE" || tok == "FLAG_SECURE" {
                return true;
            }
            if let Some(hex) = tok.strip_prefix("0x")
                && let Ok(bits) = u64::from_str_radix(hex, 16)
                && (bits & 0x2000) != 0
            {
                return true;
            }
        }
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_real_android17_dumpsys_and_blocks_flag_secure() {
        let disp = "  mScreenState=ON\n  mWakefulness=Awake\n";
        let policy = "      showing=false\n      screenState=SCREEN_STATE_ON\n";
        let wdisp = "  mCurrentFocus=Window{2fce9fa u0 com.android.launcher3/com.android.launcher3.uioverrides.QuickstepLauncher}\n  mFocusedApp=ActivityRecord{28305472 u0 com.android.launcher3/.uioverrides.QuickstepLauncher t1621}\n";
        let wwins = r#"
  Window #0 Window{111 u0 com.android.launcher3/com.android.launcher3.uioverrides.QuickstepLauncher}:
    mDisplayId=0 mOwnerUid=10123 package=com.android.launcher3
    mAttrs={(0,0)(fillxfill) fl=LAYOUT_IN_SCREEN HARDWARE_ACCELERATED}
    isOnScreen=true
  Window #1 Window{222 u0 com.chinamworld.bocmbci/com.chinamworld.bocmbci.PayActivity}:
    mDisplayId=0 mOwnerUid=10250 package=com.chinamworld.bocmbci
    mAttrs={(0,0)(fillxfill) fl=LAYOUT_IN_SCREEN SECURE}
    isOnScreen=true
"#;
        let wins = parse_windows(wwins).unwrap();
        let state = DeviceWindowState {
            display_id: 0,
            screen_on: parse_screen_on(disp, policy),
            locked: parse_keyguard_showing(policy),
            ce_unlocked: true,
            foreground_pkg: parse_foreground(wdisp).0,
            foreground_activity: parse_foreground(wdisp).1,
            flag_secure: wins.iter().any(|w| w.is_on_screen && w.flag_secure),
            visible_windows: wins,
        };
        assert!(state.screen_on);
        assert!(!state.locked);
        assert_eq!(state.foreground_pkg, "com.android.launcher3");
        assert!(state.flag_secure);

        let dec = evaluate_gate(&state, |p| p == "com.chinamworld.bocmbci", |_| false);
        assert!(matches!(dec, GateDecision::Block { .. }));
    }

    #[test]
    fn allows_clean_unlocked_launcher() {
        let state = DeviceWindowState {
            display_id: 0,
            screen_on: true,
            locked: false,
            ce_unlocked: true,
            foreground_pkg: "com.android.launcher3".into(),
            foreground_activity: "com.android.launcher3/.uioverrides.QuickstepLauncher".into(),
            visible_windows: vec![VisibleWindow {
                display_id: 0,
                title: "com.android.launcher3/.uioverrides.QuickstepLauncher".into(),
                package: "com.android.launcher3".into(),
                is_on_screen: true,
                flag_secure: false,
            }],
            flag_secure: false,
        };
        assert_eq!(
            evaluate_gate(&state, |_| false, |_| false),
            GateDecision::Allow
        );
    }

    #[test]
    fn multi_display_parses_vd_before_display0_and_scopes_windows() {
        let wdisp = r#"
  Display: mDisplayId=3 (organized)
    mCurrentFocus=Window{780492f u0 com.android.settings/com.android.settings.Settings}
    mFocusedApp=null
  Display: mDisplayId=0 (organized)
    mCurrentFocus=Window{2fce9fa u0 com.android.launcher3/com.android.launcher3.uioverrides.QuickstepLauncher}
    mFocusedApp=ActivityRecord{28305472 u0 com.android.launcher3/.uioverrides.QuickstepLauncher t1621}
"#;
        assert_eq!(
            parse_foreground_for_display(wdisp, 3),
            (
                "com.android.settings".to_string(),
                "com.android.settings/com.android.settings.Settings".to_string()
            )
        );
        assert_eq!(
            parse_foreground_for_display(wdisp, 0),
            (
                "com.android.launcher3".to_string(),
                "com.android.launcher3/com.android.launcher3.uioverrides.QuickstepLauncher"
                    .to_string()
            )
        );

        let wwins = r#"
  Window #0 Window{111 u0 com.chinamworld.bocmbci/com.chinamworld.bocmbci.MainActivity}:
    mDisplayId=0 taskId=10 mSession=Session{1}
    mOwnerUid=10250 package=com.chinamworld.bocmbci
    mAttrs={(0,0)(fillxfill) fl=LAYOUT_IN_SCREEN SECURE}
    isOnScreen=true
  Window #1 Window{222 u0 com.android.settings/com.android.settings.Settings}:
    mDisplayId=3 taskId=11 mSession=Session{2}
    mOwnerUid=1000 package=com.android.settings
    mAttrs={(0,0)(fillxfill) fl=LAYOUT_IN_SCREEN}
    isOnScreen=true
"#;
        let all_wins = parse_windows(wwins).unwrap();
        assert_eq!(all_wins.len(), 2);
        assert_eq!(all_wins[0].display_id, 0);
        assert_eq!(all_wins[1].display_id, 3);

        // Locked + allow_lockscreen_vd=false MUST return LOCKSCREEN_VD_DISABLED with user guidance
        let vd3_wins: Vec<VisibleWindow> = all_wins
            .iter()
            .filter(|w| w.display_id == 3)
            .cloned()
            .collect();
        let vd3_state = DeviceWindowState {
            display_id: 3,
            screen_on: false,
            locked: true,
            ce_unlocked: true,
            foreground_pkg: "com.android.settings".into(),
            foreground_activity: "com.android.settings/com.android.settings.Settings".into(),
            flag_secure: vd3_wins.iter().any(|w| w.is_on_screen && w.flag_secure),
            visible_windows: vd3_wins,
        };
        let locked_default = evaluate_display_gate(
            &vd3_state,
            Some(3),
            false,
            |p| p == "com.chinamworld.bocmbci",
            |_| false,
        );
        assert!(
            matches!(locked_default, GateDecision::Block { reason } if reason.contains("LOCKSCREEN_VD_DISABLED") && reason.contains("棱镜") && reason.contains("允许锁屏后台副屏"))
        );

        // Unlocked + allow_lockscreen_vd=false -> Allow
        let mut vd3_unlocked = vd3_state.clone();
        vd3_unlocked.locked = false;
        assert_eq!(
            evaluate_display_gate(
                &vd3_unlocked,
                Some(3),
                false,
                |p| p == "com.chinamworld.bocmbci",
                |_| false,
            ),
            GateDecision::Allow
        );

        // Locked + allow_lockscreen_vd=true + CE unlocked -> Allow
        assert_eq!(
            evaluate_display_gate(
                &vd3_state,
                Some(3),
                true,
                |p| p == "com.chinamworld.bocmbci",
                |_| false
            ),
            GateDecision::Allow
        );

        // Wrong display ID rejected with INVALID_DISPLAY_ID
        let bad_id = evaluate_display_gate(&vd3_state, Some(4), true, |_| false, |_| false);
        assert!(
            matches!(bad_id, GateDecision::Block { reason } if reason.contains("INVALID_DISPLAY_ID"))
        );

        // Pre-first-unlock (ce_unlocked=false) rejected even when allow_lockscreen_vd=true
        let mut pre_unlock = vd3_state.clone();
        pre_unlock.ce_unlocked = false;
        let pre_dec = evaluate_display_gate(&pre_unlock, Some(3), true, |_| false, |_| false);
        assert!(
            matches!(pre_dec, GateDecision::Block { reason } if reason.contains("pre-first-unlock"))
        );

        // Bank app or FLAG_SECURE on VD 3 still hard-blocked even when allow_lockscreen_vd=true!
        let vd3_bank = DeviceWindowState {
            display_id: 3,
            screen_on: false,
            locked: true,
            ce_unlocked: true,
            foreground_pkg: "com.chinamworld.bocmbci".into(),
            foreground_activity: "com.chinamworld.bocmbci/.MainActivity".into(),
            visible_windows: vec![VisibleWindow {
                display_id: 3,
                title: "com.chinamworld.bocmbci/.MainActivity".into(),
                package: "com.chinamworld.bocmbci".into(),
                is_on_screen: true,
                flag_secure: true,
            }],
            flag_secure: true,
        };
        let bank_dec = evaluate_display_gate(
            &vd3_bank,
            Some(3),
            true,
            |p| p == "com.chinamworld.bocmbci",
            |_| false,
        );
        assert!(
            matches!(bank_dec, GateDecision::Block { reason } if reason.contains("BLOCKED_SENSITIVE_CONTEXT"))
        );
    }

    #[test]
    fn foreground_anti_steal_guard_blocks_only_when_main_display_active_and_unlocked() {
        let main_qq_active = DeviceWindowState {
            display_id: 0,
            screen_on: true,
            locked: false,
            ce_unlocked: true,
            foreground_pkg: "com.tencent.mobileqq".into(),
            foreground_activity: "com.tencent.mobileqq/.activity.SplashActivity".into(),
            visible_windows: vec![VisibleWindow {
                display_id: 0,
                title: "com.tencent.mobileqq/.activity.SplashActivity".into(),
                package: "com.tencent.mobileqq".into(),
                is_on_screen: true,
                flag_secure: false,
            }],
            flag_secure: false,
        };
        let err = check_main_display_foreground_conflict(&main_qq_active, "com.tencent.mobileqq")
            .unwrap_err()
            .to_string();
        assert!(err.contains("FOREGROUND_CONFLICT"));

        // Different package on main display is fine
        assert!(check_main_display_foreground_conflict(&main_qq_active, "tv.danmaku.bili").is_ok());

        // Main display locked -> allowed (user not actively viewing display 0)
        let mut main_locked = main_qq_active.clone();
        main_locked.locked = true;
        assert!(
            check_main_display_foreground_conflict(&main_locked, "com.tencent.mobileqq").is_ok()
        );

        // Main display screen OFF -> allowed
        let mut main_off = main_qq_active;
        main_off.screen_on = false;
        assert!(check_main_display_foreground_conflict(&main_off, "com.tencent.mobileqq").is_ok());
    }

    #[test]
    fn cross_vd_app_collision_guard_blocks_duplicate_pkg_on_other_vd() {
        let wdisp = r#"
  Display: mDisplayId=3 (organized)
    mCurrentFocus=Window{a1 u0 com.tencent.mobileqq/com.tencent.mobileqq.activity.SplashActivity}
  Display: mDisplayId=4 (organized)
    mCurrentFocus=Window{b2 u0 com.android.settings/com.android.settings.Settings}
  Display: mDisplayId=0 (organized)
    mCurrentFocus=Window{c3 u0 com.android.launcher3/com.android.launcher3.uioverrides.QuickstepLauncher}
"#;
        let wins = vec![
            VisibleWindow {
                display_id: 3,
                title: "com.tencent.mobileqq/.activity.SplashActivity".into(),
                package: "com.tencent.mobileqq".into(),
                is_on_screen: true,
                flag_secure: false,
            },
            VisibleWindow {
                display_id: 4,
                title: "com.android.settings/.Settings".into(),
                package: "com.android.settings".into(),
                is_on_screen: true,
                flag_secure: false,
            },
        ];

        // Launching QQ on VD 4 while QQ is active on VD 3 -> VD_APP_CONFLICT!
        let err = check_cross_vd_app_conflict(wdisp, &wins, "com.tencent.mobileqq", 4, &[3])
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("VD_APP_CONFLICT") && err.contains("3"),
            "got: {err}"
        );

        // Launching QQ on VD 3 itself (same VD) -> allowed
        assert!(check_cross_vd_app_conflict(wdisp, &wins, "com.tencent.mobileqq", 3, &[4]).is_ok());

        // Launching Bilibili on VD 4 -> allowed
        assert!(check_cross_vd_app_conflict(wdisp, &wins, "tv.danmaku.bili", 4, &[3]).is_ok());
    }

    #[test]
    fn parse_screen_on_ignores_virtual_display_when_display0_is_off() {
        // OWN_DISPLAY_GROUP emits a second Display Power Controller with mScreenState=ON for the VD
        // even while physical display 0 is OFF.
        let disp_d0_off_vd_on = "\
Display Power Controller:
  mDisplayId=0
  mScreenState=OFF
Display Power Controller:
  mDisplayId=3
  mScreenState=ON
";
        let policy_off =
            "    KeyguardServiceDelegate\n      showing=true\n      screenState=SCREEN_STATE_OFF\n";
        let policy_on =
            "    KeyguardServiceDelegate\n      showing=false\n      screenState=SCREEN_STATE_ON\n";

        // Primary policy wins cleanly
        assert!(!parse_screen_on(disp_d0_off_vd_on, policy_off));
        assert!(parse_screen_on(disp_d0_off_vd_on, policy_on));
        // Even if policy lacks screenState=, fallback reads first Display Power Controller (display 0 = OFF)
        assert!(!parse_screen_on(disp_d0_off_vd_on, ""));
    }

    #[test]
    fn detects_hex_flag_secure_and_ce_available() {
        assert!(line_has_flag_secure("mAttrs={fl=0x01812100 pfl=0x10}"));
        assert!(!line_has_flag_secure("mAttrs={fl=0x01810100 pfl=0x10}"));
        assert!(parse_ce_available("true\n"));
        assert!(!parse_ce_available("false\n"));
        assert!(!parse_ce_available(""));
    }
}

#[cfg(test)]
mod probe_tests {
    use super::*;

    #[test]
    fn unknown_probe_data_is_not_an_empty_vd() {
        let windows = "Window #1 Window{123 u0 pkg/.Main}:\nmDisplayId=0\nfl=0x0\nisOnScreen=true";
        let displays = "Display: mDisplayId=4\nmCurrentFocus=null";
        assert!(checked_windows(displays, "showing=false", windows, 4).is_ok());
        assert!(checked_windows(displays, "showing=false", windows, 5).is_err());
        assert!(checked_windows(displays, "showing=?", windows, 4).is_err());
        assert!(checked_windows(displays, "showing=false", "truncated", 4).is_err());
        assert!(
            checked_windows(displays, "showing=false", &windows.replace("fl=", ""), 4).is_err()
        );
    }

    #[test]
    fn locked_android17_summary_is_not_part_of_the_last_window() {
        let displays = "Display: mDisplayId=7\nmCurrentFocus=Window{abc u0 pkg/.Calc}";
        let windows = r#"
  Window #9 Window{abc u0 pkg/.Calc}:
    mDisplayId=7 mSession=Session{123}
    mOwnerUid=10123 package=pkg
    mAttrs={(0,0)(fillxfill) fl=HARDWARE_ACCELERATED}
    isOnScreen=true

  Hiding System Alert Windows:
  #0 Window{def u0 Keyguard}
    mDisplayId=0 mSession=Session{456}
    mOwnerUid=1000 package=com.android.systemui
    mAttrs={(0,0)(fillxfill) fl=SECURE}
    isOnScreen=true
"#;
        let probe = |dump: &str| checked_windows(displays, "showing=true", dump, 7);
        let parsed = probe(windows).unwrap();
        assert_eq!(parsed.len(), 1);
        assert_eq!(parsed[0].display_id, 7);
        assert_eq!(parsed[0].package, "pkg");
        assert!(parsed[0].is_on_screen && !parsed[0].flag_secure);
        let secure = windows.replace("HARDWARE_ACCELERATED", "SECURE");
        assert!(probe(&secure).unwrap()[0].flag_secure);
        for missing in ["fl=HARDWARE_ACCELERATED", "mDisplayId=7", "isOnScreen=true"] {
            assert!(probe(&windows.replacen(missing, "", 1)).is_err());
        }
        assert!(probe(&windows.replace("mSession=Session{123}", "mDisplayId=0")).is_err());
        assert!(probe(&windows.replace("Window #9", "Window #?")).is_err());
    }

    #[tokio::test]
    #[ignore = "requires adb shell on Android, reads window metadata only"]
    async fn android_window_probe() {
        let state = probe_display_window_state(0).await.unwrap();
        assert!(!state.visible_windows.is_empty());
        if state.locked || !state.screen_on {
            assert!(matches!(
                evaluate_display_gate(&state, None, false, |_| false, |_| false),
                GateDecision::Block { .. }
            ));
        }
        assert!(probe_display_window_state(u32::MAX).await.is_err());
    }
}
