use std::cell::Cell;
use std::collections::HashMap;
use std::ops::Range;
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::{AtomicI32, Ordering};
use std::time::{Duration, Instant};

use gpui::{
    AnyView, App, AppContext, Bounds, Context, ElementInputHandler, EntityInputHandler,
    FocusHandle, Focusable, IntoElement, KeyDownEvent, MouseButton, MouseDownEvent, MouseMoveEvent,
    MouseUpEvent, ObjectFit, Pixels, Point, Render, RenderImage, ScrollDelta, ScrollEvent,
    SharedString, UTF16Selection, Window, WindowAppearance, canvas, div, img, point, prelude::*,
    px, rgb, rgba, size, svg,
};
use phone_mcp_core::types::{VdHandoff, VirtualDisplayInfo};

use crate::assets::DISPLAY;
use crate::client::{
    ConnState, ControlAction, StreamBlock, ViewerBackendHandle, ViewerCommand, ViewerEvent,
};
#[cfg(target_os = "macos")]
use crate::decoder::SendablePixelBuffer;
use crate::decoder::{DecodedFrame, map_window_point_to_vd, rgba_to_bgra_in_place};

/// Dedicated process exit code when `--auto-exit-when-empty` closes cleanly on an empty VD list.
/// A manual close alone should silence auto-preview for the current displays.
pub const EXIT_CODE_AUTO_EMPTY: i32 = 42;

/// Fixed top toolbar height in logical pixels so viewport height = `window_content_h - TOOLBAR_HEIGHT_PX`.
pub const TOOLBAR_HEIGHT_PX: f32 = 44.0;
pub const DEFAULT_VD_WIDTH: u32 = 1080;
pub const DEFAULT_VD_HEIGHT: u32 = 2340;
const MIN_WINDOW_WIDTH_PX: f32 = 340.0;
const DEFAULT_MAX_WINDOW_HEIGHT_PX: f32 = 850.0;
const MAX_ICON_CACHE_ENTRIES: usize = 24;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UiLocale {
    Zh,
    En,
}

impl UiLocale {
    fn conn_status(self, state: ConnState) -> String {
        match (self, state) {
            (Self::Zh, ConnState::Connecting) => "正在连接…".into(),
            (Self::Zh, ConnState::Connected) => "已连接 · CNSA 2.0".into(),
            (Self::Zh, ConnState::WaitingForPhone) => "等待手机连接…".into(),
            (Self::Zh, ConnState::Rejected(code)) => format!("连接被拒 (HTTP {code})"),
            (Self::En, ConnState::Connecting) => "Connecting…".into(),
            (Self::En, ConnState::Connected) => "Connected · CNSA 2.0".into(),
            (Self::En, ConnState::WaitingForPhone) => "Waiting for phone…".into(),
            (Self::En, ConnState::Rejected(code)) => format!("Rejected (HTTP {code})"),
        }
    }

    fn fallback_vd_name(self) -> &'static str {
        match self {
            Self::Zh => "副屏",
            Self::En => "Display",
        }
    }

    fn tip_back(self) -> &'static str {
        match self {
            Self::Zh => "返回",
            Self::En => "Back",
        }
    }

    fn destroy_display(self) -> &'static str {
        match self {
            Self::Zh => "销毁副屏",
            Self::En => "Destroy virtual display",
        }
    }

    fn close_viewer(self) -> &'static str {
        match self {
            Self::Zh => "关闭投屏窗口，保留手机副屏",
            Self::En => "Close viewer · Keep virtual display",
        }
    }

    fn destroy_dialog(self) -> (&'static str, &'static str, &'static str) {
        match self {
            Self::Zh => (
                "销毁这个副屏？",
                "副屏中的应用任务将结束，手机上的气泡也会消失。未保存的内容可能丢失。MCP 连接会保留。",
                "取消",
            ),
            Self::En => (
                "Destroy this virtual display?",
                "This closes the app on this display and removes its Bubble. Unsaved changes may be lost. MCP stays connected.",
                "Cancel",
            ),
        }
    }

    fn tip_relaunch(self) -> &'static str {
        match self {
            Self::Zh => "重新打开",
            Self::En => "Relaunch App",
        }
    }

    fn exited_heading(self, label: &str) -> String {
        match self {
            Self::Zh => format!("{label} 已退出"),
            Self::En => format!("{label} exited"),
        }
    }

    fn exited_subtitle(self) -> &'static str {
        match self {
            Self::Zh => "虚拟副屏无系统桌面，按返回键已退出当前应用",
            Self::En => "Virtual displays have no launcher; Back exited the app",
        }
    }

    fn paused_card(self) -> (&'static str, &'static str) {
        match self {
            Self::En => (
                "Remote Control Paused",
                "The phone owner can resume control in Prism.",
            ),
            Self::Zh => ("远程操控已熔断暂停", "手机主人可在棱镜中恢复操控"),
        }
    }

    fn stream_card(self, reason: StreamBlock) -> (&'static str, &'static str) {
        match (self, reason) {
            (Self::En, StreamBlock::Checking) => ("Stream paused", "Checking display access…"),
            (Self::Zh, StreamBlock::Checking) => ("投屏已暂停", "正在检查副屏访问权限…"),
            (Self::En, StreamBlock::Locked) => {
                ("Phone locked", "Unlock the phone to resume this display.")
            }
            (Self::Zh, StreamBlock::Locked) => ("手机已锁屏", "请解锁手机以恢复此副屏"),
            (Self::En, StreamBlock::VerifyDesktop(_)) => (
                "Check the code on your phone",
                "Only choose Keep casting if the codes match.",
            ),
            (Self::Zh, StreamBlock::VerifyDesktop(_)) => {
                ("请核对手机上的数字", "数字相同才可选择「接手并保持投屏」")
            }
            (Self::En, StreamBlock::Assistance) => (
                "Waiting for the phone owner",
                "Video and input are paused during assistance.",
            ),
            (Self::Zh, StreamBlock::Assistance) => ("等待机主协助", "协助期间已暂停投屏和远程操作"),
            (Self::En, StreamBlock::Sensitive) => (
                "Privacy Shield Active",
                "Protected content. Video and input are paused.",
            ),
            (Self::Zh, StreamBlock::Sensitive) => {
                ("隐私保护盾已触发", "检测到受保护的内容，视频流与操控已暂停")
            }
            (Self::En, StreamBlock::Denied) => {
                ("Display access denied", "Video and input are paused.")
            }
            (Self::Zh, StreamBlock::Denied) => ("副屏访问被拒绝", "视频流与操控已暂停"),
        }
    }

    fn control_error(self, action: ControlAction) -> &'static str {
        match (self, action) {
            (Self::En, ControlAction::Input) => "Input stopped. Back to view only.",
            (Self::Zh, ControlAction::Input) => "操作未完成，已切回观看",
            (Self::En, ControlAction::Close) => "Could not destroy the virtual display",
            (Self::Zh, ControlAction::Close) => "销毁副屏失败",
            (Self::En, ControlAction::Relaunch) => "Could not relaunch the app",
            (Self::Zh, ControlAction::Relaunch) => "重新打开失败",
            (Self::En, ControlAction::PhoneInUse) => "Leave the app on your phone first",
            (Self::Zh, ControlAction::PhoneInUse) => "请先在手机主屏切走这个应用",
            (Self::En, ControlAction::Reopen) => "Can't reopen now. Check your phone.",
            (Self::Zh, ControlAction::Reopen) => "暂时无法重新打开，请检查手机状态",
        }
    }

    fn handoff_card(self, pending: bool) -> (&'static str, &'static str, &'static str) {
        match self {
            Self::En => (
                "Moved to your phone",
                "Remote control stopped. Switch away from the app on your phone to reopen it here.",
                if pending {
                    "Reopening…"
                } else {
                    "Reopen on virtual display"
                },
            ),
            Self::Zh => (
                "应用已转到手机",
                "远程控制已停止。在手机主屏切走该应用后，可以在这里重新打开。",
                if pending {
                    "正在重新打开…"
                } else {
                    "在副屏重新打开"
                },
            ),
        }
    }

    fn waiting_msg(self, empty: bool) -> &'static str {
        match (self, empty) {
            (Self::Zh, true) => "等待后台虚拟副屏启动…",
            (Self::Zh, false) => "正在建立 CNSA 2.0 硬件视频流…",
            (Self::En, true) => "Waiting for virtual display…",
            (Self::En, false) => "Starting CNSA 2.0 hardware stream…",
        }
    }
}

/// Adaptive Day/Night Google Material 3 + Apple macOS surface palette driven by `window.appearance()`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct ThemePalette {
    is_dark: bool,
    bg_root: u32,
    bg_toolbar: u32,
    bg_surface: u32,
    bg_tab_active: u32,
    bg_tab_hover: u32,
    bg_btn_hover: u32,
    border_subtle: u32,
    border_control: u32,
    accent_primary: u32,
    accent_primary_hover: u32,
    accent_dot: u32,
    amber_bg: u32,
    amber_bg_hover: u32,
    amber_border: u32,
    amber_fg: u32,
    rose_bg_hover: u32,
    rose_fg: u32,
    stop_bg: u32,
    stop_fg: u32,
    icon_primary: u32,
    text_primary: u32,
    text_muted: u32,
}

impl ThemePalette {
    fn from_appearance(appearance: WindowAppearance) -> Self {
        match appearance {
            WindowAppearance::Light | WindowAppearance::VibrantLight => Self {
                is_dark: false,
                bg_root: 0xF1F5F9,
                bg_toolbar: 0xF7F9FC,
                bg_surface: 0xFFFFFF,
                bg_tab_active: 0xE6EEF8,
                bg_tab_hover: 0xEEF2F8,
                bg_btn_hover: 0xE5ECF6,
                border_subtle: 0xE2E8F0,
                border_control: 0xCBD5E1,
                accent_primary: 0x1A73E8,
                accent_primary_hover: 0x1557B0,
                accent_dot: 0x1A73E8,
                amber_bg: 0xFEF3C7,
                amber_bg_hover: 0xFDE68A,
                amber_border: 0xF59E0B,
                amber_fg: 0xB45309,
                rose_bg_hover: 0xFEE2E2,
                rose_fg: 0xDC2626,
                stop_bg: 0xFEE2E2,
                stop_fg: 0xDC2626,
                icon_primary: 0x1E293B,
                text_primary: 0x0F172A,
                text_muted: 0x64748B,
            },
            WindowAppearance::Dark | WindowAppearance::VibrantDark => Self {
                is_dark: true,
                bg_root: 0x0B0D12,
                bg_toolbar: 0x11151E,
                bg_surface: 0x181D29,
                bg_tab_active: 0x1E2534,
                bg_tab_hover: 0x19202E,
                bg_btn_hover: 0x252F42,
                border_subtle: 0x222B3B,
                border_control: 0x2F3B52,
                accent_primary: 0x4F46E5,
                accent_primary_hover: 0x6366F1,
                accent_dot: 0x22D3EE,
                amber_bg: 0x2D2111,
                amber_bg_hover: 0x3D2D16,
                amber_border: 0x854D0E,
                amber_fg: 0xFBBF24,
                rose_bg_hover: 0x331B23,
                rose_fg: 0xFCA5A5,
                stop_bg: 0x3B181E,
                stop_fg: 0xF87171,
                icon_primary: 0xE2E8F0,
                text_primary: 0xF1F5F9,
                text_muted: 0x94A3B8,
            },
        }
    }
}

struct TooltipPill {
    text: SharedString,
    font_family: SharedString,
    is_dark: bool,
}

impl Render for TooltipPill {
    fn render(&mut self, _window: &mut Window, _cx: &mut Context<Self>) -> impl IntoElement {
        let (bg, border, fg) = if self.is_dark {
            (0x1E2534, 0x334155, 0xF1F5F9)
        } else {
            (0x0F172A, 0x334155, 0xF8FAFC)
        };
        div()
            .font_family(self.font_family.clone())
            .px(px(9.0))
            .py(px(4.0))
            .rounded(px(6.0))
            .bg(rgb(bg))
            .border_1()
            .border_color(rgb(border))
            .text_size(px(11.0))
            .text_color(rgb(fg))
            .whitespace_nowrap()
            .child(self.text.clone())
    }
}

fn make_tooltip(
    label: &'static str,
    font_family: SharedString,
    is_dark: bool,
) -> impl Fn(&mut Window, &mut App) -> AnyView + 'static {
    move |_window, cx| {
        let text = SharedString::from(label);
        let ff = font_family.clone();
        cx.new(move |_| TooltipPill {
            text,
            font_family: ff,
            is_dark,
        })
        .into()
    }
}

/// Computes exact 1:1 aspect-ratio window content size `(win_w, win_h)` matching
/// `frame_w / frame_h` plus `TOOLBAR_HEIGHT_PX`, clamped within display bounds so portrait,
/// landscape, and Bubble-resized VDs render with zero black pillarbox/letterbox bars.
pub fn compute_fitted_window_size(
    frame_w: u32,
    frame_h: u32,
    display_bounds: Option<(f32, f32)>,
) -> (f32, f32) {
    let ratio = (frame_w.max(1) as f32) / (frame_h.max(1) as f32);
    let max_win_h = display_bounds
        .map(|(_, dh)| (dh * 0.85).clamp(480.0, DEFAULT_MAX_WINDOW_HEIGHT_PX))
        .unwrap_or(DEFAULT_MAX_WINDOW_HEIGHT_PX);
    let max_win_w = display_bounds
        .map(|(dw, _)| (dw * 0.85).clamp(MIN_WINDOW_WIDTH_PX, 1000.0))
        .unwrap_or(960.0);

    let max_vp_h = (max_win_h - TOOLBAR_HEIGHT_PX).max(240.0);
    let mut vp_h = max_vp_h;
    let mut vp_w = vp_h * ratio;

    if vp_w > max_win_w {
        vp_w = max_win_w;
        vp_h = vp_w / ratio;
    }
    if vp_w < MIN_WINDOW_WIDTH_PX {
        vp_w = MIN_WINDOW_WIDTH_PX;
        vp_h = (vp_w / ratio).min(max_vp_h);
    }

    (vp_w.round(), (vp_h + TOOLBAR_HEIGHT_PX).round())
}

// The compositor can apply a different size after a configure or a user
// resize. Use the actual video rectangle, excluding the measured chrome.
// Preserve the dimension that limits the contained image, never crop pixels.
fn fit_actual_viewport(
    window: (f32, f32),
    viewport: (f32, f32),
    frame: (u32, u32),
) -> Option<(f32, f32)> {
    let (w, h) = viewport;
    let (fw, fh) = frame;
    if fw == 0 || fh == 0 || w < 1.0 || h < 1.0 || window.0 < w || window.1 < h {
        return None;
    }
    let ratio = fw as f32 / fh as f32;
    let dw = (window.0 - w).max(0.0);
    let dh = (window.1 - h).max(0.0);
    let width = w
        .min(h * ratio)
        .max(MIN_WINDOW_WIDTH_PX - dw)
        .max((280.0 - dh) * ratio);
    let next = ((width + dw).round(), (width / ratio + dh).round());
    // Ignore subpixel rounding and never enlarge beyond the current window
    // to work around compositor minimums or a constrained display.
    (next.0 <= window.0 + 1.0
        && next.1 <= window.1 + 1.0
        && ((next.0 - window.0).abs() > 1.0 || (next.1 - window.1).abs() > 1.0))
        .then_some(next)
}

#[derive(Default)]
struct SettledViewport {
    sample: Option<((f32, f32), (f32, f32))>,
    due: Option<Instant>,
}

impl SettledViewport {
    fn observe(&mut self, window: (f32, f32), viewport: (f32, f32), now: Instant) -> bool {
        if self.sample != Some((window, viewport)) {
            self.sample = Some((window, viewport));
            self.due = Some(now + Duration::from_millis(180));
        }
        if self.due.is_some_and(|at| now >= at) {
            self.due = None;
            return true;
        }
        false
    }
}

fn floating_window(window: &Window) -> bool {
    !window.is_maximized()
        && !window.is_fullscreen()
        && !matches!(window.window_decorations(), gpui::Decorations::Client { tiling } if tiling.is_tiled())
}

fn decode_png_to_render_image(png_bytes: &[u8]) -> Option<Arc<RenderImage>> {
    let decoded = image::load_from_memory_with_format(png_bytes, image::ImageFormat::Png).ok()?;
    if decoded.width() == 0
        || decoded.height() == 0
        || decoded.width() > 1024
        || decoded.height() > 1024
    {
        return None;
    }
    let mut rgba = decoded.into_rgba8();
    // GPUI RenderImage expects BGRA pixel layout (parallelized via rayon for large textures)
    rgba_to_bgra_in_place(rgba.as_mut());
    let frame = image::Frame::new(rgba);
    Some(Arc::new(RenderImage::new(smallvec::smallvec![frame])))
}

fn base_vd_label(vd: &VirtualDisplayInfo, locale: UiLocale) -> &str {
    vd.app_label
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .or(vd
            .foreground_pkg
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty()))
        .or_else(|| {
            let n = vd.name.trim();
            (!n.is_empty()).then_some(n)
        })
        .unwrap_or_else(|| locale.fallback_vd_name())
}

/// Returns clean tab titles without noisy `#id` suffixes unless two active tabs share the same label.
fn build_tab_titles(displays: &[VirtualDisplayInfo], locale: UiLocale) -> HashMap<u32, String> {
    let mut counts: HashMap<&str, usize> = HashMap::new();
    for vd in displays {
        if vd.display_id.unwrap_or(0) > 0 {
            *counts.entry(base_vd_label(vd, locale)).or_insert(0) += 1;
        }
    }
    let mut out = HashMap::new();
    for vd in displays {
        let Some(vid) = vd.display_id.filter(|&id| id > 0) else {
            continue;
        };
        let label = base_vd_label(vd, locale);
        let title = if counts.get(label).copied().unwrap_or(0) > 1 {
            format!("{label} #{vid}")
        } else {
            label.to_string()
        };
        out.insert(vid, title);
    }
    out
}

// Android KeyEvent keycodes matching daemon allowlist
const KEYCODE_BACK: u32 = 4;
const KEYCODE_DPAD_UP: u32 = 19;
const KEYCODE_DPAD_DOWN: u32 = 20;
const KEYCODE_DPAD_LEFT: u32 = 21;
const KEYCODE_DPAD_RIGHT: u32 = 22;
const KEYCODE_TAB: u32 = 61;
const KEYCODE_ENTER: u32 = 66;
const KEYCODE_DEL: u32 = 67;
const KEYCODE_ESCAPE: u32 = 111;
const KEYCODE_FORWARD_DEL: u32 = 112;
const KEYCODE_MOVE_HOME: u32 = 122;
const KEYCODE_MOVE_END: u32 = 123;

enum RenderedFrame {
    #[cfg(target_os = "macos")]
    Metal {
        buffer: SendablePixelBuffer,
        width: u32,
        height: u32,
    },
    Bgra {
        image: Arc<RenderImage>,
        width: u32,
        height: u32,
    },
}

impl RenderedFrame {
    fn dimensions(&self) -> (u32, u32) {
        match self {
            #[cfg(target_os = "macos")]
            Self::Metal { width, height, .. } => (*width, *height),
            Self::Bgra { width, height, .. } => (*width, *height),
        }
    }
}

/// Bind confirmation to the display and app that were visible when the user clicked.
#[derive(Debug, PartialEq, Eq)]
struct DisplayTarget {
    display_id: u32,
    name: String,
    package: Option<String>,
}

impl DisplayTarget {
    fn matches(&self, current: Option<&VirtualDisplayInfo>) -> bool {
        current.is_some_and(|vd| {
            vd.display_id == Some(self.display_id)
                && vd.name == self.name
                && vd.foreground_pkg == self.package
        })
    }
}

// The menu and confirmation share one immutable target. Opening the menu
// cannot issue a phone command, and a refreshed tab cannot inherit consent.
enum DisplayOverlay {
    Menu(DisplayTarget),
    Confirm(DisplayTarget),
}

impl DisplayOverlay {
    fn target(&self) -> &DisplayTarget {
        match self {
            Self::Menu(target) | Self::Confirm(target) => target,
        }
    }

    fn review(self, current: Option<&VirtualDisplayInfo>) -> Option<Self> {
        match self {
            Self::Menu(target) if target.matches(current) => Some(Self::Confirm(target)),
            _ => None,
        }
    }

    fn confirm(self, current: Option<&VirtualDisplayInfo>) -> Option<ViewerCommand> {
        match self {
            Self::Confirm(target) if target.matches(current) => Some(ViewerCommand::DestroyVd {
                display_id: target.display_id,
            }),
            _ => None,
        }
    }
}

pub struct PhoneViewerApp {
    backend: ViewerBackendHandle,
    auto_exit_when_empty: bool,
    exit_code: Arc<AtomicI32>,
    font_family: SharedString,
    locale: UiLocale,
    focus_handle: FocusHandle,
    conn_state: ConnState,
    error_banner: Option<(ControlAction, Instant)>,
    displays: Vec<VirtualDisplayInfo>,
    selected_id: Option<u32>,
    display_overlay: Option<DisplayOverlay>,
    seen_first_vd_state: bool,
    last_preview_open_seq: u64,
    act_paused: bool,
    phone_handoff: Option<VdHandoff>,
    reopen_pending: Option<Instant>,
    stream_block: Option<StreamBlock>,
    stream_open: bool,
    view_only: bool,
    control: Option<DisplayTarget>,
    control_available: bool,
    destroy_available: bool,
    stream_width: u32,
    stream_height: u32,
    last_fitted_ratio: Option<f32>,
    settled_viewport: SettledViewport,
    current_frame: Option<RenderedFrame>,
    icon_cache: HashMap<String, Arc<RenderImage>>,
    viewport_bounds: Rc<Cell<Bounds<Pixels>>>,
    dragging: bool,
    last_click_pos: Option<Point<Pixels>>,
    /// Live OS IME preedit (Pinyin / Japanese / Korean composition text)
    marked_text: String,
    marked_selected_utf16: Range<usize>,
}

impl Focusable for PhoneViewerApp {
    fn focus_handle(&self, _cx: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl PhoneViewerApp {
    pub fn new(
        backend: ViewerBackendHandle,
        auto_exit_when_empty: bool,
        exit_code: Arc<AtomicI32>,
        font_family: SharedString,
        locale: UiLocale,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let focus_handle = cx.focus_handle();
        window.focus(&focus_handle, cx);
        cx.observe_window_appearance(window, |_this, _window, cx| cx.notify())
            .detach();

        cx.observe_window_activation(window, |this, window, cx| {
            if !window.is_window_active()
                && matches!(this.display_overlay, Some(DisplayOverlay::Menu(_)))
            {
                this.display_overlay = None;
                cx.notify();
            }
        })
        .detach();

        // Background 8ms (~120 Hz) wake loop: only calls `cx.notify()` when a new frame or event arrived.
        let weak_self = cx.entity().downgrade();
        window
            .spawn(cx, async move |cx| {
                loop {
                    cx.background_executor()
                        .timer(Duration::from_millis(8))
                        .await;
                    let keep_going = cx
                        .update(|window, cx| {
                            if let Some(entity) = weak_self.upgrade() {
                                entity.update(cx, |this, cx| this.poll_backend(window, cx));
                                true
                            } else {
                                false
                            }
                        })
                        .unwrap_or(false);
                    if !keep_going {
                        break;
                    }
                }
            })
            .detach();

        Self {
            backend,
            auto_exit_when_empty,
            exit_code,
            font_family,
            locale,
            focus_handle,
            conn_state: ConnState::Connecting,
            error_banner: None,
            displays: Vec::new(),
            selected_id: None,
            display_overlay: None,
            seen_first_vd_state: false,
            last_preview_open_seq: 0,
            act_paused: false,
            phone_handoff: None,
            reopen_pending: None,
            stream_block: None,
            stream_open: false,
            view_only: false,
            control: None,
            control_available: false,
            destroy_available: false,
            stream_width: DEFAULT_VD_WIDTH,
            stream_height: DEFAULT_VD_HEIGHT,
            last_fitted_ratio: None,
            settled_viewport: SettledViewport::default(),
            current_frame: None,
            icon_cache: HashMap::new(),
            viewport_bounds: Rc::new(Cell::new(Bounds::default())),
            dragging: false,
            last_click_pos: None,
            marked_text: String::new(),
            marked_selected_utf16: 0..0,
        }
    }

    pub fn shutdown_with_window(&mut self, window: &mut Window) {
        self.replace_frame(None, window);
        for (_, icon) in self.icon_cache.drain() {
            let _ = window.drop_image(icon);
        }
        self.backend.send(ViewerCommand::Shutdown);
    }

    fn replace_frame(&mut self, next: Option<RenderedFrame>, window: &mut Window) {
        if let Some(RenderedFrame::Bgra { image: old, .. }) = self.current_frame.take() {
            let _ = window.drop_image(old);
        }
        #[cfg(target_os = "linux")]
        self.backend.show_video(next.is_some());
        self.current_frame = next;
    }

    fn maybe_fit_window_to_frame(
        &mut self,
        width: u32,
        height: u32,
        window: &mut Window,
        cx: &App,
    ) {
        if width == 0 || height == 0 {
            return;
        }
        let ratio = (width as f32) / (height as f32);
        let needs_resize = match self.last_fitted_ratio {
            Some(prev) if prev > 0.0 => ((ratio - prev) / prev).abs() > 0.01,
            _ => true,
        };
        if !needs_resize {
            return;
        }
        self.last_fitted_ratio = Some(ratio);
        self.settled_viewport = SettledViewport::default();
        if !floating_window(window) {
            return;
        }
        let disp_bounds = window.display(cx).map(|d| {
            let b = d.bounds();
            (f32::from(b.size.width), f32::from(b.size.height))
        });
        let (win_w, win_h) = compute_fitted_window_size(width, height, disp_bounds);
        window.resize(size(px(win_w), px(win_h)));
    }

    fn store_app_icon(&mut self, sha: String, png_bytes: &[u8], window: &mut Window) -> bool {
        let Some(render_img) = decode_png_to_render_image(png_bytes) else {
            return false;
        };
        if let Some(old) = self.icon_cache.insert(sha, render_img) {
            let _ = window.drop_image(old);
        }
        if self.icon_cache.len() > MAX_ICON_CACHE_ENTRIES {
            let active_shas: std::collections::HashSet<&str> = self
                .displays
                .iter()
                .filter_map(|d| d.icon_sha256.as_deref())
                .collect();
            let stale_keys: Vec<String> = self
                .icon_cache
                .keys()
                .filter(|k| !active_shas.contains(k.as_str()))
                .cloned()
                .collect();
            for key in stale_keys {
                if let Some(old) = self.icon_cache.remove(&key) {
                    let _ = window.drop_image(old);
                }
            }
        }
        true
    }

    fn poll_backend(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let mut changed = false;

        if self
            .error_banner
            .is_some_and(|(_, at)| at.elapsed() >= Duration::from_secs(4))
        {
            self.error_banner = None;
            changed = true;
        }
        if self
            .reopen_pending
            .is_some_and(|at| at.elapsed() >= Duration::from_secs(15))
        {
            self.reopen_pending = None;
            self.error_banner = Some((ControlAction::Reopen, Instant::now()));
            changed = true;
        }
        while let Ok(ev) = self.backend.event_rx.try_recv() {
            match ev {
                ViewerEvent::ConnectionStatus(state) => {
                    self.conn_state = state;
                    if state != ConnState::Connected {
                        self.stop_control();
                        self.control_available = false;
                        self.display_overlay = None;
                    }
                    changed = true;
                }
                ViewerEvent::ReopenFailed(key, action) => {
                    if self.phone_handoff == Some(key) {
                        self.reopen_pending = None;
                        self.error_banner = Some((action, Instant::now()));
                        changed = true;
                    }
                }
                ViewerEvent::ControlFailed(action) => {
                    self.stop_control();
                    self.error_banner = Some((action, Instant::now()));
                    changed = true;
                }
                ViewerEvent::AppIcon {
                    icon_sha256,
                    png_bytes,
                    ..
                } => {
                    if self.store_app_icon(icon_sha256, &png_bytes, window) {
                        changed = true;
                    }
                }
                ViewerEvent::StreamEnded(id) => {
                    if self.selected_id == Some(id) {
                        self.stream_open = false;
                        self.stop_control();
                        self.replace_frame(None, window);
                        changed = true;
                    }
                }
                ViewerEvent::StreamAccess {
                    display_id,
                    blocked,
                    view_only,
                } => {
                    if self.selected_id == Some(display_id)
                        && (!self.stream_open
                            || self.stream_block != blocked
                            || self.view_only != view_only)
                    {
                        self.stream_open = blocked.is_none();
                        self.stream_block = blocked;
                        self.view_only = view_only;
                        if view_only || blocked.is_some() {
                            self.stop_control();
                            self.display_overlay = None;
                            self.marked_text.clear();
                            self.marked_selected_utf16 = 0..0;
                            self.dragging = false;
                            self.replace_frame(None, window);
                        }
                        changed = true;
                    }
                }
                ViewerEvent::StreamDimensions {
                    display_id,
                    width,
                    height,
                } => {
                    if self.selected_id == Some(display_id) {
                        self.stream_width = width;
                        self.stream_height = height;
                        self.maybe_fit_window_to_frame(width, height, window, cx);
                        changed = true;
                    }
                }
                ViewerEvent::VdState(snap) => {
                    changed = true;
                    self.error_banner = None;
                    self.act_paused = snap.act_paused;
                    self.control_available = snap
                        .viewer_access
                        .is_none_or(|a| a == phone_mcp_core::config::DisplayAccess::Control);
                    self.destroy_available = snap.viewer_destroy.unwrap_or(true);
                    self.displays = snap
                        .active_displays
                        .into_iter()
                        .filter(|d| d.active && d.display_id.unwrap_or(0) > 0)
                        .collect();

                    let handoff = snap.phone_handoff.filter(|key| {
                        key.display_id > 0 && self.displays.is_empty() && !self.act_paused
                    });
                    if self.phone_handoff != handoff {
                        self.phone_handoff = handoff;
                        self.reopen_pending = None;
                    }

                    let focus_valid = snap
                        .preview_focus_display_id
                        .filter(|&fid| self.displays.iter().any(|d| d.display_id == Some(fid)));
                    let phone_triggered = if !self.seen_first_vd_state {
                        self.seen_first_vd_state = true;
                        self.last_preview_open_seq = snap.preview_open_seq;
                        focus_valid.is_some()
                    } else if snap.preview_open_seq > self.last_preview_open_seq {
                        self.last_preview_open_seq = snap.preview_open_seq;
                        true
                    } else {
                        if snap.preview_open_seq < self.last_preview_open_seq {
                            self.last_preview_open_seq = snap.preview_open_seq;
                        }
                        false
                    };

                    if self.act_paused {
                        self.replace_frame(None, window);
                    }

                    if self.displays.is_empty() {
                        self.dragging = false;
                        self.last_click_pos = None;
                        self.marked_text.clear();
                        self.marked_selected_utf16 = 0..0;
                        self.selected_id = None;
                        self.stream_open = false;
                        self.stream_block = None;
                        self.view_only = false;
                        self.replace_frame(None, window);
                        if self.auto_exit_when_empty {
                            self.exit_code.store(EXIT_CODE_AUTO_EMPTY, Ordering::SeqCst);
                            self.shutdown_with_window(window);
                            // macOS QuitMode::LastWindowClosed terminates via [NSApp terminate:]
                            // with exit code 0 without returning to main(); exit explicitly so
                            // phone-mcp-proxy observes dedicated VIEWER_EXIT_AUTO_EMPTY (42).
                            std::process::exit(EXIT_CODE_AUTO_EMPTY);
                        }
                    } else {
                        if phone_triggered {
                            if let Some(fid) = focus_valid
                                && self.selected_id != Some(fid)
                            {
                                self.selected_id = Some(fid);
                                self.stream_open = false;
                                self.stream_block = None;
                                self.view_only = false;
                                self.replace_frame(None, window);
                                self.backend.send(ViewerCommand::SelectDisplay(Some(fid)));
                            }
                            cx.activate(true);
                            window.activate_window();
                        }

                        let still_valid = self.selected_id.is_some_and(|id| {
                            self.displays.iter().any(|d| d.display_id == Some(id))
                        });
                        if !still_valid {
                            let target = focus_valid.or(self.displays[0].display_id);
                            self.selected_id = target;
                            self.stream_open = false;
                            self.stream_block = None;
                            self.view_only = false;
                            self.replace_frame(None, window);
                            self.backend.send(ViewerCommand::SelectDisplay(target));
                        }
                        if let Some((w, h)) = self
                            .selected_vd()
                            .and_then(|vd| vd.width.zip(vd.height))
                            .filter(|&(w, h)| w > 0 && h > 0)
                            && self.current_frame.is_none()
                        {
                            self.stream_width = w;
                            self.stream_height = h;
                            self.maybe_fit_window_to_frame(w, h, window, cx);
                        }
                    }
                    if self.control.is_some() && !self.controlling() {
                        self.stop_control();
                    }
                    if self
                        .display_overlay
                        .as_ref()
                        .is_some_and(|overlay| !overlay.target().matches(self.destroyable_vd()))
                    {
                        self.display_overlay = None;
                    }
                }
            }
        }

        if let Some((frame_id, decoded)) = self.backend.frames.take()
            && self.selected_id == Some(frame_id)
            && self.stream_open
            && !self.act_paused
            && self.stream_block.is_none()
        {
            match decoded {
                #[cfg(target_os = "macos")]
                DecodedFrame::MetalSurface {
                    buffer,
                    width,
                    height,
                } => {
                    self.stream_width = width;
                    self.stream_height = height;
                    self.maybe_fit_window_to_frame(width, height, window, cx);
                    self.replace_frame(
                        Some(RenderedFrame::Metal {
                            buffer,
                            width,
                            height,
                        }),
                        window,
                    );
                    changed = true;
                }
                DecodedFrame::Bgra {
                    pixels,
                    width,
                    height,
                } => {
                    if let Some(rgba_img) = image::RgbaImage::from_raw(width, height, pixels) {
                        let frame = image::Frame::new(rgba_img);
                        let render_img = Arc::new(RenderImage::new(smallvec::smallvec![frame]));
                        self.stream_width = width;
                        self.stream_height = height;
                        self.maybe_fit_window_to_frame(width, height, window, cx);
                        self.replace_frame(
                            Some(RenderedFrame::Bgra {
                                image: render_img,
                                width,
                                height,
                            }),
                            window,
                        );
                        changed = true;
                    }
                }
            }
        }

        if self.current_frame.is_some() {
            let outer = window.viewport_size();
            let inner = self.viewport_bounds.get().size;
            let win = (f32::from(outer.width), f32::from(outer.height));
            let vp = (f32::from(inner.width), f32::from(inner.height));
            if self.settled_viewport.observe(win, vp, Instant::now())
                && floating_window(window)
                && let Some((w, h)) = fit_actual_viewport(win, vp, self.active_frame_dims())
            {
                window.resize(size(px(w), px(h)));
            }
        }
        if changed {
            cx.notify();
        }
    }

    fn selected_vd(&self) -> Option<&VirtualDisplayInfo> {
        let id = self.selected_id?;
        self.displays.iter().find(|d| d.display_id == Some(id))
    }

    fn stop_control(&mut self) {
        self.backend.stop_control();
        self.control = None;
        self.display_overlay = None;
        self.dragging = false;
        self.last_click_pos = None;
        self.marked_text.clear();
        self.marked_selected_utf16 = 0..0;
    }

    fn controlling(&self) -> bool {
        self.control
            .as_ref()
            .is_some_and(|t| t.matches(self.controllable_vd().filter(|v| !v.app_exited)))
    }

    fn destroyable_vd(&self) -> Option<&VirtualDisplayInfo> {
        self.controllable_vd()
            .filter(|v| self.destroy_available && (v.app_exited || self.controlling()))
    }

    fn controllable_vd(&self) -> Option<&VirtualDisplayInfo> {
        self.selected_vd().filter(|vd| {
            self.conn_state == ConnState::Connected
                && self.control_available
                && (vd.app_exited || (self.stream_open && self.current_frame.is_some()))
                && self.stream_block.is_none()
                && !self.act_paused
                && !vd.human_locked
                && !self.view_only
        })
    }

    fn toggle_display_menu(&mut self, display_id: u32, cx: &mut Context<Self>) {
        if self.display_overlay.take().is_some() {
            cx.notify();
            return;
        }
        let Some(vd) = self
            .destroyable_vd()
            .filter(|v| v.display_id == Some(display_id))
        else {
            return;
        };
        self.display_overlay = Some(DisplayOverlay::Menu(DisplayTarget {
            display_id,
            name: vd.name.clone(),
            package: vd.foreground_pkg.clone(),
        }));
        self.dragging = false;
        self.last_click_pos = None;
        self.marked_text.clear();
        self.marked_selected_utf16 = 0..0;
        cx.notify();
    }

    fn active_frame_dims(&self) -> (u32, u32) {
        if let Some(ref f) = self.current_frame {
            f.dimensions()
        } else {
            (self.stream_width.max(1), self.stream_height.max(1))
        }
    }

    fn map_pointer(&self, pos: Point<Pixels>, clamp: bool) -> Option<(u32, f32, f32)> {
        let display_id = self.selected_id?;
        if self.display_overlay.is_some()
            || self.act_paused
            || !self.controlling()
            || self.stream_block.is_some()
            || self.selected_vd().is_some_and(|v| v.app_exited)
        {
            return None;
        }
        let vp = self.viewport_bounds.get();
        let (fw, fh) = self.active_frame_dims();
        let (x, y) = map_window_point_to_vd(
            f32::from(pos.x),
            f32::from(pos.y),
            f32::from(vp.origin.x),
            f32::from(vp.origin.y),
            f32::from(vp.size.width),
            f32::from(vp.size.height),
            fw,
            fh,
            clamp,
        )?;
        Some((display_id, x, y))
    }

    fn on_viewport_mouse_down(
        &mut self,
        event: &MouseDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.controlling() || self.display_overlay.is_some() {
            return;
        }
        window.focus(&self.focus_handle, cx);
        self.last_click_pos = Some(event.position);
        match event.button {
            MouseButton::Left => {
                if let Some((display_id, x, y)) = self.map_pointer(event.position, false) {
                    self.dragging = true;
                    self.backend.send(ViewerCommand::Touch {
                        display_id,
                        phase: "down",
                        x,
                        y,
                    });
                }
            }
            MouseButton::Right => {
                if let Some(display_id) = self.selected_id
                    && !self.act_paused
                    && self.controlling()
                    && self.stream_block.is_none()
                {
                    self.backend.send(ViewerCommand::Key {
                        display_id,
                        keycode: KEYCODE_BACK,
                    });
                }
            }
            _ => {}
        }
    }

    fn on_viewport_mouse_move(
        &mut self,
        event: &MouseMoveEvent,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) {
        if !self.dragging || !event.dragging() {
            return;
        }
        if let Some((display_id, x, y)) = self.map_pointer(event.position, true) {
            self.backend.send(ViewerCommand::Touch {
                display_id,
                phase: "move",
                x,
                y,
            });
        }
    }

    fn on_viewport_mouse_up(
        &mut self,
        event: &MouseUpEvent,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) {
        if !self.dragging {
            return;
        }
        self.dragging = false;
        if let Some((display_id, x, y)) = self.map_pointer(event.position, true) {
            self.backend.send(ViewerCommand::Touch {
                display_id,
                phase: "up",
                x,
                y,
            });
        }
    }

    fn on_viewport_scroll(
        &mut self,
        event: &ScrollEvent,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) {
        let Some((display_id, x, y)) = self.map_pointer(event.position, false) else {
            return;
        };
        let (dx, dy) = match event.delta {
            ScrollDelta::Lines(p) => (p.x, p.y),
            ScrollDelta::Pixels(p) => (f32::from(p.x) / 40.0, f32::from(p.y) / 40.0),
        };
        if dx.abs() < 0.01 && dy.abs() < 0.01 {
            return;
        }
        self.backend.send(ViewerCommand::Scroll {
            display_id,
            x,
            y,
            dx: dx.clamp(-20.0, 20.0),
            dy: dy.clamp(-20.0, 20.0),
        });
    }

    fn on_key_down(&mut self, event: &KeyDownEvent, _window: &mut Window, cx: &mut Context<Self>) {
        if self.display_overlay.is_some() {
            if event.keystroke.key == "escape" {
                self.display_overlay = None;
                cx.notify();
            }
            cx.stop_propagation();
            return;
        }
        let Some(display_id) = self.selected_id else {
            return;
        };
        if self.act_paused
            || !self.controlling()
            || self.stream_block.is_some()
            || self.selected_vd().is_some_and(|v| v.app_exited)
        {
            return;
        }
        // Let OS IME consume keys while composing Chinese/CJK preedit!
        if !self.marked_text.is_empty() {
            return;
        }

        let ks = &event.keystroke;
        // Support Cmd+V (macOS) / Ctrl+V (Linux/Windows) paste via zero-clipboard commit_text
        if (ks.modifiers.platform || ks.modifiers.control) && ks.key.eq_ignore_ascii_case("v") {
            if let Some(text) = cx.read_from_clipboard().and_then(|item| item.text())
                && !text.is_empty()
            {
                self.backend
                    .send(ViewerCommand::CommitText { display_id, text });
            }
            return;
        }

        if ks.modifiers.platform || ks.modifiers.control || ks.modifiers.alt {
            return;
        }

        let keycode = match ks.key.as_str() {
            "backspace" => Some(KEYCODE_DEL),
            "delete" => Some(KEYCODE_FORWARD_DEL),
            "enter" | "return" => Some(KEYCODE_ENTER),
            "escape" => Some(KEYCODE_ESCAPE),
            "tab" => Some(KEYCODE_TAB),
            "up" => Some(KEYCODE_DPAD_UP),
            "down" => Some(KEYCODE_DPAD_DOWN),
            "left" => Some(KEYCODE_DPAD_LEFT),
            "right" => Some(KEYCODE_DPAD_RIGHT),
            "home" => Some(KEYCODE_MOVE_HOME),
            "end" => Some(KEYCODE_MOVE_END),
            _ => None,
        };
        if let Some(kc) = keycode {
            self.backend.send(ViewerCommand::Key {
                display_id,
                keycode: kc,
            });
        }
    }

    fn select_tab(&mut self, id: u32, window: &mut Window, cx: &mut Context<Self>) {
        if self.display_overlay.take().is_some() {
            cx.notify();
        }
        if self.selected_id != Some(id) {
            self.stop_control();
            self.selected_id = Some(id);
            self.stream_open = false;
            self.stream_block = None;
            self.view_only = false;
            self.replace_frame(None, window);
            self.backend.send(ViewerCommand::SelectDisplay(Some(id)));
            cx.notify();
        }
    }
}

impl EntityInputHandler for PhoneViewerApp {
    fn text_for_range(
        &mut self,
        range_utf16: Range<usize>,
        adjusted_range: &mut Option<Range<usize>>,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<String> {
        let utf16: Vec<u16> = self.marked_text.encode_utf16().collect();
        let start = range_utf16.start.min(utf16.len());
        let end = range_utf16.end.min(utf16.len());
        *adjusted_range = Some(start..end);
        Some(String::from_utf16_lossy(&utf16[start..end]))
    }

    fn selected_text_range(
        &mut self,
        _ignore_disabled_input: bool,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<UTF16Selection> {
        Some(UTF16Selection {
            range: self.marked_selected_utf16.clone(),
            reversed: false,
        })
    }

    fn marked_text_range(
        &self,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<Range<usize>> {
        if self.marked_text.is_empty() {
            None
        } else {
            Some(0..self.marked_text.encode_utf16().count())
        }
    }

    fn unmark_text(&mut self, _window: &mut Window, cx: &mut Context<Self>) {
        if !self.marked_text.is_empty() {
            self.marked_text.clear();
            self.marked_selected_utf16 = 0..0;
            cx.notify();
        }
    }

    fn replace_text_in_range(
        &mut self,
        _range_utf16: Option<Range<usize>>,
        text: &str,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.marked_text.clear();
        self.marked_selected_utf16 = 0..0;
        if self.display_overlay.is_none()
            && !text.is_empty()
            && let Some(display_id) = self.selected_id
            && !self.act_paused
            && self.controlling()
            && self.stream_block.is_none()
        {
            self.backend.send(ViewerCommand::CommitText {
                display_id,
                text: text.to_string(),
            });
        }
        cx.notify();
    }

    fn replace_and_mark_text_in_range(
        &mut self,
        _range_utf16: Option<Range<usize>>,
        new_text: &str,
        new_selected_range: Option<Range<usize>>,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.controlling() || self.display_overlay.is_some() {
            return;
        }
        self.marked_text = new_text.to_string();
        let len = self.marked_text.encode_utf16().count();
        self.marked_selected_utf16 = new_selected_range.unwrap_or(len..len);
        cx.notify();
    }

    fn bounds_for_range(
        &mut self,
        _range_utf16: Range<usize>,
        element_bounds: Bounds<Pixels>,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<Bounds<Pixels>> {
        let anchor = self.last_click_pos.unwrap_or_else(|| {
            point(
                element_bounds.origin.x + element_bounds.size.width * 0.5,
                element_bounds.origin.y + element_bounds.size.height * 0.72,
            )
        });
        Some(Bounds::new(anchor, size(px(2.0), px(22.0))))
    }

    fn character_index_for_point(
        &mut self,
        _point: Point<Pixels>,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<usize> {
        Some(self.marked_text.encode_utf16().count())
    }
}

impl PhoneViewerApp {
    fn toolbar_button(
        &self,
        id: &'static str,
        icon: &'static str,
        tip: &'static str,
        theme: ThemePalette,
    ) -> gpui::Stateful<gpui::Div> {
        div()
            .id(id)
            .size(px(28.0))
            .flex_shrink_0()
            .rounded_full()
            .flex()
            .items_center()
            .justify_center()
            .cursor_pointer()
            .hover(move |s| s.bg(rgb(theme.bg_btn_hover)))
            .tooltip(make_tooltip(tip, self.font_family.clone(), theme.is_dark))
            .child(
                svg()
                    .path(icon)
                    .size(px(17.0))
                    .text_color(rgb(theme.icon_primary)),
            )
    }

    fn toolbar_actions(&self, theme: ThemePalette, cx: &Context<Self>) -> impl IntoElement + use<> {
        let mut buttons = div().flex().flex_shrink_0().items_center().gap(px(4.0));
        if let Some(id) = self
            .controllable_vd()
            .filter(|v| self.controlling() || (v.app_exited && self.destroy_available))
            .and_then(|v| v.display_id)
        {
            let more = match self.locale {
                UiLocale::Zh => "副屏选项",
                UiLocale::En => "Display options",
            };
            buttons = buttons
                .when(self.controlling(), |row| {
                    row.child(
                        self.toolbar_button(
                            "btn-back",
                            "icons/back.svg",
                            self.locale.tip_back(),
                            theme,
                        )
                        .on_click(cx.listener(move |this, _, _, cx| {
                            if this.display_overlay.take().is_some() {
                                cx.notify();
                            } else if this.controlling() && this.selected_id == Some(id) {
                                this.backend.send(ViewerCommand::Key {
                                    display_id: id,
                                    keycode: KEYCODE_BACK,
                                });
                            }
                        })),
                    )
                })
                .when(self.destroy_available, |row| {
                    row.child(
                        self.toolbar_button("display-options", "icons/more.svg", more, theme)
                            .when(
                                matches!(self.display_overlay, Some(DisplayOverlay::Menu(_))),
                                |b| b.bg(rgb(theme.bg_tab_active)),
                            )
                            .on_click(
                                cx.listener(move |this, _, _, cx| this.toggle_display_menu(id, cx)),
                            ),
                    )
                })
                .child(
                    div()
                        .mx(px(4.0))
                        .w(px(1.0))
                        .h(px(16.0))
                        .bg(rgb(theme.border_control)),
                );
        }
        // Keep the mode switch next to the fixed window buttons. When
        // controls appear, they grow leftward and never replace this target.
        if let Some(id) = self
            .controllable_vd()
            .filter(|v| !v.app_exited)
            .and_then(|v| v.display_id)
        {
            let on = self.controlling();
            let (label, tip) = match (self.locale, on) {
                (UiLocale::Zh, false) => ("观看", "切换到控制模式"),
                (UiLocale::Zh, true) => ("控制", "停止发送输入"),
                (UiLocale::En, false) => ("View", "Switch to control"),
                (UiLocale::En, true) => ("Control", "Stop sending input"),
            };
            buttons = buttons.child(
                div()
                    .id("viewer-input-mode")
                    .flex()
                    .flex_shrink_0()
                    .w(px(82.))
                    .h(px(28.))
                    .justify_center()
                    .items_center()
                    .gap(px(4.))
                    .rounded_full()
                    .bg(rgb(if on {
                        theme.accent_primary
                    } else {
                        theme.bg_tab_active
                    }))
                    .cursor_pointer()
                    .tooltip(make_tooltip(tip, self.font_family.clone(), theme.is_dark))
                    .text_size(px(13.))
                    .text_color(rgb(if on { 0xffffff } else { theme.text_primary }))
                    .child(
                        svg()
                            .path(if on {
                                "icons/pointer.svg"
                            } else {
                                "icons/watch.svg"
                            })
                            .size(px(15.))
                            .text_color(rgb(if on { 0xffffff } else { theme.icon_primary })),
                    )
                    .child(label)
                    .on_click(cx.listener(move |this, _, _, cx| {
                        cx.stop_propagation();
                        this.stop_control();
                        if !on
                            && let Some(v) = this
                                .controllable_vd()
                                .filter(|v| v.display_id == Some(id) && !v.app_exited)
                        {
                            this.control = Some(DisplayTarget {
                                display_id: id,
                                name: v.name.clone(),
                                package: v.foreground_pkg.clone(),
                            });
                            this.backend.begin_control(id);
                        }
                        cx.notify();
                    })),
            );
        }
        #[cfg(target_os = "linux")]
        {
            let tip = match self.locale {
                UiLocale::Zh => "置顶 · 打开窗口菜单",
                UiLocale::En => "Always on Top · Window menu",
            };
            buttons = buttons.child(
                self.toolbar_button("pin-window", "icons/pin.svg", tip, theme)
                    // Wayland needs the serial of the press while the grab is live.
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(|this, event: &MouseDownEvent, window, cx| {
                            cx.stop_propagation();
                            this.display_overlay = None;
                            cx.notify();
                            window.show_window_menu(event.position);
                        }),
                    ),
            );
        }
        buttons.child(
            self.toolbar_button(
                "close-viewer",
                "panel/close.svg",
                self.locale.close_viewer(),
                theme,
            )
            .on_click(cx.listener(|this, _, window, cx| {
                cx.stop_propagation();
                // A programmatic close bypasses the native should-close callback.
                this.shutdown_with_window(window);
                window.remove_window();
            })),
        )
    }

    fn display_menu(&self, theme: ThemePalette, cx: &Context<Self>) -> impl IntoElement + use<> {
        // Catch the dismissing click above the entire video, leaving the local
        // window controls accessible. Do not turn a menu dismissal into input.
        div()
            .id("display-menu-backdrop")
            .absolute()
            .top(px(TOOLBAR_HEIGHT_PX))
            .bottom_0()
            .left_0()
            .right_0()
            .occlude()
            .on_click(cx.listener(|this, _, _, cx| {
                cx.stop_propagation();
                this.display_overlay = None;
                cx.notify();
            }))
            .child(
                div()
                    .absolute()
                    .top(px(4.0))
                    .right(px(16.0))
                    .p(px(4.0))
                    .rounded(px(12.0))
                    .bg(rgb(theme.bg_surface))
                    .border_1()
                    .border_color(rgb(theme.border_control))
                    .shadow_md()
                    .child(
                        div()
                            .id("destroy-display")
                            .flex()
                            .items_center()
                            .gap(px(9.0))
                            .px(px(12.0))
                            .h(px(38.0))
                            .rounded(px(8.0))
                            .cursor_pointer()
                            .text_size(px(14.0))
                            .text_color(rgb(theme.rose_fg))
                            .hover(move |s| s.bg(rgb(theme.rose_bg_hover)))
                            .on_click(cx.listener(|this, _, _, cx| {
                                cx.stop_propagation();
                                this.display_overlay = this
                                    .display_overlay
                                    .take()
                                    .and_then(|menu| menu.review(this.destroyable_vd()));
                                cx.notify();
                            }))
                            .child(
                                svg()
                                    .path("icons/end-display.svg")
                                    .size(px(18.0))
                                    .text_color(rgb(theme.rose_fg)),
                            )
                            .child(self.locale.destroy_display()),
                    ),
            )
    }

    fn destroy_dialog(
        &self,
        label: String,
        theme: ThemePalette,
        cx: &Context<Self>,
    ) -> impl IntoElement + use<> {
        let (heading, detail, cancel) = self.locale.destroy_dialog();
        let button = |id: &'static str| {
            div()
                .id(id)
                .flex_1()
                .flex()
                .items_center()
                .justify_center()
                .h(px(36.0))
                .rounded(px(10.0))
                .cursor_pointer()
                .text_size(px(13.0))
        };
        let actions = div()
            .flex()
            .w_full()
            .gap(px(10.0))
            .child(
                button("cancel-destroy")
                    .bg(rgb(theme.bg_tab_active))
                    .hover(move |s| s.bg(rgb(theme.bg_btn_hover)))
                    .on_click(cx.listener(|this, _, _, cx| {
                        cx.stop_propagation();
                        this.display_overlay = None;
                        cx.notify();
                    }))
                    .child(cancel),
            )
            .child(
                button("confirm-destroy")
                    .bg(rgb(0xB91C1C))
                    .hover(|s| s.bg(rgb(0x991B1B)))
                    .text_color(rgb(0xFFFFFF))
                    .on_click(cx.listener(|this, _, _, cx| {
                        cx.stop_propagation();
                        if let Some(target) = this.display_overlay.take()
                            && let Some(command) = target.confirm(this.destroyable_vd())
                        {
                            this.backend.send(command);
                        }
                        cx.notify();
                    }))
                    .child(match self.locale {
                        UiLocale::En => "Destroy",
                        UiLocale::Zh => "确认销毁",
                    }),
            );

        div()
            .absolute()
            .inset_0()
            .occlude()
            .flex()
            .items_center()
            .justify_center()
            .bg(rgba(0x070D1AA6))
            .child(
                div()
                    .flex()
                    .flex_col()
                    .w(px(306.0))
                    .p(px(18.0))
                    .gap(px(12.0))
                    .rounded(px(18.0))
                    .bg(rgb(theme.bg_surface))
                    .border_1()
                    .border_color(rgb(theme.border_subtle))
                    .child(div().text_size(px(16.0)).child(heading))
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(px(8.0))
                            .child(
                                svg()
                                    .path("icons/end-display.svg")
                                    .size(px(20.0))
                                    .flex_shrink_0()
                                    .text_color(rgb(theme.rose_fg)),
                            )
                            .child(
                                div()
                                    .min_w_0()
                                    .text_size(px(14.0))
                                    .text_ellipsis()
                                    .child(label),
                            ),
                    )
                    .child(
                        div()
                            .text_size(px(13.0))
                            .text_color(rgb(theme.text_muted))
                            .child(detail),
                    )
                    .child(actions),
            )
    }
}

impl Render for PhoneViewerApp {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = ThemePalette::from_appearance(window.appearance());
        let locale = self.locale;
        let ff = self.font_family.clone();
        let selected_id = self.selected_id;
        let act_paused = self.act_paused;

        // Top toolbar: adaptive Day/Night Google Material 3 + Apple pure-icon toolbar
        let tab_titles = build_tab_titles(&self.displays, locale);
        let mut tab_strip = div()
            .flex()
            .items_center()
            .gap(px(5.0))
            .flex_1()
            .min_w_0()
            .overflow_hidden();
        // On Wayland the move request must use the serial of the initiating
        // pointer press. Let the compositor take the grab before any motion.
        #[cfg(target_os = "linux")]
        {
            let tip = match locale {
                UiLocale::Zh => "拖动窗口",
                UiLocale::En => "Drag to move",
            };
            let grip = div()
                .id("move-window")
                .flex_shrink_0()
                .flex()
                .flex_col()
                .items_center()
                .justify_center()
                .w(px(18.0))
                .h_full()
                .gap(px(3.0))
                .tooltip(make_tooltip(tip, ff.clone(), theme.is_dark))
                .children((0..3).map(|_| {
                    div().flex().gap(px(3.0)).children(
                        (0..2)
                            .map(|_| div().size(px(3.0)).rounded_full().bg(rgb(theme.text_muted))),
                    )
                }));
            tab_strip = tab_strip
                .h_full()
                .cursor(gpui::CursorStyle::OpenHand)
                .on_mouse_down(MouseButton::Left, |_, window, cx| {
                    cx.stop_propagation();
                    window.start_window_move();
                })
                .child(grip);
        }
        if self.displays.is_empty() {
            tab_strip = tab_strip.child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(6.0))
                    .min_w_0()
                    .overflow_hidden()
                    .child(img(DISPLAY).size(px(18.0)).flex_shrink_0())
                    .child(
                        div()
                            .text_size(px(12.0))
                            .text_color(rgb(theme.text_muted))
                            .whitespace_nowrap()
                            .overflow_hidden()
                            .text_ellipsis()
                            .child(SharedString::from(locale.conn_status(self.conn_state))),
                    ),
            );
        } else {
            for vd in &self.displays {
                let Some(vid) = vd.display_id else {
                    continue;
                };
                let is_sel = selected_id == Some(vid);
                let tab_title = tab_titles
                    .get(&vid)
                    .cloned()
                    .unwrap_or_else(|| locale.fallback_vd_name().to_string());
                let cached_icon = vd
                    .icon_sha256
                    .as_deref()
                    .and_then(|sha| self.icon_cache.get(sha).cloned());

                let mut tab_el = div()
                    .id(("vd-tab", vid))
                    .h(px(30.0))
                    .flex()
                    .items_center()
                    .gap(px(6.0))
                    .px(px(9.0))
                    .rounded(px(9.0))
                    .min_w_0()
                    .overflow_hidden()
                    .cursor_pointer()
                    .border_1()
                    .bg(if is_sel {
                        rgb(theme.bg_tab_active)
                    } else {
                        rgba(0x00000000)
                    })
                    .border_color(if is_sel {
                        rgb(theme.border_subtle)
                    } else {
                        rgba(0x00000000)
                    })
                    .hover(move |s| {
                        if is_sel {
                            s.bg(rgb(theme.bg_btn_hover))
                        } else {
                            s.bg(rgb(theme.bg_tab_hover))
                        }
                    })
                    .text_color(if is_sel {
                        rgb(theme.text_primary)
                    } else {
                        rgb(theme.text_muted)
                    })
                    .on_click(cx.listener(move |this, _, window, cx| {
                        this.select_tab(vid, window, cx);
                    }));

                #[cfg(target_os = "linux")]
                {
                    tab_el =
                        tab_el.on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation());
                }
                if is_sel {
                    tab_el = tab_el.child(
                        div()
                            .w(px(5.0))
                            .h(px(5.0))
                            .rounded_full()
                            .flex_shrink_0()
                            .bg(rgb(theme.accent_dot)),
                    );
                }

                if let Some(icon_img) = cached_icon {
                    tab_el = tab_el.child(
                        img(icon_img)
                            .w(px(18.0))
                            .h(px(18.0))
                            .rounded(px(4.5))
                            .flex_shrink_0()
                            .object_fit(ObjectFit::Cover),
                    );
                } else {
                    tab_el = tab_el.child(img(DISPLAY).size(px(18.0)).flex_shrink_0());
                }

                if vd.human_locked {
                    tab_el = tab_el.child(
                        svg()
                            .path("icons/lock.svg")
                            .w(px(12.0))
                            .h(px(12.0))
                            .flex_shrink_0()
                            .text_color(rgb(theme.amber_fg)),
                    );
                }

                tab_el = tab_el.child(
                    div()
                        .text_size(px(12.5))
                        .whitespace_nowrap()
                        .overflow_hidden()
                        .text_ellipsis()
                        .child(tab_title),
                );

                tab_strip = tab_strip.child(tab_el);
            }
        }

        // Phone controls can disappear during handoff. Keep window controls available.
        let toolbar = div()
            .w_full()
            .h(px(TOOLBAR_HEIGHT_PX))
            .px(px(10.0))
            .flex()
            .items_center()
            .justify_between()
            .gap(px(8.0))
            .bg(rgb(theme.bg_toolbar))
            .border_b_1()
            .border_color(rgb(theme.border_subtle))
            .child(tab_strip)
            .when(
                self.view_only || (!self.control_available && self.selected_id.is_some()),
                |row| {
                    row.child(
                        div()
                            .text_size(px(13.0))
                            .text_color(rgb(theme.amber_fg))
                            .child(match locale {
                                UiLocale::En => "View only",
                                UiLocale::Zh => "仅观看",
                            }),
                    )
                },
            )
            .child(self.toolbar_actions(theme, cx));

        // Video viewport + Bounds capture + Native OS IME ElementInputHandler
        let vp_bounds_cell = self.viewport_bounds.clone();
        let focus_for_ime = self.focus_handle.clone();
        let entity_for_ime = cx.entity();

        let accept_ime = self.controlling() && self.display_overlay.is_none();
        let ime_and_bounds_layer = canvas(
            move |bounds, _window, _cx| {
                vp_bounds_cell.set(bounds);
                bounds
            },
            move |bounds, _prepaint, window, cx| {
                if !accept_ime {
                    return;
                }
                window.handle_input(
                    &focus_for_ime,
                    ElementInputHandler::new(bounds, entity_for_ime),
                    cx,
                );
            },
        )
        .absolute()
        .inset_0()
        .size_full();

        let mut viewport = div()
            .id("vd-viewport")
            .relative()
            .flex_1()
            .w_full()
            .overflow_hidden()
            .bg(rgb(theme.bg_root))
            .flex()
            .items_center()
            .justify_center()
            .on_mouse_down(MouseButton::Left, cx.listener(Self::on_viewport_mouse_down))
            .on_mouse_down(
                MouseButton::Right,
                cx.listener(Self::on_viewport_mouse_down),
            )
            .on_mouse_move(cx.listener(Self::on_viewport_mouse_move))
            .on_mouse_up(MouseButton::Left, cx.listener(Self::on_viewport_mouse_up))
            .on_mouse_up_out(MouseButton::Left, cx.listener(Self::on_viewport_mouse_up))
            .on_scroll(cx.listener(Self::on_viewport_scroll))
            .when(self.display_overlay.is_none(), |vp| {
                vp.child(ime_and_bounds_layer)
            });

        let selected_app_exited = self.selected_vd().is_some_and(|v| v.app_exited);
        let selected_label = self
            .selected_vd()
            .map(|vd| base_vd_label(vd, locale))
            .unwrap_or_else(|| locale.fallback_vd_name())
            .to_string();
        let selected_icon = self
            .selected_vd()
            .and_then(|v| v.icon_sha256.as_deref())
            .and_then(|sha| self.icon_cache.get(sha).cloned());

        let card = if act_paused {
            Some(locale.paused_card())
        } else {
            self.stream_block.map(|block| locale.stream_card(block))
        };
        if let Some((headline, detail)) = card {
            viewport = viewport.child(
                div()
                    .flex()
                    .flex_col()
                    .items_center()
                    .gap(px(8.0))
                    .px(px(24.0))
                    .py(px(20.0))
                    .mx(px(20.0))
                    .rounded(px(16.0))
                    .bg(rgb(theme.bg_surface))
                    .border_1()
                    .border_color(rgb(theme.border_subtle))
                    .child(
                        div()
                            .w(px(40.0))
                            .h(px(40.0))
                            .rounded_full()
                            .bg(rgb(if act_paused {
                                theme.stop_bg
                            } else {
                                theme.amber_bg
                            }))
                            .flex()
                            .items_center()
                            .justify_center()
                            .child(
                                svg()
                                    .path(if act_paused {
                                        "icons/stop.svg"
                                    } else {
                                        "icons/lock.svg"
                                    })
                                    .w(px(20.0))
                                    .h(px(20.0))
                                    .text_color(rgb(if act_paused {
                                        theme.stop_fg
                                    } else {
                                        theme.amber_fg
                                    })),
                            ),
                    )
                    .child(
                        div()
                            .text_size(px(14.5))
                            .text_color(rgb(theme.text_primary))
                            .child(headline),
                    )
                    .when_some(self.stream_block, |card, block| {
                        if let StreamBlock::VerifyDesktop(code) = block
                            && !act_paused
                        {
                            return card.child(
                                div()
                                    .text_size(px(28.0))
                                    .text_color(rgb(theme.text_primary))
                                    .child(format!("{code:06}")),
                            );
                        }
                        card
                    })
                    .child(
                        div()
                            .text_size(px(12.0))
                            .text_color(rgb(theme.text_muted))
                            .child(detail),
                    ),
            );
        } else if let Some(key) = self.phone_handoff {
            let pending = self.reopen_pending.is_some();
            let (title, detail, button) = locale.handoff_card(pending);
            let ready =
                self.control_available && !pending && self.conn_state == ConnState::Connected;
            viewport = viewport.child(
                div()
                    .flex()
                    .flex_col()
                    .items_center()
                    .w(px(286.0))
                    .px(px(22.0))
                    .py(px(24.0))
                    .gap(px(12.0))
                    .rounded(px(20.0))
                    .bg(rgb(theme.bg_surface))
                    .border_1()
                    .border_color(rgb(theme.border_subtle))
                    .child(img(DISPLAY).size(px(48.0)).flex_shrink_0())
                    .child(
                        div()
                            .text_size(px(16.0))
                            .text_color(rgb(theme.text_primary))
                            .child(title),
                    )
                    .child(
                        div()
                            .w_full()
                            .text_center()
                            .text_size(px(13.0))
                            .text_color(rgb(theme.text_muted))
                            .child(detail),
                    )
                    .child(
                        div()
                            .id("reopen-phone-handoff")
                            .flex()
                            .items_center()
                            .justify_center()
                            .gap(px(8.0))
                            .px(px(16.0))
                            .py(px(10.0))
                            .mt(px(4.0))
                            .rounded_full()
                            .text_size(px(13.0))
                            .bg(rgb(theme.accent_primary))
                            .text_color(rgb(0xFFFFFF))
                            .when(!ready, |btn| btn.opacity(0.5))
                            .when(ready, |btn| {
                                btn.cursor_pointer()
                                    .hover(move |s| s.bg(rgb(theme.accent_primary_hover)))
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        cx.stop_propagation();
                                        if this.control_available
                                            && this.phone_handoff == Some(key)
                                            && this.reopen_pending.is_none()
                                        {
                                            this.reopen_pending = Some(Instant::now());
                                            this.error_banner = None;
                                            this.backend.send(ViewerCommand::ReopenHandoff(key));
                                            cx.notify();
                                        }
                                    }))
                            })
                            .child(
                                svg()
                                    .path("icons/refresh.svg")
                                    .size(px(16.0))
                                    .text_color(rgb(0xFFFFFF)),
                            )
                            .child(button),
                    ),
            );
        } else if selected_app_exited {
            let mut card = div()
                .flex()
                .flex_col()
                .items_center()
                .gap(px(10.0))
                .px(px(26.0))
                .py(px(24.0))
                .mx(px(20.0))
                .rounded(px(20.0))
                .bg(rgb(theme.bg_surface))
                .border_1()
                .border_color(rgb(theme.border_subtle));

            if let Some(icon_img) = selected_icon {
                card = card.child(
                    img(icon_img)
                        .w(px(48.0))
                        .h(px(48.0))
                        .rounded(px(12.0))
                        .object_fit(ObjectFit::Cover),
                );
            } else {
                card = card.child(img(DISPLAY).size(px(48.0)).flex_shrink_0());
            }

            card = card
                .child(
                    div()
                        .text_size(px(15.0))
                        .text_color(rgb(theme.text_primary))
                        .child(locale.exited_heading(&selected_label)),
                )
                .child(
                    div()
                        .text_size(px(12.0))
                        .text_color(rgb(theme.text_muted))
                        .child(locale.exited_subtitle()),
                )
                .child(
                    div()
                        .pt(px(8.0))
                        .when(!self.control_available, |s| s.invisible())
                        .child(
                            div()
                                .id("btn-recovery-relaunch")
                                .w(px(44.0))
                                .h(px(44.0))
                                .rounded_full()
                                .flex()
                                .items_center()
                                .justify_center()
                                .cursor_pointer()
                                .bg(rgb(theme.accent_primary))
                                .hover(move |s| s.bg(rgb(theme.accent_primary_hover)))
                                .tooltip(make_tooltip(
                                    locale.tip_relaunch(),
                                    ff.clone(),
                                    theme.is_dark,
                                ))
                                .on_click(cx.listener(|this, _, _, cx| {
                                    cx.stop_propagation();
                                    if this.control_available
                                        && let Some(id) = this.selected_id
                                    {
                                        this.backend
                                            .send(ViewerCommand::RelaunchVd { display_id: id });
                                    }
                                }))
                                .child(
                                    svg()
                                        .path("icons/refresh.svg")
                                        .w(px(20.0))
                                        .h(px(20.0))
                                        .text_color(rgb(0xFFFFFF)),
                                ),
                        ),
                );

            viewport = viewport.child(card);
        } else if let Some(ref frame) = self.current_frame {
            match frame {
                #[cfg(target_os = "macos")]
                RenderedFrame::Metal { buffer, .. } => {
                    viewport = viewport.child(
                        gpui::surface(buffer.0.clone())
                            .object_fit(ObjectFit::Contain)
                            .size_full(),
                    );
                }
                RenderedFrame::Bgra { image, .. } => {
                    viewport = viewport.child(
                        img(image.clone())
                            .object_fit(ObjectFit::Contain)
                            .size_full(),
                    );
                }
            }
        } else {
            let empty = self.displays.is_empty();
            viewport = viewport.child(
                div()
                    .flex()
                    .flex_col()
                    .items_center()
                    .gap(px(14.0))
                    .when(empty, |view| view.child(img(DISPLAY).size(px(72.0))))
                    .text_size(px(13.0))
                    .text_color(rgb(theme.text_muted))
                    .child(locale.waiting_msg(empty)),
            );
        }

        // Transient error banner if any control action failed
        if let Some((action, _)) = self.error_banner {
            viewport = viewport.child(
                div()
                    .absolute()
                    .top_2()
                    .px_3()
                    .py_1()
                    .rounded_md()
                    .bg(rgba(0xB91C1CE8))
                    .text_xs()
                    .text_color(rgb(0xFFFFFF))
                    .child(SharedString::from(locale.control_error(action))),
            );
        }

        div()
            .id("phone-mcp-view-root")
            .relative()
            .font_family(self.font_family.clone())
            .track_focus(&self.focus_handle)
            .on_key_down(cx.listener(Self::on_key_down))
            .size_full()
            .flex()
            .flex_col()
            .bg(rgb(theme.bg_root))
            .text_color(rgb(theme.text_primary))
            .child(toolbar)
            .child(viewport)
            .when_some(
                self.display_overlay.as_ref(),
                |root, overlay| match overlay {
                    DisplayOverlay::Menu(_) => root.child(self.display_menu(theme, cx)),
                    DisplayOverlay::Confirm(target) => {
                        let label = tab_titles
                            .get(&target.display_id)
                            .cloned()
                            .unwrap_or_default();
                        root.child(self.destroy_dialog(label, theme, cx))
                    }
                },
            )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use image::{ImageBuffer, Rgba};

    #[test]
    fn only_a_reviewed_and_still_current_target_can_be_destroyed() {
        let mut vd: VirtualDisplayInfo = serde_json::from_value(serde_json::json!({
            "active": true, "display_id": 84, "name": "work",
            "foreground_pkg": "example.calc", "idle_timeout_secs": 600
        }))
        .unwrap();
        let menu = || {
            DisplayOverlay::Menu(DisplayTarget {
                display_id: 84,
                name: "work".into(),
                package: Some("example.calc".into()),
            })
        };
        assert!(menu().confirm(Some(&vd)).is_none());
        assert!(menu().review(None).is_none());
        let pending = || menu().review(Some(&vd)).unwrap();
        assert!(matches!(
            pending().confirm(Some(&vd)),
            Some(ViewerCommand::DestroyVd { display_id: 84 })
        ));
        assert!(pending().confirm(None).is_none());
        let before_switch = pending();
        let before_relaunch = pending();
        vd.display_id = Some(85);
        assert!(menu().review(Some(&vd)).is_none());
        assert!(before_switch.confirm(Some(&vd)).is_none());
        vd.display_id = Some(84);
        vd.foreground_pkg = Some("example.other".into());
        assert!(menu().review(Some(&vd)).is_none());
        assert!(before_relaunch.confirm(Some(&vd)).is_none());
    }

    #[test]
    fn stream_rejections_use_localized_and_distinct_reasons() {
        let lock = StreamBlock::from_forbidden("BLOCKED_SENSITIVE_CONTEXT LOCKSCREEN_VD_DISABLED");
        assert_eq!(lock, StreamBlock::Locked);
        assert_eq!(UiLocale::En.stream_card(lock).0, "Phone locked");
        assert_eq!(UiLocale::Zh.stream_card(lock).0, "手机已锁屏");
        let help = StreamBlock::from_forbidden("OWNER_ASSISTANCE");
        assert_eq!(UiLocale::Zh.stream_card(help).0, "等待机主协助");
        assert_eq!(
            UiLocale::En.stream_card(help).0,
            "Waiting for the phone owner"
        );
        assert_eq!(
            StreamBlock::from_forbidden("FLAG_SECURE"),
            StreamBlock::Sensitive
        );
        assert_eq!(
            StreamBlock::from_forbidden("unrecognized"),
            StreamBlock::Denied
        );
    }

    #[test]
    fn reconciles_actual_viewport_after_wayland_configure_without_resize_loop() {
        let mut settled = SettledViewport::default();
        let now = Instant::now();
        let win = (372.0, 850.0);
        let vp = (372.0, 806.0);
        assert!(!settled.observe(win, vp, now));
        assert!(settled.observe(win, vp, now + Duration::from_millis(200)));
        assert!(!settled.observe(win, vp, now + Duration::from_secs(1)));
        let frame = (992, 1748);
        let (w, h) = fit_actual_viewport(win, vp, frame).unwrap();
        assert_eq!((w, h), (372.0, 700.0));
        assert_eq!(fit_actual_viewport((w, h), (w, h - 44.0), frame), None);
        assert_eq!(
            fit_actual_viewport((810.0, 760.0), (810.0, 700.0), (1, 1)),
            Some((700.0, 760.0))
        );
        assert_eq!(
            fit_actual_viewport((340.0, 500.0), (340.0, 456.0), (1, 3)),
            None
        );
        assert_eq!(fit_actual_viewport(win, (0., 0.), frame), None);
    }

    #[test]
    fn fits_portrait_landscape_and_clamped_window_aspect_ratios_exactly() {
        // Default 1080x2340 with no display clamp -> exact 372x850 (372x806 viewport + 44px toolbar)
        let (w, h) = compute_fitted_window_size(1080, 2340, None);
        assert_eq!((w, h), (372.0, 850.0));
        let vp_ratio = w / (h - TOOLBAR_HEIGHT_PX);
        assert!((vp_ratio - (1080.0 / 2340.0)).abs() < 0.002);

        // 14" MacBook Pro (1512x982) -> 85% usable height, exact portrait ratio
        let (w_mbp, h_mbp) = compute_fitted_window_size(1080, 2340, Some((1512.0, 982.0)));
        assert!(h_mbp <= 850.0 && w_mbp >= MIN_WINDOW_WIDTH_PX);
        let mbp_ratio = w_mbp / (h_mbp - TOOLBAR_HEIGHT_PX);
        assert!((mbp_ratio - (1080.0 / 2340.0)).abs() < 0.003);

        // Landscape 2340x1080 -> wide window matching exact landscape ratio
        let (wl, hl) = compute_fitted_window_size(2340, 1080, Some((1512.0, 982.0)));
        assert!(wl > hl);
        let land_ratio = wl / (hl - TOOLBAR_HEIGHT_PX);
        assert!((land_ratio - (2340.0 / 1080.0)).abs() < 0.01);

        // Bubble resized VD (1008x1800) -> exact ratio
        let (wb, hb) = compute_fitted_window_size(1008, 1800, None);
        let bubble_ratio = wb / (hb - TOOLBAR_HEIGHT_PX);
        assert!((bubble_ratio - (1008.0 / 1800.0)).abs() < 0.003);
    }

    #[test]
    fn tab_titles_omit_id_unless_duplicate_labels_exist() {
        let mk = |id: u32, label: &str| VirtualDisplayInfo {
            layout_id: None,
            active: true,
            name: format!("vd_{id}"),
            display_id: Some(id),
            width: None,
            height: None,
            dpi: None,
            foreground_pkg: Some("pkg".into()),
            app_label: Some(label.into()),
            icon_sha256: None,
            idle_timeout_secs: 600,
            allow_lockscreen_vd: false,
            human_locked: false,
            human_yield_remaining_ms: 0,
            app_exited: false,
        };

        let unique = build_tab_titles(&[mk(84, "哔哩哔哩"), mk(85, "设置")], UiLocale::Zh);
        assert_eq!(unique.get(&84).map(String::as_str), Some("哔哩哔哩"));
        assert_eq!(unique.get(&85).map(String::as_str), Some("设置"));

        let dupes = build_tab_titles(
            &[mk(84, "设置"), mk(85, "设置"), mk(86, "微信")],
            UiLocale::Zh,
        );
        assert_eq!(dupes.get(&84).map(String::as_str), Some("设置 #84"));
        assert_eq!(dupes.get(&85).map(String::as_str), Some("设置 #85"));
        assert_eq!(dupes.get(&86).map(String::as_str), Some("微信"));
    }

    #[test]
    fn decodes_png_icon_to_bgra_render_image() {
        let mut png_bytes = Vec::new();
        let src: ImageBuffer<Rgba<u8>, Vec<u8>> =
            ImageBuffer::from_pixel(4, 4, Rgba([0x11, 0x22, 0x33, 0xFF]));
        let mut cursor = std::io::Cursor::new(&mut png_bytes);
        src.write_to(&mut cursor, image::ImageFormat::Png).unwrap();

        let render_img = decode_png_to_render_image(&png_bytes).expect("valid png must decode");
        assert_eq!(render_img.frame_count(), 1);
        assert!(decode_png_to_render_image(b"not a png").is_none());
    }

    #[test]
    fn adaptive_theme_palette_distinguishes_light_and_dark_appearances() {
        let light = ThemePalette::from_appearance(WindowAppearance::Light);
        let dark = ThemePalette::from_appearance(WindowAppearance::Dark);
        assert!(!light.is_dark && dark.is_dark);
        assert_eq!(light.bg_toolbar, 0xF7F9FC);
        assert_eq!(dark.bg_toolbar, 0x11151E);
        assert_eq!(
            ThemePalette::from_appearance(WindowAppearance::VibrantLight),
            light
        );
        assert_eq!(
            ThemePalette::from_appearance(WindowAppearance::VibrantDark),
            dark
        );
        assert_eq!(UiLocale::Zh.tip_back(), "返回");
        assert_eq!(UiLocale::En.tip_back(), "Back");
    }
}
