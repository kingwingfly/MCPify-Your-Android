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
    ui_query::{self, Selector},
};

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
}

fn invalid(code: &'static str) -> McpError {
    McpError::invalid_request(code, None)
}

impl Feedback {
    pub(crate) fn validate(&self) -> Result<(), McpError> {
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

impl ActionScreen {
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
        if cached.is_none() && selector.is_none() && feedback.is_none_or(|f| f.image) {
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
        &self,
        state: &DaemonState,
        selector: Option<&Selector>,
    ) -> Result<(), McpError> {
        let (Some(before), Some(target)) = (&self.before, &self.target) else {
            return Ok(());
        };
        let live = ui_query::capture(state, before.display_id).await?;
        Self::verify_approved(before, target, &live, selector)
    }

    fn verify_approved(
        before: &CachedSnapshot,
        target: &UiElement,
        live: &CachedSnapshot,
        selector: Option<&Selector>,
    ) -> Result<(), McpError> {
        let fresh = find_target(live, None, selector)?;
        if live.display_id != before.display_id
            || live.foreground_pkg != before.foreground_pkg
            || live.layout_id != before.layout_id
            || (live.display_w, live.display_h) != (before.display_w, before.display_h)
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
            } else if let Some(before) = self.before {
                let deadline = tokio::time::Instant::now()
                    + Duration::from_millis(options.wait_ms.unwrap_or(0).into());
                loop {
                    if id > 0 && state.check_vd_human_control(id).is_err() {
                        break;
                    }
                    // A time budget stops further reads. Let an in-flight
                    // ShellHelper transaction finish on its shared channel.
                    let Ok(after) = ui_query::capture(state, id).await else {
                        break;
                    };
                    if id > 0 && state.check_vd_human_control(id).is_err() {
                        break;
                    }
                    if after.elements.is_empty() || before.elements.is_empty() {
                        value["feedback"] = json!({"available":false,"reason":"SCREEN_TREE_UNAVAILABLE",
                            "next":"inspect_result_do_not_replay"});
                        break;
                    }
                    let matched = options.selector.as_ref().map_or_else(
                        || ui_query::changed(&before, &after),
                        |selector| after.elements.iter().any(|el| selector.matches(el)),
                    );
                    let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
                    if !matched && remaining > Duration::from_millis(250) {
                        tokio::time::sleep(Duration::from_millis(150)).await;
                        continue;
                    }
                    let mut feedback = delta(&before, &after, options);
                    if options.wait_ms.unwrap_or(0) > 0 {
                        feedback["timed_out"] = (!matched).into();
                    }
                    if state.publish_snapshot(after).is_ok() {
                        value["feedback"] = feedback;
                    }
                    break;
                }
            }
        }
        let mut content = vec![ContentBlock::text(value.to_string())];
        content.extend(image);
        Ok(CallToolResult::success(content))
    }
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

fn delta(before: &CachedSnapshot, after: &CachedSnapshot, options: &Feedback) -> Value {
    let same_page = before.foreground_pkg == after.foreground_pkg
        && (before.display_w, before.display_h) == (after.display_w, after.display_h);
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
