//! Local desktop management window. Monitoring is isolated from setup.
//! Only the owner-side helpers handle phone profiles and keys.
mod backend;
mod devices;
mod layout;
mod setup;

use crate::{assets::ViewerAssets, ui::UiLocale};
use anyhow::Result;
use gpui::{
    App, AppContext, Bounds, Context, QuitMode, SharedString, TitlebarOptions, Window,
    WindowBounds, WindowOptions, px, size,
};
use phone_mcp_core::desktop::{Outcome, Request, Snapshot};
use std::{
    collections::HashMap,
    path::PathBuf,
    time::{Duration, Instant},
};

struct Panel {
    link: backend::Link,
    manager: layout::Manager,
    accounts: HashMap<u32, String>,
    locale: UiLocale,
    font: SharedString,
    selected: Option<String>,
    clients: Option<layout::Clients>,
    data: Option<Snapshot>,
    loading: bool,
    waiting: bool,
    notice: Option<(Outcome, Instant)>,
}

impl Panel {
    // Names are display hints only. Keep the numeric UID visible even when a
    // local account resolves. No NSS network lookups on the render thread.
    fn account(&self, uid: u32) -> String {
        match self.accounts.get(&uid) {
            Some(name) => format!("{name} (UID {uid})"),
            None => format!("UID {uid}"),
        }
    }

    fn new(
        link: backend::Link,
        setup: setup::Setup,
        font: SharedString,
        locale: UiLocale,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        cx.observe_window_appearance(window, |_, _, cx| cx.notify())
            .detach();
        let weak = cx.entity().downgrade();
        window
            .spawn(cx, async move |cx| {
                loop {
                    cx.background_executor()
                        .timer(Duration::from_millis(120))
                        .await;
                    if !cx
                        .update(|window, cx| {
                            let Some(panel) = weak.upgrade() else {
                                return false;
                            };
                            panel.update(cx, |this, cx| this.poll(window, cx));
                            true
                        })
                        .unwrap_or(false)
                    {
                        break;
                    }
                }
            })
            .detach();
        cx.on_release(|this, cx| {
            if let Some(image) = this.manager.qr.take() {
                cx.drop_image(image, None);
            }
        })
        .detach();
        Self {
            link,
            manager: layout::Manager::new(setup, cx),
            accounts: std::fs::read_to_string("/etc/passwd")
                .unwrap_or_default()
                .lines()
                .filter_map(|line| {
                    let mut fields = line.split(':');
                    let name = fields.next()?;
                    let uid = fields.nth(1)?.parse().ok()?;
                    (!name.is_empty()
                        && name.len() <= 32
                        && name
                            .bytes()
                            .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'-' | b'_' | b'.')))
                    .then(|| (uid, name.to_owned()))
                })
                .collect(),
            locale,
            font,
            selected: None,
            clients: None,
            data: None,
            loading: true,
            waiting: false,
            notice: None,
        }
    }

    fn poll(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.poll_setup(window, cx);
        if self
            .notice
            .is_some_and(|(_, t)| t.elapsed() > Duration::from_secs(6))
        {
            self.notice = None;
            cx.notify();
        }
        while let Ok((invoked, reply)) = self.link.receive.try_recv() {
            self.loading = false;
            if invoked {
                self.waiting = false;
                let result = reply
                    .as_ref()
                    .map(|s| s.outcome)
                    .unwrap_or(Outcome::Unavailable);
                self.notice = (result != Outcome::Ok).then_some((result, Instant::now()));
            }
            if let Some(snapshot) = &reply {
                self.manager.observe_routes(&snapshot.routes);
            }
            if let Some(snapshot) = &reply
                && !self
                    .manager
                    .saved
                    .iter()
                    .any(|r| Some(&r.name) == self.selected.as_ref())
                && !snapshot
                    .routes
                    .iter()
                    .any(|r| Some(&r.name) == self.selected.as_ref())
            {
                self.selected = snapshot.routes.first().map(|r| r.name.clone());
            }
            self.data = reply;
            cx.notify();
        }
        self.poll_clients(cx);
    }

    fn send(&mut self, command: Request, cx: &mut Context<Self>) {
        if !self.waiting && self.link.send.try_send(command).is_ok() {
            self.waiting = true;
            self.notice = None;
            cx.notify();
        }
    }

    fn tr(&self, zh: &'static str, en: &'static str) -> &'static str {
        if self.locale == UiLocale::Zh { zh } else { en }
    }
}

pub fn run(config: Option<PathBuf>) -> Result<()> {
    let cfg = match config {
        Some(p) => p,
        None => backend::config_path()?,
    };
    let setup = setup::Setup::start(cfg.clone())?;
    let link = std::cell::RefCell::new(Some((backend::start(cfg)?, setup)));
    gpui_platform::application()
        .with_assets(ViewerAssets)
        .with_quit_mode(QuitMode::LastWindowClosed)
        .run(move |cx: &mut App| {
            let locale = crate::detect_system_locale();
            let font = crate::resolve_cjk_font_family(cx);
            let (link, setup) = link.borrow_mut().take().expect("panel already started");
            let bounds = Bounds::centered(None, size(px(1010.), px(718.)), cx);
            let opening = cx.open_window(
                WindowOptions {
                    titlebar: Some(TitlebarOptions {
                        title: Some("Prism Gateway".into()),
                        appears_transparent: false,
                        traffic_light_position: None,
                    }),
                    app_id: Some("io.local.phonemcp.Gateway".into()),
                    window_bounds: Some(WindowBounds::Windowed(bounds)),
                    window_min_size: Some(size(px(875.), px(540.))),
                    ..Default::default()
                },
                move |window, cx| cx.new(|cx| Panel::new(link, setup, font, locale, window, cx)),
            );
            cx.spawn(async move |cx| {
                if let Err(e) = opening.await {
                    tracing::error!(error=%e,"could not open Gateway panel");
                    cx.update(|cx| cx.quit());
                }
            })
            .detach();
        });
    Ok(())
}
