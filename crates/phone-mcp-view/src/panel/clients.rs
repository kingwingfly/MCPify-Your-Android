//! Detail for a single expanded route. Never associate two connections by
//! their reported name, even when both use the same binding.
use super::{Palette, Panel, RouteInfo, bold, col, dot, icon, label, row};
use crate::panel::setup::Job;
use gpui::{Context, Div, prelude::*, px, rgb};
use phone_mcp_core::{
    client_config::ClientFormat,
    desktop::{ConnectedClient, SubscriptionList},
};
use std::time::{Duration, Instant};
use tokio::sync::oneshot::{Receiver, channel, error::TryRecvError};

pub(in crate::panel) struct Clients {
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
    fn new(r: &RouteInfo) -> Self {
        Self {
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
        !r.paused && self.uid == r.client_uid && self.route == r.name
    }

    fn has_bindings(&self) -> bool {
        self.rows.iter().flatten().any(|c| c.binding.is_some())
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
        if !self.manager.home()
            || self.selected.as_ref() != Some(&view.route)
            || !self
                .data
                .as_ref()
                .is_some_and(|s| s.routes.iter().any(|r| view.matches(r)))
        {
            self.clients = None;
            cx.notify();
            return;
        }
        if receive(&mut view.pending, &mut view.rows) {
            cx.notify();
        }
        if receive(&mut view.lookup, &mut view.names) {
            cx.notify();
        }
        // Resolve defaults on demand, not on each poll. Reopening or
        // refreshing this block fetches renamed and paused bindings.
        if !view.requested && view.has_bindings() {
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
        if view.pending.is_none()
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

    pub(super) fn clients_toggle(
        &self,
        r: &RouteInfo,
        t: Palette,
        cx: &Context<Self>,
    ) -> impl IntoElement + use<> {
        let open = self.clients_for(r).is_some();
        let route = r.name.clone();
        let uid = r.client_uid;
        row()
            .id("toggle-clients")
            .gap(px(7.))
            .h(px(32.))
            .px(px(12.))
            .flex_shrink_0()
            .rounded(px(9.))
            .cursor_pointer()
            .bg(rgb(t.soft))
            .hover(move |s| s.bg(rgb(t.hover)))
            .child(bold(self.tr("客户端", "Clients"), 14., t.accent))
            .child(icon(
                if open {
                    "panel/up.svg"
                } else {
                    "panel/down.svg"
                },
                17.,
                t.accent,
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
                        .map(Clients::new)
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

    pub(super) fn clients_view(&self, view: &Clients, t: Palette, cx: &Context<Self>) -> Div {
        let caption = row()
            .gap(px(8.))
            .justify_between()
            .h(px(24.))
            .flex_shrink_0()
            .child(
                label(
                    self.tr(
                        "名称由客户端报告，同一路由共享手机身份",
                        "Client-reported names · one shared phone identity",
                    ),
                    13.,
                    t.muted,
                )
                .min_w_0()
                .truncate(),
            )
            .when(view.has_bindings(), |s| {
                s.child(
                    bold(self.tr("刷新绑定", "Refresh bindings"), 13., t.accent)
                        .id("reload-bindings")
                        .flex_shrink_0()
                        .cursor_pointer()
                        .on_click(cx.listener(|this, _, _, cx| {
                            if let Some(view) = &mut this.clients
                                && view.lookup.is_none()
                            {
                                view.requested = false;
                                this.poll_clients(cx);
                                cx.notify();
                            }
                        })),
                )
            });
        let heading = row()
            .h(px(24.))
            .flex_shrink_0()
            .gap(px(10.))
            .child(label(self.tr("客户端", "Client"), 13., t.muted).w(px(104.)))
            .child(label(self.tr("端点", "Endpoint"), 13., t.muted).w(px(78.)))
            .child(label(self.tr("默认绑定", "Default binding"), 13., t.muted).flex_1())
            .child(label(self.tr("当前状态", "Status"), 13., t.muted).flex_1());
        let empty = match &view.rows {
            Some(data) if !data.is_empty() => None,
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
                    let count = if task.concurrent > 1 {
                        format!(" ×{}", task.concurrent)
                    } else {
                        String::new()
                    };
                    (
                        format!(
                            "{}{count} · {}s",
                            self.action_label(task.action),
                            task.seconds
                        ),
                        t.green,
                    )
                } else {
                    (self.tr("空闲", "Idle").to_owned(), t.muted)
                };
                row()
                    .h(px(34.))
                    .flex_shrink_0()
                    .gap(px(10.))
                    .child(
                        bold(self.client_name(c.client), 14., t.text)
                            .w(px(104.))
                            .truncate(),
                    )
                    .child(label(role, 14., t.muted).w(px(78.)))
                    .child(
                        label(self.binding_name(view, c), 14., t.text)
                            .flex_1()
                            .min_w_0()
                            .truncate(),
                    )
                    .child(
                        row()
                            .flex_1()
                            .min_w_0()
                            .gap(px(7.))
                            .child(dot(color))
                            .child(
                                label(status, 14., if c.waiting { color } else { t.text })
                                    .min_w_0()
                                    .truncate(),
                            ),
                    )
            }));
        col()
            .rounded(px(14.))
            .bg(rgb(t.rail))
            .py(px(10.))
            .px(px(16.))
            .h(px(174.))
            .flex_shrink_0()
            .child(heading)
            .child(rows)
            .child(caption)
    }
}
