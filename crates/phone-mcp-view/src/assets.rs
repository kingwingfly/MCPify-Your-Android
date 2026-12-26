use std::borrow::Cow;

use anyhow::Result;
use gpui::{AssetSource, SharedString};

/// Embedded monochrome vector SVG icons rasterized as crisp HiDPI alpha masks by GPUI (`usvg`)
/// and tinted dynamically via `.text_color(...)`.
pub struct ViewerAssets;

const ICON_BACK: &[u8] = br##"<svg xmlns="http://www.w3.org/2000/svg" width="24" height="24" viewBox="0 0 24 24" fill="none" stroke="#ffffff" stroke-width="2.2" stroke-linecap="round" stroke-linejoin="round"><path d="M19 12H5"/><path d="M12 19l-7-7 7-7"/></svg>"##;

const ICON_LOCK: &[u8] = br##"<svg xmlns="http://www.w3.org/2000/svg" width="24" height="24" viewBox="0 0 24 24" fill="none" stroke="#ffffff" stroke-width="2.1" stroke-linecap="round" stroke-linejoin="round"><rect x="4" y="11" width="16" height="10" rx="2.5"/><path d="M8 11V7a4 4 0 0 1 8 0v4"/></svg>"##;

const ICON_UNLOCK: &[u8] = br##"<svg xmlns="http://www.w3.org/2000/svg" width="24" height="24" viewBox="0 0 24 24" fill="none" stroke="#ffffff" stroke-width="2.1" stroke-linecap="round" stroke-linejoin="round"><rect x="4" y="11" width="16" height="10" rx="2.5"/><path d="M8 11V7a4 4 0 0 1 7.4-2.1"/></svg>"##;

const ICON_CLOSE: &[u8] = br##"<svg xmlns="http://www.w3.org/2000/svg" width="24" height="24" viewBox="0 0 24 24" fill="none" stroke="#ffffff" stroke-width="2.3" stroke-linecap="round" stroke-linejoin="round"><path d="M18 6L6 18"/><path d="M6 6l12 12"/></svg>"##;

const ICON_STOP: &[u8] = br##"<svg xmlns="http://www.w3.org/2000/svg" width="24" height="24" viewBox="0 0 24 24" fill="none" stroke="#ffffff" stroke-width="2.2" stroke-linecap="round" stroke-linejoin="round"><path d="M12 2.5v9"/><path d="M18.36 6.64a9 9 0 1 1-12.72 0"/></svg>"##;

const ICON_PLAY: &[u8] = br##"<svg xmlns="http://www.w3.org/2000/svg" width="24" height="24" viewBox="0 0 24 24" fill="#ffffff"><path d="M7.5 4.8a1.2 1.2 0 0 1 1.82-1.03l11.2 7.2a1.2 1.2 0 0 1 0 2.06l-11.2 7.2A1.2 1.2 0 0 1 7.5 19.2V4.8z"/></svg>"##;

const ICON_PHONE: &[u8] = br##"<svg xmlns="http://www.w3.org/2000/svg" width="24" height="24" viewBox="0 0 24 24" fill="none" stroke="#ffffff" stroke-width="2.1" stroke-linecap="round" stroke-linejoin="round"><rect x="6" y="2.5" width="12" height="19" rx="2.5"/><path d="M10.5 18.2h3"/></svg>"##;

const ICON_REFRESH: &[u8] = br##"<svg xmlns="http://www.w3.org/2000/svg" width="24" height="24" viewBox="0 0 24 24" fill="none" stroke="#ffffff" stroke-width="2.2" stroke-linecap="round" stroke-linejoin="round"><path d="M21 12a9 9 0 1 1-2.64-6.36"/><path d="M21 3v6h-6"/></svg>"##;

const ALL_ICONS: &[(&str, &[u8])] = &[
    ("icons/back.svg", ICON_BACK),
    ("icons/lock.svg", ICON_LOCK),
    ("icons/unlock.svg", ICON_UNLOCK),
    ("icons/close.svg", ICON_CLOSE),
    ("icons/stop.svg", ICON_STOP),
    ("icons/play.svg", ICON_PLAY),
    ("icons/phone.svg", ICON_PHONE),
    ("icons/refresh.svg", ICON_REFRESH),
];

impl AssetSource for ViewerAssets {
    fn load(&self, path: &str) -> Result<Option<Cow<'static, [u8]>>> {
        for (k, bytes) in ALL_ICONS {
            if *k == path {
                return Ok(Some(Cow::Borrowed(*bytes)));
            }
        }
        Ok(None)
    }

    fn list(&self, path: &str) -> Result<Vec<SharedString>> {
        let prefix = path.trim_end_matches('/');
        let out = ALL_ICONS
            .iter()
            .filter(|(k, _)| prefix.is_empty() || k.starts_with(prefix))
            .map(|(k, _)| SharedString::from(*k))
            .collect();
        Ok(out)
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use gpui::SvgRenderer;

    use super::*;

    #[test]
    fn embedded_svg_assets_load_list_and_rasterize_non_empty_pixels() {
        let assets = ViewerAssets;
        let listed = assets.list("icons").unwrap();
        assert_eq!(listed.len(), 8);

        let renderer = SvgRenderer::new(Arc::new(ViewerAssets));
        for name in [
            "icons/back.svg",
            "icons/lock.svg",
            "icons/unlock.svg",
            "icons/close.svg",
            "icons/stop.svg",
            "icons/play.svg",
            "icons/phone.svg",
            "icons/refresh.svg",
        ] {
            let bytes = assets
                .load(name)
                .unwrap()
                .expect("expected embedded svg asset");
            let text = std::str::from_utf8(&bytes).unwrap();
            assert!(
                text.starts_with("<svg ")
                    && text.contains(r#"width="24" height="24""#)
                    && text.ends_with("</svg>"),
                "{name}"
            );

            let rendered = renderer
                .render_single_frame(&bytes, 2.0)
                .unwrap_or_else(|e| panic!("failed to rasterize {name}: {e}"));
            let raw = rendered.as_bytes(0).expect("rendered svg must have frame 0");
            let visible_pixels = raw.chunks_exact(4).filter(|px| px[3] > 0).count();
            assert!(
                visible_pixels > 40,
                "{name} rendered too few visible alpha pixels: {visible_pixels}"
            );
        }
        assert!(assets.load("icons/nonexistent.svg").unwrap().is_none());
    }
}
