use std::time::Duration;

use anyhow::Result;
use regex::Regex;
use serde::Serialize;
use tokio::process::Command;

const DUMPSYS_TIMEOUT: Duration = Duration::from_secs(3);

#[derive(Debug, Clone, Serialize)]
pub struct DeviceWindowState {
    pub screen_on: bool,
    pub locked: bool,
    pub foreground_pkg: String,
    pub foreground_activity: String,
    pub visible_windows: Vec<VisibleWindow>,
    pub flag_secure: bool,
}

#[derive(Debug, Clone, Serialize)]
pub struct VisibleWindow {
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

/// Evaluate Layer 1 + Layer 2 safety barrier over parsed window state.
/// `is_sensitive_pkg` and `is_sensitive_component` delegate directly to `phone_mcp_core::safety`.
pub fn evaluate_gate<FP, FC>(
    state: &DeviceWindowState,
    is_sensitive_pkg: FP,
    is_sensitive_component: FC,
) -> GateDecision
where
    FP: Fn(&str) -> bool,
    FC: Fn(&str) -> bool,
{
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
    if state.flag_secure {
        return GateDecision::Block {
            reason: "BLOCKED_SENSITIVE_CONTEXT: FLAG_SECURE window is on screen".into(),
        };
    }
    if is_sensitive_pkg(&state.foreground_pkg) {
        return GateDecision::Block {
            reason: format!(
                "BLOCKED_SENSITIVE_CONTEXT: foreground package '{}' is deny-listed",
                state.foreground_pkg
            ),
        };
    }
    if is_sensitive_component(&state.foreground_activity) {
        return GateDecision::Block {
            reason: format!(
                "BLOCKED_SENSITIVE_CONTEXT: foreground activity '{}' matches sensitive guard",
                state.foreground_activity
            ),
        };
    }
    for win in &state.visible_windows {
        if !win.is_on_screen {
            continue;
        }
        if win.flag_secure {
            return GateDecision::Block {
                reason: format!(
                    "BLOCKED_SENSITIVE_CONTEXT: on-screen window '{}' has FLAG_SECURE",
                    win.title
                ),
            };
        }
        if is_sensitive_pkg(&win.package) || is_sensitive_component(&win.title) {
            return GateDecision::Block {
                reason: format!(
                    "BLOCKED_SENSITIVE_CONTEXT: on-screen window '{}' ({}) is sensitive",
                    win.title, win.package
                ),
            };
        }
    }
    GateDecision::Allow
}

pub async fn probe_window_state() -> Result<DeviceWindowState> {
    let (disp, wdisp, wpolicy, wwins) = tokio::join!(
        run_dumpsys(&["display"]),
        run_dumpsys(&["window", "displays"]),
        run_dumpsys(&["window", "policy"]),
        run_dumpsys(&["window", "windows"]),
    );

    let screen_on = parse_screen_on(&disp, &wpolicy);
    let locked = parse_keyguard_showing(&wpolicy);
    let (foreground_pkg, foreground_activity) = parse_foreground(&wdisp);
    let visible_windows = parse_windows(&wwins);
    let flag_secure = visible_windows.iter().any(|w| w.is_on_screen && w.flag_secure);

    Ok(DeviceWindowState {
        screen_on,
        locked,
        foreground_pkg,
        foreground_activity,
        visible_windows,
        flag_secure,
    })
}

async fn run_dumpsys(args: &[&str]) -> String {
    let Ok(Ok(out)) = tokio::time::timeout(
        DUMPSYS_TIMEOUT,
        Command::new("/system/bin/dumpsys").args(args).output(),
    )
    .await
    else {
        return String::new();
    };
    String::from_utf8_lossy(&out.stdout).into_owned()
}

pub fn parse_screen_on(dumpsys_display: &str, dumpsys_policy: &str) -> bool {
    let mut saw_display_state = false;
    let mut display_on = false;
    for line in dumpsys_display.lines() {
        let l = line.trim();
        if let Some(val) = l.strip_prefix("mScreenState=") {
            saw_display_state = true;
            if val.trim() == "ON" {
                display_on = true;
            }
        }
    }
    if saw_display_state {
        return display_on;
    }
    for line in dumpsys_policy.lines() {
        let l = line.trim();
        if let Some(val) = l.strip_prefix("screenState=") {
            return val.trim() == "SCREEN_STATE_ON";
        }
    }
    false
}

pub fn parse_keyguard_showing(dumpsys_policy: &str) -> bool {
    for line in dumpsys_policy.lines() {
        let l = line.trim();
        if let Some(val) = l.strip_prefix("showing=") {
            return val.trim() == "true";
        }
        if let Some(val) = l.strip_prefix("mShowingLockscreen=") {
            return val.trim() == "true";
        }
    }
    // Fail-closed if dumpsys policy could not be read
    true
}

pub fn parse_foreground(dumpsys_window_displays: &str) -> (String, String) {
    let re_focus = Regex::new(r"mCurrentFocus=Window\{[^\s]+\s+u\d+\s+([^\}]+)\}").unwrap();
    let re_app = Regex::new(r"mFocusedApp=ActivityRecord\{[^\s]+\s+u\d+\s+([^\s\}]+)").unwrap();

    let mut focus_str = String::new();
    let mut app_str = String::new();

    for line in dumpsys_window_displays.lines() {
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

    let pkg = component
        .split('/')
        .next()
        .unwrap_or("")
        .trim()
        .to_string();

    (pkg, component)
}

pub fn parse_windows(dumpsys_window_windows: &str) -> Vec<VisibleWindow> {
    let re_hdr = Regex::new(r"Window #\d+\s+Window\{[^\s]+\s+u\d+\s+([^\}]+)\}:").unwrap();
    let re_pkg = Regex::new(r"package=([^\s\}]+)").unwrap();

    let mut out = Vec::new();
    let mut cur: Option<VisibleWindow> = None;

    for line in dumpsys_window_windows.lines() {
        if let Some(caps) = re_hdr.captures(line) {
            if let Some(w) = cur.take() {
                out.push(w);
            }
            let title = caps[1].trim().to_string();
            let pkg_guess = title.split('/').next().unwrap_or("").to_string();
            cur = Some(VisibleWindow {
                title,
                package: pkg_guess,
                is_on_screen: false,
                flag_secure: false,
            });
            continue;
        }
        if let Some(ref mut w) = cur {
            if let Some(caps) = re_pkg.captures(line) {
                w.package = caps[1].trim().to_string();
            }
            if line.contains("isOnScreen=true") {
                w.is_on_screen = true;
            }
            if line_has_flag_secure(line) {
                w.flag_secure = true;
            }
        }
    }
    if let Some(w) = cur {
        out.push(w);
    }
    out
}

fn line_has_flag_secure(line: &str) -> bool {
    if let Some(idx) = line.find("fl=") {
        let rest = &line[idx + 3..];
        let fl_section = rest
            .split(|c| c == '}' || c == ')')
            .next()
            .unwrap_or(rest);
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
    mOwnerUid=10123 package=com.android.launcher3
    mAttrs={(0,0)(fillxfill) fl=LAYOUT_IN_SCREEN HARDWARE_ACCELERATED}
    isOnScreen=true
  Window #1 Window{222 u0 com.chinamworld.bocmbci/com.chinamworld.bocmbci.PayActivity}:
    mOwnerUid=10250 package=com.chinamworld.bocmbci
    mAttrs={(0,0)(fillxfill) fl=LAYOUT_IN_SCREEN SECURE}
    isOnScreen=true
"#;
        let state = DeviceWindowState {
            screen_on: parse_screen_on(disp, policy),
            locked: parse_keyguard_showing(policy),
            foreground_pkg: parse_foreground(wdisp).0,
            foreground_activity: parse_foreground(wdisp).1,
            visible_windows: parse_windows(wwins),
            flag_secure: parse_windows(wwins).iter().any(|w| w.is_on_screen && w.flag_secure),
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
            screen_on: true,
            locked: false,
            foreground_pkg: "com.android.launcher3".into(),
            foreground_activity: "com.android.launcher3/.uioverrides.QuickstepLauncher".into(),
            visible_windows: vec![VisibleWindow {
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
    fn detects_hex_flag_secure() {
        assert!(line_has_flag_secure("mAttrs={fl=0x01812100 pfl=0x10}"));
        assert!(!line_has_flag_secure("mAttrs={fl=0x01810100 pfl=0x10}"));
    }
}
