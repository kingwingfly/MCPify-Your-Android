mod assets;
mod client;
mod decoder;
mod ui;

use std::borrow::Cow;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicI32, Ordering};

use anyhow::{Context, Result, anyhow, bail};
use clap::Parser;
use gpui::{
    App, AppContext, Bounds, QuitMode, SharedString, TitlebarOptions, WindowBounds, WindowOptions,
    px, size,
};
use phone_mcp_core::config::{DEFAULT_SERVER_NAME, ProxyConfig};
use tracing::{info, warn};

use crate::assets::ViewerAssets;
use crate::client::{ViewerClientConfig, start_viewer_backend};
use crate::ui::{
    DEFAULT_VD_HEIGHT, DEFAULT_VD_WIDTH, PhoneViewerApp, compute_fitted_window_size,
};

#[derive(Parser, Debug)]
#[command(
    name = "phone-mcp-view",
    about = "Cross-platform native CNSA 2.0 PQC mTLS VirtualDisplay viewer (gpui + FFmpeg, zero scrcpy)"
)]
struct Cli {
    /// Optional path to proxy.toml (provides default endpoint, PKI paths, and server pin)
    #[arg(long)]
    config: Option<PathBuf>,
    /// Daemon HTTPS endpoint URL (e.g. https://127.0.0.1:8765)
    #[arg(long)]
    endpoint: Option<String>,
    /// Directory containing ca-cert.pem, client-act-cert.pem, and client-act.key
    #[arg(long)]
    pki_dir: Option<PathBuf>,
    /// Expected server leaf certificate SHA-384 fingerprint (96 hex chars)
    #[arg(long)]
    ca_pin: Option<String>,
    /// TLS SNI server name (default: cas.phone-mcp.internal)
    #[arg(long)]
    server_name: Option<String>,
    /// Video codec: h264 (default) or hevc
    #[arg(long, default_value = "h264")]
    codec: String,
    /// Target hardware encoder bitrate in bps (clamped 500000..=20000000)
    #[arg(long, default_value_t = 6_000_000)]
    bitrate: u32,
    /// Target frame rate (clamped 10..=60)
    #[arg(long, default_value_t = 60)]
    fps: u32,
    /// Automatically exit cleanly when the daemon reports zero active VirtualDisplays
    #[arg(long, default_value_t = false)]
    auto_exit_when_empty: bool,
}

fn parse_endpoint_addr(endpoint: &str) -> Result<String> {
    let trimmed = endpoint.trim();
    let stripped = trimmed
        .strip_prefix("https://")
        .or_else(|| trimmed.strip_prefix("http://"))
        .unwrap_or(trimmed);
    let authority = stripped.split('/').next().unwrap_or("").trim();
    if authority.is_empty() {
        bail!("empty --endpoint authority in '{endpoint}'");
    }
    if authority.contains(':') {
        Ok(authority.to_string())
    } else {
        Ok(format!("{authority}:8765"))
    }
}

fn resolve_client_config(cli: &Cli) -> Result<ViewerClientConfig> {
    let base_cfg = match &cli.config {
        Some(path) => Some(ProxyConfig::load(path)?),
        None => None,
    };

    let target_addr = match &cli.endpoint {
        Some(ep) => parse_endpoint_addr(ep)?,
        None => base_cfg
            .as_ref()
            .map(|c| c.target_addr.clone())
            .unwrap_or_else(|| "127.0.0.1:8765".to_string()),
    };

    let server_name = cli
        .server_name
        .clone()
        .or_else(|| base_cfg.as_ref().map(|c| c.server_name.clone()))
        .unwrap_or_else(|| DEFAULT_SERVER_NAME.to_string());

    let server_cert_sha384 = cli
        .ca_pin
        .clone()
        .or_else(|| base_cfg.as_ref().map(|c| c.server_cert_sha384.clone()))
        .ok_or_else(|| anyhow!("missing --ca-pin (or --config proxy.toml)"))?;

    let (ca_cert_path, act_cert_path, act_key_path) = if let Some(ref pki) = cli.pki_dir {
        let ca = pki.join("ca-cert.pem");
        let act_cert = pki.join("client-act-cert.pem");
        let act_key = pki.join("client-act.key");
        if ca.is_file() && act_cert.is_file() && act_key.is_file() {
            (ca, act_cert, act_key)
        } else if let Some(ref base) = base_cfg {
            (
                base.ca_cert_path.clone(),
                base.act_cert_path
                    .clone()
                    .ok_or_else(|| anyhow!("act_cert_path missing in proxy.toml"))?,
                base.act_key_path
                    .clone()
                    .ok_or_else(|| anyhow!("act_key_path missing in proxy.toml"))?,
            )
        } else {
            (ca, act_cert, act_key)
        }
    } else if let Some(ref base) = base_cfg {
        (
            base.ca_cert_path.clone(),
            base.act_cert_path
                .clone()
                .ok_or_else(|| anyhow!("act_cert_path missing in proxy.toml"))?,
            base.act_key_path
                .clone()
                .ok_or_else(|| anyhow!("act_key_path missing in proxy.toml"))?,
        )
    } else {
        bail!("must supply either --config <proxy.toml> or --pki-dir <dir> --ca-pin <sha384>");
    };

    let codec = match cli.codec.trim().to_ascii_lowercase().as_str() {
        "hevc" | "h265" => "hevc".to_string(),
        _ => "h264".to_string(),
    };

    Ok(ViewerClientConfig {
        target_addr,
        server_name,
        server_cert_sha384,
        ca_cert_path,
        act_cert_path,
        act_key_path,
        codec,
        bitrate: cli.bitrate.clamp(500_000, 20_000_000),
        fps: cli.fps.clamp(10, 60),
    })
}

const PREFERRED_CJK_FONT_FAMILIES: &[&str] = &[
    "PingFang SC",
    "苹方-简",
    "Hiragino Sans GB",
    "冬青黑体简体中文",
    "Heiti SC",
    "黑体-简",
    "STHeiti",
    "Noto Sans CJK SC",
    "Microsoft YaHei",
    "SimHei",
];

const FALLBACK_CJK_FONT_PATTERNS: &[&str] = &[
    "pingfang",
    "苹方",
    "hiragino",
    "冬青",
    "heiti",
    "黑体",
    "noto sans cjk",
    "yahei",
    "微软雅黑",
];

fn pick_cjk_font_family(available: &[String]) -> Option<String> {
    for wanted in PREFERRED_CJK_FONT_FAMILIES {
        if let Some(found) = available.iter().find(|name| name.eq_ignore_ascii_case(wanted)) {
            return Some(found.clone());
        }
    }
    for pattern in FALLBACK_CJK_FONT_PATTERNS {
        if let Some(found) = available
            .iter()
            .find(|name| name.to_lowercase().contains(pattern))
        {
            return Some(found.clone());
        }
    }
    None
}

fn load_system_cjk_fonts(cx: &App) {
    let candidates: &[&str] = {
        #[cfg(target_os = "macos")]
        {
            &[
                "/System/Library/Fonts/PingFang.ttc",
                "/System/Library/Fonts/Hiragino Sans GB.ttc",
                "/System/Library/Fonts/STHeiti Medium.ttc",
                "/System/Library/Fonts/STHeiti Light.ttc",
            ]
        }
        #[cfg(target_os = "linux")]
        {
            &[
                "/usr/share/fonts/opentype/noto/NotoSansCJK-Regular.ttc",
                "/usr/share/fonts/noto-cjk/NotoSansCJK-Regular.ttc",
                "/usr/share/fonts/truetype/noto/NotoSansSC-Regular.otf",
                "/usr/share/fonts/wenquanyi/wqy-microhei/wqy-microhei.ttc",
            ]
        }
        #[cfg(target_os = "windows")]
        {
            &[
                "C:\\Windows\\Fonts\\msyh.ttc",
                "C:\\Windows\\Fonts\\simhei.ttf",
            ]
        }
        #[cfg(not(any(target_os = "macos", target_os = "linux", target_os = "windows")))]
        {
            &[]
        }
    };

    for path in candidates {
        if let Ok(bytes) = std::fs::read(path) {
            if let Err(e) = cx.text_system().add_fonts(vec![Cow::Owned(bytes)]) {
                warn!(font = path, error = %e, "failed to load system CJK font");
            } else {
                info!(font = path, "loaded system CJK font from disk");
                return;
            }
        }
    }
}

fn resolve_cjk_font_family(cx: &App) -> SharedString {
    // Check platform-registered fonts first (e.g. CoreText on macOS 15+ already registers
    // PingFang SC / 苹方-简 / Hiragino Sans GB natively even after PingFang.ttc moved to AssetsV2).
    let mut available = cx.text_system().all_font_names();
    if pick_cjk_font_family(&available).is_none() {
        load_system_cjk_fonts(cx);
        available = cx.text_system().all_font_names();
    }
    let chosen = match pick_cjk_font_family(&available) {
        Some(name) => name,
        None => {
            let sample: Vec<&str> = available.iter().take(20).map(String::as_str).collect();
            warn!(
                total_fonts = available.len(),
                sample = ?sample,
                "no preferred CJK font family matched; falling back to .SystemUIFont"
            );
            ".SystemUIFont".to_string()
        }
    };
    info!(font_family = %chosen, total_fonts = available.len(), "selected UI CJK font family");
    SharedString::from(chosen)
}

/// Renders a crisp 256×256 anti-aliased Obsidian + Indigo/Cyan Prism squircle PNG in memory
/// so macOS Dock and Cmd+Tab display a real native application icon (zero external binary blobs).
fn render_prism_dock_icon_png() -> Option<Vec<u8>> {
    const SIZE: u32 = 256;
    let mut img = image::RgbaImage::new(SIZE, SIZE);
    let half = (SIZE as f32) * 0.5;
    // Standard macOS HIG icon inset (~10% transparent margin around the squircle)
    let r = (SIZE as f32) * 0.415;
    let n: f32 = 4.6;

    // Equilateral-ish Prism triangle vertices in normalized [-1, 1] icon coordinates
    let p_top = (0.0_f32, -0.48_f32);
    let p_bl = (-0.46_f32, 0.36_f32);
    let p_br = (0.46_f32, 0.36_f32);

    fn edge_fn(a: (f32, f32), b: (f32, f32), p: (f32, f32)) -> f32 {
        (p.0 - a.0) * (b.1 - a.1) - (p.1 - a.1) * (b.0 - a.0)
    }

    fn dist_seg(a: (f32, f32), b: (f32, f32), p: (f32, f32)) -> f32 {
        let abx = b.0 - a.0;
        let aby = b.1 - a.1;
        let apx = p.0 - a.0;
        let apy = p.1 - a.1;
        let len2 = (abx * abx + aby * aby).max(1e-6);
        let t = ((apx * abx + apy * aby) / len2).clamp(0.0, 1.0);
        let cx = a.0 + t * abx;
        let cy = a.1 + t * aby;
        ((p.0 - cx).powi(2) + (p.1 - cy).powi(2)).sqrt()
    }

    fn blend(dst: [f32; 4], src: [f32; 4]) -> [f32; 4] {
        let sa = src[3].clamp(0.0, 1.0);
        let da = dst[3].clamp(0.0, 1.0);
        let out_a = sa + da * (1.0 - sa);
        if out_a <= 1e-6 {
            return [0.0; 4];
        }
        [
            (src[0] * sa + dst[0] * da * (1.0 - sa)) / out_a,
            (src[1] * sa + dst[1] * da * (1.0 - sa)) / out_a,
            (src[2] * sa + dst[2] * da * (1.0 - sa)) / out_a,
            out_a,
        ]
    }

    for y in 0..SIZE {
        for x in 0..SIZE {
            let fx = (x as f32 + 0.5) - half;
            let fy = (y as f32 + 0.5) - half;
            let nx = fx / r;
            let ny = fy / r;

            // Smooth superellipse (macOS squircle) signed distance approximation
            let super_norm = (nx.abs().powf(n) + ny.abs().powf(n)).powf(1.0 / n);
            let sd_px = (super_norm - 1.0) * r;
            let mask_alpha = (0.5 - sd_px / 1.8).clamp(0.0, 1.0);
            if mask_alpha <= 0.0 {
                img.put_pixel(x, y, image::Rgba([0, 0, 0, 0]));
                continue;
            }

            // Obsidian-indigo glass diagonal gradient background
            let grad = ((nx * 0.45 + ny * 0.55) * 0.5 + 0.5).clamp(0.0, 1.0);
            let mut col = [
                11.0 + grad * 14.0,
                15.0 + grad * 19.0,
                28.0 + grad * 32.0,
                1.0,
            ];

            // Subtle ambient indigo/cyan radial glow behind the prism
            let glow_d = ((nx - 0.05).powi(2) + (ny + 0.02).powi(2)).sqrt();
            let glow = (1.0 - glow_d * 1.15).clamp(0.0, 1.0).powf(2.0);
            col = blend(col, [56.0, 118.0, 238.0, glow * 0.28]);

            // Subtle inner squircle rim highlight
            let rim = (1.0 - ((sd_px + 2.4).abs() / 2.2)).clamp(0.0, 1.0);
            let rim_top = ((-ny * 0.5 + 0.5).clamp(0.0, 1.0) * 0.35 + 0.12) * rim;
            col = blend(col, [125.0, 211.0, 252.0, rim_top]);

            // Incoming light ray (left) & refracted cyan beam (right)
            let d_in = dist_seg((-0.82, 0.14), (-0.12, 0.02), (nx, ny));
            let in_beam = (1.0 - d_in / 0.032).clamp(0.0, 1.0);
            col = blend(col, [199.0, 210.0, 254.0, in_beam * 0.55]);

            let d_out1 = dist_seg((0.12, 0.0), (0.82, -0.18), (nx, ny));
            let out_beam1 = (1.0 - d_out1 / 0.036).clamp(0.0, 1.0);
            col = blend(col, [34.0, 211.0, 238.0, out_beam1 * 0.85]);

            let d_out2 = dist_seg((0.14, 0.05), (0.82, 0.08), (nx, ny));
            let out_beam2 = (1.0 - d_out2 / 0.032).clamp(0.0, 1.0);
            col = blend(col, [129.0, 140.0, 248.0, out_beam2 * 0.72]);

            // Crisp Prism triangle with two luminous glass facets
            let p = (nx, ny);
            let e1 = edge_fn(p_top, p_br, p);
            let e2 = edge_fn(p_br, p_bl, p);
            let e3 = edge_fn(p_bl, p_top, p);
            let inside = e1 >= 0.0 && e2 >= 0.0 && e3 >= 0.0;
            let d_tri = dist_seg(p_top, p_br, p)
                .min(dist_seg(p_br, p_bl, p))
                .min(dist_seg(p_bl, p_top, p));

            let tri_fill_alpha = if inside {
                (d_tri / 0.018).clamp(0.0, 1.0)
            } else {
                0.0
            };
            if tri_fill_alpha > 0.0 {
                // Split facet along center axis (left indigo glass, right cyan glass)
                let right_facet = ((nx / 0.06) * 0.5 + 0.5).clamp(0.0, 1.0);
                let vertical = ((ny + 0.48) / 0.84).clamp(0.0, 1.0);
                let fr = 99.0 * (1.0 - right_facet) + 34.0 * right_facet;
                let fg = 102.0 * (1.0 - right_facet) + 211.0 * right_facet;
                let fb = 241.0 * (1.0 - right_facet) + 238.0 * right_facet;
                let alpha = (0.88 - vertical * 0.22) * tri_fill_alpha;
                col = blend(col, [fr, fg, fb, alpha]);
            }

            // Razor-sharp translucent white-cyan triangle outline + center facet ridge
            let edge_alpha = (1.0 - d_tri / 0.026).clamp(0.0, 1.0);
            col = blend(col, [224.0, 242.0, 254.0, edge_alpha * 0.92]);
            if inside {
                let d_ridge = dist_seg(p_top, (0.0, 0.36), p);
                let ridge_alpha = (1.0 - d_ridge / 0.018).clamp(0.0, 1.0);
                col = blend(col, [241.0, 245.0, 249.0, ridge_alpha * 0.45]);
            }

            img.put_pixel(
                x,
                y,
                image::Rgba([
                    col[0].round().clamp(0.0, 255.0) as u8,
                    col[1].round().clamp(0.0, 255.0) as u8,
                    col[2].round().clamp(0.0, 255.0) as u8,
                    (col[3] * mask_alpha * 255.0).round().clamp(0.0, 255.0) as u8,
                ]),
            );
        }
    }

    let mut png = Vec::new();
    let mut cursor = std::io::Cursor::new(&mut png);
    img.write_to(&mut cursor, image::ImageFormat::Png).ok()?;
    Some(png)
}

#[cfg(target_os = "macos")]
fn install_macos_dock_icon() {
    use objc2::{AnyThread, MainThreadMarker};
    use objc2_app_kit::{NSApplication, NSImage};
    use objc2_foundation::NSData;

    let Some(mtm) = MainThreadMarker::new() else {
        return;
    };
    let Some(png_bytes) = render_prism_dock_icon_png() else {
        warn!("failed to synthesize Prism macOS dock icon PNG");
        return;
    };
    let ns_data = NSData::with_bytes(&png_bytes);
    if let Some(ns_img) = NSImage::initWithData(NSImage::alloc(), &ns_data) {
        let app = NSApplication::sharedApplication(mtm);
        unsafe {
            app.setApplicationIconImage(Some(&ns_img));
        }
        info!(bytes = png_bytes.len(), "installed macOS Dock Prism application icon");
    }
}

fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_writer(std::io::stderr)
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| "phone_mcp_view=info".into()),
        )
        .init();

    let cli = Cli::parse();
    let cfg = resolve_client_config(&cli)?;
    let auto_exit = cli.auto_exit_when_empty;

    info!(
        target = %cfg.target_addr,
        codec = %cfg.codec,
        bitrate = cfg.bitrate,
        fps = cfg.fps,
        auto_exit,
        "starting phone-mcp-view (CNSA 2.0 PQC mTLS)"
    );

    let backend = start_viewer_backend(cfg).context("failed to initialize PQC viewer backend")?;
    let backend_slot = std::cell::RefCell::new(Some(backend));
    let exit_code = Arc::new(AtomicI32::new(0));
    let exit_code_app = exit_code.clone();

    gpui_platform::application()
        .with_assets(ViewerAssets)
        .with_quit_mode(QuitMode::LastWindowClosed)
        .run(move |cx: &mut App| {
            #[cfg(target_os = "macos")]
            install_macos_dock_icon();
            let font_family = resolve_cjk_font_family(cx);

            let backend = backend_slot
                .borrow_mut()
                .take()
                .expect("backend already consumed");
            let exit_code_win = exit_code_app.clone();
            let display_dims = cx.primary_display().map(|d| {
                let b = d.bounds();
                (f32::from(b.size.width), f32::from(b.size.height))
            });
            let (init_w, init_h) =
                compute_fitted_window_size(DEFAULT_VD_WIDTH, DEFAULT_VD_HEIGHT, display_dims);
            let bounds = Bounds::centered(None, size(px(init_w), px(init_h)), cx);
            let opening = cx.open_window(
                WindowOptions {
                    window_bounds: Some(WindowBounds::Windowed(bounds)),
                    titlebar: Some(TitlebarOptions {
                        title: Some(SharedString::from("Phone MCP · VirtualDisplay")),
                        appears_transparent: false,
                        traffic_light_position: None,
                    }),
                    window_min_size: Some(size(px(340.0), px(280.0))),
                    ..Default::default()
                },
                move |window, cx| {
                    let entity = cx.new(|cx| {
                        PhoneViewerApp::new(
                            backend,
                            auto_exit,
                            exit_code_win,
                            font_family,
                            window,
                            cx,
                        )
                    });
                    let entity_close = entity.clone();
                    window.on_window_should_close(cx, move |window, cx| {
                        entity_close.update(cx, |this, _| this.shutdown_with_window(window));
                        true
                    });
                    entity
                },
            );
            cx.spawn(async move |cx| {
                if let Err(e) = opening.await {
                    warn!(error = %e, "failed to open phone-mcp-view window");
                    cx.update(|cx| cx.quit());
                }
            })
            .detach();
        });

    let code = exit_code.load(Ordering::SeqCst);
    if code != 0 {
        std::process::exit(code);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_endpoint_urls_cleanly() {
        assert_eq!(
            parse_endpoint_addr("https://127.0.0.1:8765").unwrap(),
            "127.0.0.1:8765"
        );
        assert_eq!(
            parse_endpoint_addr("https://cas.tailnet.ts.net:9443/internal").unwrap(),
            "cas.tailnet.ts.net:9443"
        );
        assert_eq!(
            parse_endpoint_addr("192.168.1.42").unwrap(),
            "192.168.1.42:8765"
        );
        assert!(parse_endpoint_addr("https://").is_err());
    }

    #[test]
    fn picks_preferred_cjk_font_family_in_priority_order() {
        let mac_fonts = vec![
            "Arial".into(),
            "Hiragino Sans GB".into(),
            "PingFang SC".into(),
            "Helvetica".into(),
        ];
        assert_eq!(
            pick_cjk_font_family(&mac_fonts),
            Some("PingFang SC".to_string())
        );

        let linux_fonts = vec!["DejaVu Sans".into(), "Noto Sans CJK SC".into()];
        assert_eq!(
            pick_cjk_font_family(&linux_fonts),
            Some("Noto Sans CJK SC".to_string())
        );

        let win_fonts = vec!["Segoe UI".into(), "Microsoft YaHei".into()];
        assert_eq!(
            pick_cjk_font_family(&win_fonts),
            Some("Microsoft YaHei".to_string())
        );

        let zh_cn_mac = vec!["Arial".into(), "黑体-简".into(), "苹方-简".into()];
        assert_eq!(
            pick_cjk_font_family(&zh_cn_mac),
            Some("苹方-简".to_string())
        );

        let st_heiti = vec!["Helvetica".into(), "STHeiti".into()];
        assert_eq!(
            pick_cjk_font_family(&st_heiti),
            Some("STHeiti".to_string())
        );

        let substr_fallback = vec!["Helvetica".into(), "PingFang HK".into()];
        assert_eq!(
            pick_cjk_font_family(&substr_fallback),
            Some("PingFang HK".to_string())
        );

        let none = vec!["Helvetica".into(), "Menlo".into()];
        assert_eq!(pick_cjk_font_family(&none), None);
    }

    #[test]
    fn renders_valid_256x256_prism_dock_icon_png() {
        let png = render_prism_dock_icon_png().expect("dock icon PNG must render");
        assert!(png.starts_with(b"\x89PNG\r\n\x1a\n"));
        let img = image::load_from_memory_with_format(&png, image::ImageFormat::Png)
            .expect("dock icon must decode")
            .into_rgba8();
        assert_eq!(img.dimensions(), (256, 256));
        // Rounded squircle corner must be transparent; center prism must be opaque
        assert_eq!(img.get_pixel(0, 0)[3], 0);
        assert_eq!(img.get_pixel(128, 128)[3], 255);
    }
}
