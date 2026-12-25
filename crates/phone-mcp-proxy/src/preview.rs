use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Mutex as StdMutex};
use std::time::{Duration, Instant};

use anyhow::Result;
use tokio::sync::{Notify, mpsc};
use tracing::{info, warn};

/// Default preview frame polling cadence (~5 FPS).
pub const DEFAULT_POLL_INTERVAL: Duration = Duration::from_millis(200);
/// Default grace window after `manage_virtual_display(create)` before `204` disarms polling.
pub const DEFAULT_CREATE_GRACE: Duration = Duration::from_millis(2_500);
/// Default JPEG target width & quality for the floating preview card.
pub const PREVIEW_MAX_WIDTH: u32 = 480;
pub const PREVIEW_JPEG_QUALITY: u8 = 65;

const MAX_CONSECUTIVE_ERRORS: u32 = 5;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PreviewAction {
    SwitchNextVd,
    SilenceSession,
    EmergencyPause,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VdTrigger {
    Arm {
        preferred_display_id: Option<u32>,
        is_create: bool,
    },
    CheckAfterDestroy {
        destroy_all: bool,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FramePollResult {
    Frame {
        display_id: u32,
        name: String,
        package: String,
        all_ids: Vec<u32>,
        jpeg: Vec<u8>,
    },
    Redacted {
        display_id: Option<u32>,
        name: String,
        package: String,
        all_ids: Vec<u32>,
        reason: String,
    },
    NoActiveVd,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PreviewRenderState {
    pub visible: bool,
    pub redacted: bool,
    pub title: String,
    pub subtitle: String,
    pub switch_label: String,
    pub jpeg: Vec<u8>,
}

impl PreviewRenderState {
    pub fn hidden() -> Self {
        Self {
            visible: false,
            redacted: false,
            title: String::new(),
            subtitle: String::new(),
            switch_label: String::new(),
            jpeg: Vec::new(),
        }
    }
}

pub trait PreviewSink: Send + Sync + 'static {
    fn render(&self, state: &PreviewRenderState);
}

pub trait PreviewTransport: Send + Sync + 'static {
    fn fetch_frame(
        &self,
        display_id: Option<u32>,
        max_width: u32,
        quality: u8,
    ) -> Pin<Box<dyn Future<Output = Result<FramePollResult>> + Send + '_>>;

    fn send_emergency_pause(
        &self,
    ) -> Pin<Box<dyn Future<Output = Result<()>> + Send + '_>>;
}

/// Parses comma-separated `X-VD-All-Ids` into a deterministic sorted unique list.
pub fn parse_vd_all_ids(raw: &str, fallback_id: Option<u32>) -> Vec<u32> {
    let mut ids: Vec<u32> = raw
        .split(',')
        .filter_map(|part| part.trim().parse::<u32>().ok())
        .filter(|&id| id > 0)
        .collect();
    if let Some(fid) = fallback_id {
        if fid > 0 && !ids.contains(&fid) {
            ids.push(fid);
        }
    }
    ids.sort_unstable();
    ids.dedup();
    ids
}

/// Inspects an outgoing JSON-RPC `POST /mcp/act` body to determine whether the floating VD
/// preview poller should arm or immediately verify teardown.
pub fn detect_vd_trigger(body_bytes: &[u8]) -> Option<VdTrigger> {
    let v: serde_json::Value = serde_json::from_slice(body_bytes).ok()?;
    if v.get("method").and_then(|m| m.as_str()) != Some("tools/call") {
        return None;
    }
    let params = v.get("params")?;
    let name = params.get("name").and_then(|n| n.as_str())?;
    let args = params.get("arguments");

    if name == "manage_virtual_display" {
        let op = args
            .and_then(|a| a.get("op"))
            .and_then(|o| o.as_str())
            .unwrap_or("status");
        return match op {
            "create" => Some(VdTrigger::Arm {
                preferred_display_id: None,
                is_create: true,
            }),
            "destroy" => Some(VdTrigger::CheckAfterDestroy { destroy_all: false }),
            "destroy_all" => Some(VdTrigger::CheckAfterDestroy { destroy_all: true }),
            _ => Some(VdTrigger::Arm {
                preferred_display_id: None,
                is_create: false,
            }),
        };
    }

    let did = args
        .and_then(|a| a.get("display_id"))
        .and_then(|d| d.as_u64())
        .and_then(|d| u32::try_from(d).ok())?;
    if did > 0 {
        return Some(VdTrigger::Arm {
            preferred_display_id: Some(did),
            is_create: false,
        });
    }
    None
}

fn format_switch_label(all_ids: &[u32], active_id: Option<u32>) -> String {
    if all_ids.len() <= 1 {
        return String::new();
    }
    let pos = active_id
        .and_then(|id| all_ids.iter().position(|&x| x == id))
        .unwrap_or(0)
        + 1;
    format!("切换 {pos}/{}", all_ids.len())
}

fn format_vd_title(display_id: Option<u32>, name: &str) -> String {
    match (display_id, name.trim()) {
        (Some(id), "") => format!("棱镜 · VD #{id}"),
        (Some(id), n) => format!("棱镜 · VD #{id} ({n})"),
        (None, _) => "棱镜 · 副屏预览".to_string(),
    }
}

fn next_display_id(all_ids: &[u32], current: Option<u32>) -> Option<u32> {
    if all_ids.len() <= 1 {
        return all_ids.first().copied();
    }
    let idx = current
        .and_then(|id| all_ids.iter().position(|&x| x == id))
        .unwrap_or(0);
    Some(all_ids[(idx + 1) % all_ids.len()])
}

#[derive(Debug, Default)]
struct PollerState {
    armed: bool,
    silenced: bool,
    pending_destroy_check: bool,
    ever_saw_active: bool,
    create_grace_until: Option<Instant>,
    selected_display_id: Option<u32>,
    last_active_id: Option<u32>,
    all_ids: Vec<u32>,
    consecutive_errors: u32,
}

/// Handle held by `PqcMtlsClient` / `stdio` / `serve` to arm the zero-idle VD preview poller.
#[derive(Clone)]
pub struct PreviewHandle {
    state: Arc<StdMutex<PollerState>>,
    wake: Arc<Notify>,
    #[cfg(test)]
    action_tx: mpsc::UnboundedSender<PreviewAction>,
}

impl PreviewHandle {
    pub fn apply_trigger(&self, trigger: VdTrigger, create_grace: Duration) {
        let mut st = self.state.lock().unwrap();
        match trigger {
            VdTrigger::Arm {
                preferred_display_id,
                is_create,
            } => {
                if is_create && !st.armed {
                    // Brand-new VD session after idle: clear any previous session silence.
                    st.silenced = false;
                }
                if st.silenced {
                    return;
                }
                if !st.armed {
                    st.ever_saw_active = false;
                }
                st.armed = true;
                st.consecutive_errors = 0;
                if is_create {
                    st.create_grace_until = Some(Instant::now() + create_grace);
                }
                if let Some(did) = preferred_display_id {
                    if st.selected_display_id.is_none() {
                        st.selected_display_id = Some(did);
                    }
                }
            }
            VdTrigger::CheckAfterDestroy { destroy_all } => {
                if destroy_all {
                    st.silenced = false;
                    st.selected_display_id = None;
                }
                st.create_grace_until = None;
                if st.armed {
                    // Ensure an immediate poll verifies whether any VD remains (even if silenced).
                    st.ever_saw_active = true;
                    st.pending_destroy_check = true;
                }
            }
        }
        drop(st);
        self.wake.notify_one();
    }

    #[cfg(test)]
    pub fn send_action(&self, action: PreviewAction) {
        let _ = self.action_tx.send(action);
        self.wake.notify_one();
    }

    #[cfg(test)]
    pub fn is_armed(&self) -> bool {
        self.state.lock().unwrap().armed
    }

    #[cfg(test)]
    pub fn is_silenced(&self) -> bool {
        self.state.lock().unwrap().silenced
    }
}

pub struct PreviewRuntime {
    handle: PreviewHandle,
    action_rx: mpsc::UnboundedReceiver<PreviewAction>,
    poll_interval: Duration,
}

impl PreviewRuntime {
    pub fn new(poll_interval: Duration) -> (Self, PreviewHandle, mpsc::UnboundedSender<PreviewAction>) {
        let (action_tx, action_rx) = mpsc::unbounded_channel();
        let handle = PreviewHandle {
            state: Arc::new(StdMutex::new(PollerState::default())),
            wake: Arc::new(Notify::new()),
            #[cfg(test)]
            action_tx: action_tx.clone(),
        };
        let rt = Self {
            handle: handle.clone(),
            action_rx,
            poll_interval,
        };
        (rt, handle, action_tx)
    }

    /// Runs the zero-idle event-driven preview poller & UI button dispatcher until cancelled.
    pub async fn run<T: PreviewTransport, S: PreviewSink>(
        mut self,
        transport: Arc<T>,
        sink: Arc<S>,
        mut shutdown_rx: tokio::sync::watch::Receiver<bool>,
    ) {
        loop {
            // Drain any pending UI button actions first.
            while let Ok(action) = self.action_rx.try_recv() {
                self.handle_action(action, &transport, &sink).await;
            }

            let should_poll = {
                let st = self.handle.state.lock().unwrap();
                st.armed && (!st.silenced || st.pending_destroy_check)
            };

            if !should_poll {
                tokio::select! {
                    _ = self.handle.wake.notified() => {}
                    maybe_act = self.action_rx.recv() => {
                        if let Some(act) = maybe_act {
                            self.handle_action(act, &transport, &sink).await;
                        } else {
                            break;
                        }
                    }
                    changed = shutdown_rx.changed() => {
                        if changed.is_err() || *shutdown_rx.borrow() {
                            break;
                        }
                    }
                }
                continue;
            }

            // Armed and not silenced: execute one poll step.
            self.poll_once(&transport, &sink).await;

            // Wait for poll_interval OR immediate wakeup (e.g. VD switch / silence / pause / shutdown).
            tokio::select! {
                _ = tokio::time::sleep(self.poll_interval) => {}
                _ = self.handle.wake.notified() => {}
                maybe_act = self.action_rx.recv() => {
                    if let Some(act) = maybe_act {
                        self.handle_action(act, &transport, &sink).await;
                    } else {
                        break;
                    }
                }
                changed = shutdown_rx.changed() => {
                    if changed.is_err() || *shutdown_rx.borrow() {
                        break;
                    }
                }
            }
        }

        sink.render(&PreviewRenderState::hidden());
    }

    async fn handle_action<T: PreviewTransport, S: PreviewSink>(
        &self,
        action: PreviewAction,
        transport: &Arc<T>,
        sink: &Arc<S>,
    ) {
        match action {
            PreviewAction::SwitchNextVd => {
                let next_id = {
                    let mut st = self.handle.state.lock().unwrap();
                    let cur = st.selected_display_id.or(st.last_active_id);
                    let nxt = next_display_id(&st.all_ids, cur);
                    st.selected_display_id = nxt;
                    nxt
                };
                if let Some(id) = next_id {
                    info!(display_id = id, "Mac preview switched target virtual display");
                }
            }
            PreviewAction::SilenceSession => {
                {
                    let mut st = self.handle.state.lock().unwrap();
                    st.silenced = true;
                }
                sink.render(&PreviewRenderState::hidden());
                info!("Mac preview silenced for current VD session");
            }
            PreviewAction::EmergencyPause => {
                info!("Mac preview emergency pause triggered; sending signed POST /internal/vd/pause");
                match transport.send_emergency_pause().await {
                    Ok(()) => {
                        {
                            let mut st = self.handle.state.lock().unwrap();
                            st.armed = false;
                            st.silenced = false;
                            st.pending_destroy_check = false;
                            st.ever_saw_active = false;
                            st.selected_display_id = None;
                            st.last_active_id = None;
                            st.all_ids.clear();
                            st.create_grace_until = None;
                        }
                        sink.render(&PreviewRenderState::hidden());
                        info!("emergency pause succeeded; all VDs paused and preview hidden");
                    }
                    Err(e) => {
                        warn!(error = %e, "emergency pause POST /internal/vd/pause failed");
                        let (title, switch_label) = {
                            let st = self.handle.state.lock().unwrap();
                            (
                                format_vd_title(st.last_active_id, ""),
                                format_switch_label(&st.all_ids, st.last_active_id),
                            )
                        };
                        sink.render(&PreviewRenderState {
                            visible: true,
                            redacted: false,
                            title,
                            subtitle: "紧急暂停失败，请重试".to_string(),
                            switch_label,
                            jpeg: Vec::new(),
                        });
                    }
                }
            }
        }
    }

    async fn poll_once<T: PreviewTransport, S: PreviewSink>(
        &self,
        transport: &Arc<T>,
        sink: &Arc<S>,
    ) {
        let target_id = {
            let mut st = self.handle.state.lock().unwrap();
            st.pending_destroy_check = false;
            st.selected_display_id
        };
        let mut res = transport
            .fetch_frame(target_id, PREVIEW_MAX_WIDTH, PREVIEW_JPEG_QUALITY)
            .await;

        // If a specifically selected VD was destroyed while other VDs remain active, fall back
        // immediately to `/internal/vd/active/frame` before disarming.
        if let Ok(FramePollResult::NoActiveVd) = res {
            if target_id.is_some() {
                self.handle.state.lock().unwrap().selected_display_id = None;
                res = transport
                    .fetch_frame(None, PREVIEW_MAX_WIDTH, PREVIEW_JPEG_QUALITY)
                    .await;
            }
        }

        match res {
            Ok(FramePollResult::Frame {
                display_id,
                name,
                package,
                all_ids,
                jpeg,
            }) => {
                let effective_ids = if all_ids.is_empty() && display_id > 0 {
                    vec![display_id]
                } else {
                    all_ids
                };
                let silenced = {
                    let mut st = self.handle.state.lock().unwrap();
                    st.ever_saw_active = true;
                    st.create_grace_until = None;
                    st.consecutive_errors = 0;
                    st.last_active_id = Some(display_id);
                    st.all_ids = effective_ids.clone();
                    st.silenced
                };
                if silenced {
                    return;
                }
                let pkg_display = if package.trim().is_empty() {
                    "后台副屏".to_string()
                } else {
                    package
                };
                let switch_label = format_switch_label(&effective_ids, Some(display_id));
                sink.render(&PreviewRenderState {
                    visible: true,
                    redacted: false,
                    title: format_vd_title(Some(display_id), &name),
                    subtitle: format!("{pkg_display} · 5 FPS"),
                    switch_label,
                    jpeg,
                });
            }
            Ok(FramePollResult::Redacted {
                display_id,
                name,
                package,
                all_ids,
                reason,
            }) => {
                let silenced = {
                    let mut st = self.handle.state.lock().unwrap();
                    st.ever_saw_active = true;
                    st.create_grace_until = None;
                    st.consecutive_errors = 0;
                    if let Some(id) = display_id {
                        st.last_active_id = Some(id);
                    }
                    if !all_ids.is_empty() {
                        st.all_ids = all_ids.clone();
                    }
                    st.silenced
                };
                if silenced {
                    return;
                }
                let subtitle = if !reason.trim().is_empty() {
                    reason
                } else if !package.trim().is_empty() {
                    format!("{package} (已屏蔽)")
                } else {
                    "敏感界面已屏蔽".to_string()
                };
                let ids_for_label = if all_ids.is_empty() {
                    self.handle.state.lock().unwrap().all_ids.clone()
                } else {
                    all_ids
                };
                sink.render(&PreviewRenderState {
                    visible: true,
                    redacted: true,
                    title: format_vd_title(display_id, &name),
                    subtitle,
                    switch_label: format_switch_label(&ids_for_label, display_id),
                    jpeg: Vec::new(),
                });
            }
            Ok(FramePollResult::NoActiveVd) => {
                let should_disarm = {
                    let mut st = self.handle.state.lock().unwrap();
                    let in_grace = !st.ever_saw_active
                        && st
                            .create_grace_until
                            .map(|until| Instant::now() < until)
                            .unwrap_or(false);
                    if in_grace {
                        false
                    } else {
                        st.armed = false;
                        st.silenced = false;
                        st.pending_destroy_check = false;
                        st.ever_saw_active = false;
                        st.selected_display_id = None;
                        st.last_active_id = None;
                        st.all_ids.clear();
                        st.create_grace_until = None;
                        st.consecutive_errors = 0;
                        true
                    }
                };
                if should_disarm {
                    sink.render(&PreviewRenderState::hidden());
                }
            }
            Err(e) => {
                let disarm_now = {
                    let mut st = self.handle.state.lock().unwrap();
                    st.consecutive_errors += 1;
                    if st.consecutive_errors >= MAX_CONSECUTIVE_ERRORS {
                        st.armed = false;
                        st.ever_saw_active = false;
                        st.create_grace_until = None;
                        st.consecutive_errors = 0;
                        true
                    } else {
                        false
                    }
                };
                warn!(error = %e, disarm = disarm_now, "preview frame poll failed");
                if disarm_now {
                    sink.render(&PreviewRenderState::hidden());
                }
            }
        }
    }
}

// ---------------------------------------------------------------------------
// macOS Native AppKit FFI Backend
// ---------------------------------------------------------------------------

#[cfg(target_os = "macos")]
unsafe extern "C" {
    fn phone_mcp_macos_has_gui_session() -> libc::c_int;
    fn phone_mcp_preview_init(
        cb: extern "C" fn(libc::c_int, *mut libc::c_void),
        user_data: *mut libc::c_void,
    );
    fn phone_mcp_preview_run_loop();
    fn phone_mcp_preview_stop();
    fn phone_mcp_preview_update(
        visible: libc::c_int,
        redacted: libc::c_int,
        title_utf8: *const libc::c_char,
        subtitle_utf8: *const libc::c_char,
        switch_label_utf8: *const libc::c_char,
        jpeg_bytes: *const u8,
        jpeg_len: libc::size_t,
    );
}

#[cfg(target_os = "macos")]
extern "C" fn macos_action_trampoline(action_code: libc::c_int, user_data: *mut libc::c_void) {
    if user_data.is_null() {
        return;
    }
    let tx = unsafe { &*(user_data as *const mpsc::UnboundedSender<PreviewAction>) };
    let action = match action_code {
        1 => PreviewAction::SwitchNextVd,
        2 => PreviewAction::SilenceSession,
        3 => PreviewAction::EmergencyPause,
        _ => return,
    };
    let _ = tx.send(action);
}

pub fn has_gui_session() -> bool {
    #[cfg(target_os = "macos")]
    {
        unsafe { phone_mcp_macos_has_gui_session() != 0 }
    }
    #[cfg(not(target_os = "macos"))]
    {
        false
    }
}

pub fn is_env_silent_preview() -> bool {
    matches!(
        std::env::var("PHONE_MCP_SILENT_PREVIEW")
            .ok()
            .as_deref()
            .map(str::trim),
        Some("1" | "true" | "TRUE" | "yes" | "YES")
    )
}

#[cfg(target_os = "macos")]
pub struct MacOsPreviewSink;

#[cfg(target_os = "macos")]
impl PreviewSink for MacOsPreviewSink {
    fn render(&self, state: &PreviewRenderState) {
        let title = std::ffi::CString::new(state.title.replace('\0', ""))
            .unwrap_or_else(|_| std::ffi::CString::new("棱镜 · 副屏预览").unwrap());
        let subtitle = std::ffi::CString::new(state.subtitle.replace('\0', ""))
            .unwrap_or_else(|_| std::ffi::CString::new("").unwrap());
        let switch_label = std::ffi::CString::new(state.switch_label.replace('\0', ""))
            .unwrap_or_else(|_| std::ffi::CString::new("").unwrap());
        let (ptr, len) = if state.jpeg.is_empty() {
            (std::ptr::null(), 0)
        } else {
            (state.jpeg.as_ptr(), state.jpeg.len())
        };
        unsafe {
            phone_mcp_preview_update(
                i32::from(state.visible),
                i32::from(state.redacted),
                title.as_ptr(),
                subtitle.as_ptr(),
                switch_label.as_ptr(),
                ptr,
                len,
            );
        }
    }
}

/// Runs `worker` on a dedicated OS thread with its own Tokio runtime while Thread 0 drives the
/// macOS `NSApplication` floating `NSPanel` loop cleanly without a Dock icon or focus stealing.
#[cfg(target_os = "macos")]
pub fn run_with_macos_preview_loop<F>(
    action_tx: mpsc::UnboundedSender<PreviewAction>,
    worker: F,
) -> Result<()>
where
    F: FnOnce() -> Result<()> + Send + 'static,
{
    let raw_tx = Box::into_raw(Box::new(action_tx));
    unsafe {
        phone_mcp_preview_init(macos_action_trampoline, raw_tx.cast::<libc::c_void>());
    }

    let (res_tx, res_rx) = std::sync::mpsc::sync_channel::<Result<()>>(1);
    let join = std::thread::Builder::new()
        .name("phone-mcp-tokio".to_string())
        .spawn(move || {
            let res = worker();
            let _ = res_tx.send(res);
            unsafe {
                phone_mcp_preview_stop();
            }
        })?;

    // Blocks Thread 0 inside `[NSApp run]` until `phone_mcp_preview_stop()` posts the wakeup event.
    unsafe {
        phone_mcp_preview_run_loop();
    }

    // Safe to free `raw_tx`: `gPreviewController` was torn down before `[NSApp run]` returned.
    unsafe {
        drop(Box::from_raw(raw_tx));
    }

    let _ = join.join();
    res_rx
        .recv()
        .unwrap_or_else(|_| Err(anyhow::anyhow!("proxy worker thread exited unexpectedly")))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::VecDeque;
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct MockSink {
        events: StdMutex<Vec<PreviewRenderState>>,
    }

    impl MockSink {
        fn new() -> Arc<Self> {
            Arc::new(Self {
                events: StdMutex::new(Vec::new()),
            })
        }

        fn snapshot(&self) -> Vec<PreviewRenderState> {
            self.events.lock().unwrap().clone()
        }
    }

    impl PreviewSink for MockSink {
        fn render(&self, state: &PreviewRenderState) {
            self.events.lock().unwrap().push(state.clone());
        }
    }

    struct MockTransport {
        responses: StdMutex<VecDeque<Result<FramePollResult>>>,
        requested_ids: StdMutex<Vec<Option<u32>>>,
        pause_calls: AtomicUsize,
    }

    impl MockTransport {
        fn new(responses: Vec<Result<FramePollResult>>) -> Arc<Self> {
            Arc::new(Self {
                responses: StdMutex::new(responses.into()),
                requested_ids: StdMutex::new(Vec::new()),
                pause_calls: AtomicUsize::new(0),
            })
        }
    }

    impl PreviewTransport for MockTransport {
        fn fetch_frame(
            &self,
            display_id: Option<u32>,
            _max_width: u32,
            _quality: u8,
        ) -> Pin<Box<dyn Future<Output = Result<FramePollResult>> + Send + '_>> {
            self.requested_ids.lock().unwrap().push(display_id);
            let next = self
                .responses
                .lock()
                .unwrap()
                .pop_front()
                .unwrap_or(Ok(FramePollResult::NoActiveVd));
            Box::pin(async move { next })
        }

        fn send_emergency_pause(
            &self,
        ) -> Pin<Box<dyn Future<Output = Result<()>> + Send + '_>> {
            self.pause_calls.fetch_add(1, Ordering::SeqCst);
            Box::pin(async move { Ok(()) })
        }
    }

    #[test]
    fn detects_vd_triggers_and_parses_all_ids() {
        assert_eq!(
            detect_vd_trigger(
                br#"{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"manage_virtual_display","arguments":{"op":"create"}}}"#
            ),
            Some(VdTrigger::Arm {
                preferred_display_id: None,
                is_create: true
            })
        );
        assert_eq!(
            detect_vd_trigger(
                br#"{"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"manage_virtual_display","arguments":{"op":"destroy_all"}}}"#
            ),
            Some(VdTrigger::CheckAfterDestroy { destroy_all: true })
        );
        assert_eq!(
            detect_vd_trigger(
                br#"{"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"tap","arguments":{"display_id":7,"eid":2}}}"#
            ),
            Some(VdTrigger::Arm {
                preferred_display_id: Some(7),
                is_create: false
            })
        );
        // Primary display 0 actuation must NOT arm preview
        assert_eq!(
            detect_vd_trigger(
                br#"{"jsonrpc":"2.0","id":4,"method":"tools/call","params":{"name":"tap","arguments":{"display_id":0,"eid":2}}}"#
            ),
            None
        );

        assert_eq!(parse_vd_all_ids("8, 6, 8, bad, 0", Some(7)), vec![6, 7, 8]);
        assert_eq!(format_switch_label(&[6], Some(6)), "");
        assert_eq!(format_switch_label(&[6, 7], Some(7)), "切换 2/2");
        assert_eq!(next_display_id(&[6, 7, 8], Some(7)), Some(8));
        assert_eq!(next_display_id(&[6, 7, 8], Some(8)), Some(6));
    }

    #[tokio::test]
    async fn preview_poller_handles_frame_redaction_switch_silence_204_disarm_and_pause() {
        let transport = MockTransport::new(vec![
            // 1) Normal frame with 2 active VDs -> shows switcher 1/2
            Ok(FramePollResult::Frame {
                display_id: 6,
                name: "default".into(),
                package: "com.android.settings".into(),
                all_ids: vec![6, 7],
                jpeg: vec![0xFF, 0xD8, 0xFF, 0xD9],
            }),
            // 2) After SwitchNextVd -> polls display_id=7 and gets 423 Redacted
            Ok(FramePollResult::Redacted {
                display_id: Some(7),
                name: "work".into(),
                package: "com.chinamworld.bocmbci".into(),
                all_ids: vec![6, 7],
                reason: "敏感界面已屏蔽".into(),
            }),
            // 3) 204 on selected display 7 -> falls back to active/frame -> also 204 -> auto-disarm!
            Ok(FramePollResult::NoActiveVd),
            Ok(FramePollResult::NoActiveVd),
        ]);
        let sink = MockSink::new();
        let (rt, handle, _tx) = PreviewRuntime::new(Duration::from_millis(10));
        let (shut_tx, shut_rx) = tokio::sync::watch::channel(false);

        let task = tokio::spawn(rt.run(transport.clone(), sink.clone(), shut_rx));

        // Zero-idle before arming
        tokio::time::sleep(Duration::from_millis(25)).await;
        assert!(transport.requested_ids.lock().unwrap().is_empty());
        assert!(!handle.is_armed());

        // Arm with zero grace window so 204 disarms deterministically
        handle.apply_trigger(
            VdTrigger::Arm {
                preferred_display_id: None,
                is_create: true,
            },
            Duration::ZERO,
        );

        // Wait for first frame render
        tokio::time::timeout(Duration::from_secs(1), async {
            loop {
                if !sink.snapshot().is_empty() {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .unwrap();

        {
            let evs = sink.snapshot();
            assert!(evs[0].visible);
            assert!(!evs[0].redacted);
            assert_eq!(evs[0].switch_label, "切换 1/2");
            assert_eq!(evs[0].jpeg, vec![0xFF, 0xD8, 0xFF, 0xD9]);
        }

        // Trigger multi-VD switch (6 -> 7)
        handle.send_action(PreviewAction::SwitchNextVd);

        // Wait until redacted frame renders and subsequent 204 auto-disarms
        tokio::time::timeout(Duration::from_secs(1), async {
            loop {
                if !handle.is_armed() {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .unwrap();

        let evs = sink.snapshot();
        assert!(evs.iter().any(|e| e.visible && e.redacted && e.jpeg.is_empty()));
        assert!(!evs.last().unwrap().visible);
        let reqs = transport.requested_ids.lock().unwrap().clone();
        assert!(reqs.contains(&None));
        assert!(reqs.contains(&Some(7)));

        // Re-arm and test SilenceSession + EmergencyPause
        transport.responses.lock().unwrap().push_back(Ok(FramePollResult::Frame {
            display_id: 9,
            name: "s2".into(),
            package: "com.android.settings".into(),
            all_ids: vec![9],
            jpeg: vec![1, 2, 3],
        }));
        handle.apply_trigger(
            VdTrigger::Arm {
                preferred_display_id: None,
                is_create: true,
            },
            Duration::ZERO,
        );
        tokio::time::sleep(Duration::from_millis(25)).await;
        handle.send_action(PreviewAction::SilenceSession);
        tokio::time::sleep(Duration::from_millis(20)).await;
        assert!(handle.is_silenced());

        // Emergency pause sends POST /internal/vd/pause and disarms + unsilences
        handle.send_action(PreviewAction::EmergencyPause);
        tokio::time::timeout(Duration::from_secs(1), async {
            loop {
                if transport.pause_calls.load(Ordering::SeqCst) == 1 && !handle.is_armed() {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .unwrap();
        assert!(!handle.is_silenced());

        let _ = shut_tx.send(true);
        task.await.unwrap();
    }
}
