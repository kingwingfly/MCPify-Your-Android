use std::collections::HashSet;
use std::sync::OnceLock;
use std::time::{Duration, Instant};

use anyhow::{Result, bail};
use phone_mcp_core::pqc::random_bytes;
use phone_mcp_core::safety;
use phone_mcp_core::types::{
    McpReadScrollFeedResponse, ScrollDirection, ScrollFeedItem, UiElement,
};
use regex::Regex;

use crate::gate::{self, DeviceWindowState, GateDecision};
use crate::screen_tree::{CachedSnapshot, PruneOptions};
use crate::state::DaemonState;

const SCROLL_MAX_PAGES_HARD: u32 = 8;
const SCROLL_BUDGET: Duration = Duration::from_secs(25);

/// Messaging / commerce apps with a separate rule for unidentified taps.
pub const SENSITIVE_RAW_TAP_PACKAGES: &[&str] = &[
    // The offline AVD probe alternates between a canvas and real controls.
    #[cfg(all(test, target_arch = "x86_64", target_env = "musl"))]
    "io.local.prismchatprobe",
    "com.tencent.mm",
    "com.tencent.mobileqq",
    "com.taobao.taobao",
    "com.taobao.idlefish",
    "com.jingdong.app.mall",
    "com.sankuai.meituan",
    "com.xunmeng.pinduoduo",
];

/// Messaging / social / commerce packages where outbound send/post/comment button taps require Elicitation.
pub const OUTBOUND_TAP_PACKAGES: &[&str] = &[
    "com.tencent.mm",
    "com.tencent.mobileqq",
    "com.alibaba.android.rimet",
    "com.ss.android.lark",
    "org.telegram.messenger",
    "com.android.mms",
    "com.google.android.apps.messaging",
    "com.sina.weibo",
    "com.xingin.xhs",
    "com.ss.android.ugc.aweme",
    "tv.danmaku.bili",
    "com.taobao.taobao",
    "com.taobao.idlefish",
    "com.jingdong.app.mall",
    "com.sankuai.meituan",
    "com.xunmeng.pinduoduo",
];

/// Only these messaging packages are eligible for one-off notification approval.
pub(crate) const CHAT_PACKAGES: &[&str] = &[
    "com.tencent.mm",
    "com.tencent.mobileqq",
    "com.alibaba.android.rimet",
    "com.ss.android.lark",
    "org.telegram.messenger",
    "com.android.mms",
    "com.google.android.apps.messaging",
];
const COMMERCE_PACKAGES: &[&str] = &[
    "com.taobao.taobao",
    "com.taobao.idlefish",
    "com.jingdong.app.mall",
    "com.sankuai.meituan",
    "com.xunmeng.pinduoduo",
];

fn high_risk_tap_regex() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(
            r"(?i)(支付|付款|确认支付|转账|下单|购买|删除|清空|卸载|授权|允许|Pay|Transfer|Delete|Uninstall|Buy|Allow|Grant)",
        )
        .expect("valid high-risk tap regex")
    })
}

fn outbound_send_regex() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"(?i)(发送|Send|发布|发表|回复|评论|Post|Publish|Reply)")
            .expect("valid outbound send/post regex")
    })
}

pub struct TapRisk {
    pub outbound: bool,
    pub reason: String,
    // Only a match from the fixed keyword list may reach the Manager.
    pub keyword: Option<String>,
}

/// Returns the risk if a `tap` requires mandatory L2 MCP Elicitation before execution:
/// - Trigger 1 (ANY app): money / destructive / privilege keywords (`high_risk_tap_regex`).
/// - Trigger 2 (outbound apps): send/post/comment keywords (`outbound_send_regex`) inside
///   `OUTBOUND_TAP_PACKAGES`, OR blind raw `(x, y)` tap without `eid` inside `SENSITIVE_RAW_TAP_PACKAGES`.
pub fn tap_requires_elicitation(
    target_elem: Option<&UiElement>,
    foreground_pkg: &str,
) -> Option<TapRisk> {
    let Some(el) = target_elem else {
        return SENSITIVE_RAW_TAP_PACKAGES
            .contains(&foreground_pkg)
            .then(|| TapRisk {
                outbound: false,
                reason: format!("raw coordinate tap inside sensitive app '{foreground_pkg}'"),
                keyword: None,
            });
    };
    for (kind, re) in [
        ("high-risk", high_risk_tap_regex()),
        ("outbound", outbound_send_regex()),
    ] {
        if kind == "outbound" && !OUTBOUND_TAP_PACKAGES.contains(&foreground_pkg) {
            continue;
        }
        for (field, val) in [
            ("text", el.text.as_deref()),
            ("desc", el.desc.as_deref()),
            ("res_id", el.res_id.as_deref()),
        ] {
            if let Some(s) = val
                && let Some(m) = re.find(s)
            {
                return Some(TapRisk {
                    outbound: kind == "outbound"
                        || (OUTBOUND_TAP_PACKAGES.contains(&foreground_pkg)
                            && [el.text.as_deref(), el.desc.as_deref(), el.res_id.as_deref()]
                                .into_iter()
                                .flatten()
                                .any(|v| outbound_send_regex().is_match(v))),
                    reason: format!(
                        "target element eid={} {field}='{}' matches {kind} keyword '{}'",
                        el.eid,
                        s.chars().take(48).collect::<String>(),
                        m.as_str()
                    ),
                    keyword: Some(m.as_str().to_owned()),
                });
            }
        }
    }
    None
}

/// Returns `Some(reason)` if `input_text` requires mandatory L2 MCP Elicitation before execution:
/// ONLY when `submit == true` inside a messaging or commerce app.
/// Typing/searching with `submit == false`, or searching in non-outbound apps (Settings, Bilibili, Browser), is L1.
pub fn input_text_requires_elicitation(submit: bool, foreground_pkg: &str) -> Option<String> {
    if submit
        && (CHAT_PACKAGES.contains(&foreground_pkg) || COMMERCE_PACKAGES.contains(&foreground_pkg))
    {
        Some(format!(
            "input_text with submit=true inside outbound messaging/commerce app '{foreground_pkg}'"
        ))
    } else {
        None
    }
}

/// Pure check enforcing `KillSwitch.act_paused` + Layer 2 per-display window gate + optional `expected_package`.
pub fn check_act_gate_with_state_for_display(
    act_paused: bool,
    win_state: &DeviceWindowState,
    active_vd: Option<u32>,
    allow_lockscreen_vd: bool,
    expected_package: Option<&str>,
) -> Result<()> {
    if act_paused {
        bail!("ACT_PAUSED_BY_USER: actuation is paused via kill-switch");
    }

    if let GateDecision::Block { reason } = gate::evaluate_display_gate(
        win_state,
        active_vd,
        allow_lockscreen_vd,
        safety::is_hard_denied_package,
        safety::is_sensitive_activity,
    ) {
        bail!("{reason}");
    }

    if let Some(exp) = expected_package.map(str::trim).filter(|s| !s.is_empty())
        && win_state.foreground_pkg != exp
    {
        bail!(
            "TOCTOU_PACKAGE_MISMATCH: expected foreground '{}' on display {}, actual '{}'",
            exp,
            win_state.display_id,
            win_state.foreground_pkg
        );
    }
    Ok(())
}

#[cfg(test)]
pub fn check_act_gate_with_state(
    act_paused: bool,
    win_state: &DeviceWindowState,
    expected_package: Option<&str>,
) -> Result<()> {
    check_act_gate_with_state_for_display(act_paused, win_state, None, false, expected_package)
}

/// The app and coordinate space must survive both a window probe and any
/// delay between actions. Timestamps and cached artwork may change freely.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct VdTarget {
    owner: Option<String>,
    created_seq: u64,
    worker_gen: u64,
    app_epoch: u64,
    input_revision: u64,
    layout_id: Option<String>,
    pub(crate) app_exited: bool,
    pub(crate) width: u32,
    pub(crate) height: u32,
    pub(crate) dpi: u32,
}

impl From<&crate::state::ManagedVdEntry> for VdTarget {
    fn from(vd: &crate::state::ManagedVdEntry) -> Self {
        Self {
            owner: vd.owner.clone(),
            created_seq: vd.created_seq,
            worker_gen: vd.worker_gen,
            app_epoch: vd.app_epoch,
            input_revision: vd.input.revision,
            layout_id: vd.input.layout_id.clone(),
            app_exited: vd.app_exited,
            width: vd.width,
            height: vd.height,
            dpi: vd.dpi,
        }
    }
}

pub(crate) fn vd_target(state: &DaemonState, id: u32) -> Result<VdTarget> {
    let Some(target) = state.input_view(id, |vd| VdTarget::from(vd))? else {
        if state.is_identity_scoped() && state.recent_vd_tombstone(id).is_none() {
            bail!("INVALID_DISPLAY_ID: select a virtual display owned by this agent");
        }
        bail!("{}", state.format_inactive_vd_error(id));
    };
    Ok(target)
}

impl VdTarget {
    pub(crate) fn dimensions(&self) -> (u32, u32) {
        (self.width, self.height)
    }

    pub(crate) fn validate_layout(&self, supplied: Option<&str>) -> Result<()> {
        if self.layout_id.as_deref() != supplied {
            bail!(
                "LAYOUT_CHANGED: read get_screen_image again and use its layout_id with fresh coordinates"
            );
        }
        Ok(())
    }
}

/// Record before waiting for approval. Human input and display changes retire
/// this intent even if the human releases control again before the reply.
#[derive(Clone)]
pub(crate) struct InputIntent {
    id: u32,
    before: Option<VdTarget>,
    writes: u64,
}

impl InputIntent {
    pub(crate) fn target(&self) -> Option<&VdTarget> {
        self.before.as_ref()
    }

    pub(crate) fn observe(state: &DaemonState, id: u32) -> Result<Self> {
        let before = (id > 0).then(|| vd_target(state, id)).transpose()?;
        let writes = *Self::try_turn(state, id)?;
        Ok(Self { id, before, writes })
    }

    fn try_turn(state: &DaemonState, id: u32) -> Result<tokio::sync::OwnedMutexGuard<u64>> {
        let turn = if id == 0 {
            state.primary_turn.clone()
        } else {
            let (turn, refresh) = state
                .input_view(id, |vd| (vd.input.turn.clone(), vd.input.needs_observation))?
                .ok_or_else(|| anyhow::anyhow!("DISPLAY_CHANGED"))?;
            if refresh {
                bail!(
                    "SCREEN_REFRESH_REQUIRED: read the returned display with get_screen_tree or get_screen_image"
                );
            }
            turn
        };
        turn.try_lock_owned().map_err(|_| {
            anyhow::anyhow!(
                "INPUT_BUSY: another input is in progress. Refresh the screen before continuing"
            )
        })
    }

    pub(crate) fn coordinates(&self, supplied: Option<&str>) -> Result<()> {
        if let Some(target) = &self.before {
            target.validate_layout(supplied)?;
        } else if supplied.is_some() {
            bail!("LAYOUT_CHANGED");
        }
        Ok(())
    }

    pub(crate) fn check_held(&self, state: &DaemonState) -> Result<()> {
        if state.kill_switch().act_paused {
            bail!("ACT_PAUSED_BY_USER");
        }
        if let Some(before) = &self.before
            && vd_target(state, self.id)? != *before
        {
            bail!("DISPLAY_CHANGED");
        }
        Ok(())
    }

    fn checked_turn(&self, state: &DaemonState) -> Result<tokio::sync::OwnedMutexGuard<u64>> {
        let turn = Self::try_turn(state, self.id)?;
        self.check_held(state)?;
        if *turn != self.writes {
            bail!("DISPLAY_CHANGED: input not sent. Read the current screen before continuing");
        }
        Ok(turn)
    }

    pub(crate) fn verify(&self, state: &DaemonState) -> Result<()> {
        self.checked_turn(state).map(drop)
    }

    /// No queued agent writes. Hold only across dispatch, never over an
    /// approval dialog, a UI settle delay or a feedback capture.
    pub(crate) fn commit(
        &mut self,
        state: &DaemonState,
    ) -> Result<tokio::sync::OwnedMutexGuard<u64>> {
        let mut turn = self.checked_turn(state)?;
        self.writes = self.writes.wrapping_add(1);
        *turn = self.writes;
        Ok(turn)
    }
}

/// Live pre-flight barrier before any actuation step on `display_id`.
pub async fn preflight_act_on_display(
    state: &DaemonState,
    display_id: u32,
    expected_package: Option<&str>,
) -> Result<DeviceWindowState> {
    let probe = async {
        #[cfg(test)]
        if let Some(window) = state
            .test_window_states
            .lock()
            .as_ref()
            .and_then(|windows| windows.get(&display_id).cloned())
        {
            return Ok(window);
        }
        gate::probe_display_window_state(display_id).await
    };
    preflight_with_probe(state, display_id, expected_package, probe).await
}

async fn preflight_with_probe(
    state: &DaemonState,
    display_id: u32,
    expected_package: Option<&str>,
    probe: impl Future<Output = Result<DeviceWindowState>>,
) -> Result<DeviceWindowState> {
    let ks = state.kill_switch();
    if ks.act_paused {
        bail!("ACT_PAUSED_BY_USER: actuation is paused via kill-switch");
    }
    if display_id == 0 {
        bail!("INVALID_DISPLAY_ID: select a virtual display owned by this agent");
    }
    let before = vd_target(state, display_id)?;
    state.touch_vd(display_id);
    let win_state = probe.await?;
    // Reject a recycled display before any window-specific diagnostic can
    // disclose a different owner's foreground package or activity.
    if win_state.display_id != display_id || vd_target(state, display_id)? != before {
        bail!("DISPLAY_CHANGED");
    }
    state.check_window_apps(&win_state)?;
    let ks_now = state.kill_switch();
    let effective_lockscreen = state.effective_vd_allow_lockscreen(display_id);
    check_act_gate_with_state_for_display(
        ks_now.act_paused,
        &win_state,
        Some(display_id),
        effective_lockscreen,
        expected_package,
    )?;
    Ok(win_state)
}

/// Resolve cached snapshot and validate `display_id` consistency before tapping/pasting by `eid`.
/// - If `snapshot_id` is given: targets that snapshot's `display_id`, rejecting any contradicting `explicit_display_id`.
/// - If `snapshot_id` is omitted and `explicit_display_id` is given: uses latest snapshot for that display.
/// - If both are omitted: uses latest cached snapshot and inherits its `display_id`.
pub fn resolve_snapshot_for_action(
    state: &DaemonState,
    snapshot_id: Option<&str>,
    explicit_display_id: Option<u32>,
) -> Result<(CachedSnapshot, u32)> {
    if explicit_display_id.is_some_and(|id| !state.can_access_display(id)) {
        bail!("INVALID_DISPLAY_ID");
    }
    match snapshot_id {
        Some(sid) => {
            let snap = state
                .snapshots
                .get(sid)
                .filter(|s| state.can_access_display(s.display_id))
                .ok_or_else(|| {
                    anyhow::anyhow!(
                        "SNAPSHOT_EXPIRED_OR_NOT_FOUND: snapshot_id '{sid}' not in cache"
                    )
                })?;
            if let Some(d) = explicit_display_id
                && d != snap.display_id
            {
                bail!(
                    "DISPLAY_ID_MISMATCH: snapshot '{sid}' belongs to display {}, but request specified display {d}",
                    snap.display_id
                );
            }
            let did = snap.display_id;
            Ok((snap, did))
        }
        None => {
            if let Some(d) = explicit_display_id {
                if let Some(snap) = state.snapshots.latest_for_display(d) {
                    return Ok((snap, d));
                }
                if let Some(other) = state
                    .snapshots
                    .latest()
                    .filter(|s| state.can_access_display(s.display_id))
                {
                    bail!(
                        "DISPLAY_ID_MISMATCH: no cached snapshot for display {d} (latest snapshot '{}' is for display {})",
                        other.snapshot_id,
                        other.display_id
                    );
                }
                bail!("SNAPSHOT_EXPIRED_OR_NOT_FOUND: call get_screen_tree first");
            }
            let snap = state
                .snapshots
                .latest()
                .filter(|s| state.can_access_display(s.display_id))
                .ok_or_else(|| {
                    anyhow::anyhow!("SNAPSHOT_EXPIRED_OR_NOT_FOUND: call get_screen_tree first")
                })?;
            let did = snap.display_id;
            Ok((snap, did))
        }
    }
}

/// Resolve `eid` from a resolved `CachedSnapshot` with TOCTOU foreground verification.
pub fn resolve_eid_from_snapshot(
    snap: &CachedSnapshot,
    eid: u32,
    live_foreground_pkg: &str,
) -> Result<UiElement> {
    if !snap.foreground_pkg.is_empty() && snap.foreground_pkg != live_foreground_pkg {
        bail!(
            "TOCTOU_SNAPSHOT_STALE: snapshot '{}' (display {}) belonged to '{}', live foreground is '{}'",
            snap.snapshot_id,
            snap.display_id,
            snap.foreground_pkg,
            live_foreground_pkg
        );
    }
    snap.elements
        .iter()
        .find(|el| el.eid == eid)
        .cloned()
        .ok_or_else(|| {
            anyhow::anyhow!(
                "EID_NOT_FOUND: eid {eid} not in snapshot '{}'",
                snap.snapshot_id
            )
        })
}

/// Validate `launch_app` target against immutable Layer 1 deny-list, internal `io.local.vdhost`,
/// cross-package spoofing, and kill-switch.
pub fn validate_launch_target(
    act_paused: bool,
    package: &str,
    activity: Option<&str>,
) -> Result<()> {
    if act_paused {
        bail!("ACT_PAUSED_BY_USER: actuation is paused via kill-switch");
    }
    let pkg = package.trim();
    if pkg.is_empty() || pkg.contains('/') {
        bail!("invalid Android package name '{pkg}'");
    }
    if safety::is_hard_denied_package(pkg) || pkg == phone_mcp_core::config::DEFAULT_VDHOST_PACKAGE
    {
        bail!("BLOCKED_SENSITIVE_CONTEXT: cannot launch deny-listed package '{pkg}'");
    }
    if let Some(act) = activity.map(str::trim).filter(|s| !s.is_empty()) {
        let comp = if let Some((comp_pkg, comp_cls)) = act.split_once('/') {
            if comp_cls.is_empty() || comp_cls.contains('/') {
                bail!("invalid Android activity component '{act}'");
            }
            if safety::is_hard_denied_package(comp_pkg)
                || comp_pkg == phone_mcp_core::config::DEFAULT_VDHOST_PACKAGE
            {
                bail!(
                    "BLOCKED_SENSITIVE_CONTEXT: cross-package activity '{act}' targets deny-listed package '{comp_pkg}'"
                );
            }
            if comp_pkg != pkg {
                bail!(
                    "BLOCKED_SENSITIVE_CONTEXT: cross-package activity '{act}' does not match package '{pkg}'"
                );
            }
            format!("{pkg}/{comp_cls}")
        } else {
            format!("{pkg}/{act}")
        };
        if safety::is_sensitive_activity(&comp) {
            bail!("BLOCKED_SENSITIVE_CONTEXT: cannot launch sensitive activity '{comp}'");
        }
    }
    Ok(())
}

/// Apply subtle safe humanization jitter to swipe endpoints (+-3px) and duration (+-25ms).
pub fn humanize_swipe(
    x1: u32,
    y1: u32,
    x2: u32,
    y2: u32,
    duration_ms: u32,
    max_w: u32,
    max_h: u32,
) -> (u32, u32, u32, u32, u32) {
    let rnd = random_bytes::<5>().map(|z| *z).unwrap_or([3, 3, 3, 3, 25]);
    let jitter = |val: u32, byte: u8, limit: u32| -> u32 {
        let delta = (byte % 7) as i32 - 3; // [-3, +3]
        (val as i32 + delta).clamp(1, limit.saturating_sub(1).max(1) as i32) as u32
    };
    let dur_delta = (rnd[4] % 51) as i32 - 25; // [-25, +25] ms
    let dur = (duration_ms as i32 + dur_delta).clamp(120, 4_500) as u32;
    (
        jitter(x1, rnd[0], max_w),
        jitter(y1, rnd[1], max_h),
        jitter(x2, rnd[2], max_w),
        jitter(y2, rnd[3], max_h),
        dur,
    )
}

#[derive(Debug, Clone)]
pub struct ScrollFeedParamsInternal {
    pub display_id: u32,
    pub max_pages: u32,
    pub direction: ScrollDirection,
    pub settle_ms: u32,
    pub stop_on_duplicate_ratio: f32,
    pub expected_package: Option<String>,
}

/// Resolve display `(width_px, height_px)` for swipe bounds (VD dimensions when `display_id > 0`).
pub async fn resolve_display_dimensions(state: &DaemonState, display_id: u32) -> (u32, u32) {
    if display_id > 0
        && let Some(vd) = state.active_vd(display_id)
    {
        return (vd.width, vd.height);
    }
    let m = state.android.read_display_metrics().await;
    (m.width_px, m.height_px)
}

/// Multi-page guarded feed reader with per-swipe Layer 2 gate, deduplication, 25s budget, and progress callback.
pub async fn run_read_scroll_feed<F, Fut>(
    state: &DaemonState,
    params: ScrollFeedParamsInternal,
    permit: crate::state::ActCommit,
    access: crate::state::approval::ConnectionPermit,
    mut on_progress: F,
) -> Result<McpReadScrollFeedResponse>
where
    F: FnMut(u32, u32, usize) -> Fut,
    Fut: std::future::Future<Output = ()>,
{
    let display_id = params.display_id;
    let max_pages = params.max_pages.clamp(1, SCROLL_MAX_PAGES_HARD);
    let settle_ms = params.settle_ms.clamp(150, 2_000);
    let dup_threshold = params.stop_on_duplicate_ratio.clamp(0.5, 1.0);
    let deadline = Instant::now() + SCROLL_BUDGET;

    let initial_win =
        preflight_act_on_display(state, display_id, params.expected_package.as_deref()).await?;
    let locked_pkg = initial_win.foreground_pkg.clone();
    let mut intent = InputIntent::observe(state, display_id)?;
    let (disp_w, disp_h) = resolve_display_dimensions(state, display_id).await;

    let mut seen: HashSet<(String, Option<String>)> = HashSet::new();
    let mut collected: Vec<ScrollFeedItem> = Vec::new();
    let mut pages_read = 0u32;
    let mut stopped_reason = "max_pages".to_string();

    for page_idx in 0..max_pages {
        // Re-check Layer 2 per-display gate, human-priority yield/lock & foreground package before every capture
        match preflight_act_on_display(state, display_id, Some(&locked_pkg)).await {
            Ok(_) => {}
            Err(e) => {
                let msg = e.to_string();
                stopped_reason = if msg.contains("TOCTOU_PACKAGE_MISMATCH") {
                    "package_changed".to_string()
                } else if msg.contains("HUMAN_ACTIVE_YIELD") {
                    "human_active_yield".to_string()
                } else if msg.contains("VD_HUMAN_LOCKED") {
                    "vd_human_locked".to_string()
                } else {
                    "blocked".to_string()
                };
                break;
            }
        }

        let dump = state
            .android
            .dump_screen_tree(
                display_id,
                PruneOptions {
                    max_depth: None,
                    interactive_only: false,
                    include_invisible: false,
                    max_nodes: 300,
                },
            )
            .await?;

        if !dump.package.is_empty() && dump.package != locked_pkg {
            stopped_reason = if safety::is_hard_denied_package(&dump.package) {
                "blocked".to_string()
            } else {
                "package_changed".to_string()
            };
            break;
        }

        let mut page_total = 0usize;
        let mut page_dups = 0usize;
        for el in dump.elements {
            let Some(text) = el.text.or_else(|| el.desc.clone()) else {
                continue;
            };
            if text.trim().is_empty() {
                continue;
            }
            page_total += 1;
            let key = (text.clone(), el.desc.clone());
            if seen.insert(key) {
                collected.push(ScrollFeedItem {
                    text,
                    desc: el.desc,
                    bounds: el.bounds,
                    page_idx,
                });
            } else {
                page_dups += 1;
            }
        }

        pages_read += 1;
        on_progress(pages_read, max_pages, collected.len()).await;

        if page_idx > 0 && page_total > 0 {
            let ratio = page_dups as f32 / page_total as f32;
            if ratio >= dup_threshold {
                stopped_reason = "end_of_feed".to_string();
                break;
            }
        }
        if page_idx + 1 >= max_pages {
            stopped_reason = "max_pages".to_string();
            break;
        }
        if Instant::now() + Duration::from_millis(u64::from(settle_ms) + 1_200) >= deadline {
            stopped_reason = "budget_exceeded".to_string();
            break;
        }

        // Mandatory Layer 2 per-display gate, human-priority yield/lock & package check immediately BEFORE injecting swipe!
        if let Err(e) = preflight_act_on_display(state, display_id, Some(&locked_pkg)).await {
            let msg = e.to_string();
            stopped_reason = if msg.contains("TOCTOU_PACKAGE_MISMATCH") {
                "package_changed".to_string()
            } else if msg.contains("HUMAN_ACTIVE_YIELD") {
                "human_active_yield".to_string()
            } else if msg.contains("VD_HUMAN_LOCKED") {
                "vd_human_locked".to_string()
            } else {
                "blocked".to_string()
            };
            break;
        }

        let cx = disp_w / 2;
        let (sy1, sy2) = match params.direction {
            ScrollDirection::Down => ((disp_h * 3) / 4, disp_h / 4),
            ScrollDirection::Up => (disp_h / 4, (disp_h * 3) / 4),
        };
        let (x1, y1, x2, y2, dur) = humanize_swipe(cx, sy1, cx, sy2, 340, disp_w, disp_h);
        let turn = intent.commit(state)?;
        permit.run(|| access.check(state))?;
        state
            .android
            .input_swipe(turn, display_id, (x1, y1), (x2, y2), dur)
            .await?;
        tokio::time::sleep(Duration::from_millis(u64::from(settle_ms))).await;
    }

    Ok(McpReadScrollFeedResponse {
        pages_read,
        stopped_reason,
        foreground_pkg: locked_pkg,
        items: collected,
    })
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::gate::VisibleWindow;
    use crate::screen_tree::make_snapshot;
    use phone_mcp_core::config::{DaemonConfig, ModePaths};
    use phone_mcp_core::types::RuntimeMode;
    use tempfile::tempdir;
    use zeroize::Zeroizing;

    fn sample_el(
        eid: u32,
        text: Option<&str>,
        desc: Option<&str>,
        res_id: Option<&str>,
    ) -> UiElement {
        UiElement {
            eid,
            class_short: "Button".into(),
            text: text.map(Into::into),
            desc: desc.map(Into::into),
            res_id: res_id.map(Into::into),
            bounds: [10, 10, 200, 80],
            center: [105, 45],
            clickable: true,
            scrollable: false,
            editable: false,
            checked: None,
            enabled: true,
        }
    }

    #[test]
    fn classifies_streamlined_l2_taps_outbound_and_input_text() {
        let risk = tap_requires_elicitation(
            Some(&sample_el(1, Some("Delete synthetic text"), None, None)),
            "org.example.test",
        )
        .unwrap();
        assert_eq!(risk.keyword.as_deref(), Some("Delete"));
        let mixed = tap_requires_elicitation(
            Some(&sample_el(1, Some("Delete"), Some("Send"), None)),
            "com.tencent.mm",
        )
        .unwrap();
        assert!(mixed.outbound);
        assert_eq!(mixed.keyword.as_deref(), Some("Delete"));
        // Trigger 1 (ANY app): money / destructive / privilege keywords
        assert!(
            tap_requires_elicitation(
                Some(&sample_el(2, Some("确认支付 ¥99"), None, None)),
                "com.taobao.taobao"
            )
            .is_some()
        );
        assert!(
            tap_requires_elicitation(
                Some(&sample_el(3, None, Some("Delete message"), None)),
                "com.example.mail"
            )
            .is_some()
        );
        assert!(
            tap_requires_elicitation(
                Some(&sample_el(4, Some("Uninstall"), None, None)),
                "com.android.settings"
            )
            .is_some()
        );
        assert!(
            tap_requires_elicitation(
                Some(&sample_el(5, Some("Grant permission"), None, None)),
                "com.android.permissioncontroller"
            )
            .is_some()
        );

        // Overly broad non-destructive words ("Confirm", "Submit") no longer trigger L2 globally
        assert!(
            tap_requires_elicitation(
                Some(&sample_el(6, Some("Confirm"), None, None)),
                "com.android.settings"
            )
            .is_none()
        );
        assert!(
            tap_requires_elicitation(
                Some(&sample_el(7, Some("Submit"), None, None)),
                "tv.danmaku.bili"
            )
            .is_none()
        );

        // Trigger 2 (OUTBOUND_TAP_PACKAGES): send/post/comment triggers ONLY inside outbound apps
        assert!(
            tap_requires_elicitation(
                Some(&sample_el(1, Some("发送"), None, None)),
                "com.tencent.mm"
            )
            .is_some()
        );
        assert!(
            tap_requires_elicitation(
                Some(&sample_el(8, Some("发布评论"), None, None)),
                "tv.danmaku.bili"
            )
            .is_some()
        );
        assert!(
            tap_requires_elicitation(
                Some(&sample_el(9, None, Some("Post reply"), None)),
                "com.xingin.xhs"
            )
            .is_some()
        );
        // Outside OUTBOUND_TAP_PACKAGES, "Send"/"发送"/"Reply" does NOT nag with L2
        assert!(
            tap_requires_elicitation(
                Some(&sample_el(10, Some("Send feedback"), None, None)),
                "com.android.settings"
            )
            .is_none()
        );
        assert!(
            tap_requires_elicitation(
                Some(&sample_el(11, Some("搜索"), None, Some("search_btn"))),
                "tv.danmaku.bili"
            )
            .is_none()
        );
        assert!(
            tap_requires_elicitation(
                Some(&sample_el(12, Some("设置"), None, Some("settings_btn"))),
                "com.android.launcher3"
            )
            .is_none()
        );

        // In QQ a coordinate alone still requires review even for the same spot as Search.
        let qq = "com.tencent.mobileqq";
        let search = sample_el(13, Some("搜索"), None, Some("search_btn"));
        let send = sample_el(14, Some("发送"), None, Some("send_btn"));
        assert!(tap_requires_elicitation(Some(&search), qq).is_none());
        let raw = tap_requires_elicitation(None, qq).unwrap();
        assert!(!raw.outbound && raw.keyword.is_none());
        assert!(tap_requires_elicitation(Some(&send), qq).unwrap().outbound);

        // Raw (x, y) without eid requires L2 in SENSITIVE_RAW_TAP_PACKAGES (including PDD), not in Launcher3/Bili
        assert!(tap_requires_elicitation(None, "com.tencent.mm").is_some());
        assert!(tap_requires_elicitation(None, "com.xunmeng.pinduoduo").is_some());
        assert!(tap_requires_elicitation(None, "com.android.launcher3").is_none());
        assert!(tap_requires_elicitation(None, "tv.danmaku.bili").is_none());

        // Streamlined input_text L2: ONLY submit=true inside messaging or commerce apps
        assert!(input_text_requires_elicitation(true, "com.tencent.mm").is_some());
        assert!(input_text_requires_elicitation(true, "com.taobao.taobao").is_some());
        assert!(input_text_requires_elicitation(true, "com.xunmeng.pinduoduo").is_some());
        assert!(input_text_requires_elicitation(true, "org.telegram.messenger").is_some());

        // submit=false in WeChat/Taobao (e.g. filling search box or drafting) is L1
        assert!(input_text_requires_elicitation(false, "com.tencent.mm").is_none());
        assert!(input_text_requires_elicitation(false, "com.taobao.taobao").is_none());
        // submit=true in non-outbound apps (Settings, Bilibili, Chrome) is L1
        assert!(input_text_requires_elicitation(true, "com.android.settings").is_none());
        assert!(input_text_requires_elicitation(true, "tv.danmaku.bili").is_none());
        assert!(input_text_requires_elicitation(true, "com.android.chrome").is_none());
    }

    #[test]
    fn act_paused_and_layer1_layer2_block_actuation() {
        let clean = DeviceWindowState {
            display_id: 0,
            screen_on: true,
            locked: false,
            ce_unlocked: true,
            foreground_pkg: "com.android.launcher3".into(),
            foreground_activity: "com.android.launcher3/.QuickstepLauncher".into(),
            visible_windows: vec![VisibleWindow {
                display_id: 0,
                title: "com.android.launcher3/.QuickstepLauncher".into(),
                package: "com.android.launcher3".into(),
                is_on_screen: true,
                flag_secure: false,
            }],
            flag_secure: false,
        };
        assert!(check_act_gate_with_state(false, &clean, Some("com.android.launcher3")).is_ok());
        assert!(
            check_act_gate_with_state(true, &clean, None)
                .unwrap_err()
                .to_string()
                .contains("ACT_PAUSED_BY_USER")
        );
        assert!(
            check_act_gate_with_state(false, &clean, Some("com.tencent.mm"))
                .unwrap_err()
                .to_string()
                .contains("TOCTOU_PACKAGE_MISMATCH")
        );

        // VirtualDisplay with locked main display: blocked by default (allow_lockscreen_vd=false),
        // allowed when allow_lockscreen_vd=true + CE unlocked, and still blocks act_paused / bad ID.
        let vd_clean = DeviceWindowState {
            display_id: 3,
            screen_on: false,
            locked: true,
            ce_unlocked: true,
            foreground_pkg: "tv.danmaku.bili".into(),
            foreground_activity: "tv.danmaku.bili/.MainActivityV2".into(),
            visible_windows: vec![VisibleWindow {
                display_id: 3,
                title: "tv.danmaku.bili/.MainActivityV2".into(),
                package: "tv.danmaku.bili".into(),
                is_on_screen: true,
                flag_secure: false,
            }],
            flag_secure: false,
        };
        assert!(
            check_act_gate_with_state_for_display(
                false,
                &vd_clean,
                Some(3),
                false,
                Some("tv.danmaku.bili")
            )
            .unwrap_err()
            .to_string()
            .contains("LOCKSCREEN_VD_DISABLED")
        );
        assert!(
            check_act_gate_with_state_for_display(
                false,
                &vd_clean,
                Some(3),
                true,
                Some("tv.danmaku.bili")
            )
            .is_ok()
        );
        assert!(
            check_act_gate_with_state_for_display(true, &vd_clean, Some(3), true, None)
                .unwrap_err()
                .to_string()
                .contains("ACT_PAUSED_BY_USER")
        );
        assert!(
            check_act_gate_with_state_for_display(false, &vd_clean, Some(4), true, None)
                .unwrap_err()
                .to_string()
                .contains("INVALID_DISPLAY_ID")
        );

        // Bank app launch blocked (direct & cross-package spoofing)
        assert!(
            validate_launch_target(false, "com.chinamworld.bocmbci", None)
                .unwrap_err()
                .to_string()
                .contains("BLOCKED_SENSITIVE_CONTEXT")
        );
        assert!(
            validate_launch_target(
                false,
                "com.android.settings",
                Some("com.chinamworld.bocmbci/.MainActivity")
            )
            .unwrap_err()
            .to_string()
            .contains("BLOCKED_SENSITIVE_CONTEXT")
        );
        assert!(
            validate_launch_target(
                false,
                "com.android.settings",
                Some("com.example.other/.MainActivity")
            )
            .unwrap_err()
            .to_string()
            .contains("BLOCKED_SENSITIVE_CONTEXT")
        );
        // Internal launcherless vdhost package must also be rejected (direct & cross-package)
        assert!(
            validate_launch_target(false, "io.local.vdhost", None)
                .unwrap_err()
                .to_string()
                .contains("BLOCKED_SENSITIVE_CONTEXT")
        );
        assert!(
            validate_launch_target(
                false,
                "com.android.settings",
                Some("io.local.vdhost/.DummyMainActivity")
            )
            .unwrap_err()
            .to_string()
            .contains("BLOCKED_SENSITIVE_CONTEXT")
        );
        assert!(validate_launch_target(false, "com.android.settings/bad", None).is_err());
        assert!(
            validate_launch_target(false, "com.tencent.mm", Some(".plugin.wallet.ui.PayUI"))
                .is_err()
        );
        assert!(validate_launch_target(false, "com.android.settings", Some(".Settings")).is_ok());
        assert!(
            validate_launch_target(
                false,
                "com.android.settings",
                Some("com.android.settings/.Settings")
            )
            .is_ok()
        );
        assert!(validate_launch_target(false, "com.android.settings", None).is_ok());
    }

    pub(crate) fn test_display() -> (tempfile::TempDir, DaemonState, crate::state::ManagedVdEntry) {
        let dir = tempdir().unwrap();
        let paths = ModePaths::for_mode(RuntimeMode::Shell, Some(dir.path()));
        paths.ensure_dirs().unwrap();
        let state = DaemonState::new(
            RuntimeMode::Shell,
            paths,
            DaemonConfig::default(),
            Zeroizing::new([0x44; 32]),
            vec![],
        )
        .unwrap();
        let display = crate::state::ManagedVdEntry {
            display_id: 7,
            owner: None,
            name: "test".into(),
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
            worker_gen: state.android.worker_generation(),
            created_seq: 1,
        };
        (dir, state, display)
    }

    #[tokio::test]
    async fn input_dispatch_is_exclusive_and_rejects_stale_approvals() {
        let (_dir, state, display) = test_display();
        state.insert_vd_entry(display.clone()).unwrap();
        let observe = || InputIntent::observe(&state, 7).unwrap();
        let mut old = observe();
        let mut concurrent = observe();
        let turn = old.commit(&state).unwrap();
        assert!(
            concurrent
                .commit(&state)
                .unwrap_err()
                .to_string()
                .starts_with("INPUT_BUSY")
        );
        drop(turn);
        assert!(
            concurrent
                .commit(&state)
                .unwrap_err()
                .to_string()
                .starts_with("DISPLAY_CHANGED")
        );
        assert!(old.commit(&state).is_ok());
        let human = state.human_turn(&display).await.unwrap();
        assert!(old.commit(&state).is_err());
        state.record_human_input(7).unwrap();
        drop(human);
        assert!(state.release_human_yield(7).unwrap());
        assert!(
            old.commit(&state)
                .unwrap_err()
                .to_string()
                .starts_with("DISPLAY_CHANGED")
        );
        let mut old = observe();
        state.set_vd_human_lock(7, true).unwrap();
        state.set_vd_human_lock(7, false).unwrap();
        assert!(old.commit(&state).is_err());
        assert!(observe().commit(&state).is_ok());
        state.record_desktop_input(7).unwrap();
        state.record_human_input(7).unwrap();
        assert!(!state.release_human_yield(7).unwrap());
        assert!(
            state
                .check_vd_human_control(7)
                .unwrap_err()
                .to_string()
                .starts_with("HUMAN_ACTIVE_YIELD")
        );
        state.store.shutdown();
    }

    #[tokio::test]
    async fn resize_requires_new_layout_even_after_round_trip() {
        let (_dir, state, display) = test_display();
        state.insert_vd_entry(display).unwrap();
        let mut old = InputIntent::observe(&state, 7).unwrap();
        old.coordinates(None).unwrap();
        assert!(state.update_vd_dimensions(7, 960, 600, 280));
        let wide = state.active_vd(7).unwrap().input.layout_id.unwrap();
        assert!(state.update_vd_dimensions(7, 600, 960, 280));
        let fresh = InputIntent::observe(&state, 7).unwrap();
        assert!(old.commit(&state).is_err());
        assert!(fresh.coordinates(None).is_err());
        assert!(fresh.coordinates(Some(&wide)).is_err());
        fresh
            .coordinates(state.active_vd(7).unwrap().input.layout_id.as_deref())
            .unwrap();
        state.store.shutdown();
    }

    #[tokio::test]
    async fn act_rechecks_display_and_human_control_after_window_probe() {
        let (_dir, state, display) = test_display();
        let window = DeviceWindowState {
            display_id: 7,
            screen_on: true,
            locked: false,
            ce_unlocked: true,
            foreground_pkg: "example.clock".into(),
            foreground_activity: "example.clock/.Main".into(),
            visible_windows: vec![],
            flag_secure: false,
        };
        // Inject each transition inside the probe, while the returned
        // window itself still describes the original foreground.
        let check = async |change: fn(&DaemonState)| {
            state.insert_vd_entry(display.clone()).unwrap();
            preflight_with_probe(&state, 7, Some("example.clock"), async {
                change(&state);
                Ok(window.clone())
            })
            .await
            .err()
            .map(|e| e.to_string().split(':').next().unwrap().to_owned())
        };
        assert!(check(|_| {}).await.is_none());
        let locked = check(|s| {
            s.set_vd_human_lock(7, true).unwrap();
        })
        .await;
        assert_eq!(locked.as_deref(), Some("VD_HUMAN_LOCKED"));
        let active = check(|s| {
            s.record_human_input(7).unwrap();
        })
        .await;
        assert_eq!(active.as_deref(), Some("HUMAN_ACTIVE_YIELD"));
        let changes: [fn(&DaemonState); 4] = [
            |s| s.vds.write().get_mut(&7).unwrap().width += 1,
            |s| s.vds.write().get_mut(&7).unwrap().app_epoch += 1,
            |s| s.vds.write().get_mut(&7).unwrap().app_exited = true,
            |s| s.vds.write().get_mut(&7).unwrap().created_seq += 1,
        ];
        for change in changes {
            assert_eq!(check(change).await.as_deref(), Some("DISPLAY_CHANGED"));
        }
        let worker_restarted = check(|s| s.vds.write().get_mut(&7).unwrap().worker_gen += 1).await;
        assert_eq!(worker_restarted.as_deref(), Some("INVALID_DISPLAY_ID"));
        let removed = check(|s| {
            s.vds.write().remove(&7);
        })
        .await;
        assert_eq!(removed.as_deref(), Some("INVALID_DISPLAY_ID"));
        state.insert_vd_entry(display).unwrap();
        let changed = preflight_with_probe(&state, 7, Some("example.clock"), async {
            state.vds.write().get_mut(&7).unwrap().owner = Some("other".into());
            Ok(DeviceWindowState {
                foreground_pkg: "other.package".into(),
                ..window
            })
        })
        .await
        .unwrap_err();
        assert_eq!(changed.to_string(), "DISPLAY_CHANGED");
        state.store.shutdown();
    }

    #[tokio::test]
    async fn snapshot_cache_enforces_display_id_consistency() {
        let dir = tempdir().unwrap();
        let paths = ModePaths::for_mode(RuntimeMode::Shell, Some(dir.path()));
        paths.ensure_dirs().unwrap();
        let state = DaemonState::new(
            RuntimeMode::Shell,
            paths,
            DaemonConfig::default(),
            Zeroizing::new([0x44u8; 32]),
            vec![],
        )
        .unwrap();

        state.snapshots.insert(make_snapshot(
            "snap_d0".into(),
            1000,
            0,
            "com.android.launcher3".into(),
            1080,
            2340,
            vec![sample_el(1, Some("Settings"), None, None)],
        ));
        state.snapshots.insert(make_snapshot(
            "snap_vd3".into(),
            2000,
            3,
            "com.android.settings".into(),
            1080,
            2340,
            vec![sample_el(1, Some("Apps"), None, None)],
        ));

        // Explicit snapshot_id without display_id inherits snapshot's display_id
        let (snap, did) = resolve_snapshot_for_action(&state, Some("snap_vd3"), None).unwrap();
        assert_eq!(did, 3);
        assert_eq!(snap.foreground_pkg, "com.android.settings");

        // Contradicting explicit display_id rejected
        let err = resolve_snapshot_for_action(&state, Some("snap_vd3"), Some(0))
            .unwrap_err()
            .to_string();
        assert!(err.contains("DISPLAY_ID_MISMATCH"));

        // Omitting snapshot_id with explicit display_id picks that display's latest snapshot
        let (snap0, did0) = resolve_snapshot_for_action(&state, None, Some(0)).unwrap();
        assert_eq!(did0, 0);
        assert_eq!(snap0.snapshot_id, "snap_d0");

        // Non-existent display_id with no snapshot rejected with DISPLAY_ID_MISMATCH
        let err2 = resolve_snapshot_for_action(&state, None, Some(5))
            .unwrap_err()
            .to_string();
        assert!(err2.contains("DISPLAY_ID_MISMATCH"));

        state.store.shutdown();
    }
}
