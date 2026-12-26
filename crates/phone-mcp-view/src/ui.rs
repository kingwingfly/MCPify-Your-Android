use std::cell::Cell;
use std::collections::HashMap;
use std::ops::Range;
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::{AtomicI32, Ordering};
use std::time::Duration;

use gpui::{
    App, Bounds, Context, ElementInputHandler, EntityInputHandler, FocusHandle, Focusable,
    IntoElement, KeyDownEvent, MouseButton, MouseDownEvent, MouseMoveEvent, MouseUpEvent,
    ObjectFit, Pixels, Point, Render, RenderImage, ScrollDelta, ScrollEvent, SharedString,
    UTF16Selection, Window, canvas, div, img, point, prelude::*, px, rgb, rgba, size, svg,
};
use phone_mcp_core::types::VirtualDisplayInfo;

use crate::client::{ViewerBackendHandle, ViewerCommand, ViewerEvent};
#[cfg(target_os = "macos")]
use crate::decoder::SendablePixelBuffer;
use crate::decoder::{DecodedFrame, map_window_point_to_vd};

/// Dedicated process exit code when `--auto-exit-when-empty` closes cleanly on an empty VD list.
/// Distinct from exit `0` (manual window close) so `phone-mcp-proxy --pause-on-preview-close`
/// never fires a false emergency pause or silences future sessions during SSE race windows.
pub const EXIT_CODE_AUTO_EMPTY: i32 = 42;

/// Fixed top toolbar height in logical pixels so viewport height = `window_content_h - TOOLBAR_HEIGHT_PX`.
pub const TOOLBAR_HEIGHT_PX: f32 = 44.0;
pub const DEFAULT_VD_WIDTH: u32 = 1080;
pub const DEFAULT_VD_HEIGHT: u32 = 2340;
const MIN_WINDOW_WIDTH_PX: f32 = 340.0;
const DEFAULT_MAX_WINDOW_HEIGHT_PX: f32 = 850.0;
const MAX_ICON_CACHE_ENTRIES: usize = 24;

// Refined Apple / Linear Obsidian Glass palette matching Prism
const BG_ROOT: u32 = 0x0B0D12;
const BG_TOOLBAR: u32 = 0x11151E;
const BG_SURFACE: u32 = 0x181D29;
const BG_TAB_ACTIVE: u32 = 0x1D2434;
const BG_TAB_HOVER: u32 = 0x181F2E;
const BG_BTN: u32 = 0x19202E;
const BG_BTN_HOVER: u32 = 0x242E42;
const BORDER_SUBTLE: u32 = 0x1F2633;
const BORDER_CONTROL: u32 = 0x2A3448;
const BORDER_TAB_ACTIVE: u32 = 0x334155;
const ACCENT_CYAN: u32 = 0x22D3EE;
const ACCENT_INDIGO_BG: u32 = 0x4F46E5;
const ACCENT_INDIGO_HOVER: u32 = 0x6366F1;
const ACCENT_INDIGO_BORDER: u32 = 0x818CF8;
const AMBER_BG: u32 = 0x2D2111;
const AMBER_BG_HOVER: u32 = 0x3D2D16;
const AMBER_BORDER: u32 = 0x854D0E;
const AMBER_TEXT: u32 = 0xFBBF24;
const ROSE_BG_HOVER: u32 = 0x331B23;
const ROSE_BORDER_HOVER: u32 = 0x7F1D1D;
const CRIMSON_BG: u32 = 0x991B1B;
const CRIMSON_BG_HOVER: u32 = 0xB91C1C;
const CRIMSON_BORDER: u32 = 0xDC2626;
const EMERALD_BG: u32 = 0x065F46;
const EMERALD_BG_HOVER: u32 = 0x047857;
const EMERALD_BORDER: u32 = 0x10B981;
const SOFT_ROSE: u32 = 0xFCA5A5;
const TEXT_PRIMARY: u32 = 0xF1F5F9;
const TEXT_SECONDARY: u32 = 0xCBD5E1;
const TEXT_MUTED: u32 = 0x94A3B8;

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
    // GPUI RenderImage expects BGRA pixel layout
    for px in rgba.chunks_exact_mut(4) {
        px.swap(0, 2);
    }
    let frame = image::Frame::new(rgba);
    Some(Arc::new(RenderImage::new(smallvec::smallvec![frame])))
}

fn base_vd_label(vd: &VirtualDisplayInfo) -> &str {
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
        .unwrap_or("副屏")
}

/// Returns clean tab titles without noisy `#id` suffixes unless two active tabs share the same label.
fn build_tab_titles(displays: &[VirtualDisplayInfo]) -> HashMap<u32, String> {
    let mut counts: HashMap<&str, usize> = HashMap::new();
    for vd in displays {
        if vd.display_id.unwrap_or(0) > 0 {
            *counts.entry(base_vd_label(vd)).or_insert(0) += 1;
        }
    }
    let mut out = HashMap::new();
    for vd in displays {
        let Some(vid) = vd.display_id.filter(|&id| id > 0) else {
            continue;
        };
        let label = base_vd_label(vd);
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

pub struct PhoneViewerApp {
    backend: ViewerBackendHandle,
    auto_exit_when_empty: bool,
    exit_code: Arc<AtomicI32>,
    font_family: SharedString,
    focus_handle: FocusHandle,
    status_text: String,
    error_banner: Option<String>,
    displays: Vec<VirtualDisplayInfo>,
    selected_id: Option<u32>,
    seen_first_vd_state: bool,
    last_preview_open_seq: u64,
    act_paused: bool,
    sensitive_paused: bool,
    stream_width: u32,
    stream_height: u32,
    last_fitted_ratio: Option<f32>,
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
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let focus_handle = cx.focus_handle();
        window.focus(&focus_handle, cx);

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
            focus_handle,
            status_text: "正在连接…".into(),
            error_banner: None,
            displays: Vec::new(),
            selected_id: None,
            seen_first_vd_state: false,
            last_preview_open_seq: 0,
            act_paused: false,
            sensitive_paused: false,
            stream_width: DEFAULT_VD_WIDTH,
            stream_height: DEFAULT_VD_HEIGHT,
            last_fitted_ratio: Some((DEFAULT_VD_WIDTH as f32) / (DEFAULT_VD_HEIGHT as f32)),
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
        self.current_frame = next;
    }

    fn maybe_fit_window_to_frame(&mut self, width: u32, height: u32, window: &mut Window, cx: &App) {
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

        while let Ok(ev) = self.backend.event_rx.try_recv() {
            match ev {
                ViewerEvent::ConnectionStatus(s) => {
                    self.status_text = s;
                    changed = true;
                }
                ViewerEvent::ErrorBanner(msg) => {
                    self.error_banner = Some(msg);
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
                ViewerEvent::SensitivePaused(paused) => {
                    self.sensitive_paused = paused;
                    if paused {
                        self.replace_frame(None, window);
                    }
                    changed = true;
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
                    self.displays = snap
                        .active_displays
                        .into_iter()
                        .filter(|d| d.active && d.display_id.unwrap_or(0) > 0)
                        .collect();

                    let focus_valid = snap.preview_focus_display_id.filter(|&fid| {
                        self.displays.iter().any(|d| d.display_id == Some(fid))
                    });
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
                        self.selected_id = None;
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
                            if let Some(fid) = focus_valid {
                                if self.selected_id != Some(fid) {
                                    self.selected_id = Some(fid);
                                    self.sensitive_paused = false;
                                    self.replace_frame(None, window);
                                    self.backend.send(ViewerCommand::SelectDisplay(Some(fid)));
                                }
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
                            self.replace_frame(None, window);
                            self.backend.send(ViewerCommand::SelectDisplay(target));
                        }
                        if let Some((w, h)) = self
                            .selected_vd()
                            .and_then(|vd| vd.width.zip(vd.height))
                            .filter(|&(w, h)| w > 0 && h > 0)
                        {
                            if self.current_frame.is_none() {
                                self.stream_width = w;
                                self.stream_height = h;
                                self.maybe_fit_window_to_frame(w, h, window, cx);
                            }
                        }
                    }
                }
            }
        }

        if let Some((frame_id, decoded)) = self.backend.frames.take() {
            if self.selected_id == Some(frame_id) && !self.act_paused && !self.sensitive_paused {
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
        }

        if changed {
            cx.notify();
        }
    }

    fn selected_vd(&self) -> Option<&VirtualDisplayInfo> {
        let id = self.selected_id?;
        self.displays.iter().find(|d| d.display_id == Some(id))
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
        if self.act_paused
            || self.sensitive_paused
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
                if let Some(display_id) = self.selected_id {
                    if !self.act_paused && !self.sensitive_paused {
                        self.backend.send(ViewerCommand::Key {
                            display_id,
                            keycode: KEYCODE_BACK,
                        });
                    }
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
        let Some(display_id) = self.selected_id else {
            return;
        };
        if self.act_paused
            || self.sensitive_paused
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
            if let Some(text) = cx.read_from_clipboard().and_then(|item| item.text()) {
                if !text.is_empty() {
                    self.backend.send(ViewerCommand::CommitText { display_id, text });
                }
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
        if self.selected_id != Some(id) {
            self.selected_id = Some(id);
            self.sensitive_paused = false;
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
        if !text.is_empty() {
            if let Some(display_id) = self.selected_id {
                if !self.act_paused && !self.sensitive_paused {
                    self.backend.send(ViewerCommand::CommitText {
                        display_id,
                        text: text.to_string(),
                    });
                }
            }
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

impl Render for PhoneViewerApp {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let selected_id = self.selected_id;
        let selected_locked = self.selected_vd().map(|v| v.human_locked).unwrap_or(false);
        let act_paused = self.act_paused;
        let sensitive_paused = self.sensitive_paused;

        // Top toolbar: sleek Apple/Linear Obsidian Glass bar with real Android app-icon tabs
        // and refined macOS tonal/ghost controls
        let tab_titles = build_tab_titles(&self.displays);
        let mut tab_strip = div()
            .flex()
            .items_center()
            .gap(px(4.0))
            .flex_1()
            .min_w_0()
            .overflow_hidden();
        if self.displays.is_empty() {
            tab_strip = tab_strip.child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(6.0))
                    .min_w_0()
                    .overflow_hidden()
                    .child(
                        svg()
                            .path("icons/phone.svg")
                            .w(px(14.0))
                            .h(px(14.0))
                            .flex_shrink_0()
                            .text_color(rgb(ACCENT_CYAN)),
                    )
                    .child(
                        div()
                            .text_size(px(12.0))
                            .text_color(rgb(TEXT_MUTED))
                            .whitespace_nowrap()
                            .overflow_hidden()
                            .text_ellipsis()
                            .child(SharedString::from(self.status_text.clone())),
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
                    .unwrap_or_else(|| "副屏".to_string());
                let cached_icon = vd
                    .icon_sha256
                    .as_deref()
                    .and_then(|sha| self.icon_cache.get(sha).cloned());

                let mut tab_el = div()
                    .id(("vd-tab", vid))
                    .h(px(28.0))
                    .flex()
                    .items_center()
                    .gap(px(5.0))
                    .px(px(7.0))
                    .rounded(px(7.0))
                    .min_w_0()
                    .overflow_hidden()
                    .cursor_pointer()
                    .border_1()
                    .bg(if is_sel {
                        rgb(BG_TAB_ACTIVE)
                    } else {
                        rgba(0x00000000)
                    })
                    .border_color(if is_sel {
                        rgb(BORDER_TAB_ACTIVE)
                    } else {
                        rgba(0x00000000)
                    })
                    .hover(move |s| {
                        if is_sel {
                            s.bg(rgb(BG_BTN_HOVER))
                        } else {
                            s.bg(rgb(BG_TAB_HOVER)).border_color(rgb(BORDER_SUBTLE))
                        }
                    })
                    .text_color(if is_sel {
                        rgb(TEXT_PRIMARY)
                    } else {
                        rgb(TEXT_MUTED)
                    })
                    .on_click(cx.listener(move |this, _, window, cx| {
                        this.select_tab(vid, window, cx);
                    }));

                if is_sel {
                    tab_el = tab_el.child(
                        div()
                            .w(px(5.0))
                            .h(px(5.0))
                            .rounded_full()
                            .flex_shrink_0()
                            .bg(rgb(ACCENT_CYAN)),
                    );
                }

                if let Some(icon_img) = cached_icon {
                    tab_el = tab_el.child(
                        img(icon_img)
                            .w(px(18.0))
                            .h(px(18.0))
                            .rounded(px(4.0))
                            .flex_shrink_0()
                            .object_fit(ObjectFit::Cover),
                    );
                } else {
                    tab_el = tab_el.child(
                        svg()
                            .path("icons/phone.svg")
                            .w(px(14.0))
                            .h(px(14.0))
                            .flex_shrink_0()
                            .text_color(if is_sel {
                                rgb(ACCENT_CYAN)
                            } else {
                                rgb(TEXT_MUTED)
                            }),
                    );
                }

                if vd.human_locked {
                    tab_el = tab_el.child(
                        svg()
                            .path("icons/lock.svg")
                            .w(px(11.0))
                            .h(px(11.0))
                            .flex_shrink_0()
                            .text_color(rgb(AMBER_TEXT)),
                    );
                }

                tab_el = tab_el.child(
                    div()
                        .text_size(px(12.0))
                        .whitespace_nowrap()
                        .overflow_hidden()
                        .text_ellipsis()
                        .child(tab_title),
                );

                tab_strip = tab_strip.child(tab_el);
            }
        }

        let toolbar = div()
            .w_full()
            .h(px(TOOLBAR_HEIGHT_PX))
            .px(px(8.0))
            .flex()
            .items_center()
            .justify_between()
            .gap(px(6.0))
            .bg(rgb(BG_TOOLBAR))
            .border_b_1()
            .border_color(rgb(BORDER_SUBTLE))
            .child(tab_strip)
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(4.0))
                    .flex_shrink_0()
                    .child(
                        div()
                            .id("btn-back")
                            .h(px(28.0))
                            .flex()
                            .items_center()
                            .gap(px(3.0))
                            .px(px(7.0))
                            .rounded(px(7.0))
                            .text_size(px(12.0))
                            .whitespace_nowrap()
                            .flex_shrink_0()
                            .cursor_pointer()
                            .bg(rgb(BG_BTN))
                            .border_1()
                            .border_color(rgb(BORDER_CONTROL))
                            .text_color(rgb(TEXT_PRIMARY))
                            .hover(|s| s.bg(rgb(BG_BTN_HOVER)))
                            .on_click(cx.listener(|this, _, _, _| {
                                if let Some(id) = this.selected_id {
                                    this.backend.send(ViewerCommand::Key {
                                        display_id: id,
                                        keycode: KEYCODE_BACK,
                                    });
                                }
                            }))
                            .child(
                                svg()
                                    .path("icons/back.svg")
                                    .w(px(13.0))
                                    .h(px(13.0))
                                    .flex_shrink_0()
                                    .text_color(rgb(TEXT_SECONDARY)),
                            )
                            .child("返回"),
                    )
                    .child(
                        div()
                            .id("btn-lock")
                            .h(px(28.0))
                            .flex()
                            .items_center()
                            .gap(px(3.0))
                            .px(px(7.0))
                            .rounded(px(7.0))
                            .text_size(px(12.0))
                            .whitespace_nowrap()
                            .flex_shrink_0()
                            .cursor_pointer()
                            .bg(if selected_locked {
                                rgb(AMBER_BG)
                            } else {
                                rgb(BG_BTN)
                            })
                            .border_1()
                            .border_color(if selected_locked {
                                rgb(AMBER_BORDER)
                            } else {
                                rgb(BORDER_CONTROL)
                            })
                            .text_color(if selected_locked {
                                rgb(AMBER_TEXT)
                            } else {
                                rgb(TEXT_PRIMARY)
                            })
                            .hover(move |s| {
                                if selected_locked {
                                    s.bg(rgb(AMBER_BG_HOVER))
                                } else {
                                    s.bg(rgb(BG_BTN_HOVER))
                                }
                            })
                            .on_click(cx.listener(|this, _, _, _| {
                                if let Some(id) = this.selected_id {
                                    let currently_locked =
                                        this.selected_vd().map(|v| v.human_locked).unwrap_or(false);
                                    this.backend.send(ViewerCommand::SetLock {
                                        display_id: id,
                                        locked: !currently_locked,
                                    });
                                }
                            }))
                            .child(
                                svg()
                                    .path(if selected_locked {
                                        "icons/unlock.svg"
                                    } else {
                                        "icons/lock.svg"
                                    })
                                    .w(px(13.0))
                                    .h(px(13.0))
                                    .flex_shrink_0()
                                    .text_color(if selected_locked {
                                        rgb(AMBER_TEXT)
                                    } else {
                                        rgb(TEXT_SECONDARY)
                                    }),
                            )
                            .child(if selected_locked { "解锁" } else { "锁定" }),
                    )
                    .child(
                        div()
                            .id("btn-close-vd")
                            .h(px(28.0))
                            .flex()
                            .items_center()
                            .gap(px(3.0))
                            .px(px(7.0))
                            .rounded(px(7.0))
                            .text_size(px(12.0))
                            .whitespace_nowrap()
                            .flex_shrink_0()
                            .cursor_pointer()
                            .bg(rgb(BG_BTN))
                            .border_1()
                            .border_color(rgb(BORDER_CONTROL))
                            .text_color(rgb(TEXT_PRIMARY))
                            .hover(|s| {
                                s.bg(rgb(ROSE_BG_HOVER))
                                    .border_color(rgb(ROSE_BORDER_HOVER))
                            })
                            .on_click(cx.listener(|this, _, _, _| {
                                if let Some(id) = this.selected_id {
                                    this.backend.send(ViewerCommand::DestroyVd { display_id: id });
                                }
                            }))
                            .child(
                                svg()
                                    .path("icons/close.svg")
                                    .w(px(13.0))
                                    .h(px(13.0))
                                    .flex_shrink_0()
                                    .text_color(rgb(SOFT_ROSE)),
                            )
                            .child("关闭"),
                    )
                    .child(
                        div()
                            .id("btn-pause-resume")
                            .h(px(28.0))
                            .flex()
                            .items_center()
                            .gap(px(3.0))
                            .px(px(7.0))
                            .rounded(px(7.0))
                            .text_size(px(12.0))
                            .whitespace_nowrap()
                            .flex_shrink_0()
                            .cursor_pointer()
                            .bg(if act_paused {
                                rgb(EMERALD_BG)
                            } else {
                                rgb(CRIMSON_BG)
                            })
                            .border_1()
                            .border_color(if act_paused {
                                rgb(EMERALD_BORDER)
                            } else {
                                rgb(CRIMSON_BORDER)
                            })
                            .text_color(rgb(TEXT_PRIMARY))
                            .hover(move |s| {
                                if act_paused {
                                    s.bg(rgb(EMERALD_BG_HOVER))
                                } else {
                                    s.bg(rgb(CRIMSON_BG_HOVER))
                                }
                            })
                            .on_click(cx.listener(|this, _, _, _| {
                                if this.act_paused {
                                    this.backend.send(ViewerCommand::EmergencyResume);
                                } else {
                                    this.backend.send(ViewerCommand::EmergencyPause);
                                }
                            }))
                            .child(
                                svg()
                                    .path(if act_paused {
                                        "icons/play.svg"
                                    } else {
                                        "icons/stop.svg"
                                    })
                                    .w(px(13.0))
                                    .h(px(13.0))
                                    .flex_shrink_0()
                                    .text_color(rgb(TEXT_PRIMARY)),
                            )
                            .child(if act_paused { "恢复" } else { "熔断" }),
                    ),
            );

        // Video viewport + Bounds capture + Native OS IME ElementInputHandler
        let vp_bounds_cell = self.viewport_bounds.clone();
        let focus_for_ime = self.focus_handle.clone();
        let entity_for_ime = cx.entity();

        let ime_and_bounds_layer = canvas(
            move |bounds, _window, _cx| {
                vp_bounds_cell.set(bounds);
                bounds
            },
            move |bounds, _prepaint, window, cx| {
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
            .bg(rgb(BG_ROOT))
            .flex()
            .items_center()
            .justify_center()
            .on_mouse_down(MouseButton::Left, cx.listener(Self::on_viewport_mouse_down))
            .on_mouse_down(MouseButton::Right, cx.listener(Self::on_viewport_mouse_down))
            .on_mouse_move(cx.listener(Self::on_viewport_mouse_move))
            .on_mouse_up(MouseButton::Left, cx.listener(Self::on_viewport_mouse_up))
            .on_mouse_up_out(MouseButton::Left, cx.listener(Self::on_viewport_mouse_up))
            .on_scroll(cx.listener(Self::on_viewport_scroll))
            .child(ime_and_bounds_layer);

        let selected_app_exited = self.selected_vd().is_some_and(|v| v.app_exited);
        let selected_label = self
            .selected_vd()
            .map(base_vd_label)
            .unwrap_or("当前应用")
            .to_string();
        let selected_icon = self
            .selected_vd()
            .and_then(|v| v.icon_sha256.as_deref())
            .and_then(|sha| self.icon_cache.get(sha).cloned());

        if act_paused || sensitive_paused {
            let (headline, detail) = if act_paused {
                ("远程操控已熔断暂停", "所有后台副屏已销毁，点击右上角「恢复」重新启用")
            } else {
                ("隐私保护盾已触发", "检测到金融 / FLAG_SECURE 敏感页面，视频流与远程操控已自动阻断")
            };
            viewport = viewport.child(
                div()
                    .flex()
                    .flex_col()
                    .items_center()
                    .gap_2()
                    .px_6()
                    .py_4()
                    .rounded_xl()
                    .bg(rgb(BG_SURFACE))
                    .border_1()
                    .border_color(rgb(BORDER_SUBTLE))
                    .child(
                        div()
                            .text_base()
                            .text_color(rgb(ACCENT_CYAN))
                            .child(headline),
                    )
                    .child(
                        div()
                            .text_xs()
                            .text_color(rgb(TEXT_MUTED))
                            .child(detail),
                    ),
            );
        } else if selected_app_exited {
            let mut card = div()
                .flex()
                .flex_col()
                .items_center()
                .gap(px(10.0))
                .px(px(24.0))
                .py(px(22.0))
                .mx(px(20.0))
                .rounded(px(14.0))
                .bg(rgb(BG_SURFACE))
                .border_1()
                .border_color(rgb(BORDER_CONTROL));

            if let Some(icon_img) = selected_icon {
                card = card.child(
                    img(icon_img)
                        .w(px(44.0))
                        .h(px(44.0))
                        .rounded(px(10.0))
                        .object_fit(ObjectFit::Cover),
                );
            } else {
                card = card.child(
                    div()
                        .w(px(44.0))
                        .h(px(44.0))
                        .rounded(px(10.0))
                        .bg(rgb(BG_TAB_ACTIVE))
                        .border_1()
                        .border_color(rgb(BORDER_TAB_ACTIVE))
                        .flex()
                        .items_center()
                        .justify_center()
                        .child(
                            svg()
                                .path("icons/phone.svg")
                                .w(px(22.0))
                                .h(px(22.0))
                                .text_color(rgb(ACCENT_CYAN)),
                        ),
                );
            }

            card = card
                .child(
                    div()
                        .text_size(px(15.0))
                        .text_color(rgb(TEXT_PRIMARY))
                        .child(format!("{selected_label} 已退出")),
                )
                .child(
                    div()
                        .text_size(px(12.0))
                        .text_color(rgb(TEXT_MUTED))
                        .child("虚拟副屏无系统桌面，按返回键已退出当前应用"),
                )
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(10.0))
                        .pt(px(6.0))
                        .child(
                            div()
                                .id("btn-recovery-relaunch")
                                .h(px(34.0))
                                .flex()
                                .items_center()
                                .gap(px(6.0))
                                .px(px(14.0))
                                .rounded(px(8.0))
                                .text_size(px(13.0))
                                .whitespace_nowrap()
                                .cursor_pointer()
                                .bg(rgb(ACCENT_INDIGO_BG))
                                .border_1()
                                .border_color(rgb(ACCENT_INDIGO_BORDER))
                                .text_color(rgb(TEXT_PRIMARY))
                                .hover(|s| s.bg(rgb(ACCENT_INDIGO_HOVER)))
                                .on_click(cx.listener(|this, _, _, cx| {
                                    cx.stop_propagation();
                                    if let Some(id) = this.selected_id {
                                        this.backend.send(ViewerCommand::RelaunchVd {
                                            display_id: id,
                                        });
                                    }
                                }))
                                .child(
                                    svg()
                                        .path("icons/refresh.svg")
                                        .w(px(14.0))
                                        .h(px(14.0))
                                        .flex_shrink_0()
                                        .text_color(rgb(TEXT_PRIMARY)),
                                )
                                .child("重新打开"),
                        )
                        .child(
                            div()
                                .id("btn-recovery-close")
                                .h(px(34.0))
                                .flex()
                                .items_center()
                                .gap(px(6.0))
                                .px(px(14.0))
                                .rounded(px(8.0))
                                .text_size(px(13.0))
                                .whitespace_nowrap()
                                .cursor_pointer()
                                .bg(rgb(BG_BTN))
                                .border_1()
                                .border_color(rgb(BORDER_CONTROL))
                                .text_color(rgb(TEXT_PRIMARY))
                                .hover(|s| {
                                    s.bg(rgb(ROSE_BG_HOVER))
                                        .border_color(rgb(ROSE_BORDER_HOVER))
                                })
                                .on_click(cx.listener(|this, _, _, cx| {
                                    cx.stop_propagation();
                                    if let Some(id) = this.selected_id {
                                        this.backend.send(ViewerCommand::DestroyVd {
                                            display_id: id,
                                        });
                                    }
                                }))
                                .child(
                                    svg()
                                        .path("icons/close.svg")
                                        .w(px(14.0))
                                        .h(px(14.0))
                                        .flex_shrink_0()
                                        .text_color(rgb(SOFT_ROSE)),
                                )
                                .child("关闭副屏"),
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
            let msg = if self.displays.is_empty() {
                "等待后台虚拟副屏启动…"
            } else {
                "正在建立 CNSA 2.0 硬件视频流…"
            };
            viewport = viewport.child(
                div()
                    .text_sm()
                    .text_color(rgb(TEXT_MUTED))
                    .child(msg),
            );
        }

        // Transient error banner if any control action failed
        if let Some(ref err) = self.error_banner {
            viewport = viewport.child(
                div()
                    .absolute()
                    .top_2()
                    .px_3()
                    .py_1()
                    .rounded_md()
                    .bg(rgba(0x7F1D1DE8))
                    .text_xs()
                    .text_color(rgb(TEXT_PRIMARY))
                    .child(SharedString::from(err.clone())),
            );
        }

        div()
            .id("phone-mcp-view-root")
            .font_family(self.font_family.clone())
            .track_focus(&self.focus_handle)
            .on_key_down(cx.listener(Self::on_key_down))
            .size_full()
            .flex()
            .flex_col()
            .bg(rgb(BG_ROOT))
            .text_color(rgb(TEXT_PRIMARY))
            .child(toolbar)
            .child(viewport)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use image::{ImageBuffer, Rgba};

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

        let unique = build_tab_titles(&[mk(84, "哔哩哔哩"), mk(85, "设置")]);
        assert_eq!(unique.get(&84).map(String::as_str), Some("哔哩哔哩"));
        assert_eq!(unique.get(&85).map(String::as_str), Some("设置"));

        let dupes = build_tab_titles(&[mk(84, "设置"), mk(85, "设置"), mk(86, "微信")]);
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
}
