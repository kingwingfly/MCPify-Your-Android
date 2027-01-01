//! Detail for a single expanded route. Never associate two connections by
//! their reported name, even when both use the same binding.
use super::{Palette, Panel, RouteInfo, bold, col, dot, icon, label, row};
use crate::panel::setup::Job;
use gpui::{Context, Div, prelude::*, px, rgb};
use phone_mcp_core::{
    client_config::ClientFormat,
    desktop::{ConnectedClient, Connection, SessionGrant, SubscriptionList},
};
use std::time::{Duration, Instant};
use tokio::sync::oneshot::{Receiver, channel, error::TryRecvError};

#[derive(Clone, Copy, PartialEq, Eq)]
enum Tab {
    Clients,
    Bindings,
}

// Drop one-shot binding results when the route, identity or grants change.
// Never hold a lookup across a paused or disconnected Gateway.
#[derive(PartialEq, Eq)]
enum Scope {
    Offline,
    NoAccess,
    Online(Option<String>, Option<u8>),
}

fn scope(r: &RouteInfo) -> Scope {
    match &r.connection {
        Connection::Online(p) if p.shared_conversations == Some(false) => Scope::NoAccess,
        Connection::Online(p) => Scope::Online(p.identity.clone(), p.chat_grants),
        _ => Scope::Offline,
    }
}

pub(in crate::panel) struct Clients {
    tab: Tab,
    scope: Scope,
    route: String,
    uid: u32,
    rows: Option<Vec<ConnectedClient>>,
    pending: Option<Receiver<Vec<ConnectedClient>>>,
    last: Option<Instant>,
    names: Option<SubscriptionList>,
    lookup: Option<Receiver<SubscriptionList>>,
    requested: bool,
}

impl Clients {
    fn new(r: &RouteInfo, tab: Tab) -> Self {
        Self {
            tab,
            scope: scope(r),
            route: r.name.clone(),
            uid: r.client_uid,
            rows: None,
            pending: None,
            last: None,
            names: None,
            lookup: None,
            requested: false,
        }
    }

    fn matches(&self, r: &RouteInfo) -> bool {
        !r.paused && self.uid == r.client_uid && self.route == r.name && self.scope == scope(r)
    }

    fn needs_bindings(&self) -> bool {
        matches!(self.scope, Scope::Online(..))
            && (self.tab == Tab::Bindings
                || self.rows.iter().flatten().any(|c| c.binding.is_some()))
    }
}

fn receive<T>(pending: &mut Option<Receiver<T>>, data: &mut Option<T>) -> bool {
    let Some(rx) = pending else { return false };
    *data = match rx.try_recv() {
        Ok(value) => Some(value),
        Err(TryRecvError::Closed) => None,
        Err(TryRecvError::Empty) => return false,
    };
    *pending = None;
    true
}

impl Panel {
    pub(in crate::panel) fn poll_clients(&mut self, cx: &mut Context<Self>) {
        let Some(view) = &mut self.clients else {
            return;
        };
        let route = self.data.as_ref().and_then(|s| {
            s.routes
                .iter()
                .find(|r| !r.paused && r.name == view.route && r.client_uid == view.uid)
        });
        let Some(route) =
            route.filter(|_| self.manager.home() && self.selected.as_ref() == Some(&view.route))
        else {
            self.clients = None;
            cx.notify();
            return;
        };
        if !view.matches(route) {
            // A probe can go offline while another client is still working.
            // Keep the selected tab, but discard its rows and in-flight lookups.
            *view = Clients::new(route, view.tab);
            cx.notify();
        }
        if receive(&mut view.pending, &mut view.rows) {
            cx.notify();
        }
        if receive(&mut view.lookup, &mut view.names) {
            cx.notify();
        }
        // One lookup per opening or explicit refresh. Client polls never
        // trigger a second subscription request.
        if !view.requested && view.needs_bindings() {
            let (reply, result) = channel();
            if self
                .manager
                .setup
                .jobs
                .try_send(Job::Subscriptions {
                    route: view.route.clone(),
                    client_uid: view.uid,
                    reply,
                })
                .is_ok()
            {
                view.requested = true;
                view.lookup = Some(result);
            }
        }
        if view.tab == Tab::Clients
            && view.pending.is_none()
            && view
                .last
                .is_none_or(|t| t.elapsed() >= Duration::from_millis(1500))
        {
            let (reply, result) = channel();
            if self
                .manager
                .setup
                .jobs
                .try_send(Job::Clients {
                    route: view.route.clone(),
                    client_uid: view.uid,
                    reply,
                })
                .is_ok()
            {
                view.pending = Some(result);
                view.last = Some(Instant::now());
            }
        }
    }

    pub(super) fn clients_for(&self, r: &RouteInfo) -> Option<&Clients> {
        self.clients.as_ref().filter(|v| v.matches(r))
    }

    pub(super) fn details_toggles(&self, r: &RouteInfo, t: Palette, cx: &Context<Self>) -> Div {
        row()
            .gap(px(6.))
            .flex_shrink_0()
            .child(self.tab_toggle(r, Tab::Bindings, t, cx))
            .child(self.tab_toggle(r, Tab::Clients, t, cx))
    }

    fn tab_toggle(
        &self,
        r: &RouteInfo,
        tab: Tab,
        t: Palette,
        cx: &Context<Self>,
    ) -> impl IntoElement + use<> {
        let open = self.clients_for(r).is_some_and(|v| v.tab == tab);
        let (id, title) = match tab {
            Tab::Clients => ("toggle-clients", self.tr("客户端", "Clients")),
            Tab::Bindings => ("toggle-bindings", self.tr("绑定", "Bindings")),
        };
        let route = r.name.clone();
        let uid = r.client_uid;
        row()
            .id(id)
            .gap(px(7.))
            .h(px(32.))
            .px(px(12.))
            .flex_shrink_0()
            .rounded(px(9.))
            .cursor_pointer()
            .bg(rgb(if open { t.soft } else { t.rail }))
            .hover(move |s| s.bg(rgb(t.hover)))
            .child(bold(title, 14., if open { t.accent } else { t.muted }))
            .child(icon(
                if open {
                    "panel/up.svg"
                } else {
                    "panel/down.svg"
                },
                17.,
                if open { t.accent } else { t.muted },
            ))
            .on_click(cx.listener(move |this, _, _, cx| {
                this.clients = if open {
                    None
                } else {
                    this.data
                        .as_ref()
                        .and_then(|s| {
                            s.routes
                                .iter()
                                .find(|r| !r.paused && r.name == route && r.client_uid == uid)
                        })
                        .map(|r| Clients::new(r, tab))
                };
                this.poll_clients(cx);
                cx.notify();
            }))
    }

    fn client_name(&self, family: Option<ClientFormat>) -> &'static str {
        use ClientFormat::*;
        match family {
            Some(Codex) => "Codex",
            Some(Agy) => "agy",
            Some(Claude) => "Claude",
            Some(Dsh) => "dsh",
            Some(Gemini) => "Gemini CLI",
            Some(Cursor) => "Cursor",
            Some(VsCode) => "VS Code",
            Some(OpenCode) => "OpenCode",
            _ => self.tr("其他客户端", "Other client"),
        }
    }

    fn binding_name(&self, view: &Clients, c: &ConnectedClient) -> String {
        let Some(id) = &c.binding else {
            return "—".into();
        };
        if !view.needs_bindings() {
            return self.tr("不可用", "Unavailable").into();
        }
        if view.lookup.is_some() || !view.requested {
            return "…".into();
        }
        let Some(list) = &view.names else {
            return self.tr("无法查询", "Unavailable").into();
        };
        match list.subscriptions.iter().find(|s| &s.binding_id == id) {
            Some(s) if s.paused => format!("{} · {}", s.name, self.tr("已暂停", "Paused")),
            Some(s) => s.name.clone(),
            None => self.tr("绑定已失效", "Missing binding").into(),
        }
    }

    fn binding_rows(&self, view: &Clients, t: Palette) -> Div {
        let heading = row()
            .gap(px(12.))
            .h(px(24.))
            .flex_shrink_0()
            .child(label(self.tr("绑定名称", "Binding"), 13., t.muted).flex_1())
            .child(label(self.tr("待处理", "Pending"), 13., t.muted).w(px(80.)))
            .child(label(self.tr("上次确认", "Last confirmed"), 13., t.muted).w(px(110.)))
            .child(label(self.tr("订阅状态", "Status"), 13., t.muted).w(px(146.)));
        let message = match &view.scope {
            Scope::Offline => {
                Some(self.tr("连接手机后可查看绑定", "Connect the phone to view bindings"))
            }
            Scope::NoAccess => {
                Some(self.tr("此配对身份未共享会话", "No chats shared with this identity"))
            }
            Scope::Online(..) if view.lookup.is_some() || !view.requested => {
                Some(self.tr("正在读取绑定", "Loading bindings"))
            }
            _ => match &view.names {
                None => Some(self.tr(
                    "无法读取绑定，请检查连接或刷新",
                    "Could not load bindings. Check the connection or refresh.",
                )),
                Some(list) if list.subscriptions.is_empty() => {
                    Some(self.tr("未找到可读取的绑定", "No readable bindings"))
                }
                Some(_) => None,
            },
        };
        let rows = col()
            .id("route-bindings")
            .flex_1()
            .min_h_0()
            .overflow_y_scroll()
            .when_some(message, |s, text| {
                s.child(label(text, 14., t.muted).pt(px(16.)))
            })
            .children(
                view.names
                    .iter()
                    .flat_map(|list| &list.subscriptions)
                    .map(|entry| {
                        let status = match (entry.paused, entry.gap) {
                            (true, true) => self.tr("暂停 · 有缺口", "Paused · Gap"),
                            (true, false) => self.tr("已暂停", "Paused"),
                            (false, true) => self.tr("历史有缺口", "History gap"),
                            (false, false) => self.tr("正常", "Active"),
                        };
                        let last = entry
                            .last_ack_ms
                            .map(|v| self.age(v / 1000))
                            .unwrap_or_else(|| self.tr("尚未确认", "Never").to_owned());
                        row()
                            .h(px(36.))
                            .flex_shrink_0()
                            .gap(px(12.))
                            .child(
                                bold(entry.name.clone(), 15., t.text)
                                    .flex_1()
                                    .min_w_0()
                                    .truncate(),
                            )
                            .child(
                                bold(
                                    entry.pending.to_string(),
                                    15.,
                                    if entry.pending == 0 {
                                        t.muted
                                    } else {
                                        t.accent
                                    },
                                )
                                .w(px(80.))
                                .truncate(),
                            )
                            .child(label(last, 14., t.muted).w(px(110.)).truncate())
                            .child(
                                row()
                                    .w(px(146.))
                                    .gap(px(7.))
                                    .child(dot(if entry.gap {
                                        t.amber
                                    } else if entry.paused {
                                        t.muted
                                    } else {
                                        t.green
                                    }))
                                    .child(label(status, 14., t.text)),
                            )
                    }),
            );
        col().min_h_0().flex_1().child(heading).child(rows)
    }

    fn grant_label(&self, c: &ConnectedClient) -> String {
        if !c.role.allows_act() {
            return "—".into();
        }
        match c.grant {
            None | Some(SessionGrant::Inactive) if c.waiting => self.tr("待确认", "Pending").into(),
            Some(SessionGrant::Inactive) => self.tr("未授权", "Not granted").into(),
            Some(SessionGrant::UntilDisconnect) => self.tr("至断开", "Until disconnect").into(),
            Some(SessionGrant::Seconds(s)) if s >= 3600 => {
                format!("{}:{:02}:{:02}", s / 3600, s / 60 % 60, s % 60)
            }
            Some(SessionGrant::Seconds(s)) => format!("{}:{:02}", s / 60, s % 60),
            None => "—".into(),
        }
    }

    pub(super) fn clients_view(
        &self,
        view: &Clients,
        r: &RouteInfo,
        t: Palette,
        cx: &Context<Self>,
    ) -> Div {
        let caption = row()
            .gap(px(8.))
            .justify_between()
            .h(px(24.))
            .flex_shrink_0()
            .child(
                label(
                    if view.tab == Tab::Clients
                        && view.rows.iter().flatten().any(reconnected_without_grant)
                    {
                        self.tr(
                            "重连不继承临时授权，请按手机提示重新确认",
                            "Grants end on disconnect. Approve again on the phone when asked.",
                        )
                    } else if view.tab == Tab::Clients {
                        self.tr(
                            "名称由客户端报告，授权按连接计算",
                            "Client-reported names · grants per session",
                        )
                    } else {
                        self.tr(
                            "仅显示可读取的绑定，刷新时更新",
                            "Readable bindings · updated on refresh",
                        )
                    },
                    13.,
                    t.muted,
                )
                .min_w_0()
                .truncate(),
            )
            .when(view.needs_bindings(), |s| {
                s.child(
                    bold(self.tr("刷新绑定", "Refresh bindings"), 13., t.accent)
                        .id("reload-bindings")
                        .flex_shrink_0()
                        .cursor_pointer()
                        .on_click(cx.listener(|this, _, _, cx| {
                            if let Some(view) = &mut this.clients
                                && view.lookup.is_none()
                            {
                                view.names = None;
                                view.requested = false;
                                this.poll_clients(cx);
                                cx.notify();
                            }
                        })),
                )
            });
        let frame = col()
            .rounded(px(14.))
            .bg(rgb(t.rail))
            .py(px(10.))
            .px(px(16.))
            .h(px(if view.tab == Tab::Clients { 224. } else { 180. }))
            .flex_shrink_0();
        if view.tab == Tab::Bindings {
            return frame.child(self.binding_rows(view, t)).child(caption);
        }
        let heading = row()
            .h(px(24.))
            .flex_shrink_0()
            .gap(px(10.))
            .child(label(self.tr("客户端", "Client"), 13., t.muted).w(px(96.)))
            .child(label(self.tr("当前连接", "Live link"), 13., t.muted).w(px(129.)))
            .child(label(self.tr("默认绑定", "Binding"), 13., t.muted).flex_1())
            .child(label(self.tr("临时授权", "Time left"), 13., t.muted).w(px(98.)))
            .child(label(self.tr("当前状态", "Status"), 13., t.muted).flex_1());
        let empty = match &view.rows {
            Some(data) if !data.is_empty() || r.viewer => None,
            Some(_) => Some(self.tr("暂无客户端连接", "No clients connected")),
            None if view.pending.is_some() => Some(self.tr("正在获取连接", "Loading clients")),
            None => Some(self.tr("暂时无法读取连接", "Client list unavailable")),
        };
        let rows = col()
            .id("live-clients")
            .flex_1()
            .min_h_0()
            .overflow_y_scroll()
            .when_some(empty, |s, msg| {
                s.child(label(msg, 14., t.muted).pt(px(16.)))
            })
            .when(r.viewer, |s| {
                let link = r.viewer_report.map(|v| v.link);
                let mode = match r.viewer_report {
                    Some(v) if v.control => self.tr("控制模式", "Control mode"),
                    Some(v) if v.video => self.tr("仅观看", "View only"),
                    Some(v) if v.link.phase == phone_mcp_core::desktop::link::LinkPhase::Online => {
                        self.tr("暂无画面", "No video")
                    }
                    _ => "—",
                };
                s.child(
                    row()
                        .gap(px(10.))
                        .h(px(50.))
                        .flex_shrink_0()
                        .child(bold(self.tr("投屏", "Viewer"), 14., t.text).w(px(96.)))
                        .child(self.link_cell(link, t))
                        .child(label("—", 14., t.muted).flex_1())
                        .child(label("—", 14., t.muted).w(px(98.)))
                        .child(
                            col()
                                .min_w_0()
                                .flex_1()
                                .child(label(mode, 14., t.text).truncate())
                                .child(self.last_issue(link, t)),
                        ),
                )
            })
            .children(view.rows.iter().flatten().map(|c| {
                let role = if c.role.allows_act() {
                    self.tr("操作", "Act")
                } else {
                    self.tr("只读", "Readonly")
                };
                let (status, color) = if c.waiting {
                    (
                        self.tr("等待手机确认", "Waiting for phone").to_owned(),
                        t.amber,
                    )
                } else if let Some(task) = c.current {
                    use phone_mcp_core::desktop::ToolAction;
                    let action = match task.action {
                        ToolAction::ReadMessages => self.tr("读消息", "Reading chats"),
                        ToolAction::ConfirmProgress => self.tr("确认进度", "Confirming"),
                        ToolAction::Display => self.tr("管理副屏", "Displays"),
                        _ => self.action_label(task.action),
                    };
                    let count = if task.concurrent > 1 {
                        format!(" ×{}", task.concurrent)
                    } else {
                        String::new()
                    };
                    (format!("{action}{count} · {}s", task.seconds), t.green)
                } else if reconnected_without_grant(c) {
                    (
                        self.tr("在线 · 无授权", "Online · No grant").to_owned(),
                        t.text,
                    )
                } else {
                    (self.tr("空闲", "Idle").to_owned(), t.muted)
                };
                row()
                    .h(px(50.))
                    .flex_shrink_0()
                    .gap(px(10.))
                    .child(
                        col()
                            .w(px(96.))
                            .flex_shrink_0()
                            .child(bold(self.client_name(c.client), 14., t.text).truncate())
                            .child(label(role, 13., t.muted)),
                    )
                    .child(self.link_cell(c.link, t))
                    .child(
                        label(self.binding_name(view, c), 14., t.text)
                            .flex_1()
                            .min_w_0()
                            .truncate(),
                    )
                    .child(
                        label(self.grant_label(c), 14., t.text)
                            .w(px(98.))
                            .truncate(),
                    )
                    .child(
                        col()
                            .flex_1()
                            .min_w_0()
                            .child(
                                label(status, 14., if c.waiting { color } else { t.text })
                                    .truncate(),
                            )
                            .child(self.last_issue(c.link, t)),
                    )
            }));
        frame.child(heading).child(rows).child(caption)
    }
}

fn reconnected_without_grant(c: &ConnectedClient) -> bool {
    c.role.allows_act()
        && c.grant == Some(SessionGrant::Inactive)
        && c.link.is_some_and(|link| {
            link.phase == phone_mcp_core::desktop::link::LinkPhase::Online
                && link.last_issue.is_some()
        })
}
