//! Summarize actual sessions separately from the route's last health check.
use super::{Palette, Panel, RouteInfo, bold, col, dot, label, row};
use gpui::{Context, Div, prelude::*, px, rgb};
use phone_mcp_core::{
    desktop::{
        Request,
        link::{LanCheck, LinkIssue, LinkPath, LinkPhase, LinkStatus},
    },
    types::ClientRole,
};

fn uniform(links: &[LinkStatus]) -> Option<LinkStatus> {
    let first = *links.first()?;
    links
        .iter()
        .all(|s| (s.phase, s.path) == (first.phase, first.path))
        .then_some(first)
}

impl Panel {
    pub(super) fn lan_row(
        &self,
        r: &RouteInfo,
        check: LanCheck,
        t: Palette,
        cx: &Context<Self>,
    ) -> Div {
        let caption = if r.has_lan_fallback {
            self.tr("备用地址", "Fallback address")
        } else {
            self.tr("局域网发现", "LAN discovery")
        };
        let (tip, color) = if r.paused {
            (
                self.tr("恢复接入后可以检查", "Resume access to check"),
                t.muted,
            )
        } else {
            match check {
                LanCheck::Unchecked => (
                    self.tr(
                        "可独立验证，不切换当前连接",
                        "Test without switching live connections",
                    ),
                    t.muted,
                ),
                LanCheck::Checking => (
                    self.tr("正在核对手机身份…", "Checking phone identity…"),
                    t.accent,
                ),
                LanCheck::Verified => (
                    self.tr("刚刚通过只读连接验证", "Read-only check passed just now"),
                    t.green,
                ),
                LanCheck::Alias => (
                    self.tr(
                        "请检查 /etc/hosts 中的别名和地址",
                        "Check the alias and address in /etc/hosts",
                    ),
                    t.amber,
                ),
                LanCheck::OffLink => (
                    self.tr(
                        "地址不在本地网络，请核对 Wi-Fi 和地址",
                        "Off network · Check Wi-Fi and address",
                    ),
                    t.amber,
                ),
                LanCheck::NoAdvertisement => (
                    self.tr(
                        "未能验证发现地址，可在编辑中填备用地址",
                        "No verified hint · Set a fallback in Edit",
                    ),
                    t.amber,
                ),
                LanCheck::Unreachable => (
                    self.tr(
                        "无法连接，请核对手机局域网开关和地址",
                        "Check LAN access and the phone address",
                    ),
                    t.amber,
                ),
                LanCheck::Unverified => (
                    self.tr(
                        "身份未验证，请核对配对和证书",
                        "Check the pairing and certificate",
                    ),
                    t.amber,
                ),
                LanCheck::Busy => (
                    self.tr(
                        "证书续期中，请稍后再试",
                        "Renewing certificate · Try again soon",
                    ),
                    t.amber,
                ),
            }
        };
        let cmd = Request::CheckLan {
            route: r.name.clone(),
            client_uid: r.client_uid,
        };
        let enabled = !self.waiting && !r.paused && check != LanCheck::Checking;
        row()
            .h(px(52.))
            .flex_shrink_0()
            .gap(px(10.))
            .px(px(16.))
            .border_t_1()
            .border_color(rgb(t.border))
            .child(bold(caption, 14., t.text).flex_shrink_0())
            .child(dot(color))
            .child(label(tip, 14., color).flex_1().min_w_0().truncate())
            .child(
                row()
                    .id("check-lan")
                    .flex_shrink_0()
                    .justify_center()
                    .w(px(106.))
                    .h(px(32.))
                    .rounded(px(9.))
                    .bg(rgb(t.soft))
                    .when(!enabled, |b| b.opacity(0.55))
                    .when(enabled, |b| {
                        b.cursor_pointer()
                            .hover(move |s| s.bg(rgb(t.hover)))
                            .on_click(cx.listener(move |this, _, _, cx| this.send(cmd.clone(), cx)))
                    })
                    .child(bold(self.tr("检查局域网", "Check LAN"), 14., t.accent)),
            )
    }

    fn path_name(&self, link: LinkStatus) -> &'static str {
        match link.phase {
            LinkPhase::Idle => self.tr("等待请求", "Waiting"),
            LinkPhase::Connecting => self.tr("连接中", "Connecting"),
            LinkPhase::Reconnecting => self.tr("重连中", "Reconnecting"),
            LinkPhase::Offline => self.tr("已断开", "Disconnected"),
            LinkPhase::Online => match link.path {
                Some(LinkPath::Adb(a)) => self.adb_label(a),
                Some(LinkPath::Lan) => self.tr("局域网", "LAN"),
                Some(LinkPath::Tunnel) => self.tr("本机隧道", "Local tunnel"),
                None => "—",
            },
        }
    }

    fn link_color(&self, status: LinkStatus, t: Palette) -> u32 {
        match status.phase {
            LinkPhase::Online => t.green,
            LinkPhase::Idle => t.muted,
            _ => t.amber,
        }
    }

    pub(super) fn link_cell(&self, link: Option<LinkStatus>, t: Palette) -> Div {
        let Some(link) = link else {
            return label("—", 14., t.muted).w(px(129.));
        };
        let setup = link
            .setup_ms
            .map(|n| format!("{} {n} ms", self.tr("建连", "Setup")))
            .unwrap_or_default();
        col()
            .w(px(129.))
            .flex_shrink_0()
            .child(
                row()
                    .gap(px(6.))
                    .child(dot(self.link_color(link, t)))
                    .child(bold(self.path_name(link), 14., t.text).min_w_0().truncate()),
            )
            .when(!setup.is_empty(), |s| s.child(label(setup, 13., t.muted)))
    }

    pub(super) fn last_issue(&self, link: Option<LinkStatus>, t: Palette) -> Div {
        let issue = match link.and_then(|s| s.last_issue) {
            None => return gpui::div(),
            Some(LinkIssue::Adb) => self.tr("ADB 不可用", "ADB unavailable"),
            Some(LinkIssue::Unreachable) => self.tr("手机不可达", "Unreachable"),
            Some(LinkIssue::Handshake) => self.tr("握手失败", "Handshake failed"),
            Some(LinkIssue::Timeout) => self.tr("连接超时", "Timeout"),
            Some(LinkIssue::Closed) => self.tr("连接关闭", "Link closed"),
            Some(LinkIssue::Interrupted) => self.tr("传输中断", "Interrupted"),
            Some(LinkIssue::Access) => self.tr("权限变化", "Access changed"),
        };
        label(
            format!("{} · {issue}", self.tr("最近", "Last")),
            13.,
            t.muted,
        )
        .min_w_0()
        .truncate()
    }

    // The preferred order is a policy for the next connection. It must
    // never be used to populate any of the current link labels.
    fn priority(&self, r: &RouteInfo) -> String {
        let primary = if r.usb_preferred {
            self.tr("USB › 无线 ADB", "USB › Wi-Fi ADB")
        } else if r.adb {
            "ADB"
        } else {
            self.tr("直连", "Direct")
        };
        let fallback = if r.has_lan_fallback || r.lan_discovery {
            self.tr(" › 局域网", " › LAN")
        } else {
            ""
        };
        format!("{primary}{fallback}")
    }

    pub(super) fn live_links(&self, r: &RouteInfo, t: Palette) -> Div {
        let group = |title, entries: Vec<LinkStatus>, total: usize| {
            let link = uniform(&entries);
            let text = if total == 0 {
                "—".to_owned()
            } else if entries.len() < total {
                self.tr("未知", "Unknown").to_owned()
            } else if let Some(s) = link {
                let name = self.path_name(s);
                if total == 1 {
                    name.to_owned()
                } else {
                    format!("{name} ×{total}")
                }
            } else {
                self.tr("多种连接", "Mixed").to_owned()
            };
            col()
                .min_w_0()
                .flex_1()
                .gap(px(3.))
                .child(label(title, 13., t.muted).truncate())
                .child(
                    row()
                        .gap(px(7.))
                        .when_some(link, |s, one| s.child(dot(self.link_color(one, t))))
                        .child(bold(text, 15., t.text).min_w_0().truncate()),
                )
        };
        let sessions = |role| {
            r.links
                .iter()
                .filter(|(r, _)| *r == role)
                .map(|(_, v)| *v)
                .collect()
        };
        let viewer = match r.viewer_report {
            Some(rep) if rep.control => self.tr("投屏 · 控制模式", "Viewer · Control"),
            Some(rep) if rep.video => self.tr("投屏 · 仅观看", "Viewer · View only"),
            _ => self.tr("投屏", "Viewer"),
        };
        row()
            .gap(px(10.))
            .h(px(64.))
            .px(px(16.))
            .border_t_1()
            .border_color(rgb(t.border))
            .child(group(
                self.tr("只读", "Readonly"),
                sessions(ClientRole::Readonly),
                r.readers.into(),
            ))
            .child(group(
                self.tr("操作", "Act"),
                sessions(ClientRole::Act),
                r.controllers.into(),
            ))
            .child(group(
                viewer,
                r.viewer_report.iter().map(|r| r.link).collect(),
                usize::from(r.viewer),
            ))
            .child(
                col()
                    .min_w_0()
                    .flex_1()
                    .when(r.usb_preferred, |s| s.min_w(px(169.)))
                    .gap(px(3.))
                    .child(label(self.tr("新连接顺序", "New connections"), 13., t.muted).truncate())
                    .child(bold(self.priority(r), 14., t.text).truncate()),
            )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn mixed_connections_do_not_get_a_single_transport_label() {
        let mut a = LinkStatus::default();
        assert!(uniform(&[]).is_none());
        a.online(LinkPath::Lan, std::time::Duration::from_millis(5));
        let mut b = a;
        b.setup_ms = Some(30);
        assert!(uniform(&[a, b]).is_some());
        b.path = Some(LinkPath::Tunnel);
        assert!(uniform(&[a, b]).is_none());
        b.offline(LinkIssue::Closed);
        assert!(uniform(&[a, b]).is_none());
    }
}
