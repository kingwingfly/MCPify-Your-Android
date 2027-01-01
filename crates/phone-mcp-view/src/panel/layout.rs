use super::Panel;
use crate::assets::GATEWAY;
use gpui::{
    Context, Div, FontWeight, MouseButton, Render, SharedString, Window, WindowAppearance, div,
    img, prelude::*, px, rgb, svg,
};
use phone_mcp_core::config::AgentApproval;
use phone_mcp_core::desktop::{Connection, Event, Outcome, Request, RouteInfo, ToolAction};
use std::time::{SystemTime, UNIX_EPOCH};
#[path = "access.rs"]
mod access;
#[path = "clients.rs"]
mod clients;
#[path = "links.rs"]
mod links;
pub(super) use clients::Clients;
#[path = "input.rs"]
mod input;
#[path = "manage.rs"]
mod manage;
#[path = "pages.rs"]
mod pages;
pub(super) use manage::Manager;
use manage::{Action, Page};

#[derive(Clone, Copy)]
struct Palette {
    rail: u32,
    canvas: u32,
    surface: u32,
    text: u32,
    muted: u32,
    border: u32,
    accent: u32,
    soft: u32,
    hover: u32,
    green: u32,
    mint: u32,
    red: u32,
    peach: u32,
    amber: u32,
}

impl Palette {
    fn new(appearance: WindowAppearance) -> Self {
        if matches!(
            appearance,
            WindowAppearance::Dark | WindowAppearance::VibrantDark
        ) {
            Self {
                rail: 0x171921,
                canvas: 0x1c1f29,
                surface: 0x232733,
                text: 0xf0f2fa,
                muted: 0xabb2c6,
                border: 0x353a49,
                accent: 0xb7b4ff,
                soft: 0x343450,
                hover: 0x2b303f,
                green: 0x61dabe,
                mint: 0x193c3a,
                red: 0xff9c99,
                peach: 0x472a33,
                amber: 0xffc477,
            }
        } else {
            Self {
                rail: 0xf4f5fa,
                canvas: 0xffffff,
                surface: 0xffffff,
                text: 0x1c2034,
                muted: 0x606a83,
                border: 0xe3e6ef,
                accent: 0x5346d3,
                soft: 0xe9e8ff,
                hover: 0xedeff5,
                green: 0x087863,
                mint: 0xe0f7ed,
                red: 0xbc354b,
                peach: 0xffe9ed,
                amber: 0xb4670a,
            }
        }
    }
}
fn row() -> Div {
    div().flex().items_center()
}
fn col() -> Div {
    div().flex().flex_col()
}
fn label(s: impl Into<SharedString>, size: f32, color: u32) -> Div {
    div()
        .text_size(px(size))
        .line_height(px(size * 1.4))
        .text_color(rgb(color))
        .child(s.into())
}
fn bold(s: impl Into<SharedString>, size: f32, color: u32) -> Div {
    label(s, size, color).font_weight(FontWeight::SEMIBOLD)
}
fn icon(path: &'static str, sz: f32, color: u32) -> impl IntoElement {
    svg()
        .path(path)
        .size(px(sz))
        .flex_shrink_0()
        .text_color(rgb(color))
}
fn dot(color: u32) -> Div {
    div()
        .size(px(8.))
        .flex_shrink_0()
        .rounded_full()
        .bg(rgb(color))
}
fn pill(title: impl Into<SharedString>, fg: u32, bg: u32) -> Div {
    row()
        .gap(px(6.))
        .px(px(10.))
        .h(px(26.))
        .flex_shrink_0()
        .bg(rgb(bg))
        .rounded_full()
        .child(dot(fg))
        .child(bold(title, 13., fg))
}
fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

#[derive(Clone, Copy)]
enum Style {
    Plain,
    Accent,
    Stop,
}

impl Panel {
    fn adb_label(&self, link: phone_mcp_core::desktop::AdbLink) -> &'static str {
        use phone_mcp_core::desktop::AdbLink;
        match link {
            AdbLink::Usb => "USB · ADB",
            AdbLink::Wireless => self.tr("无线 ADB", "Wireless ADB"),
            AdbLink::Emulator => self.tr("模拟器", "Emulator"),
            AdbLink::Unknown => "ADB",
        }
    }

    fn button(
        &self,
        title: impl IntoElement,
        glyph: &'static str,
        cmd: Request,
        style: Style,
        t: Palette,
        cx: &Context<Self>,
    ) -> gpui::Stateful<Div> {
        let (fg, bg, hover, border) = match style {
            Style::Plain => (t.text, t.surface, t.hover, t.border),
            Style::Accent => (0xffffff, 0x5b50dc, 0x4a3ec7, 0x5b50dc),
            Style::Stop => (t.red, t.peach, t.hover, t.peach),
        };
        row()
            .id(glyph)
            .gap(px(7.))
            .px(px(13.))
            .h(px(37.))
            .rounded(px(10.))
            .justify_center()
            .border_1()
            .border_color(rgb(border))
            .bg(rgb(bg))
            .text_size(px(14.))
            .line_height(px(14. * 1.4))
            .font_weight(FontWeight::SEMIBOLD)
            .text_color(rgb(fg))
            .cursor_pointer()
            .hover(move |s| s.bg(rgb(hover)))
            .when(self.waiting, |s| s.opacity(0.55))
            .on_click(cx.listener(move |this, _, _, cx| this.send(cmd.clone(), cx)))
            .child(icon(glyph, 16., fg))
            .child(title)
    }

    fn preview_switch(
        &self,
        r: &RouteInfo,
        t: Palette,
        cx: &Context<Self>,
    ) -> impl IntoElement + use<> {
        let enabled = r.auto_preview;
        let command = Request::SetAutoPreview {
            route: r.name.clone(),
            enabled: !enabled,
        };
        row()
            .id("auto-preview")
            .h(px(36.))
            .gap(px(9.))
            .px(px(8.))
            .rounded(px(9.))
            .cursor_pointer()
            .hover(move |style| style.bg(rgb(t.hover)))
            .when(self.waiting, |s| s.opacity(0.55))
            .on_click(cx.listener(move |this, _, _, cx| this.send(command.clone(), cx)))
            .child(label(self.tr("自动投屏", "Auto-open viewer"), 14., t.text))
            .child(
                row()
                    .w(px(36.))
                    .h(px(21.))
                    .px(px(3.))
                    .rounded_full()
                    .bg(rgb(if enabled { 0x5b50dc } else { t.muted }))
                    .when(enabled, |s| s.justify_end())
                    .child(div().size(px(15.)).rounded_full().bg(rgb(0xffffff))),
            )
    }

    fn state(&self, r: &RouteInfo, t: Palette) -> (&'static str, u32, u32) {
        if r.paused {
            return (self.tr("已暂停", "Paused"), t.red, t.peach);
        }
        match &r.connection {
            Connection::Online(phone) if phone.act_paused => {
                (self.tr("手机已暂停", "Paused on phone"), t.amber, t.rail)
            }
            Connection::Online(_) => (self.tr("在线", "Online"), t.green, t.mint),
            Connection::Pending => (self.tr("正在连接", "Connecting"), t.accent, t.soft),
            Connection::Offline => (self.tr("离线", "Offline"), t.muted, t.hover),
        }
    }

    fn probe_issue(&self, r: &RouteInfo) -> (&'static str, &'static str) {
        use phone_mcp_core::desktop::ProbeIssue::*;
        match r.issue {
            Some(Renewing) => (
                self.tr("正在更新凭据", "Credentials busy"),
                self.tr("续期完成后再刷新。", "Refresh after renewal finishes."),
            ),
            Some(Profile) => (
                self.tr("无法加载配对配置", "Could not load the profile"),
                self.tr(
                    "检查配置文件、证书和本机访问权限。",
                    "Check the profile, certificates and local permissions.",
                ),
            ),
            Some(Adb) => (
                self.tr("ADB 转发不可用", "ADB forwarding unavailable"),
                self.tr(
                    "重新连接配对时的设备，在手机上确认调试授权。",
                    "Reconnect the original device and check debugging access.",
                ),
            ),
            Some(Handshake) => (
                self.tr("未完成安全连接", "Secure connection failed"),
                self.tr(
                    "请核对手机服务、配对身份和证书有效期。",
                    "Check the phone service, paired identity and certificate expiry.",
                ),
            ),
            Some(Session) => (
                self.tr("未能建立 MCP 会话", "MCP session failed"),
                self.tr(
                    "请在 Manager 核对配对身份，并检查手机服务是否正常。",
                    "Check the paired identity in Manager and the service on the phone.",
                ),
            ),
            Some(Status) => (
                self.tr("无法读取手机状态", "Phone status unavailable"),
                self.tr(
                    "已建立连接，请检查手机的服务状态后刷新。",
                    "Connected. Check the service on the phone and refresh.",
                ),
            ),
            Some(Timeout) => (
                self.tr("连接超时", "Connection timed out"),
                self.tr(
                    "检查手机与网络，连接恢复后刷新。",
                    "Check the phone and network, then refresh.",
                ),
            ),
            _ => (
                self.tr("未连接到配对的手机", "Paired phone unreachable"),
                if r.has_lan_fallback {
                    self.tr(
                        "检查原连接、备用地址和手机局域网开关。",
                        "Check the link, fallback address and LAN access in Manager.",
                    )
                } else if r.lan_discovery {
                    self.tr(
                        "检查原连接或在 Manager 开启局域网发现。",
                        "Check the link or enable LAN discovery in Manager.",
                    )
                } else if r.adb {
                    self.tr(
                        "请检查 ADB 调试授权和手机服务。",
                        "Check debugging access and the service on the phone.",
                    )
                } else {
                    self.tr(
                        "检查隧道或手机的局域网监听。",
                        "Check the tunnel or LAN access on the phone.",
                    )
                },
            ),
        }
    }

    fn sidebar(&self, routes: &[RouteInfo], t: Palette, cx: &Context<Self>) -> Div {
        let pending: Vec<_> = self
            .manager
            .saved
            .iter()
            .filter(|draft| !routes.iter().any(|r| r.name == draft.name))
            .collect();
        let brand = row()
            .gap(px(11.))
            .h(px(75.))
            .px(px(10.))
            .child(img(GATEWAY).size(px(42.)).flex_shrink_0())
            .child(
                col()
                    .child(bold("Prism", 20., t.text))
                    .child(label("Gateway", 13., t.muted)),
            );
        let list = col()
            .id("routes")
            .min_h_0()
            .flex_1()
            .overflow_y_scroll()
            .gap(px(6.))
            .children(
                routes
                    .iter()
                    .map(|r| (&r.name, r.client_uid, r.adb, self.state(r, t).1))
                    .chain(
                        pending
                            .iter()
                            .map(|r| (&r.name, r.client_uid, r.adb, t.muted)),
                    )
                    .enumerate()
                    .map(|(ix, (name, uid, adb, status))| {
                        let title = name.clone();
                        let name = name.clone();
                        let selected = self.selected.as_ref() == Some(&name);
                        row()
                            .id(("route", ix))
                            .flex_shrink_0()
                            .gap(px(11.))
                            .h(px(64.))
                            .px(px(12.))
                            .rounded(px(12.))
                            .when(self.manager.home(), |s| s.cursor_pointer())
                            .when(selected, |s| s.bg(rgb(t.soft)))
                            .when(!selected, |s| s.hover(move |s| s.bg(rgb(t.hover))))
                            .on_click(cx.listener(move |this, _, _, cx| {
                                if !this.manager.home() || this.manager.busy {
                                    return;
                                }
                                if this.selected.as_ref() != Some(&name) {
                                    this.clients = None;
                                }
                                this.selected = Some(name.clone());
                                this.notice = None;
                                this.manager.problem = None;
                                cx.notify();
                            }))
                            .child(icon(
                                "icons/phone.svg",
                                22.,
                                if selected { t.accent } else { t.muted },
                            ))
                            .child(
                                col()
                                    .flex_1()
                                    .min_w_0()
                                    .gap(px(2.))
                                    .child(
                                        bold(title, 15., if selected { t.accent } else { t.text })
                                            .truncate(),
                                    )
                                    .child(label(
                                        format!(
                                            "UID {}  ·  {}",
                                            uid,
                                            if adb {
                                                "ADB"
                                            } else {
                                                self.tr("直连", "Direct")
                                            }
                                        ),
                                        13.,
                                        t.muted,
                                    )),
                            )
                            .child(dot(status))
                    }),
            );
        col()
            .w(px(231.))
            .h_full()
            .flex_shrink_0()
            .px(px(14.))
            .pb(px(20.))
            .bg(rgb(t.rail))
            .border_r_1()
            .border_color(rgb(t.border))
            .child(brand)
            .child(self.action(
                Action::Add,
                self.tr("添加设备", "Add device"),
                "panel/add.svg",
                Style::Accent,
                t,
                cx,
            ))
            .child(
                row()
                    .px(px(12.))
                    .mt(px(19.))
                    .mb(px(13.))
                    .justify_between()
                    .child(bold(self.tr("路由", "Routes"), 14., t.muted))
                    .child(bold(
                        (routes.len() + pending.len()).to_string(),
                        14.,
                        t.muted,
                    )),
            )
            .child(list)
            .child(
                col()
                    .gap(px(12.))
                    .pt(px(17.))
                    .border_t_1()
                    .border_color(rgb(t.border))
                    .child(
                        row()
                            .px(px(8.))
                            .gap(px(8.))
                            .child(dot(if self.data.is_some() {
                                t.green
                            } else {
                                t.muted
                            }))
                            .child(label(
                                if self.loading {
                                    self.tr("正在连接", "Connecting")
                                } else if self.data.is_some() {
                                    self.tr("网关正在运行", "Gateway running")
                                } else if self.manager.saved.is_empty()
                                    && self.manager.problem.is_none()
                                {
                                    self.tr("等待配置", "Setup needed")
                                } else {
                                    self.tr("网关未连接", "Gateway unavailable")
                                },
                                14.,
                                t.text,
                            )),
                    )
                    .when(!routes.is_empty(), |s| {
                        s.child(self.button(
                            self.tr("暂停全部接入", "Pause all routes"),
                            "icons/stop.svg",
                            Request::PauseAll,
                            Style::Stop,
                            t,
                            cx,
                        ))
                    }),
            )
    }

    fn event_name(&self, event: Event) -> &'static str {
        use Event::*;
        match event {
            ReaderOpened => self.tr("只读客户端已连接", "Read-only client connected"),
            ReaderClosed => self.tr("只读客户端已断开", "Read-only client disconnected"),
            ActOpened => self.tr("操作客户端已连接", "Control client connected"),
            ActClosed => self.tr("操作客户端已断开", "Control client disconnected"),
            Disconnected => self.tr("已断开客户端", "Clients disconnected"),
            Paused => self.tr("已暂停此路由", "Access paused here"),
            Resumed => self.tr("已允许客户端重新连接", "Client access resumed"),
            ViewerOpened => self.tr("已打开投屏", "Viewer opened"),
            ViewerClosed => self.tr("已关闭投屏", "Viewer closed"),
            Online => self.tr("路由已上线", "Route online"),
            Offline => self.tr("路由已离线", "Route offline"),
            ProgressRequested => self.tr("请求确认进度", "Progress confirmation requested"),
            InputRequested => self.tr("请求输入操作", "Input requested"),
            ReadRequested => self.tr("请求读取副屏", "Display read requested"),
            DisplayRequested => self.tr("请求管理副屏", "Display management requested"),
            LaunchRequested => self.tr("请求启动应用", "App launch requested"),
        }
    }
    fn age(&self, when: u64) -> String {
        let sec = now().saturating_sub(when);
        match sec {
            0..=59 => self.tr("刚刚", "Just now").into(),
            60..=3599 => format!("{}{}", sec / 60, self.tr(" 分钟前", "m ago")),
            3600..=86399 => format!("{}{}", sec / 3600, self.tr(" 小时前", "h ago")),
            _ => format!("{}{}", sec / 86400, self.tr(" 天前", "d ago")),
        }
    }
    fn lifetime(&self, route: &RouteInfo) -> String {
        let Some(exp) = route.expires_at else {
            return "—".into();
        };
        let left = exp - now() as i64;
        if left <= 0 {
            self.tr("已到期", "Expired").into()
        } else if left < 86400 {
            self.tr("不足一天", "< 1 day").into()
        } else if left < 2 * 86400 {
            self.tr("1 天", "1 day").into()
        } else {
            format!("{}{}", left / 86400, self.tr(" 天", " days"))
        }
    }

    fn action_label(&self, action: ToolAction) -> &'static str {
        match action {
            ToolAction::Tap => self.tr("点按", "Tapping"),
            ToolAction::Swipe => self.tr("滑动", "Swiping"),
            ToolAction::Type => self.tr("输入文字", "Entering text"),
            ToolAction::Key => self.tr("按键", "Pressing a key"),
            ToolAction::Scroll => self.tr("滚动阅读", "Scrolling"),
            ToolAction::Batch => self.tr("连续操作", "Running steps"),
            ToolAction::ReadScreen => self.tr("读取画面", "Reading screen"),
            ToolAction::ConfirmProgress => self.tr("确认消息进度", "Confirming progress"),
            ToolAction::ReadMessages => self.tr("读取已分享的消息", "Reading shared messages"),
            ToolAction::WaitFor => self.tr("等待界面", "Waiting for UI"),
            ToolAction::Display => self.tr("管理副屏", "Managing displays"),
            ToolAction::Handoff => self.tr("移交应用", "Handing off app"),
            ToolAction::Launch => self.tr("打开应用", "Opening app"),
        }
    }

    fn details(&self, r: &RouteInfo, t: Palette, cx: &Context<Self>) -> impl IntoElement + use<> {
        let phone = match &r.connection {
            Connection::Online(s) => Some(s),
            _ => None,
        };
        let count = r.readers + r.controllers;
        let (state, fg, bg) = self.state(r, t);
        let approval = phone.and_then(|p| p.approval);
        let caps = access::Capabilities::for_route(r.act, phone);
        let control = caps.controls();
        let viewer = r.act
            && phone
                .and_then(|p| p.viewer_access)
                .map_or(control, |v| v != phone_mcp_core::config::DisplayAccess::Off);
        let scoped = phone.is_some_and(|p| p.actions.is_some());
        let label_access = if !r.act {
            self.tr("只读端点", "Readonly endpoint")
        } else if !control && caps.display.is_some() && caps.confirm == Some(false) {
            self.tr("手机仅允许读取", "Read only on phone")
        } else {
            match approval {
                _ if scoped => self.tr("只读和操作 · 按权限确认", "Readonly + Act · Scoped access"),
                Some(AgentApproval::Phone) => {
                    self.tr("只读和操作 · 手机确认", "Readonly + Act · Phone approval")
                }
                Some(AgentApproval::AllowedApps) => {
                    self.tr("只读和操作 · 指定应用", "Readonly + Act · Listed apps")
                }
                Some(AgentApproval::Client) => self.tr(
                    "只读和操作 · 客户端确认",
                    "Readonly + Act · Client approval",
                ),
                Some(AgentApproval::ReadOnly | AgentApproval::Disabled) => {
                    self.tr("手机仅允许读取", "Read only on phone")
                }
                None => self.tr("只读和操作端点", "Readonly + Act"),
            }
        };
        let approval_label = match approval {
            _ if !r.act || approval == Some(AgentApproval::ReadOnly) => {
                self.tr("只读", "Read only")
            }
            _ if phone.is_none() => "—",
            _ if !control && caps.display.is_some() && caps.confirm == Some(false) => {
                self.tr("只读", "Read only")
            }
            _ if scoped => self.tr("分项授权", "Scoped"),
            Some(AgentApproval::Phone) => self.tr("手机确认", "Phone"),
            Some(AgentApproval::AllowedApps) => self.tr("指定应用", "App list"),
            Some(AgentApproval::Client) => self.tr("客户端", "Client"),
            _ => "—",
        };
        let main_title = row()
            .gap(px(12.))
            .child(label(self.tr("路由", "Route"), 15., t.muted).flex_shrink_0())
            .child(bold(r.name.clone(), 29., t.text).min_w_0().truncate())
            .child(pill(state, fg, bg));
        let header = row()
            .gap(px(12.))
            .justify_between()
            .child(
                col()
                    .min_w_0()
                    .flex_1()
                    .gap(px(6.))
                    .child(main_title)
                    .child(
                        row()
                            .gap(px(7.))
                            .child(icon("panel/shield.svg", 16., t.muted))
                            .child(label(label_access, 15., t.muted).min_w_0().truncate()),
                    ),
            )
            .when(count > 0, |s| {
                s.child(self.button(
                    self.tr("断开", "Disconnect"),
                    "panel/exit.svg",
                    Request::Disconnect {
                        route: r.name.clone(),
                    },
                    Style::Plain,
                    t,
                    cx,
                ))
            })
            .child(if r.paused {
                self.button(
                    self.tr("恢复接入", "Resume access"),
                    "icons/play.svg",
                    Request::Resume {
                        route: r.name.clone(),
                    },
                    Style::Accent,
                    t,
                    cx,
                )
            } else {
                self.button(
                    self.tr("暂停接入", "Pause access"),
                    "panel/pause.svg",
                    Request::Pause {
                        route: r.name.clone(),
                    },
                    Style::Plain,
                    t,
                    cx,
                )
            });
        let battery = phone
            .and_then(|p| p.battery_pct)
            .map(|p| format!("{p}%"))
            .unwrap_or_else(|| "—".into());
        let transport = if phone.is_none() {
            "—"
        } else if r.using_lan {
            self.tr("局域网", "LAN")
        } else if r.adb {
            r.adb_link.map_or("ADB", |link| self.adb_label(link))
        } else {
            self.tr("直连", "Direct")
        };
        let highlights = [
            (
                if r.adb && !r.using_lan {
                    "panel/usb.svg"
                } else {
                    "panel/link.svg"
                },
                self.tr("最近探测", "Last probe"),
                transport.to_owned(),
            ),
            (
                if phone.is_some_and(|p| p.charging == Some(true)) {
                    "panel/bolt.svg"
                } else {
                    "panel/battery.svg"
                },
                self.tr("手机电量", "Battery"),
                battery,
            ),
            (
                "panel/link.svg",
                self.tr("MCP 连接", "MCP sessions"),
                count.to_string(),
            ),
            (
                "panel/shield.svg",
                self.tr("证书剩余", "Certificate"),
                self.lifetime(r),
            ),
        ];
        // The local route alias can be renamed without changing the pairing.
        // Keep the row in place during reconnects and never infer a name from the path.
        let pairing = [
            (
                self.tr("手机型号", "Phone model"),
                phone
                    .and_then(|p| p.model.as_deref())
                    .unwrap_or("—")
                    .to_owned(),
            ),
            (
                self.tr("配对身份", "Paired identity"),
                phone
                    .and_then(|p| p.identity.as_deref())
                    .unwrap_or("—")
                    .to_owned(),
            ),
            (
                self.tr("客户端账号", "Client account"),
                self.account(r.client_uid),
            ),
        ];
        let pairing_row = row()
            .gap(px(18.))
            .px(px(16.))
            .py(px(13.))
            .bg(rgb(t.rail))
            .rounded(px(12.))
            .children(pairing.into_iter().map(|(title, value)| {
                col()
                    .min_w_0()
                    .flex_1()
                    .gap(px(4.))
                    .child(label(title, 14., t.muted))
                    .child(bold(value, 16., t.text).min_w_0().truncate())
            }));
        let summary = col()
            .bg(rgb(t.surface))
            .rounded(px(15.))
            .border_1()
            .border_color(rgb(t.border))
            .child(
                row()
                    .py(px(12.))
                    .children(highlights.into_iter().enumerate().map(
                        |(i, (glyph, title, value))| {
                            col()
                                .gap(px(6.))
                                .flex_1()
                                .min_w_0()
                                .px(px(16.))
                                .when(i != 0, |s| s.border_l_1().border_color(rgb(t.border)))
                                .child(
                                    row()
                                        .gap(px(7.))
                                        .child(icon(glyph, 16., t.muted))
                                        .child(label(title, 14., t.muted)),
                                )
                                .child(bold(value, 20., t.text))
                        },
                    )),
            )
            .child(self.access_row(caps, t))
            .when_some(phone.filter(|p| p.actions.is_some() && r.act), |s, p| {
                use phone_mcp_core::config::DisplayAccess;
                use phone_mcp_core::permissions::Action::*;
                let tags = p
                    .actions
                    .iter()
                    .flatten()
                    .map(|a| match a {
                        Launch => self.tr("启动", "Launch"),
                        Tap => self.tr("点按", "Tap"),
                        Swipe => self.tr("滑动", "Swipe"),
                        Text => self.tr("输入", "Type"),
                        Key => self.tr("按键", "Keys"),
                        Submit => self.tr("提交", "Submit"),
                        Destroy => self.tr("销毁", "Destroy"),
                    })
                    .collect::<Vec<_>>()
                    .join(" · ");
                let viewer = match p.viewer_access {
                    Some(DisplayAccess::Control) if p.viewer_destroy == Some(true) => {
                        self.tr("控制与销毁", "Control + destroy")
                    }
                    Some(DisplayAccess::Control) => self.tr("可控制", "Control"),
                    Some(DisplayAccess::View) => self.tr("仅观看", "View only"),
                    Some(DisplayAccess::Off) => self.tr("关闭", "Off"),
                    None => "—",
                };
                let text = format!(
                    "{}  {}    /    {}  {}",
                    self.tr("按应用可用", "Across apps"),
                    if tags.is_empty() { "—" } else { &tags },
                    self.tr("投屏", "Viewer"),
                    viewer
                );
                s.child(
                    row()
                        .px(px(16.))
                        .pb(px(12.))
                        .child(label(text, 14., t.muted).min_w_0().truncate()),
                )
            });
        let screens = phone.map(|p| p.displays.as_slice()).unwrap_or_default();
        let screen_header = row()
            .gap(px(10.))
            .justify_between()
            .h(px(38.))
            .child(
                row()
                    .gap(px(8.))
                    .child(bold(self.tr("虚拟副屏", "Virtual displays"), 19., t.text))
                    .child(label(screens.len().to_string(), 16., t.muted))
                    .when(
                        r.act
                            && r.can_set_auto_preview
                            && (!matches!(r.connection, Connection::Online(_)) || viewer),
                        |s| s.child(self.preview_switch(r, t, cx)),
                    ),
            )
            .when(r.viewer, |s| {
                s.child(self.button(
                    self.tr("关闭投屏", "Close viewer"),
                    "panel/close.svg",
                    Request::CloseViewer {
                        route: r.name.clone(),
                    },
                    Style::Plain,
                    t,
                    cx,
                ))
            })
            .when(!screens.is_empty() && viewer && !r.viewer, |s| {
                s.child(self.button(
                    self.tr("打开投屏", "Open viewer"),
                    "panel/screen.svg",
                    Request::OpenViewer {
                        route: r.name.clone(),
                    },
                    Style::Accent,
                    t,
                    cx,
                ))
            });
        let screen_body = if screens.is_empty() {
            let (glyph, title, sub) = match &r.connection {
                Connection::Pending => (
                    "icons/refresh.svg",
                    self.tr("正在检查手机", "Connecting to phone"),
                    self.tr("正在验证设备身份", "Verifying device identity"),
                ),
                Connection::Offline => {
                    let (title, sub) = self.probe_issue(r);
                    ("panel/off.svg", title, sub)
                }
                Connection::Online(p)
                    if p.display_access == Some(phone_mcp_core::config::DisplayAccess::Off)
                        && p.shared_conversations == Some(false)
                        && p.acknowledge == Some(false)
                        && p.viewer_access == Some(phone_mcp_core::config::DisplayAccess::Off) =>
                {
                    (
                        "panel/shield.svg",
                        self.tr("仅配对 · 尚未开放工具", "Paired · No tools enabled"),
                        self.tr(
                            "在 Manager → 远程访问 → 配对身份中开放应用或消息。",
                            "Grant apps or messages in Manager → Remote → Identities.",
                        ),
                    )
                }
                Connection::Online(_)
                    if caps.display == Some(phone_mcp_core::config::DisplayAccess::Off) =>
                {
                    (
                        "panel/off.svg",
                        self.tr("副屏权限已关闭", "Display access is off"),
                        self.tr(
                            "可在手机的配对身份中调整权限",
                            "Manage access for this paired identity in Prism Manager",
                        ),
                    )
                }
                Connection::Online(_) => (
                    "panel/screen.svg",
                    self.tr("暂无运行中的副屏", "No active displays"),
                    self.tr(
                        "此配对身份创建的副屏将显示在这里",
                        "Displays created under this identity will appear here",
                    ),
                ),
            };
            row()
                .gap(px(17.))
                .p(px(22.))
                .rounded(px(14.))
                .bg(rgb(t.rail))
                .child(
                    row()
                        .justify_center()
                        .size(px(48.))
                        .rounded(px(15.))
                        .bg(rgb(t.soft))
                        .child(icon(glyph, 26., t.accent)),
                )
                .child(
                    col()
                        .gap(px(3.))
                        .min_w_0()
                        .child(bold(title, 16., t.text))
                        .child(label(sub, 14., t.muted)),
                )
        } else {
            col().gap(px(8.)).children(screens.iter().map(|display| {
                let size = match (display.width, display.height) {
                    (Some(w), Some(h)) => format!("  ·  {w} × {h}"),
                    _ => String::new(),
                };
                let title = display
                    .app
                    .clone()
                    .filter(|s| !s.is_empty())
                    .unwrap_or_else(|| self.tr("等待应用", "Waiting for app").into());
                row()
                    .gap(px(14.))
                    .p(px(16.))
                    .rounded(px(14.))
                    .bg(rgb(t.rail))
                    .child(
                        row()
                            .justify_center()
                            .size(px(44.))
                            .rounded(px(12.))
                            .bg(rgb(t.soft))
                            .child(icon("icons/phone.svg", 25., t.accent)),
                    )
                    .child(
                        col()
                            .flex_1()
                            .min_w_0()
                            .gap(px(3.))
                            .child(bold(title, 16., t.text).truncate())
                            .child(
                                label(
                                    format!("{}  ·  #{}{}", display.name, display.id, size),
                                    14.,
                                    t.muted,
                                )
                                .truncate(),
                            ),
                    )
                    .when(display.human_active && !display.human_locked, |s| {
                        s.child(pill(self.tr("机主操作中", "In use"), t.accent, t.soft))
                    })
                    .when(display.human_locked, |s| {
                        s.child(pill(
                            self.tr("手动接管", "Manual control"),
                            t.accent,
                            t.soft,
                        ))
                    })
            }))
        };
        let waiting = phone.is_some_and(|p| p.approval_pending);
        let active = r.current.is_some() || waiting;
        let action = if waiting {
            self.tr("等待手机确认", "Waiting for phone approval")
        } else if let Some(task) = r.current {
            self.action_label(task.action)
        } else if r.paused || phone.is_some_and(|p| p.act_paused) {
            self.tr("操作已暂停", "Control paused")
        } else {
            self.tr("暂无进行中的调用", "No active calls")
        };
        // A route-wide approval flag may belong to a different connection.
        let detail = r
            .current
            .filter(|_| !waiting)
            .map(|task| {
                let mut segments = Vec::new();
                if task.concurrent > 1 {
                    segments.push(format!(
                        "{} {}",
                        task.concurrent,
                        self.tr("项并行", "in progress")
                    ));
                }
                segments.push(format!("{}s", task.seconds));
                segments.join("  ·  ")
            })
            .unwrap_or_default();
        let current = row()
            .h(px(36.))
            .gap(px(10.))
            .min_w_0()
            .child(dot(if waiting {
                t.amber
            } else if active {
                t.green
            } else {
                t.muted
            }))
            .child(
                bold(action, 16., if active { t.text } else { t.muted })
                    .min_w_0()
                    .truncate(),
            )
            .child(label(detail, 14., t.muted).flex_1().min_w_0().truncate())
            .when(!r.paused, |s| s.child(self.details_toggles(r, t, cx)));
        let access = col()
            .flex_1()
            .gap(px(13.))
            .min_w_0()
            .child(bold(self.tr("路由详情", "Route details"), 18., t.text))
            .children(
                [
                    (
                        self.tr("只读连接", "Read-only sessions"),
                        r.readers.to_string(),
                    ),
                    (
                        self.tr("操作连接", "Act sessions"),
                        r.controllers.to_string(),
                    ),
                    (self.tr("操作授权", "Approval"), approval_label.to_owned()),
                    (
                        self.tr("自动续期", "Auto-renewal"),
                        if r.auto_renew {
                            self.tr("已开启", "On")
                        } else {
                            self.tr("已关闭", "Off")
                        }
                        .to_string(),
                    ),
                ]
                .into_iter()
                .map(|(k, v)| {
                    row()
                        .justify_between()
                        .child(label(k, 14., t.muted))
                        .child(bold(v, 14., t.text))
                }),
            );
        let history = col()
            .flex_1()
            .min_w_0()
            .gap(px(12.))
            .child(
                row()
                    .gap(px(8.))
                    .child(icon("panel/history.svg", 19., t.muted))
                    .child(bold(self.tr("最近活动", "Recent activity"), 18., t.text)),
            )
            .when(r.events.is_empty(), |s| {
                s.child(label(self.tr("暂无活动", "No activity yet"), 14., t.muted))
            })
            .children(r.events.iter().map(|entry| {
                let color = match entry.event {
                    Event::Online | Event::Resumed => t.green,
                    Event::Offline | Event::Paused => t.red,
                    _ => t.accent,
                };
                row()
                    .gap(px(9.))
                    .child(dot(color))
                    .child(
                        label(self.event_name(entry.event), 14., t.text)
                            .min_w_0()
                            .flex_1()
                            .truncate(),
                    )
                    .child(label(self.age(entry.at), 13., t.muted).flex_shrink_0())
            }));
        let footer = div()
            .flex()
            .gap(px(27.))
            .child(
                div()
                    .w(px(219.))
                    .pr(px(24.))
                    .border_r_1()
                    .border_color(rgb(t.border))
                    .child(access),
            )
            .child(history);
        let mut body = col().gap(px(24.)).p(px(30.)).pt(px(20.)).child(header);
        if let Some((outcome, _)) = self.notice {
            let msg = match outcome {
                Outcome::ReadOnly => self.tr(
                    "只读路由不能打开操作窗口",
                    "Control is disabled for this route",
                ),
                Outcome::ViewerUnavailable => self.tr(
                    "暂时无法投屏，请检查副屏和查看器",
                    "Could not open the viewer. Check the display and viewer installation.",
                ),
                Outcome::StorageFailure => self.tr(
                    "无法保存状态，请检查配置目录权限",
                    "Could not save changes. Check the configuration and its permissions.",
                ),
                _ => self.tr(
                    "操作未确认，请刷新后检查",
                    "Operation unconfirmed. Refresh to check its result.",
                ),
            };
            body = body.child(label(msg, 14., t.red));
        }
        if r.paused {
            body = body.child(label(
                self.tr(
                    "已阻止此路由的 MCP 连接。手机上的应用继续运行。",
                    "MCP access is blocked on this route. Apps on the phone keep running.",
                ),
                14.,
                t.red,
            ));
        }
        if r.renewal_pending {
            body = body.child(label(
                self.tr(
                    "续期结果待核对，请在手机上检查证书。",
                    "Renewal result unknown. Verify the certificate on the phone.",
                ),
                14.,
                t.amber,
            ));
        }
        body = body
            .child(
                col()
                    .gap(px(6.))
                    .child(pairing_row)
                    .child(
                        summary
                            .child(self.live_links(r, t))
                            .when_some(r.lan_check, |s, check| {
                                s.child(self.lan_row(r, check, t, cx))
                            }),
                    )
                    .child(current)
                    .when_some(self.clients_for(r), |s, clients| {
                        s.child(self.clients_view(clients, r, t, cx))
                    }),
            )
            .child(col().gap(px(10.)).child(screen_header).child(screen_body))
            .child(footer);
        div()
            .id(SharedString::from(format!("detail-{}", r.name)))
            .min_h_0()
            .flex_1()
            .overflow_y_scroll()
            .child(body)
    }
}

impl Render for Panel {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let t = Palette::new(window.appearance());
        let routes = self
            .data
            .as_ref()
            .map(|d| d.routes.as_slice())
            .unwrap_or_default();
        let chosen = routes
            .iter()
            .find(|r| Some(&r.name) == self.selected.as_ref());
        let title = row()
            .flex_1()
            .h_full()
            .gap(px(8.))
            .cursor(gpui::CursorStyle::OpenHand)
            .on_mouse_down(MouseButton::Left, |_, window, cx| {
                cx.stop_propagation();
                window.start_window_move();
            })
            .child(icon("panel/shield.svg", 17., t.accent))
            .min_w_0()
            .child(
                bold(
                    format!(
                        "{}   ·   {}",
                        self.tr("网关账号", "Gateway owner"),
                        self.account(unsafe { libc::geteuid() })
                    ),
                    14.,
                    t.muted,
                )
                .min_w_0()
                .truncate(),
            );
        let toolbar = row()
            .gap(px(10.))
            .h(px(63.))
            .flex_shrink_0()
            .pl(px(30.))
            .pr(px(20.))
            .child(title)
            .when(
                self.manager.home() && self.selected_config().is_some(),
                |s| {
                    s.child(self.action(
                        Action::Export,
                        self.tr("MCP 配置", "MCP config"),
                        "panel/code.svg",
                        Style::Plain,
                        t,
                        cx,
                    ))
                    .child(self.action(
                        Action::Edit,
                        self.tr("编辑", "Edit"),
                        "panel/edit.svg",
                        Style::Plain,
                        t,
                        cx,
                    ))
                },
            )
            .when_some(chosen.filter(|_| self.manager.home()), |s, r| {
                // Both labels size the same cell, keeping the icon and toolbar
                // stationary even when the locale or the UI font changes.
                let caption = div()
                    .grid()
                    .grid_cols_max_content(1)
                    .flex_shrink_0()
                    .text_center()
                    .children(
                        [
                            (self.tr("刷新", "Refresh"), !r.checking),
                            (self.tr("正在检查", "Checking"), r.checking),
                        ]
                        .map(|(text, show)| {
                            div()
                                .col_start(1)
                                .row_start(1)
                                .when(!show, |s| s.invisible())
                                .child(text)
                        }),
                    );
                s.child(self.button(
                    caption,
                    "icons/refresh.svg",
                    Request::Refresh {
                        route: r.name.clone(),
                    },
                    Style::Plain,
                    t,
                    cx,
                ))
            })
            .child(
                row()
                    .id("dismiss")
                    .size(px(34.))
                    .justify_center()
                    .rounded_full()
                    .cursor_pointer()
                    .hover(move |s| s.bg(rgb(t.hover)))
                    .on_click(|_, window, _| window.remove_window())
                    .child(icon("panel/close.svg", 18., t.muted)),
            );
        let mut body = col().min_w_0().flex_1().h_full().child(toolbar);
        if !self.manager.home() {
            body = body.child(self.setup_page(t, cx));
        } else {
            if self.manager.needs_restart()
                || (self.data.is_none() && !self.loading && !self.manager.saved.is_empty())
            {
                body = body.child(self.apply_banner(t, cx));
            }
            if self.manager.problem.is_some() {
                body = body.child(
                    row()
                        .px(px(26.))
                        .gap(px(12.))
                        .justify_between()
                        .child(
                            label(self.manager.problem.unwrap_or_default(), 14., t.red)
                                .min_w_0()
                                .flex_1(),
                        )
                        .child(self.action(
                            Action::Reload,
                            self.tr("重新载入", "Reload"),
                            "icons/refresh.svg",
                            Style::Plain,
                            t,
                            cx,
                        )),
                );
            }
            if let Some(route) = chosen {
                body = body.child(self.details(route, t, cx));
            } else if let Some(route) = self.selected_config() {
                body = body.child(self.saved_details(route, t));
            } else {
                body = body.child(
                    // Give Add a separate click target from the sidebar action.
                    col()
                        .id("first-phone")
                        .gap(px(14.))
                        .items_center()
                        .justify_center()
                        .flex_1()
                        .px(px(45.))
                        .child(img(GATEWAY).size(px(72.)).flex_shrink_0())
                        .child(bold(
                            if self.loading || self.manager.busy {
                                self.tr("正在连接网关", "Connecting to Gateway")
                            } else {
                                self.tr("连接第一台手机", "Connect your first phone")
                            },
                            24.,
                            t.text,
                        ))
                        .when(!self.loading && !self.manager.busy, |s| {
                            s.child(label(
                                self.tr(
                                    "通过 ADB 或二维码配对，也可以使用已有的配对配置。",
                                    "Pair with ADB, scan a QR code or add an existing profile.",
                                ),
                                15.,
                                t.muted,
                            ))
                            .child(self.action(
                                Action::Add,
                                self.tr("添加设备", "Add device"),
                                "panel/add.svg",
                                Style::Accent,
                                t,
                                cx,
                            ))
                        }),
                );
            }
        }
        div()
            .flex()
            .size_full()
            .font_family(self.font.clone())
            .bg(rgb(t.canvas))
            .text_color(rgb(t.text))
            .child(self.sidebar(routes, t, cx))
            .child(body)
    }
}
