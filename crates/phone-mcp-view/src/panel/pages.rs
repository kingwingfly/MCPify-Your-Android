use super::manage::Method;
use super::*;
use gpui::{Entity, img};
use phone_mcp_core::{client_config::ClientFormat, desktop::RouteDraft};

fn field(name: &'static str, value: &Entity<input::Field>, t: Palette) -> Div {
    col()
        .gap(px(7.))
        .flex_1()
        .min_w_0()
        .child(bold(name, 14., t.text))
        .child(value.clone())
}

impl Panel {
    pub(super) fn action(
        &self,
        action: Action,
        title: &'static str,
        glyph: &'static str,
        style: Style,
        t: Palette,
        cx: &Context<Self>,
    ) -> impl IntoElement + use<> {
        let (fg, bg, border, hover) = match style {
            Style::Plain => (t.text, t.surface, t.border, t.hover),
            Style::Accent => (0xffffff, 0x5b50dc, 0x5b50dc, 0x4a3ec7),
            Style::Stop => (t.red, t.peach, t.peach, t.hover),
        };
        let disabled = (self.manager.busy
            && (action != Action::Back || !self.manager.can_cancel()))
            || (action == Action::ScanDevices && self.manager.form.picker.loading.is_some())
            || (self.manager.form.method == Method::Adb
                && matches!(action, Action::Next | Action::Collect)
                && self.manager.form.picker.target().is_none())
            || (action == Action::Add && !self.manager.home())
            || (action == Action::Copy
                && matches!(&self.manager.page, Page::Export(data) if data.unavailable(self.manager.client)));
        row()
            // Refresh and Restart can be visible together and use the same icon.
            .id(SharedString::from(format!("setup-{action:?}")))
            .gap(px(7.))
            .px(px(13.))
            .h(px(38.))
            .when(action == Action::Copy, |s| s.min_w(px(132.)))
            .rounded(px(10.))
            .justify_center()
            .flex_shrink_0()
            .border_1()
            .border_color(rgb(border))
            .bg(rgb(bg))
            .when(disabled, |s| s.opacity(0.5))
            .when(!disabled, |s| {
                s.cursor_pointer()
                    .hover(move |s| s.bg(rgb(hover)))
                    .on_click(cx.listener(move |this, _, w, cx| this.manage(action, w, cx)))
            })
            .child(icon(glyph, 16., fg))
            .child(bold(title, 14., fg))
    }

    fn choices<const N: usize>(
        &self,
        key: &'static str,
        opts: [(&'static str, Action, bool); N],
        t: Palette,
        cx: &Context<Self>,
    ) -> Div {
        row()
            .rounded(px(11.))
            .p(px(4.))
            .bg(rgb(t.rail))
            .gap(px(4.))
            .children(
                opts.into_iter()
                    .enumerate()
                    .map(|(i, (title, action, selected))| {
                        row()
                            .id((key, i))
                            .flex_1()
                            .rounded(px(8.))
                            .justify_center()
                            .h(px(34.))
                            .cursor_pointer()
                            .when(selected, |s| s.bg(rgb(t.soft)))
                            .when(!selected, |s| s.hover(move |s| s.bg(rgb(t.hover))))
                            .on_click(cx.listener(move |this, _, w, cx| this.manage(action, w, cx)))
                            .child(bold(title, 14., if selected { t.accent } else { t.muted }))
                    }),
            )
    }

    fn route_card(&self, route: &RouteDraft, t: Palette) -> Div {
        let rows = [
            (self.tr("路由名称", "Route"), route.name.clone()),
            (
                self.tr("客户端账号", "Client account"),
                self.account(route.client_uid),
            ),
            (
                self.tr("连接方式", "Transport"),
                if route.lan_discovery && route.adb {
                    self.tr("ADB 优先 · 局域网发现", "ADB first · LAN discovery")
                } else if route.lan_discovery {
                    self.tr("直连 · 局域网发现", "Direct · LAN discovery")
                } else if route.adb && route.lan_fallback.is_some() {
                    self.tr("ADB 优先", "ADB first")
                } else if route.adb {
                    "ADB"
                } else {
                    self.tr("直连", "Direct")
                }
                .into(),
            ),
            (
                self.tr("MCP 端点", "MCP endpoints"),
                if route.act {
                    self.tr("只读和操作", "Readonly + Act")
                } else {
                    self.tr("只读", "Read only")
                }
                .into(),
            ),
            (
                self.tr("自动续期", "Auto-renewal"),
                if route.auto_renew {
                    self.tr("开启", "On")
                } else {
                    self.tr("关闭", "Off")
                }
                .into(),
            ),
        ];
        col()
            .p(px(16.))
            .bg(rgb(t.rail))
            .rounded(px(15.))
            .gap(px(10.))
            .children(rows.into_iter().map(|(k, v)| {
                row()
                    .justify_between()
                    .gap(px(12.))
                    .child(label(k, 15., t.muted))
                    .child(bold(v, 15., t.text).min_w_0().truncate())
            }))
            .when_some(route.lan_fallback.as_ref(), |s, target| {
                s.child(
                    row()
                        .justify_between()
                        .gap(px(12.))
                        .child(
                            label(self.tr("手机备用地址", "Fallback address"), 15., t.muted)
                                .whitespace_nowrap(),
                        )
                        .child(bold(target.to_string(), 15., t.text).min_w_0().truncate()),
                )
            })
            .child(
                col()
                    .pt(px(12.))
                    .border_t_1()
                    .border_color(rgb(t.border))
                    .child(label(self.tr("配对配置", "Profile"), 14., t.muted))
                    .child(
                        div()
                            .id("profile-path")
                            .w_full()
                            .overflow_x_scroll()
                            .child(label(route.profile.clone(), 15., t.text).whitespace_nowrap()),
                    ),
            )
    }

    pub(super) fn saved_details(&self, route: &RouteDraft, t: Palette) -> impl IntoElement + use<> {
        div()
            .id("saved-details")
            .flex_1()
            .min_h_0()
            .overflow_y_scroll()
            .child(
                col()
                    .p(px(30.))
                    .gap(px(20.))
                    .child(
                        row()
                            .gap(px(14.))
                            .child(bold(route.name.clone(), 27., t.text).min_w_0().truncate())
                            .child(pill(self.tr("已保存", "Saved"), t.accent, t.soft)),
                    )
                    .child(self.route_card(route, t)),
            )
    }

    pub(super) fn apply_banner(&self, t: Palette, cx: &Context<Self>) -> Div {
        let offline = self.data.is_none();
        row()
            .gap(px(14.))
            .justify_between()
            .mx(px(28.))
            .my(px(8.))
            .bg(rgb(t.rail))
            .rounded(px(13.))
            .p(px(14.))
            .child(icon("panel/shield.svg", 22., t.accent))
            .child(
                label(
                    if !self.manager.setup.default_config {
                        self.tr(
                            "自定义配置已保存。请用此文件手动启动或重启 Gateway。",
                            "Custom configuration. Start or restart Gateway manually with this file.",
                        )
                    } else if offline {
                        self.tr("启动网关后客户端才可连接。", "Start Gateway to accept clients.")
                    } else {
                        self.tr(
                            "配置已保存。当前连接仍使用旧设置，重启后生效。",
                            "Saved. Active routes use the previous settings until restart.",
                        )
                    },
                    14.,
                    t.text,
                )
                .flex_1()
                .min_w_0(),
            )
            .when(self.manager.setup.default_config, |s| {
                s.child(self.action(
                    Action::Restart,
                    if offline {
                        self.tr("启动网关", "Start Gateway")
                    } else {
                        self.tr("重启网关", "Restart Gateway")
                    },
                    "icons/refresh.svg",
                    Style::Plain,
                    t,
                    cx,
                ))
            })
    }

    fn devices(&self, t: Palette, cx: &Context<Self>) -> Div {
        use crate::panel::devices::{Problem, State};
        let picker = &self.manager.form.picker;
        let loading = picker.loading.is_some();
        let mut list = col().gap(px(9.)).child(
            row()
                .justify_between()
                .child(bold(
                    self.tr("本机 ADB 设备", "Local ADB devices"),
                    16.,
                    t.text,
                ))
                .child(self.action(
                    Action::ScanDevices,
                    self.tr("刷新", "Refresh"),
                    "icons/refresh.svg",
                    Style::Plain,
                    t,
                    cx,
                )),
        );
        let message = if loading {
            Some(self.tr("正在读取 ADB 设备列表…", "Checking ADB devices…"))
        } else {
            match picker.problem {
                Some(Problem::Missing) => Some(self.tr("未找到 adb。请安装 Android 平台工具。","Install Android platform tools to use ADB.")),
                Some(Problem::Timeout) => Some(self.tr("ADB 响应超时。检查连接后刷新。","ADB timed out. Check the connection and refresh.")),
                Some(Problem::Failed) => Some(self.tr("无法读取设备列表。请检查本机的 ADB 服务。","Could not list devices. Check the local ADB service.")),
                None if picker.devices.is_empty() => Some(self.tr("请连接 USB 并打开调试，或连接已配对的无线调试设备，然后刷新。","Connect a phone over USB with debugging enabled or use paired wireless debugging, then refresh.")),
                None => None,
            }
        };
        if let Some(message) = message {
            return list.child(
                label(message, 15., t.muted)
                    .bg(rgb(t.rail))
                    .rounded(px(12.))
                    .p(px(18.)),
            );
        }
        for (i, device) in picker.devices.iter().enumerate() {
            let selected = picker.selected == Some(i);
            let ready = device.state == State::Ready;
            let (status, fg) = match device.state {
                State::Ready if selected => (self.tr("已选择", "Selected"), t.accent),
                State::Ready => (self.tr("可配对", "Available"), t.green),
                State::Unauthorized => (
                    self.tr("请在手机上允许调试", "Allow debugging on the phone"),
                    t.amber,
                ),
                State::NoAccess => (
                    self.tr("请检查 USB 访问权限", "Check USB permissions"),
                    t.amber,
                ),
                State::Offline => (self.tr("离线，请重新连接", "Offline · Reconnect"), t.muted),
                State::Unavailable => (self.tr("暂不可用", "Unavailable"), t.muted),
            };
            let number = device
                .transport_id
                .map_or_else(|| (i + 1).to_string(), |id| id.to_string());
            list = list.child(
                row()
                    .id(("adb-target", i))
                    .gap(px(12.))
                    .h(px(56.))
                    .flex_shrink_0()
                    .rounded(px(12.))
                    .px(px(14.))
                    .border_1()
                    .border_color(rgb(if selected { t.accent } else { t.border }))
                    .bg(rgb(if selected { t.soft } else { t.surface }))
                    .when(ready, |s| {
                        s.cursor_pointer()
                            .when(!selected, |s| s.hover(move |s| s.bg(rgb(t.hover))))
                            .on_click(cx.listener(move |this, _, w, cx| {
                                this.manage(Action::Device(i), w, cx)
                            }))
                    })
                    .child(
                        row()
                            .size(px(18.))
                            .rounded_full()
                            .border_1()
                            .justify_center()
                            .flex_shrink_0()
                            .border_color(rgb(if selected { t.accent } else { t.border }))
                            .when(selected, |s| s.child(dot(t.accent))),
                    )
                    .child(bold(device.model.clone(), 15., t.text).min_w_0().truncate())
                    .child(
                        label(
                            format!("{}  ·  #{}", self.adb_label(device.link), number),
                            14.,
                            t.muted,
                        )
                        .flex_shrink_0(),
                    )
                    .child(div().flex_1())
                    .child(bold(status, 14., fg).flex_shrink_0()),
            );
        }
        list.child(label(self.tr(
            "选择连接后，解锁手机，在 root 版 Prism Manager 核对申请指纹。",
            "Choose a connection, then verify the fingerprint in the root version of Prism Manager on the unlocked phone."
        ),14.,t.muted))
    }

    fn setup_steps(&self, current: usize, t: Palette) -> Div {
        let labels = [
            self.tr("设备", "Device"),
            self.tr("手机批准", "Approval"),
            self.tr("路由", "Route"),
            self.tr("客户端", "MCP client"),
        ];
        let mut steps = row().gap(px(10.));
        for (i, title) in labels.into_iter().enumerate() {
            let active = i == current;
            let done = i < current;
            let color = if active {
                t.accent
            } else if done {
                t.green
            } else {
                t.muted
            };
            if i > 0 {
                steps = steps.child(div().flex_1().h(px(1.)).bg(rgb(t.border)));
            }
            steps = steps
                .child(
                    row()
                        .size(px(24.))
                        .rounded_full()
                        .justify_center()
                        .bg(rgb(if active {
                            t.accent
                        } else if done {
                            t.mint
                        } else {
                            t.rail
                        }))
                        .when(done, |s| s.child(icon("panel/check.svg", 16., t.green)))
                        .when(!done, |s| {
                            s.child(bold(
                                (i + 1).to_string(),
                                14.,
                                if active { 0xffffff } else { t.muted },
                            ))
                        }),
                )
                .child(bold(title, 14., color));
        }
        steps
    }

    fn editor(&self, t: Palette, cx: &Context<Self>) -> Div {
        let f = &self.manager.form;
        let mut form = col().gap(px(16.));
        if let Some(identity) = &f.paired {
            form = form.child(
                row()
                    .gap(px(10.))
                    .child(icon("panel/check.svg", 19., t.green))
                    .child(bold(self.tr("已配对", "Paired"), 15., t.green))
                    .child(bold(identity.clone(), 15., t.text).min_w_0().truncate()),
            );
        } else if f.original.is_none() {
            form = form.child(self.choices(
                "method",
                [
                    (
                        self.tr("ADB 配对", "ADB pairing"),
                        Action::How(Method::Adb),
                        f.method == Method::Adb,
                    ),
                    (
                        self.tr("二维码", "QR code"),
                        Action::How(Method::Scan),
                        f.method == Method::Scan,
                    ),
                    (
                        self.tr("已有配置", "Existing profile"),
                        Action::How(Method::Existing),
                        f.method == Method::Existing,
                    ),
                ],
                t,
                cx,
            ));
        }
        let name = field(
            if f.method == Method::Existing {
                self.tr("路由名称", "Route name")
            } else {
                self.tr("配对身份名称", "Identity name")
            },
            &f.name,
            t,
        );
        if f.method == Method::Existing {
            let access = self.choices(
                "access",
                [
                    (self.tr("只读", "Read only"), Action::Access(false), !f.act),
                    (
                        self.tr("只读和操作", "Readonly + Act"),
                        Action::Access(true),
                        f.act,
                    ),
                ],
                t,
                cx,
            );
            let transport = self.choices(
                "transport",
                [
                    ("ADB", Action::Adb(true), f.adb),
                    (self.tr("直连", "Direct"), Action::Adb(false), !f.adb),
                ],
                t,
                cx,
            );
            let discovery = self.choices(
                "discovery",
                [
                    (
                        self.tr("关闭", "Off"),
                        Action::Discovery(false),
                        !f.discovery,
                    ),
                    (self.tr("开启", "On"), Action::Discovery(true), f.discovery),
                ],
                t,
                cx,
            );
            let renewal = self.choices(
                "renewal",
                [
                    (self.tr("关闭", "Off"), Action::Renew(false), !f.renew),
                    (self.tr("开启", "On"), Action::Renew(true), f.renew),
                ],
                t,
                cx,
            );
            let main = form.child(row().gap(px(16.)).child(name).child(field(self.tr("客户端 UID", "Client UID"), &f.user, t)))
                .when(f.paired.is_some(), |s| s.child(label(
                    self.tr(
                        "填入运行 MCP 客户端的账号 UID。该账号下的所有进程都可以连接。",
                        "Use the UID running the MCP client. All processes under that account can connect.",
                    ), 14., t.muted,
                )))
                .when(f.paired.is_none(), |s| s.child(col().gap(px(6.)).child(field(self.tr("配对配置路径", "Profile path"), &f.path, t)).child(label(
                    self.tr(
                        "相对路径从 gateway.toml 所在目录开始。留空使用 agents/名称/proxy.toml。",
                        "Relative to gateway.toml. Leave blank to use agents/<name>/proxy.toml.",
                    ),
                    14.,
                    t.muted,
                ))))
                .child(
                    row()
                        .gap(px(16.))
                        .child(col().flex_1().gap(px(7.)).child(bold(self.tr("连接方式", "Transport"), 14., t.text)).child(transport))
                        .child(col().flex_1().gap(px(7.)).child(bold(self.tr("MCP 端点", "MCP endpoints"), 14., t.text)).child(access)),
                )
                .when(f.paired.is_some(), |s| s.child(
                    col().rounded(px(12.)).bg(rgb(t.rail)).p(px(14.)).gap(px(6.))
                        .child(bold(self.tr("手机权限 · Manager → 远程访问 → 配对身份","Phone access · Manager → Remote → Identities"),15.,t.text))
                        .child(label(self.tr("「仅配对」没有工具。请在手机开放所需的应用或消息。桌面选项只能收窄权限。","Pair only starts with no tools. Grant apps or messages on the phone. This route can only restrict access."),14.,t.muted))
                ).when(!f.adb && f.paired_via_adb, |s| s.child(label(self.tr(
                    "直连需提前建立本机隧道，或开启手机局域网后填写备用地址或启用发现。",
                    "For direct access, set up a local tunnel or enable LAN on the phone and use a fallback address or discovery."
                ),14.,t.amber))).child(
                    row()
                        .id("optional-route-settings")
                        .h(px(39.))
                        .gap(px(9.))
                        .cursor_pointer()
                        .on_click(cx.listener(|this, _, w, cx| this.manage(Action::ToggleAdvanced, w, cx)))
                        .child(icon(if f.advanced { "panel/up.svg" } else { "panel/down.svg" }, 16., t.accent))
                        .child(bold(self.tr("备用地址、发现与续期", "Fallback address, discovery and renewal"), 14., t.accent))
                ));
            if f.paired.is_some() && !f.advanced {
                return main;
            }
            main.child(
                row()
                    .gap(px(16.))
                    .justify_between()
                    .child(
                        col()
                            .flex_1()
                            .gap(px(4.))
                            .child(bold(
                                self.tr("手机备用地址（可选）", "Fallback address (optional)"),
                                15.,
                                t.text,
                            ))
                            .child(label(
                                self.tr(
                                    "内网 IPv4 或 /etc/hosts 中的别名。",
                                    "Private IPv4 or alias from /etc/hosts.",
                                ),
                                14.,
                                t.muted,
                            )),
                    )
                    .child(div().w(px(165.)).child(f.fallback.clone())),
            )
            .child(
                row()
                    .gap(px(16.))
                    .justify_between()
                    .child(
                        col()
                            .flex_1()
                            .gap(px(4.))
                            .child(bold(self.tr("局域网发现", "LAN discovery"), 15., t.text))
                            .child(label(
                                self.tr(
                                    "从手机通告或 ADB 获取最新地址。",
                                    "Find this phone via ADB or LAN announcements.",
                                ),
                                14.,
                                t.muted,
                            )),
                    )
                    .child(div().w(px(165.)).child(discovery)),
            )
            .child(
                row()
                    .gap(px(16.))
                    .justify_between()
                    .child(
                        col()
                            .flex_1()
                            .gap(px(4.))
                            .child(bold(self.tr("自动续期", "Auto-renewal"), 15., t.text))
                            .child(label(
                                self.tr(
                                    "须先在手机上允许此身份自动续期。",
                                    "Requires renewal permission in Prism Manager.",
                                ),
                                14.,
                                t.muted,
                            )),
                    )
                    .child(div().w(px(165.)).child(renewal)),
            )
        } else {
            if f.method == Method::Adb {
                return form.child(name.flex_none()).child(self.devices(t, cx));
            }
            form.child(row().gap(px(16.)).child(name).child(field(
                self.tr("本机局域网 IPv4", "Local IPv4 address"), &f.ip, t
            ))).child(
                col().gap(px(14.)).bg(rgb(t.rail)).p(px(21.)).rounded(px(14.))
                    .child(row().gap(px(10.)).child(icon("panel/qr.svg",22.,t.accent))
                        .child(bold(self.tr("在可信局域网上配对","Pair on a trusted network"),18.,t.text)))
                    .child(label(self.tr(
                        "手机和电脑须连接同一个局域网。生成的二维码仅限本次配对，3 分钟内有效。",
                        "Connect both devices to the same network. The one-time code is valid for 3 minutes.",
                    ),15.,t.text))
                    .child(bold(self.tr(
                        "在手机上批准会开启局域网监听。请勿分享二维码。",
                        "Approval turns on LAN access on the phone. Keep the code private.",
                    ),14.,t.amber))
            )
        }
    }

    fn pairing(&self, t: Palette) -> Div {
        let m = &self.manager;
        let mut instructions = col().flex_1().gap(px(12.)).min_w_0();
        if m.qr.is_some() {
            instructions = instructions
                .child(label(
                    self.tr(
                        "用可信的本地工具扫码，选择 Prism Manager。请勿转发或截图。",
                        "Scan locally and open Prism Manager. Keep the code private.",
                    ),
                    15.,
                    t.text,
                ))
                .child(bold(m.endpoint.clone(), 16., t.accent));
        } else {
            instructions = instructions.child(label(
                self.tr(
                    "在解锁的 Prism Manager 打开「远程访问 → 配对身份 → 待审批」。",
                    "On the unlocked phone, open Prism Manager → Remote → Identities → Requests.",
                ),
                16.,
                t.text,
            ));
        }
        instructions = instructions
            .child(label(
                if m.qr.is_some() {
                    self.tr(
                        "核对配对身份名称、地址和完整申请指纹，再在手机上批准。",
                        "Check the identity name, address and full request fingerprint before approving.",
                    )
                } else {
                    self.tr(
                        "核对配对身份名称和完整申请指纹，再在手机上批准。",
                        "Check the identity name and full request fingerprint before approving.",
                    )
                },
                15.,
                t.text,
            ))
            .child(
                col()
                    .gap(px(8.))
                    .rounded(px(13.))
                    .bg(rgb(t.rail))
                    .p(px(15.))
                    .child(bold(
                        self.tr("申请指纹 · SHA-384", "Request · SHA-384"),
                        14.,
                        t.muted,
                    ))
                    .children(m.digest.as_bytes().chunks(24).map(|line| {
                        let grouped = line
                            .chunks(6)
                            .map(|chunk| String::from_utf8_lossy(chunk))
                            .collect::<Vec<_>>()
                            .join(" ");
                        bold(grouped, 15., t.text).font_family("monospace")
                    })),
            );
        if m.approval.is_some() || (m.busy && m.qr.is_none()) {
            instructions = instructions.child(row().gap(px(9.)).child(dot(t.accent)).child(bold(
                if m.busy {
                    self.tr("已批准，正在安装凭据…", "Approved. Installing credentials…")
                } else {
                    self.tr(
                        "正在自动检查授权，最多等待 2 分钟。",
                        "Checking for approval for up to 2 minutes.",
                    )
                },
                15.,
                t.accent,
            )));
        }
        row()
            .gap(px(20.))
            .when_some(m.qr.clone(), |s, qr| {
                s.child(
                    div()
                        .bg(rgb(0xffffff))
                        .rounded(px(13.))
                        .p(px(6.))
                        .child(img(qr).size(px(256.))),
                )
            })
            .child(instructions)
    }

    fn subscription_picker(
        &self,
        data: &manage::ClientExport,
        t: Palette,
        cx: &Context<Self>,
    ) -> Div {
        let current = data.drafts[&self.manager.client].binding.as_ref();
        let mut choices = col().gap(px(4.));
        let hint = if data.loading.is_some() {
            Some(self.tr("正在读取绑定…", "Loading bindings…"))
        } else if let Some(list) = &data.list {
            for (i, entry) in list.subscriptions.iter().enumerate() {
                let selected = current == Some(&entry.binding_id);
                let last = entry
                    .last_ack_ms
                    .map(|ms| {
                        format!(
                            "{}{}",
                            self.tr("上次确认于 ", "Confirmed "),
                            self.age(ms / 1000)
                        )
                    })
                    .unwrap_or_else(|| self.tr("尚未确认", "No confirmations yet").to_owned());
                let status = format!(
                    "{}{}{}",
                    if entry.paused {
                        self.tr("已暂停 · ", "Paused · ")
                    } else {
                        ""
                    },
                    entry.pending,
                    self.tr(" 条待处理", " pending")
                );
                choices = choices.child(
                    row()
                        .id(("subscription-option", i))
                        .gap(px(10.))
                        .px(px(10.))
                        .py(px(9.))
                        .rounded(px(9.))
                        .flex_shrink_0()
                        .when(selected, |s| s.bg(rgb(t.soft)))
                        .when(!entry.paused, |s| {
                            s.cursor_pointer()
                                .hover(move |s| s.bg(rgb(t.hover)))
                                .on_click(cx.listener(move |this, _, w, cx| {
                                    this.manage(Action::ChooseSubscription(Some(i)), w, cx)
                                }))
                        })
                        .child(
                            col()
                                .flex_1()
                                .min_w_0()
                                .child(
                                    bold(
                                        entry.name.clone(),
                                        15.,
                                        if entry.paused { t.muted } else { t.text },
                                    )
                                    .truncate(),
                                )
                                .child(label(last, 14., t.muted))
                                .when(entry.gap, |s| {
                                    s.child(label(
                                        self.tr("部分消息已被清理", "Some messages expired"),
                                        14.,
                                        t.amber,
                                    ))
                                }),
                        )
                        .child(
                            bold(status, 14., if entry.paused { t.muted } else { t.accent })
                                .flex_shrink_0(),
                        ),
                );
            }
            list.subscriptions.is_empty().then(|| {
                self.tr(
                    "请在 Manager 的「收件箱 → 订阅」中绑定此身份。",
                    "Bind this identity in Manager → Inbox → Subscriptions.",
                )
            })
        } else {
            Some(self.tr(
                "请检查手机连接、服务版本和会话授权后重试。",
                "Check the phone connection, daemon version and chat access.",
            ))
        };
        col()
            .min_h_0()
            .flex_1()
            .rounded(px(13.))
            .bg(rgb(t.rail))
            .p(px(6.))
            .gap(px(4.))
            .child(
                row()
                    .justify_between()
                    .flex_shrink_0()
                    .px(px(10.))
                    .h(px(32.))
                    .child(
                        row()
                            .id("no-subscription")
                            .cursor_pointer()
                            .on_click(cx.listener(|this, _, w, cx| {
                                this.manage(Action::ChooseSubscription(None), w, cx)
                            }))
                            .child(bold(
                                self.tr("不设置默认绑定", "No default binding"),
                                14.,
                                t.accent,
                            )),
                    )
                    .child(
                        row()
                            .id("refresh-subscriptions")
                            .gap(px(6.))
                            .cursor_pointer()
                            .on_click(cx.listener(|this, _, w, cx| {
                                this.manage(Action::ReloadSubscriptions, w, cx)
                            }))
                            .child(icon("icons/refresh.svg", 15., t.muted))
                            .child(label(self.tr("刷新", "Refresh"), 14., t.muted)),
                    ),
            )
            .child(
                div()
                    .id("subscription-list")
                    .flex_1()
                    .min_h_0()
                    .overflow_y_scroll()
                    .child(choices.when_some(hint, |s, msg| {
                        s.child(label(msg, 14., t.muted).px(px(10.)).py(px(8.)))
                    })),
            )
    }

    fn export_page(&self, data: &manage::ClientExport, t: Palette, cx: &Context<Self>) -> Div {
        use ClientFormat::*;
        let preset = |format| match format {
            Codex => ("Codex", ".codex/config.toml"),
            Agy => ("Antigravity · agy", ".agents/mcp_config.json"),
            Claude => ("Claude Code", ".mcp.json"),
            Dsh => ("DeepSeek · dsh", "phone.cordis.yml"),
            Gemini => ("Gemini CLI", ".gemini/settings.json"),
            Cursor => ("Cursor", ".cursor/mcp.json"),
            VsCode => ("VS Code", ".vscode/mcp.json"),
            OpenCode => ("OpenCode 2", "opencode.jsonc"),
            Json => ("MCP JSON", "mcpServers"),
        };
        let active = self.manager.client;
        let draft = &data.drafts[&active];
        let choice = data.selected(active);
        let paused = choice.is_some_and(|s| s.paused);
        let enabled = data.act && !data.unavailable(active) && choice.is_some();
        let text = data.render(active);
        let binding_label = choice.map(|s| s.name.clone()).unwrap_or_else(|| {
            if draft.binding.is_none() {
                self.tr("未选择", "None")
            } else {
                self.tr("绑定不可用", "Unavailable")
            }
            .to_string()
        });
        let progress = row()
            .id("confirm-recap")
            .h(px(30.))
            .gap(px(9.))
            .when(enabled, |s| {
                s.cursor_pointer().on_click(
                    cx.listener(|this, _, w, cx| this.manage(Action::ToggleProgress, w, cx)),
                )
            })
            .when(data.act, |s| {
                s.child(
                    row()
                        .justify_center()
                        .size(px(17.))
                        .rounded(px(5.))
                        .border_1()
                        .border_color(rgb(if draft.ack { t.accent } else { t.border }))
                        .when(draft.ack, |s| {
                            s.bg(rgb(t.accent))
                                .child(icon("panel/check.svg", 13., 0xffffff))
                        }),
                )
            })
            .child(label(
                if paused {
                    self.tr(
                        "已暂停，请先在 Manager 中继续",
                        "Paused · Resume in Manager first",
                    )
                } else if data.act {
                    self.tr(
                        "总结成功后确认订阅进度",
                        "Confirm progress after a successful summary",
                    )
                } else {
                    self.tr(
                        "此路由只能查看消息",
                        "Read-only route · progress stays unchanged",
                    )
                },
                14.,
                if enabled { t.text } else { t.muted },
            ));
        let instructions = match active {
            Dsh => self.tr(
                "保存后运行 dsh web --patch ./phone.cordis.yml",
                "Run dsh web --patch ./phone.cordis.yml",
            ),
            Json => self.tr(
                "将条目合并到客户端的 MCP 配置。",
                "Merge these entries into your client’s MCP config.",
            ),
            _ => self.tr(
                "合并到项目配置后，在客户端确认信任。",
                "Merge into the project file and confirm trust in the client.",
            ),
        };
        let clients =
            col().w(px(168.)).flex_shrink_0().gap(px(3.)).children(
                ClientFormat::ALL.into_iter().map(|format| {
                    let selected = active == format;
                    row()
                        .id(format.key())
                        .flex_1()
                        .max_h(px(36.))
                        .rounded(px(9.))
                        .px(px(10.))
                        .justify_between()
                        .cursor_pointer()
                        .when(selected, |s| s.bg(rgb(t.soft)))
                        .when(!selected, |s| s.hover(move |s| s.bg(rgb(t.hover))))
                        .on_click(cx.listener(move |this, _, w, cx| {
                            this.manage(Action::Client(format), w, cx)
                        }))
                        .child(bold(
                            preset(format).0,
                            14.,
                            if selected { t.accent } else { t.muted },
                        ))
                        .when(selected, |s| {
                            s.child(icon("panel/check.svg", 16., t.accent))
                        })
                }),
            );
        let preview =
            col()
                .min_w_0()
                .flex_1()
                .gap(px(8.))
                .child(bold(preset(active).1, 16., t.text).font_family("monospace"))
                .child(label(instructions, 14., t.muted).h(px(40.)))
                .child(
                    row()
                        .gap(px(8.))
                        .child(bold(self.tr("默认绑定", "Default binding"), 14., t.text))
                        .child(
                            row()
                                .id("choose-subscription")
                                .min_w_0()
                                .flex_1()
                                .h(px(42.))
                                .px(px(12.))
                                .justify_between()
                                .rounded(px(10.))
                                .child(bold(binding_label, 14., t.text).min_w_0().truncate())
                                .cursor_pointer()
                                .bg(rgb(t.soft))
                                .hover(move |s| s.bg(rgb(t.hover)))
                                .on_click(cx.listener(|this, _, w, cx| {
                                    this.manage(Action::ToggleSubscriptions, w, cx)
                                }))
                                .child(icon(
                                    if data.picker {
                                        "panel/up.svg"
                                    } else {
                                        "panel/down.svg"
                                    },
                                    20.,
                                    t.accent,
                                )),
                        ),
                )
                .child(progress)
                .when(data.picker, |s| {
                    s.child(self.subscription_picker(data, t, cx))
                })
                .when(!data.picker, |s| {
                    s.child(
                div()
                    .id(("client-code", active as usize))
                    .overflow_scroll()
                    .flex_1()
                    .min_h_0()
                    .rounded(px(13.))
                    .bg(rgb(t.rail))
                    .p(px(14.))
                    .child(match text {
                        Some(text) => label(text, 14., t.text).font_family("monospace"),
                        None => label(self.tr(
                            "绑定已暂停或不可用，请刷新并重新选择。",
                            "Binding paused or unavailable. Refresh and choose a binding.",
                        ), 14., t.red),
                    }),
            )
                });
        div()
            .flex()
            .h_full()
            .min_h(px(304.))
            .gap(px(18.))
            .child(clients)
            .child(preview)
    }

    fn saved_route(&self, t: Palette) -> Div {
        let m = &self.manager;
        let mut summary = col().gap(px(18.));
        if let Some(route) = self.selected_config() {
            summary = summary.child(
                col()
                    .gap(px(10.))
                    .bg(rgb(t.rail))
                    .p(px(20.))
                    .rounded(px(14.))
                    .child(
                        row()
                            .gap(px(10.))
                            .child(icon("panel/check.svg", 22., t.green))
                            .child(bold(route.name.clone(), 19., t.text).min_w_0().truncate()),
                    )
                    .child(label(
                        format!(
                            "{}  ·  {}",
                            self.account(route.client_uid),
                            if route.act {
                                self.tr("只读和操作", "Readonly + Act")
                            } else {
                                self.tr("只读", "Read only")
                            }
                        ),
                        15.,
                        t.text,
                    )),
            );
        }
        if m.needs_restart() {
            summary = summary.child(label(
                if m.setup.default_config {
                    self.tr(
                        "路由已保存。启动或重启 Gateway 后，新路由才会生效。重启会短暂断开已有连接。",
                        "Start or restart Gateway to activate this route. Restarting briefly disconnects existing clients.",
                    )
                } else {
                    self.tr(
                        "请使用刚保存的自定义配置文件，手动启动或重启 Gateway。",
                        "Start or restart Gateway manually with the saved custom configuration.",
                    )
                }, 16., t.text,
            ));
        }
        summary.child(label(self.tr(
            "选择客户端，将 MCP 配置复制到对应的项目。密钥留在网关账号下。",
            "Choose a client and copy its MCP config into your project. Keys stay with the Gateway account.",
        ), 15., t.muted))
    }

    pub(super) fn setup_page(&self, t: Palette, cx: &Context<Self>) -> Div {
        let m = &self.manager;
        let (title, main) = match &m.page {
            Page::Edit if m.busy => (
                self.tr("正在处理配对", "Pairing device"),
                label(self.tr("请等待手机响应。", "Waiting for the phone."), 16., t.muted),
            ),
            Page::Edit => (
                if m.form.original.is_some() {
                    self.tr("编辑路由", "Edit route")
                } else if m.form.paired.is_some() {
                    self.tr("设置路由", "Set up route")
                } else {
                    self.tr("添加设备", "Add device")
                },
                self.editor(t, cx),
            ),
            Page::Approve => (self.tr("在手机上批准", "Approve on the phone"), self.pairing(t)),
            Page::Fingerprint => (
                self.tr("确认手机身份", "Verify this phone"),
                col()
                    .gap(px(20.))
                    .child(label(
                        self.tr(
                            "在手机的 Prism Manager → 设置 → 手机服务 → 手机服务证书中找到指纹。请独立核对手机，并输入前 16 个十六进制字符。",
                            "Open Prism Manager → Settings → Phone service → Server certificate. Enter the first 16 hexadecimal digits of the fingerprint shown on the phone.",
                        ),
                        16.,
                        t.text,
                    ))
                    .child(row().child(field(self.tr("手机服务证书指纹", "Server fingerprint"), &m.form.prefix, t))),
            ),
            Page::Review(route) => (
                self.tr("确认接入配置", "Review access"),
                col().gap(px(12.)).child(label(
                    self.tr(
                        "该账号下的所有进程都能接入。应用权限由手机上的 Prism Manager 管理。",
                        "All processes under this UID can connect. Manage app access in Prism Manager.",
                    ),
                    15.,
                    t.text,
                )).child(self.route_card(route, t)),
            ),
            Page::Remove => (
                self.tr("移除路由", "Remove route"),
                col().gap(px(14.)).child(bold(m.form.original.clone().unwrap_or_default(), 19., t.text)).child(label(
                    self.tr(
                        "仅移除此电脑上的路由配置，重启 Gateway 后生效。配对文件将保留。如需撤销授权，请在手机的 Prism Manager 中操作。",
                        "Removes this route after Gateway restarts. Pairing files remain on this computer. Revoke the identity in Prism Manager to end phone access.",
                    ),
                    16.,
                    t.text,
                )),
            ),
            Page::Saved => (
                if m.needs_restart() { self.tr("路由已保存", "Route saved") } else { self.tr("连接客户端", "Connect a client") },
                self.saved_route(t),
            ),
            Page::Restart { .. } => (
                self.tr("应用配置", "Apply settings"),
                label(
                    self.tr(
                        "即将启动或重启桌面账号的 Gateway 服务。所有已连接的 MCP 客户端将暂时断开。",
                        "This starts or restarts the Gateway user service. All connected MCP clients will be disconnected.",
                    ),
                    16.,
                    t.text,
                ),
            ),
            Page::Export(data) => (
                self.tr("MCP 客户端配置", "MCP client config"),
                self.export_page(data, t, cx),
            ),
            Page::Home => unreachable!(),
        };
        let next = match &m.page {
            Page::Edit => Some(match m.form.method {
                Method::Existing => (
                    Action::Next,
                    self.tr("检查配置", "Review"),
                    "panel/next.svg",
                ),
                Method::Adb => (
                    Action::Next,
                    self.tr("提交配对申请", "Request pairing"),
                    "panel/usb.svg",
                ),
                Method::Scan => (
                    Action::Next,
                    self.tr("生成二维码", "Create QR code"),
                    "panel/qr.svg",
                ),
            }),
            Page::Approve if m.qr.is_none() && m.approval.is_none() && !m.busy => Some((
                Action::Collect,
                self.tr("取回授权", "Collect grant"),
                "panel/shield.svg",
            )),
            Page::Fingerprint => Some((
                Action::Confirm,
                self.tr("确认指纹", "Verify"),
                "panel/shield.svg",
            )),
            Page::Review(_) => Some((
                Action::Save,
                self.tr("保存配置", "Save route"),
                "panel/check.svg",
            )),
            Page::Remove => Some((
                Action::Delete,
                self.tr("确认移除", "Remove route"),
                "icons/end-display.svg",
            )),
            Page::Saved if m.setup.default_config && m.needs_restart() => Some((
                Action::Restart,
                if self.data.is_none() {
                    self.tr("启动网关", "Start Gateway")
                } else {
                    self.tr("重启网关", "Restart Gateway")
                },
                "icons/refresh.svg",
            )),
            Page::Saved => Some((
                Action::Export,
                self.tr("MCP 配置", "MCP config"),
                "panel/copy.svg",
            )),
            Page::Restart { .. } => Some((
                Action::Apply,
                self.tr("确认应用", "Apply now"),
                "icons/refresh.svg",
            )),
            Page::Export(_) => Some((
                Action::Copy,
                if m.copied {
                    self.tr("已复制", "Copied")
                } else {
                    self.tr("复制配置", "Copy config")
                },
                "panel/copy.svg",
            )),
            _ => None,
        };
        let step = match m.page {
            Page::Edit if m.form.method != Method::Existing => Some(0),
            Page::Approve | Page::Fingerprint => Some(1),
            Page::Edit | Page::Review(_) if m.form.paired.is_some() => Some(2),
            Page::Saved | Page::Restart { after_save: true } if m.form.paired.is_some() => Some(3),
            _ => None,
        };
        let is_edit = matches!(m.page, Page::Edit);
        let scroll = match m.page {
            Page::Review(_) => "review",
            Page::Approve => "approve",
            Page::Export(_) => "export",
            Page::Edit if m.form.paired.is_some() => "paired-route",
            Page::Edit => "edit",
            _ => "setup",
        };
        col()
            .flex_1()
            .min_h_0()
            .px(px(30.))
            .pt(px(14.))
            .gap(px(20.))
            .child(
                row()
                    .justify_between()
                    .child(bold(title, 27., t.text))
                    .when(
                        matches!(m.page, Page::Approve | Page::Fingerprint | Page::Export(_)),
                        |s| {
                            s.child(
                                bold(
                                    if matches!(m.page, Page::Export(_)) {
                                        self.selected.clone().unwrap_or_default()
                                    } else {
                                        m.form.name.read(cx).value.clone()
                                    },
                                    15.,
                                    t.accent,
                                )
                                .min_w_0()
                                .truncate(),
                            )
                        },
                    ),
            )
            .when_some(step, |s, i| s.child(self.setup_steps(i, t)))
            .child(
                div()
                    .id(scroll)
                    .flex_1()
                    .min_h_0()
                    .overflow_y_scroll()
                    .child(main),
            )
            .when_some(m.problem, |s, p| s.child(label(p, 14., t.red)))
            .child(
                row()
                    .gap(px(12.))
                    .pt(px(16.))
                    .pb(px(22.))
                    .border_t_1()
                    .border_color(rgb(t.border))
                    .when(
                        matches!(m.page, Page::Saved)
                            && m.setup.default_config
                            && m.needs_restart(),
                        |s| {
                            s.child(self.action(
                                Action::Export,
                                self.tr("MCP 配置", "MCP config"),
                                "panel/copy.svg",
                                Style::Plain,
                                t,
                                cx,
                            ))
                        },
                    )
                    .when(is_edit && m.form.method == Method::Adb && !m.busy, |s| {
                        s.child(self.action(
                            Action::Collect,
                            self.tr("取回已有授权", "Collect existing grant"),
                            "panel/shield.svg",
                            Style::Plain,
                            t,
                            cx,
                        ))
                    })
                    .when(is_edit && m.form.original.is_some(), |s| {
                        s.child(self.action(
                            Action::Remove,
                            self.tr("移除", "Remove"),
                            "icons/end-display.svg",
                            Style::Stop,
                            t,
                            cx,
                        ))
                    })
                    .child(div().flex_1())
                    .child(self.action(
                        Action::Back,
                        if matches!(m.page, Page::Saved) {
                            self.tr("完成", "Done")
                        } else if m.approval.is_some() {
                            self.tr("停止检查", "Stop checking")
                        } else if is_edit || matches!(m.page, Page::Approve | Page::Fingerprint) {
                            self.tr("取消", "Cancel")
                        } else {
                            self.tr("返回", "Back")
                        },
                        "icons/back.svg",
                        Style::Plain,
                        t,
                        cx,
                    ))
                    .when_some(next, |s, (action, name, glyph)| {
                        s.child(self.action(
                            action,
                            if m.busy {
                                self.tr("处理中", "Working…")
                            } else {
                                name
                            },
                            glyph,
                            if action == Action::Delete {
                                Style::Stop
                            } else {
                                Style::Accent
                            },
                            t,
                            cx,
                        ))
                    }),
            )
    }
}
