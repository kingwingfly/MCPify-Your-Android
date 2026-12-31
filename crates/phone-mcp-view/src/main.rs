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
    #[cfg(target_os = "linux")]
    #[arg(long, hide = true, conflicts_with_all = ["endpoint","panel"])]
    gateway_stdin: bool,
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

#[cfg(target_os = "linux")]
use phone_mcp_core::desktop::link::GatewayTarget;

#[cfg(target_os = "linux")]
fn next_gateway_address(reader: &mut impl std::io::BufRead) -> Result<GatewayTarget> {
    use std::io::{BufRead, Read};
    let mut line = String::new();
    reader.take(192).read_line(&mut line)?;
    let value = line
        .strip_suffix('\n')
        .context("missing Gateway endpoint")?;
    // A running older service may still supply a bare address. Never infer
    // a USB connection from a loopback address.
    let target = if value.starts_with('{') {
        serde_json::from_str::<GatewayTarget>(value)?
    } else {
        GatewayTarget::direct(value.parse()?)
    };
    if !target.valid() {
        bail!("invalid Gateway endpoint")
    }
    Ok(target)
}

#[cfg(target_os = "linux")]
fn gateway_addresses() -> Result<tokio::sync::watch::Receiver<GatewayTarget>> {
    let mut reader = std::io::BufReader::new(std::io::stdin());
    let (tx, rx) = tokio::sync::watch::channel(next_gateway_address(&mut reader)?);
    std::thread::Builder::new()
        .name("gateway-endpoints".into())
        .spawn(move || {
            while let Ok(addr) = next_gateway_address(&mut reader) {
                if tx.send(addr).is_err() {
                    break;
                }
            }
        })?;
    Ok(rx)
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

    let cfg = ViewerClientConfig::builder()
        .target_addr(target_addr)
        .server_name(server_name)
        .server_cert_sha384(server_cert_sha384)
        .ca_cert_path(ca_cert_path)
        .act_cert_path(act_cert_path)
        .act_key_path(act_key_path)
        .codec(codec)
        .bitrate(cli.bitrate.clamp(500_000, 20_000_000))
        .fps(cli.fps.clamp(10, 60));
    #[cfg(target_os = "linux")]
    let cfg = cfg.maybe_gateway(cli.gateway_stdin.then(gateway_addresses).transpose()?);
    Ok(cfg.build())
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

/// Reuse the viewer artwork with the transparent inset of a macOS Dock tile.
#[cfg(any(target_os = "macos", test))]
fn render_prism_dock_icon_png() -> Option<Vec<u8>> {
    use image::{RgbaImage, imageops};
    let renderer = gpui::SvgRenderer::new(std::sync::Arc::new(ViewerAssets));
    let icon = renderer
        .render_single_frame(assets::DISPLAY_SVG, 1.0)
        .ok()?;
    let size = icon.size(0);
    let mut rgba = icon.as_bytes(0)?.to_vec();
    // GPUI returns BGRA. Swapping red and blue is its own inverse.
    decoder::rgba_to_bgra_in_place(&mut rgba);
    let source = RgbaImage::from_raw(size.width.0 as u32, size.height.0 as u32, rgba)?;
    let tile = imageops::resize(&source, 212, 212, imageops::FilterType::Lanczos3);
    let mut img = RgbaImage::new(256, 256);
    imageops::overlay(&mut img, &tile, 22, 22);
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
                    #[cfg(target_os = "linux")]
                    app_id: Some("io.local.phonemcp.Viewer".into()),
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

    #[cfg(target_os = "linux")]
    #[test]
    fn gateway_pipe_only_accepts_complete_local_addresses() {
        let mut input = &b"127.0.0.1:45123\n10.20.30.4:8765\n"[..];
        assert_eq!(
            next_gateway_address(&mut input).unwrap().addr.to_string(),
            "127.0.0.1:45123"
        );
        assert_eq!(
            next_gateway_address(&mut input).unwrap().addr.to_string(),
            "10.20.30.4:8765"
        );
        let target = GatewayTarget {
            addr: "127.0.0.1:8765".parse().unwrap(),
            path: phone_mcp_core::desktop::link::LinkPath::Adb(
                phone_mcp_core::desktop::AdbLink::Usb,
            ),
        };
        let line = format!("{}\n", serde_json::to_string(&target).unwrap());
        assert!(next_gateway_address(&mut line.as_bytes()).unwrap() == target);
        for raw in [
            "{\"addr\":\"127.0.0.1:8765\",\"path\":\"lan\"}\n",
            "",
            "10.0.0.1:8765",
            "192.0.2.9:8765\n",
            "hostname:8765\n",
            "10.0.0.1:0\n",
        ] {
            assert!(next_gateway_address(&mut raw.as_bytes()).is_err());
        }
    }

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
        assert_eq!(img.get_pixel(0, 0)[3], 0);
        assert_eq!(img.get_pixel(128, 20)[3], 0);
        let head = img.get_pixel(128, 115);
        assert!(head[3] == 255 && head[1] > 180 && head[0] < 110);
        let sky = img.get_pixel(128, 45);
        assert!(sky[2] > sky[0] && sky[2] > sky[1]);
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
