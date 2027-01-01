//! Resolve scoped UI targets against live Android state. Observation after an
//! input is best effort: its failure must never invite a second write.
use std::time::Duration;

use phone_mcp_core::types::{McpActExecResponse, UiElement};
use rmcp::{
    ErrorData as McpError,
    model::{CallToolResult, ContentBlock},
};
use schemars::JsonSchema;
use serde::Deserialize;
use serde_json::{Value, json};

use crate::{
    actuation::{preflight_act_on_display, resolve_eid_from_snapshot},
    image_som::{OutputImageFormat, process_screenshot},
    screen_tree::CachedSnapshot,
    state::DaemonState,
    ui_query::{self, EditorState, Selector},
};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
enum Expect {
    Present,
    Unique,
    Appeared,
    Gone,
    Editor,
}

#[derive(Debug, Default, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct Feedback {
    /// Request a gated JPEG instead of element changes, e.g. on private displays without a tree.
    #[serde(default)]
    image: bool,
    /// Delay before the fresh observation, 0..=2000 ms (default 250).
    settle_ms: Option<u32>,
    /// After settling, wait up to 2000 ms for a changed tree or a selector match.
    /// Omit for a single observation. Not available for JPEG feedback.
    wait_ms: Option<u32>,
    /// Maximum number of changed elements to include, 1..=32 (default 8).
    limit: Option<usize>,
    /// Return all visible matches up to limit instead of changed elements.
    selector: Option<Selector>,
    /// With selector, check present (default), unique, appeared (absent before)
    /// or gone (present before) within the same app and layout. Without selector,
    /// editor checks for a focused non-password field without tapping or typing.
    condition: Option<Expect>,
}

fn invalid(code: &'static str) -> McpError {
    McpError::invalid_request(code, None)
}

impl Feedback {
    pub(crate) fn validate(&self) -> Result<(), McpError> {
        if self.condition == Some(Expect::Editor) {
            if self.image || self.selector.is_some() || self.limit.is_some() {
                return Err(McpError::invalid_params(
                    "editor feedback accepts only settle_ms and wait_ms",
                    None,
                ));
            }
        } else if self.condition.is_some() && self.selector.is_none() {
            return Err(McpError::invalid_params(
                "feedback condition requires selector",
                None,
            ));
        }
        if self.image && (self.selector.is_some() || self.limit.is_some() || self.wait_ms.is_some())
        {
            return Err(McpError::invalid_params(
                "image feedback does not accept selector, limit or wait_ms",
                None,
            ));
        }
        if self.wait_ms.unwrap_or(0) > 2000
            || self.settle_ms.unwrap_or(250) > 2000
            || !(1..=32).contains(&self.limit.unwrap_or(8))
        {
            return Err(McpError::invalid_params("INVALID_FEEDBACK_LIMIT", None));
        }
        if let Some(s) = &self.selector {
            validate_selector(s)?;
        }
        Ok(())
    }
}

fn validate_selector(selector: &Selector) -> Result<(), McpError> {
    selector
        .validate()
        .map_err(|e| McpError::invalid_params(e.to_string(), None))
}

/// An eid is local to its snapshot and may change with pruning or sorting.
/// Never move an old tap to a new position, even if its resource ID matches.
fn same_element(left: &UiElement, right: &UiElement) -> bool {
    left.bounds == right.bounds
        && left.center == right.center
        && left.class_short == right.class_short
        && left.res_id == right.res_id
        && left.text == right.text
        && left.desc == right.desc
        && left.enabled == right.enabled
        && left.checked == right.checked
        && left.clickable == right.clickable
        && left.editable == right.editable
        && left.scrollable == right.scrollable
}

fn find_target(
    live: &CachedSnapshot,
    cached: Option<(&CachedSnapshot, u32)>,
    selector: Option<&Selector>,
) -> Result<Option<UiElement>, McpError> {
    if live.elements.is_empty() && (cached.is_some() || selector.is_some()) {
        return Err(invalid(ui_query::TREE_UNAVAILABLE));
    }
    let target = if let Some((snap, eid)) = cached {
        let old = resolve_eid_from_snapshot(snap, eid, &live.foreground_pkg)
            .map_err(|e| McpError::invalid_params(e.to_string(), None))?;
        if (snap.display_id, snap.display_w, snap.display_h)
            != (live.display_id, live.display_w, live.display_h)
            || snap.layout_id != live.layout_id
            || live
                .elements
                .iter()
                .filter(|v| same_element(v, &old))
                .count()
                != 1
        {
            return Err(invalid(
                "TOCTOU_SNAPSHOT_STALE: refresh screen before acting",
            ));
        }
        old
    } else if let Some(query) = selector {
        let mut matches = live.elements.iter().filter(|el| query.matches(el));
        let found = matches
            .next()
            .ok_or_else(|| invalid("SELECTOR_NOT_FOUND"))?;
        if matches.next().is_some() {
            return Err(invalid(
                "SELECTOR_AMBIGUOUS: refine attributes or use wait_for and eid",
            ));
        }
        found.clone()
    } else {
        return Ok(None);
    };
    if !target.enabled {
        return Err(invalid("ELEMENT_DISABLED"));
    }
    Ok(Some(target))
}

pub(crate) struct ActionScreen {
    before: Option<CachedSnapshot>,
    pub(crate) target: Option<UiElement>,
}

/// A coordinate can describe a target, but must never move to its centre.
/// An overlapping button, disabled control or partial tree is not evidence
/// of a blank canvas. Do not let an unidentified-tap grant cover those cases.
fn point_target(tree: &CachedSnapshot, x: u32, y: u32) -> Result<Option<UiElement>, McpError> {
    if tree.truncated || tree.elements.len() >= 1000 {
        return Err(invalid("SCREEN_TREE_INCOMPLETE"));
    }
    if x >= tree.display_w || y >= tree.display_h {
        return Err(invalid("LAYOUT_CHANGED"));
    }
    let (x, y) = (x as i32, y as i32);
    let hits = tree.elements.iter().filter(|el| {
        let [l, t, r, b] = el.bounds;
        l <= x && x < r && t <= y && y < b
    });
    let mut found = None;
    for el in hits {
        let sensitive =
            crate::actuation::tap_requires_elicitation(Some(el), &tree.foreground_pkg).is_some();
        if !el.clickable && !el.editable && !sensitive {
            continue;
        }
        if found.is_some() || !el.enabled || (sensitive && !el.clickable && !el.editable) {
            return Err(invalid(
                "AMBIGUOUS_TARGET: use a unique control or refresh the display",
            ));
        }
        found = Some((el, sensitive));
    }
    let Some((el, sensitive)) = found else {
        return Ok(None);
    };
    // A resource ID alone on a full-screen canvas does not identify a button.
    let labelled = [el.text.as_deref(), el.desc.as_deref()]
        .into_iter()
        .flatten()
        .any(|s| !s.trim().is_empty());
    Ok((labelled || sensitive).then(|| el.clone()))
}

impl ActionScreen {
    pub(crate) async fn coordinate(
        state: &DaemonState,
        window: &crate::gate::DeviceWindowState,
        x: u32,
        y: u32,
        feedback: Option<&Feedback>,
    ) -> Result<Self, McpError> {
        if let Some(f) = feedback {
            f.validate()?;
        }
        let live = ui_query::begin_capture(state, window.display_id).await?;
        verify_tap_window(window, &live.window)?;
        let options = crate::screen_tree::PruneOptions {
            max_nodes: 1000,
            ..Default::default()
        };
        // None means a valid helper response with no application root.
        // A failed probe, locked phone or malformed dump propagates an error.
        let before = ui_query::capture_tree(state, &live, options)
            .await?
            .map(|(s, _)| s);
        let target = before
            .as_ref()
            .map(|s| point_target(s, x, y))
            .transpose()?
            .flatten();
        Ok(Self { before, target })
    }

    pub(crate) fn same_point(&self, fresh: &Self) -> bool {
        let same = match (&self.before, &fresh.before) {
            (Some(a), Some(b)) => same_layout(a, b),
            (None, None) => true,
            _ => false,
        };
        same && match (&self.target, &fresh.target) {
            (Some(a), Some(b)) => same_element(a, b),
            (None, None) => true,
            _ => false,
        }
    }

    /// Without a selector/eid the tree is only a baseline for optional feedback.
    /// The helper still has to find a live focused editor on the requested display.
    pub(crate) fn focused_edit_fallback(error: McpError, targeted: bool) -> Result<Self, McpError> {
        if !targeted
            && matches!(
                error.message.as_ref(),
                ui_query::TREE_UNAVAILABLE | "SCREEN_TREE_INCOMPLETE"
            )
        {
            Ok(Self {
                before: None,
                target: None,
            })
        } else {
            Err(error)
        }
    }

    pub(crate) async fn prepare(
        state: &DaemonState,
        display: u32,
        package: &str,
        cached: Option<(&CachedSnapshot, u32)>,
        selector: Option<&Selector>,
        feedback: Option<&Feedback>,
    ) -> Result<Self, McpError> {
        if let Some(s) = selector {
            validate_selector(s)?;
        }
        if let Some(f) = feedback {
            f.validate()?;
        }
        if cached.is_none()
            && selector.is_none()
            && feedback.is_none_or(|f| f.image || f.condition == Some(Expect::Editor))
        {
            return Ok(Self {
                before: None,
                target: None,
            });
        }
        let live = ui_query::capture(state, display).await?;
        if package != live.foreground_pkg {
            return Err(invalid("TOCTOU_SNAPSHOT_STALE"));
        }
        let target = find_target(&live, cached, selector)?;
        preflight_act_on_display(state, display, Some(package))
            .await
            .map_err(|e| McpError::invalid_request(e.to_string(), None))?;
        if cached.is_some_and(|(s, _)| state.snapshots.get(&s.snapshot_id).is_none()) {
            return Err(invalid("SNAPSHOT_EXPIRED_OR_NOT_FOUND"));
        }
        Ok(Self {
            before: Some(live),
            target,
        })
    }

    pub(crate) async fn recheck(
        &mut self,
        state: &DaemonState,
        selector: Option<&Selector>,
    ) -> Result<(), McpError> {
        let Some(before) = &self.before else {
            return Ok(());
        };
        let live = ui_query::capture(state, before.display_id).await?;
        if let Some(target) = &self.target {
            Self::verify_approved(before, target, &live, selector)?;
        } else if !same_layout(before, &live) {
            return Err(invalid("TOCTOU_SNAPSHOT_STALE"));
        }
        // A control that appeared while waiting for phone approval cannot
        // be the result of this action. Compare with the last pre-dispatch read.
        self.before = Some(live);
        Ok(())
    }

    fn verify_approved(
        before: &CachedSnapshot,
        target: &UiElement,
        live: &CachedSnapshot,
        selector: Option<&Selector>,
    ) -> Result<(), McpError> {
        let fresh = find_target(live, None, selector)?;
        if !same_layout(before, live)
            || fresh.as_ref().is_some_and(|el| !same_element(target, el))
            || live
                .elements
                .iter()
                .filter(|el| same_element(el, target))
                .count()
                != 1
        {
            return Err(invalid("TOCTOU_SNAPSHOT_STALE"));
        }
        Ok(())
    }

    pub(crate) async fn finish(
        self,
        state: &DaemonState,
        response: McpActExecResponse,
        feedback: Option<&Feedback>,
    ) -> Result<CallToolResult, McpError> {
        let mut value = serde_json::to_value(&response)
            .map_err(|_| McpError::internal_error("response encoding failed", None))?;
        let mut image = None;
        if let Some(options) = feedback {
            tokio::time::sleep(Duration::from_millis(
                options.settle_ms.unwrap_or(250).into(),
            ))
            .await;
            let id = response.display_id;
            value["feedback"] = json!({"available":false,"reason":"OBSERVATION_UNAVAILABLE","next":"inspect_result_do_not_replay"});
            if options.image {
                if let Some((metadata, content)) = feedback_image(state, id).await {
                    value["feedback"] = metadata;
                    image = Some(content);
                }
            } else if let Some(result) = options
                .observe(state, &response, self.before.as_ref())
                .await
            {
                value["feedback"] = result;
            }
        }
        let mut content = vec![ContentBlock::text(value.to_string())];
        content.extend(image);
        Ok(CallToolResult::success(content))
    }
}

impl Feedback {
    // Never issue another action here. A time budget stops further reads,
    // but an in-flight ShellHelper transaction must finish on its shared channel.
    async fn observe(
        &self,
        state: &DaemonState,
        response: &McpActExecResponse,
        before: Option<&CachedSnapshot>,
    ) -> Option<Value> {
        let id = response.display_id;
        let deadline =
            tokio::time::Instant::now() + Duration::from_millis(self.wait_ms.unwrap_or(0).into());
        loop {
            state.check_vd_human_control(id).ok()?;
            let (mut feedback, matched) = if self.condition == Some(Expect::Editor) {
                let capture = ui_query::begin_capture(state, id).await.ok()?;
                if capture.window.foreground_pkg != response.foreground_pkg {
                    return None;
                }
                let editor = ui_query::check_editor(state, &capture).await.ok()?;
                state.check_vd_human_control(id).ok()?;
                let matched = editor == EditorState::Focused;
                if !matched && wait_again(deadline).await {
                    continue;
                }
                let mut report = editor.report(
                    state,
                    id,
                    &response.foreground_pkg,
                    response.action == "tap",
                );
                report["available"] = true.into();
                (report, matched)
            } else {
                let before = before?;
                let after = ui_query::capture(state, id).await.ok()?;
                state.check_vd_human_control(id).ok()?;
                if after.elements.is_empty() || before.elements.is_empty() {
                    return Some(json!({"available":false,"reason":"SCREEN_TREE_UNAVAILABLE",
                        "next":"inspect_result_do_not_replay"}));
                }
                if self.condition.is_some() && !same_layout(before, &after) {
                    return Some(json!({"available":false,"reason":"DISPLAY_CONTEXT_CHANGED",
                        "next":"inspect_result_do_not_replay"}));
                }
                let verification = verify_feedback(before, &after, self);
                if !verification.matched && wait_again(deadline).await {
                    continue;
                }
                let mut feedback = delta(before, &after, self);
                if let Some(count) = verification.before_count {
                    feedback["before_count"] = count.into();
                }
                state.publish_snapshot(after).ok()?;
                (feedback, verification.matched)
            };
            feedback["matched"] = matched.into();
            if !matched && feedback.get("next").is_none() {
                feedback["next"] = "inspect_result_do_not_replay".into();
            }
            if self.wait_ms.unwrap_or(0) > 0 {
                feedback["timed_out"] = (!matched).into();
            }
            return Some(feedback);
        }
    }
}

async fn wait_again(deadline: tokio::time::Instant) -> bool {
    if deadline.saturating_duration_since(tokio::time::Instant::now()) <= Duration::from_millis(150)
    {
        return false;
    }
    tokio::time::sleep(Duration::from_millis(150)).await;
    true
}

async fn feedback_image(state: &DaemonState, display: u32) -> Option<(Value, ContentBlock)> {
    let context = ui_query::begin_capture(state, display).await.ok()?;
    let png = state.android.capture_screenshot_png(display).await.ok()?;
    let frame = tokio::task::spawn_blocking(move || {
        process_screenshot(&png, 720, OutputImageFormat::Jpeg, 78, None)
    })
    .await
    .ok()?
    .ok()?;
    context.recheck(state).await.ok()?;
    if display > 0 {
        state.check_vd_human_control(display).ok()?;
    }
    let meta = json!({"available":true,"layout_id":context.layout_id(),"foreground_pkg":context.window.foreground_pkg,"orig_size":[frame.orig_w,frame.orig_h],
        "out_size":[frame.out_w,frame.out_h],"scale":frame.scale,"mime_type":frame.mime_type});
    Some((
        meta,
        ContentBlock::image(frame.base64_data, frame.mime_type),
    ))
}

pub(crate) fn verify_tap_window(
    before: &crate::gate::DeviceWindowState,
    after: &crate::gate::DeviceWindowState,
) -> Result<(), McpError> {
    fn single(w: &crate::gate::DeviceWindowState) -> Option<&str> {
        let mut visible = w.visible_windows.iter().filter(|v| v.is_on_screen);
        let top = visible.next()?;
        (top.display_id == w.display_id
            && top.package == w.foreground_pkg
            && visible.next().is_none())
        .then_some(top.title.as_str())
    }
    if before.display_id != after.display_id
        || before.foreground_pkg != after.foreground_pkg
        || before.foreground_activity != after.foreground_activity
        || single(before).is_none()
        || single(before) != single(after)
    {
        return Err(invalid(
            "AMBIGUOUS_TARGET: refresh this display and use a unique control",
        ));
    }
    Ok(())
}

fn same_layout(before: &CachedSnapshot, after: &CachedSnapshot) -> bool {
    before.display_id == after.display_id
        && before.foreground_pkg == after.foreground_pkg
        && before.layout_id == after.layout_id
        && (before.display_w, before.display_h) == (after.display_w, after.display_h)
}

struct Verification {
    matched: bool,
    before_count: Option<usize>,
}

/// Count the full projection, independent of how many results fit in the reply.
fn verify_feedback(
    before: &CachedSnapshot,
    after: &CachedSnapshot,
    options: &Feedback,
) -> Verification {
    let Some(selector) = &options.selector else {
        return Verification {
            matched: ui_query::changed(before, after),
            before_count: None,
        };
    };
    let count = |s: &CachedSnapshot| s.elements.iter().filter(|el| selector.matches(el)).count();
    let previous = count(before);
    let current = count(after);
    let matched = match options.condition.unwrap_or(Expect::Present) {
        Expect::Present => current > 0,
        Expect::Unique => current == 1,
        Expect::Appeared => previous == 0 && current > 0,
        Expect::Gone => previous > 0 && current == 0,
        Expect::Editor => unreachable!("editor checks use no selector"),
    };
    Verification {
        matched,
        before_count: Some(previous),
    }
}

fn delta(before: &CachedSnapshot, after: &CachedSnapshot, options: &Feedback) -> Value {
    let same_page = same_layout(before, after);
    let mut elements = Vec::new();
    let mut total = 0;
    for el in &after.elements {
        let selected = match &options.selector {
            Some(query) => query.matches(el),
            None => !same_page || !before.elements.iter().any(|old| same_element(el, old)),
        };
        if selected {
            total += 1;
            if elements.len() < options.limit.unwrap_or(8) {
                elements.push(el);
            }
        }
    }
    let removed = before
        .elements
        .iter()
        .filter(|el| !same_page || !after.elements.iter().any(|new| same_element(new, el)))
        .count();
    json!({
        "available": true, "snapshot_id": after.snapshot_id, "layout_id":after.layout_id,"foreground_pkg": after.foreground_pkg,
        "changed":ui_query::changed(before,after), "count":total, "removed_count":removed,
        "truncated":total>elements.len(), "elements":elements,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::screen_tree::make_snapshot;

    #[test]
    fn missing_feedback_never_downgrades_a_target_or_a_policy_failure() {
        for reason in [ui_query::TREE_UNAVAILABLE, "SCREEN_TREE_INCOMPLETE"] {
            assert!(ActionScreen::focused_edit_fallback(invalid(reason), true).is_err());
            let fallback = ActionScreen::focused_edit_fallback(invalid(reason), false).unwrap();
            assert!(fallback.before.is_none() && fallback.target.is_none());
        }
        for reason in [
            "BLOCKED_SENSITIVE_CONTEXT",
            "DISPLAY_CHANGED",
            "SHELL_HELPER_TIMEOUT",
            "INVALID_FEEDBACK_LIMIT",
            "SNAPSHOT_FOREGROUND_CHANGED",
        ] {
            assert!(ActionScreen::focused_edit_fallback(invalid(reason), false).is_err());
        }
    }

    fn tree(labels: &[&str]) -> CachedSnapshot {
        let elements = labels
            .iter()
            .enumerate()
            .map(|(i, label)| {
                let x = i as i32 * 90;
                UiElement {
                    eid: i as u32 + 1,
                    class_short: "Button".into(),
                    text: Some((*label).into()),
                    desc: None,
                    res_id: Some("choice".into()),
                    bounds: [x, 0, x + 80, 40],
                    center: [x + 40, 20],
                    clickable: true,
                    scrollable: false,
                    editable: false,
                    checked: None,
                    enabled: true,
                }
            })
            .collect();
        make_snapshot("s".into(), 0, 2, "test.clock".into(), 600, 800, elements)
    }

    #[test]
    fn coordinate_requires_an_unambiguous_live_label_and_keeps_outbound_risk() {
        let mut page = tree(&["搜索", "发送"]);
        page.foreground_pkg = "com.tencent.mobileqq".into();
        let hit = |p: &CachedSnapshot, x| point_target(p, x, 1);
        let search = hit(&page, 1).unwrap().unwrap();
        assert!(
            crate::actuation::tap_requires_elicitation(Some(&search), &page.foreground_pkg)
                .is_none()
        );
        assert!(hit(&page, 80).unwrap().is_none());
        let send = hit(&page, 91).unwrap().unwrap();
        assert!(
            crate::actuation::tap_requires_elicitation(Some(&send), &page.foreground_pkg)
                .unwrap()
                .outbound
        );
        let before = ActionScreen {
            before: Some(page.clone()),
            target: None,
        };
        assert!(!before.same_point(&ActionScreen {
            before: Some(page.clone()),
            target: Some(send)
        }));
        page.elements[0].text = None;
        assert!(hit(&page, 1).unwrap().is_none());
        page.elements[0].res_id = Some("send_button".to_owned());
        assert!(hit(&page, 1).unwrap().is_some());
        page.elements[0].clickable = false;
        assert!(hit(&page, 1).is_err());
        page.elements[0].clickable = true;
        page.elements[0].enabled = false;
        assert!(hit(&page, 1).is_err());
        page.elements[0].enabled = true;
        page.elements[0].bounds[2] = 150;
        assert!(hit(&page, 91).is_err());
        page.truncated = true;
        assert!(hit(&page, 1).is_err());
        assert!(hit(&tree(&[]), 1).unwrap().is_none());
    }

    #[test]
    fn coordinate_rejects_changed_or_obscured_windows() {
        use crate::gate::{DeviceWindowState, VisibleWindow};
        let pkg = "com.tencent.mobileqq";
        let window = DeviceWindowState {
            display_id: 7,
            screen_on: true,
            locked: false,
            ce_unlocked: true,
            foreground_pkg: pkg.into(),
            foreground_activity: "main".into(),
            visible_windows: vec![VisibleWindow {
                display_id: 7,
                title: "main".into(),
                package: pkg.into(),
                is_on_screen: true,
                flag_secure: false,
            }],
            flag_secure: false,
        };
        let mut other = window.clone();
        assert!(verify_tap_window(&window, &other).is_ok());
        other.visible_windows.push(other.visible_windows[0].clone());
        assert!(verify_tap_window(&window, &other).is_err());
        other.visible_windows[1].is_on_screen = false;
        assert!(verify_tap_window(&window, &other).is_ok());
        other.visible_windows[0].title = "dialog".into();
        assert!(verify_tap_window(&window, &other).is_err());
        other.visible_windows.clear();
        assert!(verify_tap_window(&window, &other).is_err());
    }

    #[test]
    fn an_empty_tree_never_proves_a_missing_element() {
        let empty = tree(&[]);
        let selector = Selector {
            editable: Some(true),
            ..Default::default()
        };
        assert_eq!(
            find_target(&empty, None, Some(&selector))
                .unwrap_err()
                .message,
            ui_query::TREE_UNAVAILABLE
        );
        assert!(find_target(&empty, None, None).unwrap().is_none());
    }

    #[test]
    fn target_must_be_unique_and_enabled() {
        let selector = Selector {
            text: Some("Start".into()),
            ..Default::default()
        };
        for (buttons, reason) in [
            (vec!["Start", "Start"], "SELECTOR_AMBIGUOUS"),
            (vec!["Stop"], "SELECTOR_NOT_FOUND"),
        ] {
            let err = find_target(&tree(&buttons), None, Some(&selector)).unwrap_err();
            assert!(err.message.starts_with(reason));
        }
        let mut disabled = tree(&["Start"]);
        disabled.elements[0].enabled = false;
        let err = find_target(&disabled, None, Some(&selector)).unwrap_err();
        assert_eq!(err.message, "ELEMENT_DISABLED");
    }

    #[test]
    fn old_eid_cannot_follow_a_replacement_or_a_moved_control() {
        let first = tree(&["Start", "Reset"]);
        let old = Some((&first, 1));
        for live in [tree(&["Stop", "Reset"]), tree(&["Reset", "Start"])] {
            let err = find_target(&live, old, None).unwrap_err();
            assert!(err.message.starts_with("TOCTOU_SNAPSHOT_STALE"));
        }
        let mut resized = first.clone();
        resized.display_w += 1;
        assert!(find_target(&resized, old, None).is_err());
        let mut reordered = first.clone();
        reordered.elements[0].eid = 8;
        assert!(find_target(&reordered, old, None).unwrap().is_some());
    }

    #[test]
    fn approval_cannot_move_to_another_matching_target() {
        let before = tree(&["Delete", "Clock"]);
        let query = Selector {
            text: Some("Delete".into()),
            ..Default::default()
        };
        for live in [
            tree(&["Clock", "Delete"]),
            tree(&["Delete", "Delete"]),
            tree(&["Clock"]),
        ] {
            assert!(
                ActionScreen::verify_approved(&before, &before.elements[0], &live, Some(&query))
                    .is_err()
            );
        }
        let other_changed = tree(&["Delete", "Timer"]);
        ActionScreen::verify_approved(&before, &before.elements[0], &other_changed, Some(&query))
            .unwrap();
    }

    #[test]
    fn verification_requires_the_requested_transition_and_counts_all_matches() {
        let dashboard = tree(&["Idle"]);
        let found = tree(&["Idle", "Search"]);
        let duplicate = tree(&["Search", "Search"]);
        let verify = |condition: &str, before: &CachedSnapshot, after: &CachedSnapshot| {
            let options: Feedback = serde_json::from_value(json!({
                "selector":{"text":"Search"}, "condition":condition, "limit":1
            }))
            .unwrap();
            options.validate().unwrap();
            verify_feedback(before, after, &options)
        };
        assert!(verify("appeared", &dashboard, &found).matched);
        assert!(!verify("appeared", &found, &duplicate).matched);
        assert!(verify("present", &found, &duplicate).matched);
        assert!(!verify("unique", &dashboard, &duplicate).matched);
        assert!(verify("unique", &duplicate, &found).matched);
        assert!(!verify("gone", &dashboard, &dashboard).matched);
        let gone = verify("gone", &duplicate, &dashboard);
        assert!(gone.matched);
        assert_eq!(gone.before_count, Some(2));
        let mut different = found.clone();
        different.foreground_pkg = "other".into();
        assert!(!same_layout(&dashboard, &different));
        different
            .foreground_pkg
            .clone_from(&dashboard.foreground_pkg);
        different.layout_id = Some("rotated".into());
        assert!(!same_layout(&dashboard, &different));
    }

    #[test]
    fn compact_feedback_is_bounded_and_can_match_unchanged_controls() {
        let before = tree(&["Start", "Timer"]);
        let after = tree(&["Stop", "Timer", "Reset"]);
        let mut options = Feedback {
            limit: Some(1),
            ..Default::default()
        };
        let v = delta(&before, &after, &options);
        assert_eq!(v["count"], 2);
        assert_eq!(v["removed_count"], 1);
        assert_eq!(v["truncated"], true);
        assert_eq!(v["elements"].as_array().unwrap().len(), 1);
        options.selector = Some(Selector {
            text: Some("Timer".into()),
            ..Default::default()
        });
        let v = delta(&before, &after, &options);
        assert_eq!(v["elements"][0]["text"], "Timer");
        assert_eq!(v["truncated"], false);
        assert_eq!(v["elements"][0]["eid"], 2);
        for bad in [
            json!({"image":true,"limit":1}),
            json!({"condition":"gone"}),
            json!({"condition":"editor","selector":{"enabled":true}}),
            json!({"condition":"editor","image":true}),
            json!({"condition":"editor","limit":1}),
            json!({"condition":"unique","selector":{"enabled":true},"image":true}),
            json!({"limit":0}),
            json!({"limit":33}),
            json!({"settle_ms":2001}),
            json!({"wait_ms":2001}),
            json!({"wait_ms":10,"image":true}),
            json!({"selector":{}}),
        ] {
            assert!(
                serde_json::from_value::<Feedback>(bad)
                    .unwrap()
                    .validate()
                    .is_err()
            );
        }
    }
}
