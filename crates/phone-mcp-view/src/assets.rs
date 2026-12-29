use std::borrow::Cow;

use anyhow::Result;
use gpui::{AssetSource, SharedString};

/// Use GPUI img for full-color artwork and svg for tintable controls.
pub struct ViewerAssets;

const ICON_BACK: &[u8] = br##"<svg xmlns="http://www.w3.org/2000/svg" width="24" height="24" viewBox="0 0 24 24" fill="none" stroke="#ffffff" stroke-width="2.2" stroke-linecap="round" stroke-linejoin="round"><path d="M19 12H5"/><path d="M12 19l-7-7 7-7"/></svg>"##;

const ICON_LOCK: &[u8] = br##"<svg xmlns="http://www.w3.org/2000/svg" width="24" height="24" viewBox="0 0 24 24" fill="none" stroke="#ffffff" stroke-width="2.1" stroke-linecap="round" stroke-linejoin="round"><rect x="4" y="11" width="16" height="10" rx="2.5"/><path d="M8 11V7a4 4 0 0 1 8 0v4"/></svg>"##;

const ICON_END_DISPLAY: &[u8] = br##"<svg xmlns="http://www.w3.org/2000/svg" width="24" height="24" viewBox="0 0 24 24" fill="none" stroke="#ffffff" stroke-width="1.9" stroke-linecap="round" stroke-linejoin="round"><path d="M10 16H4a2 2 0 0 1-2-2V5a2 2 0 0 1 2-2h14a2 2 0 0 1 2 2v3M8 16v4M5 20h6"/><path d="M13 13h10m-7 0v-2h4v2m-6 0 .7 8a1 1 0 0 0 1 1h4.6a1 1 0 0 0 1-1l.7-8M18 16v3"/></svg>"##;

const ICON_STOP: &[u8] = br##"<svg xmlns="http://www.w3.org/2000/svg" width="24" height="24" viewBox="0 0 24 24" fill="none" stroke="#ffffff" stroke-width="2.2" stroke-linecap="round" stroke-linejoin="round"><path d="M12 2.5v9"/><path d="M18.36 6.64a9 9 0 1 1-12.72 0"/></svg>"##;

const ICON_PHONE: &[u8] = br##"<svg xmlns="http://www.w3.org/2000/svg" width="24" height="24" viewBox="0 0 24 24" fill="none" stroke="#ffffff" stroke-width="2.1" stroke-linecap="round" stroke-linejoin="round"><rect x="6" y="2.5" width="12" height="19" rx="2.5"/><path d="M10.5 18.2h3"/></svg>"##;

const ICON_REFRESH: &[u8] = br##"<svg xmlns="http://www.w3.org/2000/svg" width="24" height="24" viewBox="0 0 24 24" fill="none" stroke="#ffffff" stroke-width="2.2" stroke-linecap="round" stroke-linejoin="round"><path d="M21 12a9 9 0 1 1-2.64-6.36"/><path d="M21 3v6h-6"/></svg>"##;

macro_rules! glyph {
    ($d:literal) => {{
        concat!(r##"<svg xmlns="http://www.w3.org/2000/svg" width="24" height="24" viewBox="0 0 24 24" fill="none" stroke="#fff" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round"><path d=""##,$d,r#""/></svg>"#).as_bytes()
    }};
}

pub const DISPLAY: &str = "artwork/display.svg";
pub const GATEWAY: &str = "artwork/gateway.svg";
pub const DISPLAY_SVG: &[u8] = include_bytes!("../../../artwork/display.svg");

const ALL_ICONS: &[(&str, &[u8])] = &[
    (DISPLAY, DISPLAY_SVG),
    (
        GATEWAY,
        include_bytes!("../../../packaging/linux/io.local.phonemcp.Gateway.svg"),
    ),
    ("panel/chats.svg", glyph!("M4 4h16v12H9l-5 4zM8 8h8M8 12h5")),
    (
        "panel/apps.svg",
        glyph!("M3 3h7v7H3zM14 3h7v7h-7zM3 14h7v7H3zM14 14h7v7h-7z"),
    ),
    ("panel/add.svg", glyph!("M12 4v16M4 12h16")),
    (
        "panel/code.svg",
        glyph!("M7 6l-5 6 5 6m10-12 5 6-5 6M14 4l-4 16"),
    ),
    ("panel/edit.svg", glyph!("M14 6l4 4M4 16L17 3l4 4L8 20H4z")),
    ("panel/check.svg", glyph!("M4 12l5 5L20 6")),
    ("panel/down.svg", glyph!("M6 9l6 6 6-6")),
    ("panel/up.svg", glyph!("M6 15l6-6 6 6")),
    ("panel/next.svg", glyph!("M4 12h16m-7-7 7 7-7 7")),
    ("panel/copy.svg", glyph!("M9 8h11v13H9zM15 8V3H4v13h5")),
    (
        "panel/qr.svg",
        glyph!("M3 3h6v6H3zM15 3h6v6h-6zM3 15h6v6H3zM13 13h3v4h5m-8 4h4m4 0v-1m0-7v1"),
    ),
    ("panel/pause.svg", glyph!("M5.5 5h4v14h-4zM14.5 5h4v14h-4z")),
    (
        "panel/usb.svg",
        glyph!(
            "M12 21V3m-3 3 3-3 3 3M12 17l-6-5V9m6 5 6-5V7m-1-1h2v2h-2zM5 8h2v2H5zM10 20a2 2 0 1 1 4 0 2 2 0 1 1-4 0"
        ),
    ),
    (
        "panel/screen.svg",
        glyph!("M4 4h16q2 0 2 2v9q0 2-2 2H4q-2 0-2-2V6q0-2 2-2ZM8 21h8m-4 0v-4"),
    ),
    (
        "panel/link.svg",
        glyph!("M8 15l8-7M10 7l3-3a5 5 0 0 1 7 7l-3 3M14 17l-3 3a5 5 0 0 1-7-7l3-3"),
    ),
    (
        "panel/battery.svg",
        glyph!("M3 6h14q2 0 2 2v8q0 2-2 2H3q-2 0-2-2V8q0-2 2-2Zm19 4v4M5 10v4m3-4v4m3-4v4"),
    ),
    (
        "panel/shield.svg",
        glyph!("M12 2 3.5 5v6q.5 7 8.5 11 8-4 8.5-11V5L12 2ZM8 12l3 3 5-6"),
    ),
    (
        "panel/person.svg",
        glyph!("M8 8a4 4 0 1 0 8 0 4 4 0 1 0-8 0ZM4 20q0-6 8-6t8 6"),
    ),
    (
        "panel/history.svg",
        glyph!("M3 11a9 9 0 1 1 2 7M3 5v6h5m4-4v6l3 2"),
    ),
    ("panel/close.svg", glyph!("M6 6l12 12M18 6 6 18")),
    ("panel/bolt.svg", glyph!("M14 2 4 14h7l-1 8 10-12h-7l1-8Z")),
    (
        "panel/exit.svg",
        glyph!("M10 4H4v16h6M9 12h12m-5-5 5 5-5 5"),
    ),
    (
        "panel/off.svg",
        glyph!("M4 4l16 16M3 11l1-1m3-3a9 9 0 0 1 14 4M7 15a7 7 0 0 1 6-2m-2 6q1-1 2 0"),
    ),
    ("icons/back.svg", ICON_BACK),
    (
        "icons/pointer.svg",
        glyph!("M4 3l16 8-7 2 4 7-3 1-4-7-5 5z"),
    ),
    (
        "icons/watch.svg",
        glyph!("M2 12q10-15 20 0Q12 27 2 12zM15 12a3 3 0 1 1-6 0 3 3 0 1 1 6 0"),
    ),
    (
        "icons/more.svg",
        glyph!(
            "M11 5a1 1 0 1 0 2 0a1 1 0 1 0-2 0M11 12a1 1 0 1 0 2 0a1 1 0 1 0-2 0M11 19a1 1 0 1 0 2 0a1 1 0 1 0-2 0"
        ),
    ),
    (
        "icons/pin.svg",
        glyph!("M15 3l6 6M16 4l-6 5-4 1-1 1 8 8 1-1 1-4 5-6M9 15l-6 6"),
    ),
    ("icons/lock.svg", ICON_LOCK),
    ("icons/end-display.svg", ICON_END_DISPLAY),
    ("icons/stop.svg", ICON_STOP),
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
    fn gallery_icons_keep_their_color_and_rounded_corners() {
        let renderer = SvgRenderer::new(Arc::new(ViewerAssets));
        for name in [DISPLAY, GATEWAY] {
            let bytes = ViewerAssets.load(name).unwrap().unwrap();
            let frame = renderer.render_single_frame(&bytes, 1.0).unwrap();
            let pixels = frame.as_bytes(0).unwrap().as_chunks::<4>().0;
            assert_eq!(pixels[0][3], 0);
            let green = pixels
                .iter()
                .filter(|[_, g, r, a]| *a == 255 && *g > 180 && *r < 100)
                .count();
            assert!(green > pixels.len() / 20, "{name} is missing its mascot");
        }
    }

    #[test]
    fn embedded_svg_assets_load_list_and_rasterize_non_empty_pixels() {
        let assets = ViewerAssets;
        let listed = assets.list("icons").unwrap();
        assert_eq!(listed.len(), 10);

        let renderer = SvgRenderer::new(Arc::new(ViewerAssets));
        for name in [
            "icons/back.svg",
            "icons/pointer.svg",
            "icons/watch.svg",
            "icons/more.svg",
            "icons/pin.svg",
            "icons/lock.svg",
            "icons/end-display.svg",
            "icons/stop.svg",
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
            let raw = rendered
                .as_bytes(0)
                .expect("rendered svg must have frame 0");
            let visible_pixels = raw.as_chunks::<4>().0.iter().filter(|px| px[3] > 0).count();
            assert!(
                visible_pixels > 40,
                "{name} rendered too few visible alpha pixels: {visible_pixels}"
            );
        }
        assert!(assets.load("icons/nonexistent.svg").unwrap().is_none());
    }
}
