use std::collections::{BTreeMap, VecDeque};
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use parking_lot::Mutex;
use phone_mcp_core::types::UiElement;
use serde::{Deserialize, Serialize};

const SNAPSHOT_TTL: Duration = Duration::from_secs(30);
const MAX_CACHED_SNAPSHOTS: usize = 8;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RawShellNode {
    #[serde(default)]
    pub c: Option<String>,
    #[serde(default)]
    pub t: Option<String>,
    #[serde(default)]
    pub d: Option<String>,
    #[serde(default)]
    pub id: Option<String>,
    #[serde(default)]
    pub b: [i32; 4],
    #[serde(default)]
    pub clk: bool,
    #[serde(default)]
    pub scr: bool,
    #[serde(default)]
    pub ed: bool,
    #[serde(default)]
    pub chk: Option<bool>,
    #[serde(default = "default_true")]
    pub en: bool,
    #[serde(default = "default_true")]
    pub vis: bool,
    #[serde(default)]
    pub depth: Option<u32>,
    #[serde(default)]
    pub parent: Option<i32>,
}

fn default_true() -> bool {
    true
}

#[derive(Debug, Clone, Copy)]
pub struct PruneOptions {
    pub max_depth: Option<u32>,
    pub interactive_only: bool,
    pub include_invisible: bool,
    pub max_nodes: usize,
}

impl Default for PruneOptions {
    fn default() -> Self {
        Self {
            max_depth: None,
            interactive_only: false,
            include_invisible: false,
            max_nodes: 250,
        }
    }
}

#[derive(Debug, Clone)]
#[allow(dead_code)]
pub struct CachedSnapshot {
    pub snapshot_id: String,
    pub layout_id: Option<String>,
    pub captured_at_ms: i64,
    pub display_id: u32,
    pub foreground_pkg: String,
    pub display_w: u32,
    pub display_h: u32,
    // Preserve the projection for comparisons against a later tree.
    pub options: PruneOptions,
    pub truncated: bool,
    pub elements: Vec<UiElement>,
    created_at: Instant,
}

// Share invalidation across all sessions. Snapshots from an unlisted app
// are visible only to the session holding that exact temporary grant.
struct SnapshotRow {
    ticket: Option<[u8; 16]>,
    snapshot: CachedSnapshot,
}

#[derive(Clone, Default)]
pub struct SnapshotCache {
    inner: Arc<Mutex<VecDeque<SnapshotRow>>>,
    temporary: Option<Arc<BTreeMap<String, [u8; 16]>>>,
}

impl SnapshotCache {
    pub(crate) fn scope(&mut self, tickets: BTreeMap<String, [u8; 16]>) {
        self.temporary = (!tickets.is_empty()).then(|| Arc::new(tickets));
    }

    fn ticket(&self, pkg: &str) -> Option<[u8; 16]> {
        self.temporary.as_ref()?.get(pkg).copied()
    }

    pub fn insert(&self, snapshot: CachedSnapshot) {
        let mut guard = self.inner.lock();
        let now = Instant::now();
        guard.retain(|s| now.duration_since(s.snapshot.created_at) <= SNAPSHOT_TTL);
        while guard.len() >= MAX_CACHED_SNAPSHOTS {
            guard.pop_front();
        }
        guard.push_back(SnapshotRow {
            ticket: self.ticket(&snapshot.foreground_pkg),
            snapshot,
        });
    }

    fn find(&self, matches: impl Fn(&CachedSnapshot) -> bool) -> Option<CachedSnapshot> {
        let mut guard = self.inner.lock();
        let now = Instant::now();
        guard.retain(|s| now.duration_since(s.snapshot.created_at) <= SNAPSHOT_TTL);
        guard
            .iter()
            .rev()
            .find(|row| {
                row.ticket == self.ticket(&row.snapshot.foreground_pkg) && matches(&row.snapshot)
            })
            .map(|row| row.snapshot.clone())
    }

    pub fn get(&self, snapshot_id: &str) -> Option<CachedSnapshot> {
        self.find(|s| s.snapshot_id == snapshot_id)
    }

    pub fn latest(&self) -> Option<CachedSnapshot> {
        self.find(|_| true)
    }

    pub fn latest_for_display(&self, display_id: u32) -> Option<CachedSnapshot> {
        self.find(|s| s.display_id == display_id)
    }

    pub fn clear_display(&self, display_id: u32) {
        self.inner
            .lock()
            .retain(|s| s.snapshot.display_id != display_id);
    }

    pub fn clear_non_primary_displays(&self) {
        self.inner.lock().retain(|s| s.snapshot.display_id == 0);
    }
}

pub fn make_snapshot(
    snapshot_id: String,
    captured_at_ms: i64,
    display_id: u32,
    foreground_pkg: String,
    display_w: u32,
    display_h: u32,
    elements: Vec<UiElement>,
) -> CachedSnapshot {
    CachedSnapshot {
        snapshot_id,
        layout_id: None,
        captured_at_ms,
        display_id,
        foreground_pkg,
        display_w,
        display_h,
        options: PruneOptions::default(),
        truncated: false,
        elements,
        created_at: Instant::now(),
    }
}

pub fn short_class_name(full: &str) -> String {
    full.rsplit('.').next().unwrap_or(full).to_string()
}

fn non_empty(s: Option<&str>) -> Option<String> {
    s.map(str::trim)
        .filter(|v| !v.is_empty())
        .map(ToOwned::to_owned)
}

fn valid_bounds(b: [i32; 4]) -> bool {
    b[2] > b[0] && b[3] > b[1]
}

fn bounds_contains(outer: [i32; 4], inner: [i32; 4]) -> bool {
    outer[0] <= inner[0] && outer[1] <= inner[1] && outer[2] >= inner[2] && outer[3] >= inner[3]
}

/// Prune flat pre-order nodes returned by ShellHelper `dump` JSON.
/// Hoists clickable flag from parent containers onto contained text/desc nodes so
/// interactive leaf labels stay clickable even when Android attaches OnClickListener
/// to a surrounding LinearLayout/FrameLayout.
/// Report truncation only when another node passes all the same filters.
pub fn prune_shell_nodes(raw: &[RawShellNode], opts: PruneOptions) -> (Vec<UiElement>, bool) {
    let max_nodes = opts.max_nodes.clamp(1, 1000);
    let has_parent_links = raw.iter().any(|n| n.parent.is_some());

    // Compute exact clickable inheritance via parent pointers when available,
    // or bounding-box containment fallback otherwise.
    let mut ancestor_clickable = vec![false; raw.len()];
    let mut clickable_containers: Vec<[i32; 4]> = Vec::new();
    if has_parent_links {
        for (i, n) in raw.iter().enumerate() {
            let mut cur = n.parent;
            let mut hops = 0usize;
            while let Some(pidx) = cur {
                if pidx < 0 || (pidx as usize) >= raw.len() || hops > 64 {
                    break;
                }
                if raw[pidx as usize].clk {
                    ancestor_clickable[i] = true;
                    break;
                }
                cur = raw[pidx as usize].parent;
                hops += 1;
            }
        }
    } else {
        for n in raw {
            if n.clk
                && valid_bounds(n.b)
                && non_empty(n.t.as_deref()).is_none()
                && non_empty(n.d.as_deref()).is_none()
            {
                clickable_containers.push(n.b);
            }
        }
    }

    let mut out = Vec::with_capacity(raw.len().min(max_nodes));
    for (idx, n) in raw.iter().enumerate() {
        if !opts.include_invisible && !n.vis {
            continue;
        }
        if let (Some(max_d), Some(d)) = (opts.max_depth, n.depth)
            && d > max_d
        {
            continue;
        }
        if !valid_bounds(n.b) {
            continue;
        }

        let text = non_empty(n.t.as_deref());
        let desc = non_empty(n.d.as_deref());
        let res_id = non_empty(n.id.as_deref()).map(|id| {
            id.split_once(":id/")
                .map(|(_, short)| short.to_string())
                .unwrap_or(id)
        });

        let has_content = text.is_some() || desc.is_some();
        let hoisted_clickable = n.clk
            || (has_content
                && (ancestor_clickable[idx]
                    || clickable_containers
                        .iter()
                        .any(|c| bounds_contains(*c, n.b))));
        let is_interactive = hoisted_clickable || n.scr || n.ed;

        // Drop empty non-interactive layout wrappers
        if !has_content && !is_interactive {
            continue;
        }
        if opts.interactive_only && !is_interactive {
            continue;
        }
        // Drop empty clickable wrapper if a text/desc child inside it carries the hoisted click
        if !has_content && n.clk && !n.scr && !n.ed {
            let has_labeled_child = raw.iter().enumerate().any(|(j, other)| {
                if j == idx {
                    return false;
                }
                let labeled = non_empty(other.t.as_deref()).is_some()
                    || non_empty(other.d.as_deref()).is_some();
                if !labeled {
                    return false;
                }
                if has_parent_links {
                    let mut cur = other.parent;
                    let mut hops = 0usize;
                    while let Some(pidx) = cur {
                        if pidx == idx as i32 {
                            return true;
                        }
                        if pidx < 0 || (pidx as usize) >= raw.len() || hops > 64 {
                            break;
                        }
                        cur = raw[pidx as usize].parent;
                        hops += 1;
                    }
                    false
                } else {
                    valid_bounds(other.b) && other.b != n.b && bounds_contains(n.b, other.b)
                }
            });
            if has_labeled_child {
                continue;
            }
        }

        if out.len() >= max_nodes {
            return (out, true);
        }
        let eid = (out.len() + 1) as u32;
        out.push(UiElement {
            eid,
            class_short: short_class_name(n.c.as_deref().unwrap_or("View")),
            text,
            desc,
            res_id,
            bounds: n.b,
            center: [(n.b[0] + n.b[2]) / 2, (n.b[1] + n.b[3]) / 2],
            clickable: hoisted_clickable,
            scrollable: n.scr,
            editable: n.ed,
            checked: n.chk,
            enabled: n.en,
        });
    }
    (out, false)
}

/// Parse & prune fallback `/system/bin/uiautomator dump --compressed /dev/stdout` XML.
pub fn parse_uiautomator_xml(
    xml_raw: &str,
    opts: PruneOptions,
) -> Result<(String, Vec<UiElement>, bool)> {
    let xml = xml_raw.trim_start();
    if !xml.starts_with("<?xml") && !xml.starts_with("<hierarchy") {
        bail!(
            "uiautomator output is not XML (prefix: {:?})",
            xml.chars().take(64).collect::<String>()
        );
    }
    // Strip trailing "UI hierchary dumped to: /dev/stdout" if present after </hierarchy>
    let xml_clean = match xml.rfind("</hierarchy>") {
        Some(idx) => &xml[..idx + "</hierarchy>".len()],
        None => xml,
    };

    let doc = roxmltree::Document::parse(xml_clean).context("parse uiautomator XML")?;
    let mut raw_nodes = Vec::new();
    let mut pkg = String::new();

    for node in doc.descendants() {
        if !node.is_element() || node.tag_name().name() != "node" {
            continue;
        }
        if pkg.is_empty()
            && let Some(p) = node.attribute("package")
            && !p.is_empty()
        {
            pkg = p.to_string();
        }
        let depth = node.ancestors().count().saturating_sub(2) as u32;
        let bounds = node
            .attribute("bounds")
            .and_then(parse_bounds_str)
            .unwrap_or([0, 0, 0, 0]);
        let ancestor_clickable = node
            .ancestors()
            .skip(1)
            .any(|a| a.attribute("clickable") == Some("true"));
        let self_clickable = node.attribute("clickable") == Some("true");
        let class_name = node.attribute("class").map(ToOwned::to_owned);
        let editable = class_name
            .as_deref()
            .is_some_and(|c| c.contains("EditText"));
        let checked = node.attribute("checkable").and_then(|c| {
            if c == "true" {
                Some(node.attribute("checked") == Some("true"))
            } else {
                None
            }
        });

        raw_nodes.push(RawShellNode {
            c: class_name,
            t: node.attribute("text").map(ToOwned::to_owned),
            d: node.attribute("content-desc").map(ToOwned::to_owned),
            id: node.attribute("resource-id").map(ToOwned::to_owned),
            b: bounds,
            clk: self_clickable || ancestor_clickable,
            scr: node.attribute("scrollable") == Some("true"),
            ed: editable,
            chk: checked,
            en: node.attribute("enabled") != Some("false"),
            vis: true,
            depth: Some(depth),
            parent: None,
        });
    }

    let (elements, truncated) = prune_shell_nodes(&raw_nodes, opts);
    Ok((pkg, elements, truncated))
}

pub fn parse_bounds_str(s: &str) -> Option<[i32; 4]> {
    // Format: "[x1,y1][x2,y2]"
    let inner = s.strip_prefix('[')?.strip_suffix(']')?;
    let (a, b) = inner.split_once("][")?;
    let (x1, y1) = a.split_once(',')?;
    let (x2, y2) = b.split_once(',')?;
    Some([
        x1.parse().ok()?,
        y1.parse().ok()?,
        x2.parse().ok()?,
        y2.parse().ok()?,
    ])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn prunes_empty_wrappers_and_hoists_clickable() {
        let nodes = vec![
            RawShellNode {
                c: Some("android.widget.FrameLayout".into()),
                t: None,
                d: None,
                id: None,
                b: [0, 0, 1080, 2340],
                clk: false,
                scr: false,
                ed: false,
                chk: None,
                en: true,
                vis: true,
                depth: Some(0),
                parent: Some(-1),
            },
            RawShellNode {
                c: Some("android.widget.LinearLayout".into()),
                t: None,
                d: None,
                id: None,
                b: [100, 200, 500, 300],
                clk: true,
                scr: false,
                ed: false,
                chk: None,
                en: true,
                vis: true,
                depth: Some(1),
                parent: Some(0),
            },
            RawShellNode {
                c: Some("android.widget.TextView".into()),
                t: Some("设置".into()),
                d: None,
                id: Some("com.android.launcher3:id/label".into()),
                b: [120, 220, 480, 280],
                clk: false,
                scr: false,
                ed: false,
                chk: None,
                en: true,
                vis: true,
                depth: Some(2),
                parent: Some(1),
            },
        ];

        let (elems, truncated) = prune_shell_nodes(&nodes, PruneOptions::default());
        assert!(!truncated);
        assert_eq!(elems.len(), 1);
        assert_eq!(elems[0].eid, 1);
        assert_eq!(elems[0].class_short, "TextView");
        assert_eq!(elems[0].text.as_deref(), Some("设置"));
        assert_eq!(elems[0].res_id.as_deref(), Some("label"));
        assert!(elems[0].clickable);
        assert_eq!(elems[0].center, [300, 250]);
    }

    #[test]
    fn only_an_omitted_match_truncates_the_projection() {
        let label: RawShellNode = serde_json::from_str(r#"{"t":"A","b":[0,0,9,9]}"#).unwrap();
        for limit in [1, 1000] {
            let opts = PruneOptions {
                max_nodes: limit,
                ..Default::default()
            };
            let mut nodes = vec![label.clone(); limit];
            nodes.push(RawShellNode {
                vis: false,
                ..label.clone()
            });
            assert!(!prune_shell_nodes(&nodes, opts).1);
            nodes.push(label.clone());
            let (visible, truncated) = prune_shell_nodes(&nodes, opts);
            assert!(truncated);
            assert_eq!(visible.len(), limit);
        }
    }

    #[test]
    fn parses_uiautomator_xml_and_strips_footer() {
        let xml = r#"<?xml version='1.0' encoding='UTF-8' standalone='yes' ?>
<hierarchy rotation="0">
  <node index="0" text="" resource-id="" class="android.widget.FrameLayout" package="com.android.launcher3" content-desc="" checkable="false" checked="false" clickable="true" enabled="true" scrollable="false" bounds="[0,0][1080,2340]">
    <node index="0" text="微信" resource-id="com.android.launcher3:id/icon" class="android.widget.TextView" package="com.android.launcher3" content-desc="微信" checkable="false" checked="false" clickable="false" enabled="true" scrollable="false" bounds="[40,400][240,600]" />
  </node>
</hierarchy>UI hierchary dumped to: /dev/stdout"#;

        let (pkg, elems, truncated) = parse_uiautomator_xml(xml, PruneOptions::default()).unwrap();
        assert!(!truncated);
        assert_eq!(pkg, "com.android.launcher3");
        assert_eq!(elems.len(), 1);
        assert_eq!(elems[0].text.as_deref(), Some("微信"));
        assert!(elems[0].clickable);
        assert_eq!(elems[0].center, [140, 500]);
    }

    #[test]
    fn rejects_non_xml_error_banner() {
        let err =
            parse_uiautomator_xml("ERROR: could not get idle state.", PruneOptions::default());
        assert!(err.is_err());
    }
}
