use super::{Panel, input::Field};
use crate::panel::devices::{Picker, State};
use crate::panel::setup::{self, Job, Setup, Update};
use gpui::{App, ClipboardItem, Context, Entity, RenderImage, Window};
use phone_mcp_core::client_config::{ClientConfig, ClientFormat};
use phone_mcp_core::desktop::{Connection, RouteInfo, SubscriptionList};
use phone_mcp_core::desktop::{LanFallback, RouteDraft, SetupOutcome, SetupReply, SetupRequest};
use phone_mcp_core::types::BindingId;
use std::{collections::BTreeMap, net::Ipv4Addr, sync::Arc};
use tokio::sync::oneshot;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Method {
    Adb,
    Scan,
    Existing,
}

pub(super) enum Page {
    Home,
    Edit,
    Approve,
    Fingerprint,
    Review(RouteDraft),
    Remove,
    Export(ClientExport),
    Saved,
    Restart { after_save: bool },
}

pub(super) struct Editor {
    pub original: Option<String>,
    pub paired: Option<String>,
    pub advanced: bool,
    pub method: Method,
    pub picker: Picker,
    pub paired_via_adb: bool,
    pub name: Entity<Field>,
    pub path: Entity<Field>,
    pub user: Entity<Field>,
    pub ip: Entity<Field>,
    pub fallback: Entity<Field>,
    pub prefix: Entity<Field>,
    pub act: bool,
    pub adb: bool,
    pub discovery: bool,
    pub renew: bool,
}

impl Editor {
    fn new(route: Option<&RouteDraft>, cx: &mut App) -> Self {
        let owner = unsafe { libc::geteuid() };
        Self {
            original: route.map(|r| r.name.clone()),
            paired: None,
            paired_via_adb: false,
            picker: Picker::default(),
            advanced: false,
            method: if route.is_some() {
                Method::Existing
            } else {
                Method::Adb
            },
            name: Field::create(route.map_or("", |r| r.name.as_str()), "office", cx),
            path: Field::create(
                route.map_or("", |r| r.profile.as_str()),
                "agents/<name>/proxy.toml",
                cx,
            ),
            user: Field::create(
                &route.map_or(owner, |r| r.client_uid).to_string(),
                "UID",
                cx,
            ),
            ip: Field::create("", "192.168.1.23", cx),
            fallback: Field::create(
                &route
                    .and_then(|r| r.lan_fallback.as_ref())
                    .map(ToString::to_string)
                    .unwrap_or_default(),
                "my-phone",
                cx,
            ),
            prefix: Field::create("", "0123456789abcdef", cx),
            act: route.is_some_and(|r| r.act),
            adb: route.is_none_or(|r| r.adb),
            discovery: route.is_some_and(|r| r.lan_discovery),
            renew: route.is_some_and(|r| r.auto_renew),
        }
    }
}

pub(super) struct ClientExport {
    config: ClientConfig,
    pub act: bool,
    pub drafts: BTreeMap<ClientFormat, Preferences>,
    pub picker: bool,
    pub list: Option<SubscriptionList>,
    pub loading: Option<oneshot::Receiver<SubscriptionList>>,
    route: String,
    client_uid: u32,
}

#[derive(Default)]
pub(super) struct Preferences {
    pub binding: Option<BindingId>,
    pub ack: bool,
}

impl ClientExport {
    fn refresh(&mut self, setup: &Setup) {
        if self.loading.is_some() {
            return;
        }
        let (reply, result) = oneshot::channel();
        self.loading = Some(result);
        let _ = setup.jobs.try_send(Job::Subscriptions {
            route: self.route.clone(),
            client_uid: self.client_uid,
            reply,
        });
    }

    pub fn selected(
        &self,
        client: ClientFormat,
    ) -> Option<&phone_mcp_core::desktop::SubscriptionInfo> {
        let id = self.drafts[&client].binding.as_ref()?;
        self.list
            .as_ref()?
            .subscriptions
            .iter()
            .find(|s| &s.binding_id == id)
    }

    pub fn unavailable(&self, client: ClientFormat) -> bool {
        self.drafts[&client].binding.is_some()
            && (self.loading.is_some() || self.selected(client).is_none_or(|entry| entry.paused))
    }

    pub fn render(&self, client: ClientFormat) -> Option<String> {
        if self.unavailable(client) {
            return None;
        }
        let draft = &self.drafts[&client];
        self.config
            .render_gateway(client, draft.binding.as_ref(), draft.ack)
            .ok()
    }
}

// An export contains only connect commands, never a profile or a credential.
// Reject unexpected helper output before showing it or touching the clipboard.
fn validated_config(route: &str, act: bool, raw: &str) -> Option<ClientConfig> {
    let cfg: ClientConfig = serde_json::from_str(raw).ok()?;
    if !setup::valid_name(route) || !cfg.servers.contains_key(&format!("phone-{route}-readonly")) {
        return None;
    }
    let owner = unsafe { libc::geteuid() }.to_string();
    if cfg.servers.contains_key(&format!("phone-{route}-act")) != act {
        return None;
    }
    for (key, server) in &cfg.servers {
        let role = key.strip_prefix(&format!("phone-{route}-"))?;
        if !matches!(role, "readonly" | "act")
            || server.args
                != [
                    "connect",
                    "--owner-uid",
                    &owner,
                    "--route",
                    route,
                    "--endpoint",
                    role,
                ]
            || !server.command.ends_with("/phone-mcp-proxy")
            || !server.command.starts_with('/')
            || server.command.chars().any(char::is_control)
        {
            return None;
        }
    }
    Some(cfg)
}

enum Activation {
    Current,
    FirstPairing(String),
    NeedsRestart,
}

impl Activation {
    // A manually started custom service has no Restarted reply. Only infer
    // first activation for a newly paired route. Existing routes can look
    // identical after a profile or fallback address edit.
    fn observe(&mut self, saved: &[RouteDraft], live: &[RouteInfo]) {
        if let (Self::FirstPairing(identity), [draft], [route]) = (&*self, saved, live)
            && let Connection::Online(phone) = &route.connection
            && phone.identity.as_ref() == Some(identity)
            && draft.name == route.name
            && draft.client_uid == route.client_uid
            && draft.act == route.act
            && draft.adb == route.adb
            && draft.lan_discovery == route.lan_discovery
            && draft.lan_fallback.is_some() == route.has_lan_fallback
            && draft.auto_renew == route.auto_renew
        {
            *self = Self::Current;
        }
    }
}

pub(in crate::panel) struct Manager {
    pub(in crate::panel) saved: Vec<RouteDraft>,
    pub(in crate::panel) qr: Option<Arc<RenderImage>>,
    pub(super) page: Page,
    pub(super) form: Editor,
    pub digest: String,
    pub approval: Option<oneshot::Receiver<setup::AdbStatus>>,
    pub endpoint: String,
    pub problem: Option<&'static str>,
    activation: Activation,
    pub busy: bool,
    pub copied: bool,
    pub client: ClientFormat,
    pub setup: Setup,
    pending: Option<SetupRequest>,
    confirm: Option<oneshot::Sender<String>>,
}

impl Manager {
    pub(in crate::panel) fn new(setup: Setup, cx: &mut App) -> Self {
        Self {
            saved: Vec::new(),
            page: Page::Home,
            qr: None,
            form: Editor::new(None, cx),
            digest: String::new(),
            approval: None,
            endpoint: String::new(),
            busy: true,
            problem: None,
            activation: Activation::Current,
            setup,
            copied: false,
            client: ClientFormat::Codex,
            pending: Some(SetupRequest::List),
            confirm: None,
        }
    }

    pub fn can_cancel(&self) -> bool {
        !self.busy || self.confirm.is_some()
    }

    pub fn needs_restart(&self) -> bool {
        !matches!(self.activation, Activation::Current)
    }

    pub(in crate::panel) fn observe_routes(&mut self, routes: &[RouteInfo]) {
        self.activation.observe(&self.saved, routes);
    }

    pub fn home(&self) -> bool {
        matches!(self.page, Page::Home)
    }

    fn clear_qr(&mut self, w: &mut Window) {
        if let Some(img) = self.qr.take() {
            let _ = w.drop_image(img);
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Action {
    Add,
    Edit,
    How(Method),
    ScanDevices,
    Device(usize),
    ToggleAdvanced,
    Access(bool),
    Adb(bool),
    Discovery(bool),
    Renew(bool),
    Next,
    Collect,
    Confirm,
    Save,
    Back,
    Remove,
    Delete,
    Export,
    Copy,
    Client(ClientFormat),
    ToggleSubscriptions,
    ReloadSubscriptions,
    ChooseSubscription(Option<usize>),
    ToggleProgress,
    Restart,
    Apply,
    Reload,
}

impl Panel {
    pub(super) fn selected_config(&self) -> Option<&RouteDraft> {
        self.manager
            .saved
            .iter()
            .find(|r| Some(&r.name) == self.selected.as_ref())
    }

    fn setup_error(&self, outcome: SetupOutcome) -> &'static str {
        match outcome {
            SetupOutcome::InvalidConfig => self.tr(
                "无法读取 gateway.toml，请检查文件格式和权限。",
                "Check the format and permissions of gateway.toml.",
            ),
            SetupOutcome::InvalidRoute => self.tr(
                "请检查路由名称、用户编号和连接方式。",
                "Check the route name, UID and transport.",
            ),
            SetupOutcome::Duplicate => self.tr(
                "名称或配对身份已在使用。",
                "A route already uses this name or identity.",
            ),
            SetupOutcome::UnknownRoute => self.tr(
                "配置已变化，请重新载入。",
                "This route changed. Reload the configuration.",
            ),
            SetupOutcome::ProfileRejected => self.tr(
                "请检查 proxy.toml、客户端账号绑定和连接方式。",
                "Check proxy.toml, its UID binding and the transport.",
            ),
            SetupOutcome::StorageFailure => self.tr(
                "无法保存，请检查配置目录权限。",
                "Could not save. Check permissions on the configuration directory.",
            ),
            _ => self.tr(
                "无法确认结果，请检查本地 Gateway 工具并重新载入。",
                "Result unknown. Check the local Gateway tools and reload.",
            ),
        }
    }

    fn on_config(&mut self, reply: Option<SetupReply>) {
        self.manager.busy = false;
        let request = self.manager.pending.take();
        let outcome = reply
            .as_ref()
            .map_or(SetupOutcome::Unavailable, |r| r.outcome);
        let Some(reply) = reply.filter(|r| r.outcome == SetupOutcome::Ok) else {
            self.manager.problem = Some(self.setup_error(outcome));
            return;
        };
        self.manager.saved = reply.routes;
        match request {
            Some(SetupRequest::SaveRoute { route, original }) => {
                self.selected = Some(route.name);
                self.manager.page = if original.is_none() {
                    Page::Saved
                } else {
                    Page::Home
                };
                self.manager.activation = if original.is_none()
                    && self.manager.saved.len() == 1
                    && !self.manager.needs_restart()
                    && self.data.is_none()
                    && let Some(identity) = &self.manager.form.paired
                {
                    Activation::FirstPairing(identity.clone())
                } else {
                    Activation::NeedsRestart
                };
            }
            Some(SetupRequest::RemoveRoute { .. }) => {
                self.selected = self.manager.saved.first().map(|r| r.name.clone());
                self.manager.page = Page::Home;
                self.manager.activation = Activation::NeedsRestart;
            }
            Some(SetupRequest::Export { route }) => {
                let saved = self.manager.saved.iter().find(|r| r.name == route);
                if let Some(saved) = saved
                    && let Some(config) = reply
                        .export
                        .as_deref()
                        .and_then(|raw| validated_config(&route, saved.act, raw))
                {
                    // Keep edits per client while this route's export page is open.
                    let drafts = ClientFormat::ALL
                        .into_iter()
                        .map(|client| (client, Preferences::default()))
                        .collect();
                    let mut export = ClientExport {
                        config,
                        act: saved.act,
                        drafts,
                        picker: false,
                        loading: None,
                        list: None,
                        route,
                        client_uid: saved.client_uid,
                    };
                    export.refresh(&self.manager.setup);
                    self.manager.page = Page::Export(export);
                    self.manager.copied = false;
                } else {
                    self.manager.problem =
                        Some(self.tr("配置格式不受支持。", "Unsupported configuration format."));
                }
            }
            _ => {
                if self.selected_config().is_none() {
                    self.selected = self.manager.saved.first().map(|r| r.name.clone());
                }
            }
        }
    }

    fn paired(&mut self, adb: bool, cx: &mut Context<Self>) {
        let name = self.manager.form.name.read(cx).value.clone();
        self.manager.form.path = Field::create(&setup::profile(&name), "proxy.toml", cx);
        self.manager.form.paired = Some(name);
        self.manager.form.paired_via_adb = adb;
        self.manager.form.picker = Picker::default();
        self.manager.form.method = Method::Existing;
        self.manager.form.adb = adb;
        self.manager.page = Page::Edit;
        self.manager.digest.clear();
        self.manager.endpoint.clear();
        self.manager.busy = false;
    }

    pub(in crate::panel) fn poll_setup(&mut self, w: &mut Window, cx: &mut Context<Self>) {
        if self.manager.form.picker.poll() {
            cx.notify();
        }
        if let Page::Export(export) = &mut self.manager.page
            && let Some(loading) = export.loading.as_mut()
        {
            match loading.try_recv() {
                Err(oneshot::error::TryRecvError::Empty) => {}
                result => {
                    export.loading = None;
                    export.list = result.ok();
                    for client in ClientFormat::ALL {
                        if export.unavailable(client) {
                            export.drafts.get_mut(&client).unwrap().ack = false;
                            self.manager.copied = false;
                        }
                    }
                    cx.notify();
                }
            }
        }
        if let Some(approval) = self.manager.approval.as_mut() {
            use oneshot::error::TryRecvError;
            let status = match approval.try_recv() {
                Ok(value) => Some(value),
                Err(TryRecvError::Closed) => Some(setup::AdbStatus::Interrupted),
                Err(TryRecvError::Empty) => None,
            };
            if let Some(status) = status {
                self.manager.approval = None;
                match status {
                    setup::AdbStatus::Approved => self.manage(Action::Collect, w, cx),
                    setup::AdbStatus::TimedOut => {
                        self.manager.problem = Some(self.tr(
                            "两分钟内未收到授权。若已在手机上批准，可手动取回。",
                            "No grant after two minutes. If approved, collect it below.",
                        ))
                    }
                    setup::AdbStatus::Interrupted => {
                        self.manager.problem = Some(self.tr(
                            "自动检查已停止。请确认连接的是提交申请时的 ADB 设备。",
                            "Check stopped. Reconnect the original ADB device to collect access.",
                        ))
                    }
                }
                cx.notify();
            }
        }
        while let Ok(reply) = self.manager.setup.updates.try_recv() {
            match reply {
                Update::Config(reply) => self.on_config(reply),
                Update::Restarted(ok) => {
                    self.manager.busy = false;
                    if ok {
                        self.manager.activation = Activation::Current;
                    }
                    self.manager.page =
                        if matches!(self.manager.page, Page::Restart { after_save: true }) {
                            Page::Saved
                        } else {
                            Page::Home
                        };
                    if !ok {
                        self.manager.problem = Some(self.tr(
                            "无法重启用户服务，请检查安装与服务状态。",
                            "Restart failed. Check the installed user service.",
                        ));
                    }
                }
                Update::Submitted(result) => {
                    self.manager.busy = false;
                    if let Some(request) = result {
                        self.manager.form.name = Field::create(&request.name, "office", cx);
                        self.manager.digest = request.digest;
                        self.manager.approval = Some(request.approval);
                        self.manager.page = Page::Approve;
                    } else {
                        self.manager.problem = Some(self.tr(
                            "提交未确认。请检查 ADB 连接和手机上的待审批列表。",
                            "Submission unconfirmed. Check ADB and pending requests on the phone.",
                        ));
                    }
                }
                Update::Collected(result) => {
                    self.manager.busy = false;
                    if let Some(name) = result {
                        self.manager.form.name = Field::create(&name, "office", cx);
                        self.paired(true, cx);
                    } else {
                        self.manager.problem = Some(self.tr(
                            "未取回授权。检查手机上的审批结果和原 ADB 连接。",
                            "Grant unavailable. Check approval on the phone and the original ADB connection.",
                        ));
                    }
                }
                Update::Invitation {
                    endpoint,
                    digest,
                    svg,
                } => {
                    if self.manager.confirm.is_none() {
                        continue;
                    }
                    if let Ok(img) = cx.svg_renderer().render_single_frame(&svg, 0.5) {
                        self.manager.qr = Some(img);
                        self.manager.endpoint = endpoint.to_string();
                        self.manager.digest = digest;
                        self.manager.page = Page::Approve;
                    } else {
                        self.manager.confirm.take();
                        self.manager.problem =
                            Some(self.tr("无法生成二维码。", "Could not render the QR code."));
                    }
                }
                Update::Confirm => {
                    if self.manager.confirm.is_none() {
                        continue;
                    }
                    self.manager.clear_qr(w);
                    self.manager.form.prefix = Field::create("", "0123456789abcdef", cx);
                    self.manager.page = Page::Fingerprint;
                    self.manager.busy = false;
                }
                Update::Paired(ok) => {
                    self.manager.busy = false;
                    self.manager.clear_qr(w);
                    let waiting = self.manager.confirm.take().is_some();
                    if ok {
                        self.paired(false, cx);
                    } else if waiting || matches!(self.manager.page, Page::Fingerprint) {
                        self.manager.page = Page::Edit;
                        self.manager.problem = Some(self.tr(
                            "配对未完成。请检查私网地址、手机审批和证书指纹。",
                            "Pairing incomplete. Check the local IP, phone approval and fingerprint.",
                        ));
                    }
                }
            }
            cx.notify();
        }
    }

    fn submit(&mut self, job: Job) {
        if let Job::Configure(request) = &job {
            self.manager.pending = Some(request.clone());
        }
        if self.manager.setup.jobs.try_send(job).is_ok() {
            self.manager.busy = true;
        } else {
            self.manager.pending = None;
            self.manager.confirm = None;
            self.manager.problem = Some(self.setup_error(SetupOutcome::Unavailable));
        }
    }

    fn scan_devices(&mut self) {
        let (tx, rx) = oneshot::channel();
        self.manager.form.picker.loading = Some(rx);
        // Dropping the sender also resolves a busy worker as a failed scan.
        let _ = self.manager.setup.jobs.try_send(Job::Devices(tx));
    }

    fn continue_setup(&mut self, cx: &mut Context<Self>) {
        let form = &self.manager.form;
        let name = form.name.read(cx).value.clone();
        if !setup::valid_name(&name) {
            self.manager.problem = Some(self.tr(
                "请用小写字母开头，可含数字和内部连字符，最多 32 个字符。",
                "Start with a lowercase letter. Use up to 32 lowercase letters, digits and internal hyphens.",
            ));
            return;
        }
        if form.original.as_ref() != Some(&name)
            && self.manager.saved.iter().any(|route| route.name == name)
        {
            self.manager.problem = Some(self.setup_error(SetupOutcome::Duplicate));
            return;
        }
        match form.method {
            Method::Adb => {
                if let Some(target) = form.picker.target() {
                    self.submit(Job::SubmitAdb {
                        name,
                        serial: target.to_owned(),
                    });
                }
            }
            Method::Scan => {
                let Some(ip) = form
                    .ip
                    .read(cx)
                    .value
                    .trim()
                    .parse::<Ipv4Addr>()
                    .ok()
                    .filter(|ip| ip.is_private())
                else {
                    self.manager.problem = Some(self.tr(
                        "请输入本机的局域网 IPv4 地址。",
                        "Enter this computer’s private IPv4 address.",
                    ));
                    return;
                };
                let (tx, confirmation) = oneshot::channel();
                self.manager.confirm = Some(tx);
                self.submit(Job::Pair {
                    name,
                    ip,
                    confirmation,
                });
            }
            Method::Existing => {
                let Some(client_uid) = form
                    .user
                    .read(cx)
                    .value
                    .parse::<u32>()
                    .ok()
                    .filter(|u| *u != 0)
                else {
                    self.manager.problem =
                        Some(self.tr("请输入非零的 Linux UID。", "Enter a nonzero Linux UID."));
                    return;
                };
                let path = form.path.read(cx).value.trim().to_owned();
                let fallback = form.fallback.read(cx).value.trim();
                let lan_fallback = if fallback.is_empty() {
                    None
                } else if let Ok(target) = fallback.parse::<LanFallback>() {
                    Some(target)
                } else {
                    self.manager.problem = Some(self.tr(
                        "请输入内网 IPv4 或 /etc/hosts 别名，无需端口。留空可关闭。",
                        "Use a private IPv4 or /etc/hosts alias without a port, or leave it blank.",
                    ));
                    return;
                };
                let mut draft = RouteDraft {
                    profile: if path.is_empty() {
                        setup::profile(&name)
                    } else {
                        path
                    },
                    name,
                    client_uid,
                    act: form.act,
                    adb: form.adb,
                    lan_discovery: form.discovery,
                    lan_fallback,
                    auto_renew: form.renew,
                };
                draft.clear_inherited_fallback(
                    self.manager
                        .saved
                        .iter()
                        .find(|r| Some(&r.name) == form.original.as_ref()),
                );
                self.manager.page = Page::Review(draft);
            }
        }
    }

    pub(super) fn manage(&mut self, action: Action, w: &mut Window, cx: &mut Context<Self>) {
        use Action::*;
        if self.manager.busy && !(action == Back && self.manager.can_cancel()) {
            return;
        }
        self.manager.problem = None;
        match action {
            Add | Edit => {
                let config = if action == Edit {
                    self.selected_config()
                } else {
                    None
                };
                self.manager.form = Editor::new(config, cx);
                self.manager.page = Page::Edit;
                if self.manager.form.method == Method::Adb {
                    self.scan_devices();
                }
            }
            Reload => self.submit(Job::Configure(SetupRequest::List)),
            How(m) => {
                if self.manager.form.method != m {
                    self.manager.form.method = m;
                    if m == Method::Adb {
                        self.scan_devices();
                    } else {
                        self.manager.form.picker.loading = None;
                    }
                }
            }
            ScanDevices => self.scan_devices(),
            Device(index) => {
                let picker = &mut self.manager.form.picker;
                if picker.loading.is_none()
                    && picker
                        .devices
                        .get(index)
                        .is_some_and(|d| d.state == State::Ready)
                {
                    picker.selected = Some(index);
                }
            }
            ToggleAdvanced => self.manager.form.advanced = !self.manager.form.advanced,
            Access(on) => self.manager.form.act = on,
            Adb(on) => {
                self.manager.form.adb = on;
                if !on && self.manager.form.paired_via_adb {
                    self.manager.form.advanced = true;
                }
            }
            Discovery(on) => self.manager.form.discovery = on,
            Renew(on) => self.manager.form.renew = on,
            Next => self.continue_setup(cx),
            Collect => {
                let name = self.manager.form.name.read(cx).value.clone();
                if !setup::valid_name(&name) {
                    self.manager.problem = Some(self.tr(
                        "请输入提交申请时的配对身份名称。",
                        "Enter the identity name used for the original request.",
                    ));
                } else {
                    let digest = matches!(self.manager.page, Page::Approve)
                        .then(|| self.manager.digest.clone());
                    if let Some(target) = self.manager.form.picker.target() {
                        self.submit(Job::CollectAdb {
                            name,
                            serial: target.to_owned(),
                            digest,
                        });
                    }
                }
            }
            Confirm => {
                let value = self.manager.form.prefix.read(cx).value.clone();
                if !setup::valid_prefix(&value) {
                    self.manager.problem = Some(self.tr(
                        "请输入指纹的前 16 个十六进制字符。",
                        "Enter the first 16 hexadecimal digits.",
                    ));
                } else if let Some(tx) = self.manager.confirm.take() {
                    self.manager.busy = tx.send(value).is_ok();
                }
            }
            Save => {
                if let Page::Review(route) = &self.manager.page {
                    self.submit(Job::Configure(SetupRequest::SaveRoute {
                        original: self.manager.form.original.clone(),
                        route: route.clone(),
                    }));
                }
            }
            Remove => self.manager.page = Page::Remove,
            Delete => {
                if let Some(route) = &self.manager.form.original {
                    self.submit(Job::Configure(SetupRequest::RemoveRoute {
                        route: route.clone(),
                    }));
                }
            }
            Export => {
                if let Some(route) = &self.selected {
                    self.submit(Job::Configure(SetupRequest::Export {
                        route: route.clone(),
                    }));
                }
            }
            Client(client) => {
                self.manager.client = client;
                self.manager.copied = false;
                if let Page::Export(export) = &mut self.manager.page {
                    export.picker = false;
                }
            }
            ToggleSubscriptions | ReloadSubscriptions => {
                if let Page::Export(export) = &mut self.manager.page {
                    export.picker = action == ReloadSubscriptions || !export.picker;
                    if action == ReloadSubscriptions {
                        export.refresh(&self.manager.setup);
                    }
                }
            }
            ChooseSubscription(selection) => {
                if let Page::Export(export) = &mut self.manager.page
                    && export.picker
                {
                    let binding = match selection {
                        None => None,
                        Some(i) => {
                            let Some(entry) = export
                                .list
                                .as_ref()
                                .and_then(|list| list.subscriptions.get(i))
                            else {
                                return;
                            };
                            if entry.paused || export.loading.is_some() {
                                return;
                            }
                            Some(entry.binding_id.clone())
                        }
                    };
                    let draft = export.drafts.get_mut(&self.manager.client).unwrap();
                    if draft.binding != binding {
                        draft.binding = binding;
                        draft.ack = false;
                    }
                    export.picker = false;
                    self.manager.copied = false;
                }
            }
            ToggleProgress => {
                if let Page::Export(data) = &mut self.manager.page
                    && data.act
                    && !data.unavailable(self.manager.client)
                    && let Some(draft) = data.drafts.get_mut(&self.manager.client)
                    && draft.binding.is_some()
                {
                    draft.ack = !draft.ack;
                    self.manager.copied = false;
                }
            }
            Copy => {
                if let Page::Export(data) = &self.manager.page
                    && let Some(config) = data.render(self.manager.client)
                {
                    cx.write_to_clipboard(ClipboardItem::new_string(config));
                    self.manager.copied = true;
                }
            }
            Restart => {
                self.manager.page = Page::Restart {
                    after_save: matches!(self.manager.page, Page::Saved),
                }
            }
            Apply => self.submit(Job::Restart),
            Back => {
                self.manager.confirm.take();
                self.manager.approval.take();
                self.manager.form.picker.loading = None;
                self.manager.clear_qr(w);
                self.manager.page = match self.manager.page {
                    Page::Restart { after_save: true } => Page::Saved,
                    Page::Review(_) | Page::Remove | Page::Approve | Page::Fingerprint => {
                        Page::Edit
                    }
                    _ => {
                        self.manager.form.picker = Picker::default();
                        Page::Home
                    }
                };
            }
        }
        cx.notify();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_matching_online_first_pairing_clears_the_restart_prompt() {
        let saved = [RouteDraft {
            name: "work".into(),
            profile: "proxy.toml".into(),
            client_uid: 1002,
            act: false,
            adb: true,
            lan_discovery: false,
            lan_fallback: None,
            auto_renew: false,
        }];
        let mut live: [RouteInfo; 1] = serde_json::from_value(serde_json::json!([{
            "name":"work", "client_uid":1002, "act":false, "adb":true, "auto_renew":false,
            "renewal_pending":false, "paused":false, "readers":0, "controllers":0,
            "viewer":false, "checking":false, "events":[], "connection":"Offline"
        }]))
        .unwrap();
        let mut activation = Activation::FirstPairing("office".into());
        activation.observe(&saved, &live);
        live[0].connection = serde_json::from_value(serde_json::json!({
            "Online":{"identity":"work","act_paused":false,"displays":[]}
        }))
        .unwrap();
        activation.observe(&saved, &live);
        if let Connection::Online(phone) = &mut live[0].connection {
            phone.identity = Some("office".into());
        }
        live[0].act = true;
        activation.observe(&saved, &live);
        assert!(matches!(activation, Activation::FirstPairing(_)));
        live[0].act = false;
        activation.observe(&saved, &live);
        assert!(matches!(activation, Activation::Current));
        let mut edit = Activation::NeedsRestart;
        edit.observe(&saved, &live);
        assert!(matches!(edit, Activation::NeedsRestart));
    }

    #[test]
    fn a_rename_keeps_the_export_but_a_replacement_never_inherits_the_default() {
        let client = ClientFormat::Codex;
        let id: BindingId = "b:11111111111111111111111111111111".parse().unwrap();
        let mut export=ClientExport{
            config:validated_config("demo",false,&serde_json::json!({
                "mcpServers":{"phone-demo-readonly":{
                    "command":"/tmp/phone-mcp-proxy",
                    "args":["connect","--owner-uid",unsafe { libc::geteuid() }.to_string(),"--route","demo","--endpoint","readonly"]
                }}
            }).to_string()).unwrap(),
            act:false,route:"demo".into(), client_uid:unsafe {libc::geteuid()},
            picker:false,loading:None,
            drafts:BTreeMap::from([(client,Preferences{binding:Some(id.clone()),ack:false})]),
            list:Some(SubscriptionList{subscriptions:vec![phone_mcp_core::desktop::SubscriptionInfo{
                name:"daily".into(),binding_id:id.clone(),paused:false,pending:0,last_ack_ms:None,gap:false
            }]}),
        };
        let initial = export.render(client).unwrap();
        assert!(initial.contains(id.as_str()) && !initial.contains("daily"));
        export.list.as_mut().unwrap().subscriptions[0].name = "项目日报".into();
        assert_eq!(export.selected(client).unwrap().name, "项目日报");
        assert_eq!(export.render(client).unwrap(), initial);
        export.list.as_mut().unwrap().subscriptions[0].binding_id =
            "b:22222222222222222222222222222222".parse().unwrap();
        assert!(export.render(client).is_none());
    }

    #[test]
    fn export_is_limited_to_the_selected_route_and_explicit_endpoints() {
        let owner = unsafe { libc::geteuid() }.to_string();
        let mut config = serde_json::json!({"mcpServers":{"phone-demo-readonly":{
            "command":"/opt/Prism Suite/phone-mcp-proxy",
            "args":["connect","--owner-uid",owner,"--route","demo","--endpoint","readonly"]
        }}});
        let formats = |cfg: ClientConfig| {
            ClientFormat::ALL
                .into_iter()
                .map(|client| (client, cfg.render(client).unwrap()))
                .collect::<BTreeMap<_, _>>()
        };
        let valid = formats(validated_config("demo", false, &config.to_string()).unwrap());
        assert!(valid[&ClientFormat::Codex].contains("[mcp_servers.phone-demo-readonly]"));
        assert!(valid[&ClientFormat::Codex].contains("/opt/Prism Suite/phone-mcp-proxy"));
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&valid[&ClientFormat::Json]).unwrap(),
            config
        );
        assert_eq!(valid.len(), ClientFormat::ALL.len());
        assert!(valid.values().all(|text| !text.contains("phone-demo-act")));
        assert!(validated_config("other", false, &config.to_string()).is_none());
        assert!(validated_config("demo", true, &config.to_string()).is_none());
        let mut both = config.clone();
        both["mcpServers"]["phone-demo-act"] = config["mcpServers"]["phone-demo-readonly"].clone();
        both["mcpServers"]["phone-demo-act"]["args"][6] = "act".into();
        assert!(validated_config("demo", false, &both.to_string()).is_none());
        let paired = validated_config("demo", true, &both.to_string()).unwrap();
        let recap = paired
            .render_gateway(
                ClientFormat::Codex,
                Some(&"b:12345678901234567890123456789012".parse().unwrap()),
                true,
            )
            .unwrap();
        assert_eq!(recap.matches("--ack-after-summary").count(), 2);
        let valid = formats(paired);
        assert!(valid.values().all(|text| text.contains("phone-demo-act")));
        config["mcpServers"]["phone-demo-readonly"]["args"][6] = "act".into();
        assert!(validated_config("demo", false, &config.to_string()).is_none());
        config["mcpServers"]["phone-demo-readonly"]["args"][6] = "readonly".into();
        config["mcpServers"]["phone-demo-readonly"]["env"] = serde_json::json!({});
        assert!(validated_config("demo", false, &config.to_string()).is_none());
    }
}
