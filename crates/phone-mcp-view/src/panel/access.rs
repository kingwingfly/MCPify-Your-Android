//! Describe the intersection of the running route and this phone identity.
//! This presentation is never used to authorize an MCP request.
use super::{Palette, Panel, bold, col, icon, label, row};
use gpui::{Div, prelude::*, px, rgb};
use phone_mcp_core::config::{AgentApproval, DisplayAccess};
use phone_mcp_core::desktop::{AppScope, Phone};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub(super) struct Capabilities {
    pub(super) display: Option<DisplayAccess>,
    pub(super) confirm: Option<bool>,
    shared: Option<bool>,
    chats: Option<u8>,
    apps: Option<AppScope>,
}

impl Capabilities {
    pub(super) fn for_route(act: bool, phone: Option<&Phone>) -> Self {
        let Some(p) = phone else {
            return Self::default();
        };
        let allowed = match (act, p.approval) {
            (false, _) | (_, Some(AgentApproval::ReadOnly)) => Some(false),
            (true, Some(_)) => Some(true),
            _ => None,
        };
        let no_apps = p.app_scope == Some(AppScope::Listed(0));
        let display = match (p.display_access, allowed) {
            (Some(_), _) if no_apps => Some(DisplayAccess::Off),
            (Some(DisplayAccess::Control), Some(false)) => Some(DisplayAccess::View),
            (Some(DisplayAccess::Control), None) => None,
            (other, _) => other,
        };
        let confirm = match (allowed, p.acknowledge, p.shared_conversations) {
            _ if no_apps && p.actions.is_none() => Some(false),
            (Some(false), _, _) | (_, Some(false), _) | (_, _, Some(false)) => Some(false),
            (Some(true), Some(true), Some(true)) => Some(true),
            _ => None,
        };
        Self {
            display: if display == Some(DisplayAccess::Control)
                && p.actions.as_ref().is_some_and(Vec::is_empty)
            {
                Some(DisplayAccess::View)
            } else {
                display
            },
            confirm,
            shared: p.shared_conversations,
            chats: p.chat_grants,
            apps: p.app_scope,
        }
    }
    pub(super) fn controls(&self) -> bool {
        self.display == Some(DisplayAccess::Control)
    }
}

impl Panel {
    pub(super) fn access_row(&self, caps: Capabilities, t: Palette) -> Div {
        let unknown = self.tr("未知", "Unknown");
        let off = self.tr("关闭", "Off");
        let shared = match (caps.shared, caps.chats) {
            (Some(true), Some(n)) => format!("{n}{}", self.tr(" 项授权", " granted")),
            (Some(true), None) => self.tr("已共享", "Shared").into(),
            (Some(false), _) => off.into(),
            _ => unknown.into(),
        };
        let display = match caps.display {
            Some(DisplayAccess::Control) => self.tr("可操作", "Control"),
            Some(DisplayAccess::View) => self.tr("仅查看", "View only"),
            Some(DisplayAccess::Off) => off,
            None => unknown,
        };
        let confirm = match caps.confirm {
            Some(true) => self.tr("可确认", "Can confirm"),
            Some(false) => off,
            None => unknown,
        };
        let apps = match caps.apps {
            Some(AppScope::Global) => self.tr("全局限制", "Global limits").to_owned(),
            Some(AppScope::Listed(0)) => self.tr("未允许应用", "No apps").to_owned(),
            Some(AppScope::Listed(1)) => self.tr("指定 1 个", "1 listed app").to_owned(),
            Some(AppScope::Listed(n)) => format!("{n}{}", self.tr(" 个指定应用", " listed apps")),
            None => unknown.into(),
        };
        let fields = [
            (
                "panel/chats.svg",
                self.tr("共享会话", "Shared chats"),
                shared,
            ),
            (
                "panel/check.svg",
                self.tr("确认进度", "Progress"),
                confirm.to_owned(),
            ),
            (
                "panel/screen.svg",
                self.tr("副屏权限", "Display"),
                display.to_owned(),
            ),
            ("panel/apps.svg", self.tr("应用范围", "App scope"), apps),
        ];
        row()
            .border_t_1()
            .border_color(rgb(t.border))
            .py(px(12.))
            .children(fields.into_iter().map(|(glyph, title, value)| {
                let muted = value == off || value == unknown;
                col()
                    .min_w_0()
                    .flex_1()
                    .px(px(16.))
                    .gap(px(5.))
                    .child(
                        row()
                            .gap(px(7.))
                            .child(icon(glyph, 16., t.muted))
                            .child(label(title, 14., t.muted).min_w_0().truncate()),
                    )
                    .child(
                        bold(value, 16., if muted { t.muted } else { t.text })
                            .min_w_0()
                            .truncate(),
                    )
            }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn phone() -> Phone {
        Phone {
            identity: None,
            model: None,
            approval_pending: false,
            approval: Some(AgentApproval::Phone),
            display_access: Some(DisplayAccess::Control),
            acknowledge: Some(true),
            shared_conversations: Some(true),
            chat_grants: Some(2),
            app_scope: Some(AppScope::Global),
            actions: None,
            viewer_access: None,
            viewer_destroy: None,
            battery_pct: None,
            charging: None,
            act_paused: false,
            displays: vec![],
        }
    }
    #[test]
    fn route_limits_only_reduce_the_phones_capabilities() {
        let mut p = phone();
        let view = Capabilities::for_route(false, Some(&p));
        assert_eq!(view.display, Some(DisplayAccess::View));
        assert_eq!(view.shared, Some(true));
        assert_eq!(view.confirm, Some(false));
        assert!(Capabilities::for_route(true, Some(&p)).controls());
        p.display_access = Some(DisplayAccess::Off);
        let progress = Capabilities::for_route(true, Some(&p));
        assert!(!progress.controls());
        assert_eq!(progress.confirm, Some(true));
        p.display_access = Some(DisplayAccess::Control);
        p.approval = Some(AgentApproval::ReadOnly);
        assert_eq!(Capabilities::for_route(true, Some(&p)), view);
        p.approval = Some(AgentApproval::Phone);
        p.app_scope = Some(AppScope::Listed(0));
        let blocked = Capabilities::for_route(true, Some(&p));
        assert_eq!(blocked.display, Some(DisplayAccess::Off));
        assert_eq!(blocked.confirm, Some(false));
        p.actions = Some(vec![]);
        let progress_only = Capabilities::for_route(true, Some(&p));
        assert_eq!(progress_only.display, Some(DisplayAccess::Off));
        assert_eq!(progress_only.confirm, Some(true));
        assert_eq!(
            Capabilities::for_route(false, Some(&p)).confirm,
            Some(false)
        );
    }
    #[test]
    fn missing_fields_do_not_imply_denial_or_control() {
        assert_eq!(Capabilities::for_route(true, None), Capabilities::default());
        let mut p = phone();
        p.approval = None;
        p.acknowledge = None;
        let caps = Capabilities::for_route(true, Some(&p));
        assert_eq!(caps.confirm, None);
        assert_eq!(caps.display, None);
    }
}
