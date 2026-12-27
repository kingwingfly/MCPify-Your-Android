mod assets;
mod client;
mod decoder;
#[cfg(target_os = "linux")]
mod panel;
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
use mimalloc::MiMalloc;
use phone_mcp_core::config::{DEFAULT_SERVER_NAME, ProxyConfig};
#[cfg(any(target_os = "macos", test))]
use rayon::prelude::*;
use tracing::{info, warn};

use crate::assets::ViewerAssets;
use crate::client::{ViewerClientConfig, start_viewer_backend};
use crate::ui::{
    DEFAULT_VD_HEIGHT, DEFAULT_VD_WIDTH, PhoneViewerApp, UiLocale, compute_fitted_window_size,
};

#[global_allocator]
static GLOBAL: MiMalloc = MiMalloc;

#[derive(Parser, Debug)]
#[command(
    name = "phone-mcp-view",
    about = "Cross-platform native CNSA 2.0 PQC mTLS VirtualDisplay viewer (gpui + FFmpeg, zero scrcpy)"
)]
struct Cli {
    /// Open the local Gateway management panel. --config selects gateway.toml.
    #[cfg(target_os = "linux")]
    #[arg(long, conflicts_with_all=["endpoint","pki_dir","ca_pin","server_name","auto_exit_when_empty"])]
    panel: bool,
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

    Ok(ViewerClientConfig::builder()
        .target_addr(target_addr)
        .server_name(server_name)
        .server_cert_sha384(server_cert_sha384)
        .ca_cert_path(ca_cert_path)
        .act_cert_path(act_cert_path)
        .act_key_path(act_key_path)
        .codec(codec)
        .bitrate(cli.bitrate.clamp(500_000, 20_000_000))
        .fps(cli.fps.clamp(10, 60))
        .build())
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
        if let Some(found) = available
            .iter()
            .find(|name| name.eq_ignore_ascii_case(wanted))
        {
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

fn parse_ui_locale(tag: &str) -> Option<UiLocale> {
    let lower = tag.trim().to_ascii_lowercase();
    if lower.is_empty() || lower == "c" || lower == "posix" {
        return None;
    }
    if lower.starts_with("zh") {
        Some(UiLocale::Zh)
    } else {
        Some(UiLocale::En)
    }
}

fn detect_system_locale() -> UiLocale {
    for key in ["LC_ALL", "LC_MESSAGES", "LANG"] {
        if let Ok(val) = std::env::var(key)
            && let Some(loc) = parse_ui_locale(&val)
        {
            return loc;
        }
    }
    #[cfg(target_os = "macos")]
    {
        use objc2_foundation::NSLocale;
        let langs = NSLocale::preferredLanguages();
        if let Some(first) = langs.firstObject() {
            if let Some(loc) = parse_ui_locale(&first.to_string()) {
                return loc;
            }
        }
    }
    UiLocale::En
}

/// Renders a crisp 256×256 anti-aliased Sunny Sky Crystal **Prism** squircle PNG in parallel
/// via `rayon` (matching Android Prism's joyful luminous rainbow-refraction identity).
#[cfg(any(target_os = "macos", test))]
fn render_prism_dock_icon_png() -> Option<Vec<u8>> {
    const SIZE: u32 = 256;
    let half = (SIZE as f32) * 0.5;
    // Standard macOS HIG icon inset (~10% transparent margin around the squircle)
    let r = (SIZE as f32) * 0.415;
    let n: f32 = 4.6;

    // Centered crystal prism vertices in normalized [-1, 1] icon coordinates
    let p_top = (-0.02_f32, -0.47_f32);
    let p_bl = (-0.46_f32, 0.36_f32);
    let p_br = (0.42_f32, 0.36_f32);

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

    // Vibrant 5-band Google-inspired rainbow light fan refracting out the right face
    type Ray = ((f32, f32), (f32, f32), [f32; 3]);
    const RAINBOW_RAYS: &[Ray] = &[
        ((0.08, -0.08), (0.94, -0.42), [234.0, 67.0, 53.0]), // #EA4335 Red
        ((0.10, -0.02), (0.95, -0.20), [251.0, 188.0, 4.0]), // #FBBC04 Amber
        ((0.12, 0.04), (0.95, 0.02), [52.0, 168.0, 83.0]),   // #34A853 Green
        ((0.14, 0.10), (0.94, 0.24), [66.0, 133.0, 244.0]),  // #4285F4 Blue
        ((0.16, 0.16), (0.90, 0.46), [168.0, 85.0, 247.0]),  // #A855F7 Violet
    ];

    let row_stride = (SIZE as usize) * 4;
    let mut pixels = vec![0u8; row_stride * (SIZE as usize)];

    pixels
        .par_chunks_exact_mut(row_stride)
        .enumerate()
        .for_each(|(y, row)| {
            let fy = (y as f32 + 0.5) - half;
            let ny = fy / r;
            for x in 0..(SIZE as usize) {
                let fx = (x as f32 + 0.5) - half;
                let nx = fx / r;

                let super_norm = (nx.abs().powf(n) + ny.abs().powf(n)).powf(1.0 / n);
                let sd_px = (super_norm - 1.0) * r;
                let mask_alpha = (0.5 - sd_px / 1.8).clamp(0.0, 1.0);
                if mask_alpha <= 0.0 {
                    continue;
                }

                // Bright sunlit sky-blue & morning-glow backdrop
                let diag = ((nx * 0.45 + ny * 0.55) * 0.5 + 0.5).clamp(0.0, 1.0);
                let mut col = [
                    246.0 * (1.0 - diag) + 186.0 * diag,
                    250.0 * (1.0 - diag) + 230.0 * diag,
                    255.0 * (1.0 - diag) + 253.0 * diag,
                    1.0,
                ];

                // Warm morning sunlight halo in upper-left corner
                let sun_d = ((nx + 0.62).powi(2) + (ny + 0.62).powi(2)).sqrt();
                let sun_glow = (1.0 - sun_d * 0.72).clamp(0.0, 1.0).powf(1.8);
                col = blend(col, [254.0, 240.0, 184.0, sun_glow * 0.78]);

                // Soft sky-blue radiance in lower-right
                let sky_d = ((nx - 0.58).powi(2) + (ny - 0.58).powi(2)).sqrt();
                let sky_glow = (1.0 - sky_d * 0.85).clamp(0.0, 1.0).powf(1.6);
                col = blend(col, [125.0, 211.0, 252.0, sky_glow * 0.42]);

                // Crisp white sunlit incoming beam on the left
                let p = (nx, ny);
                let d_in = dist_seg((-0.92, 0.14), (-0.12, 0.02), p);
                let in_halo = (1.0 - d_in / 0.09).clamp(0.0, 1.0).powf(2.0);
                let in_core = (1.0 - d_in / 0.036).clamp(0.0, 1.0);
                col = blend(col, [255.0, 251.0, 235.0, in_halo * 0.55]);
                col = blend(col, [255.0, 255.0, 255.0, in_core * 0.96]);

                // Vibrant 5-band refracted rainbow fan on the right
                for &(a, b, rgb_ray) in RAINBOW_RAYS {
                    let d = dist_seg(a, b, p);
                    let width = 0.042 + ((nx - a.0).max(0.0)) * 0.048;
                    let alpha = (1.0 - d / width).clamp(0.0, 1.0).powf(1.25);
                    col = blend(col, [rgb_ray[0], rgb_ray[1], rgb_ray[2], alpha * 0.88]);
                }

                // Luminous multi-faceted crystal glass prism triangle
                let e1 = edge_fn(p_top, p_br, p);
                let e2 = edge_fn(p_br, p_bl, p);
                let e3 = edge_fn(p_bl, p_top, p);
                let inside = e1 >= 0.0 && e2 >= 0.0 && e3 >= 0.0;
                let d_tri = dist_seg(p_top, p_br, p)
                    .min(dist_seg(p_br, p_bl, p))
                    .min(dist_seg(p_bl, p_top, p));

                // Soft grounded shadow right beneath the crystal
                if !inside {
                    let sh_d = dist_seg(
                        (p_bl.0 + 0.04, p_bl.1 + 0.05),
                        (p_br.0 + 0.04, p_br.1 + 0.05),
                        p,
                    );
                    let sh = (1.0 - sh_d / 0.11).clamp(0.0, 1.0).powf(2.0);
                    col = blend(col, [56.0, 102.0, 168.0, sh * 0.20]);
                }

                if inside {
                    let tri_a = (d_tri / 0.018).clamp(0.0, 1.0);
                    let right_facet = (((nx + 0.02) / 0.05) * 0.5 + 0.5).clamp(0.0, 1.0);
                    let vertical = ((ny + 0.47) / 0.83).clamp(0.0, 1.0);
                    // Left sunlit white-crystal facet vs right cool sky-crystal facet
                    let fr = 255.0 * (1.0 - right_facet) + 224.0 * right_facet;
                    let fg = 255.0 * (1.0 - right_facet) + 242.0 * right_facet;
                    let fb = 255.0 * (1.0 - right_facet) + 254.0 * right_facet;
                    col = blend(col, [fr, fg, fb, (0.90 - vertical * 0.14) * tri_a]);

                    // Internal prismatic cyan/indigo refraction shimmer
                    let shimmer = (1.0 - (ny - 0.10).abs() / 0.26).clamp(0.0, 1.0) * right_facet;
                    col = blend(col, [96.0, 165.0, 250.0, shimmer * 0.26 * tri_a]);

                    // Center crystal ridge specular line
                    let d_ridge = dist_seg(p_top, (-0.02, 0.36), p);
                    let ridge_a = (1.0 - d_ridge / 0.022).clamp(0.0, 1.0);
                    col = blend(col, [255.0, 255.0, 255.0, ridge_a * 0.80]);
                }

                // Crisp crystal glass bevel edge
                let edge_a = (1.0 - d_tri / 0.028).clamp(0.0, 1.0);
                col = blend(col, [255.0, 255.0, 255.0, edge_a * 0.96]);
                let outer_tint = (1.0 - (d_tri - 0.018).abs() / 0.022).clamp(0.0, 1.0);
                col = blend(col, [59.0, 130.0, 246.0, outer_tint * 0.24]);

                // Delicate white-sky outer squircle rim highlight
                let rim = (1.0 - ((sd_px + 2.2).abs() / 2.2)).clamp(0.0, 1.0);
                col = blend(col, [255.0, 255.0, 255.0, rim * 0.55]);

                let off = x * 4;
                row[off] = col[0].round().clamp(0.0, 255.0) as u8;
                row[off + 1] = col[1].round().clamp(0.0, 255.0) as u8;
                row[off + 2] = col[2].round().clamp(0.0, 255.0) as u8;
                row[off + 3] = (col[3] * mask_alpha * 255.0).round().clamp(0.0, 255.0) as u8;
            }
        });

    let img = image::RgbaImage::from_raw(SIZE, SIZE, pixels)?;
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
        info!(
            bytes = png_bytes.len(),
            "installed macOS Dock Prism application icon"
        );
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
    #[cfg(target_os = "linux")]
    if ["DISPLAY", "WAYLAND_DISPLAY"]
        .iter()
        .all(|key| std::env::var_os(key).is_none_or(|s| s.is_empty()))
    {
        bail!("Native preview requires a Wayland or X11 desktop session");
    }
    #[cfg(target_os = "linux")]
    if cli.panel {
        return panel::run(cli.config);
    }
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
            let locale = detect_system_locale();
            info!(?locale, "detected UI locale");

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
                        title: Some(SharedString::from(match locale {
                            UiLocale::Zh => "棱镜 · 虚拟副屏",
                            UiLocale::En => "Prism · VirtualDisplay",
                        })),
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
                            locale,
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
        assert_eq!(pick_cjk_font_family(&st_heiti), Some("STHeiti".to_string()));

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
        // Rounded squircle corner must be transparent; sunny backdrop bright; center prism opaque
        assert_eq!(img.get_pixel(0, 0)[3], 0);
        assert_eq!(img.get_pixel(128, 128)[3], 255);
        let bg = img.get_pixel(56, 56);
        assert!(bg[3] == 255 && bg[0] > 180 && bg[1] > 180 && bg[2] > 180);
    }

    #[test]
    fn parses_system_locale_tags_cleanly() {
        assert_eq!(parse_ui_locale("zh_CN.UTF-8"), Some(UiLocale::Zh));
        assert_eq!(parse_ui_locale("zh-Hans-CN"), Some(UiLocale::Zh));
        assert_eq!(parse_ui_locale("en_US.UTF-8"), Some(UiLocale::En));
        assert_eq!(parse_ui_locale("C"), None);
        assert_eq!(parse_ui_locale(""), None);
    }
}
