//! Phone-owned handoffs from a private display. No user-supplied strings,
//! credentials, or continuations go into a request.
use super::{
    ActCommit, DaemonState, ManagedVdEntry, StreamStopReason, approval::ConnectionPermit,
    now_epoch_ms,
};
use crate::ui_query::DisplayInstance;
use anyhow::{Context, Result, ensure};
use phone_mcp_core::{
    pqc::{hex_encode, random_bytes, sha384},
    types::RuntimeMode,
};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{sync::Arc, time::Duration};
use tokio::time::Instant;

const WAIT: Duration = Duration::from_secs(55);

#[derive(Debug, Clone, Copy, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Reason {
    ManualInput,
    /// The editor cannot be verified on this display. The owner opens the app.
    MainScreenInput,
    Login,
    Verification,
}

#[derive(Clone, Copy, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Action {
    Take,
    TakeWithViewer,
    Decline,
    Return,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Decision {
    request: String,
    sha384: String,
    help_action: Action,
    viewer_check: Option<String>,
}

// The digits let the owner compare two screens. They never authenticate a
// connection. Only the live TLS permit that received video before the request
// can be selected, and a reconnect gets a different permit.
#[derive(Clone)]
struct Viewer {
    connection: ConnectionPermit,
    check: String,
}

#[derive(Clone)]
pub(crate) struct Help {
    viewer: Option<Viewer>,
    id: String,
    card: String,
    phone_card: String,
    reason: Reason,
    package: String,
    epoch: u64,
    layout: Option<String>,
    access: ConnectionPermit,
    commit: ActCommit,
    until: Option<Instant>,
}

impl std::fmt::Debug for Help {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Help")
            .field("pending", &self.until.is_some())
            .finish_non_exhaustive()
    }
}

impl Help {
    fn viewer(&self) -> Option<&Viewer> {
        self.viewer
            .as_ref()
            .filter(|v| !v.connection.stop.is_cancelled())
    }

    pub(crate) fn viewer_check(
        &self,
        connection: &ConnectionPermit,
        vd: &ManagedVdEntry,
    ) -> Option<&str> {
        self.viewer()
            .filter(|v| self.valid_pending(vd) && v.connection.same_connection(connection))
            .map(|v| v.check.as_str())
    }

    pub(crate) fn may_stream(
        &self,
        connection: Option<&ConnectionPermit>,
        vd: &ManagedVdEntry,
    ) -> bool {
        self.until.is_none()
            && self.epoch == vd.app_epoch
            && !vd.app_exited
            && vd.foreground_pkg.as_ref() == Some(&self.package)
            && self
                .viewer()
                .is_some_and(|v| connection.is_some_and(|c| c.same_connection(&v.connection)))
    }

    fn valid_pending(&self, vd: &ManagedVdEntry) -> bool {
        self.until.is_some_and(|until| Instant::now() < until)
            && !self.access.stop.is_cancelled()
            && !self.commit.permit.is_cancelled()
            && self.layout == vd.input.layout_id
            && self.epoch == vd.app_epoch
            && !vd.app_exited
            && vd.foreground_pkg.as_ref() == Some(&self.package)
    }

    pub(crate) fn status(&self, id: u32, requester: &ConnectionPermit) -> Value {
        let pending = self.until.is_some();
        let mut status = json!({
            "display_id": id, "status": if pending {"help_requested"} else {"owner_assisting"},
            "request_id": (pending && self.access.same_connection(requester)).then_some(&self.id),
            "can_reopen": false, "next":"handoff_wait",
            "handoff":{"op":"wait","display_id":id}
        });
        if matches!(self.reason, Reason::MainScreenInput) {
            status["owner_action"] = "main_screen_input".into();
        }
        if self.access.same_connection(requester) {
            status["handoff"]["request_id"] = self.id.clone().into();
        }
        status
    }

    fn card(&self, id: u32, moved: bool) -> Option<Value> {
        let client = self.access.client.as_ref()?;
        Some(json!({
            "request":if moved { &self.phone_card } else { &self.card },
            "sha384":client.sha384, "name":client.label,
            "seconds":self.until.map(|t|t.saturating_duration_since(Instant::now()).as_secs()+1),
            "operation":{"kind":if self.until.is_some() {"help"} else {"assisting"},
                "reason":self.reason,"display_id":id,"package":self.package,
                "on_phone":moved,
                "viewer_check":self.viewer().filter(|_|self.until.is_some() && !moved).map(|v|v.check.as_str()),
                "view_only":!moved && self.until.is_none() && self.viewer().is_some()}
        }))
    }
}

// A request can outlive both the Android display and the original connection.
// Only an accepted request for this exact application may survive the move.
impl super::VdTombstone {
    pub(crate) fn phone_help_returned(&self) -> bool {
        self.handoff
            .as_ref()
            .is_some_and(|v| v.input.help_result == Some("returned"))
    }

    pub(super) fn phone_help(&self) -> Option<&Arc<Help>> {
        self.handoff.as_ref()?.input.help.as_ref()
    }
}

impl ManagedVdEntry {
    pub(super) fn movable_help(&self) -> bool {
        self.input.help.as_ref().is_none_or(|h| {
            h.until.is_none()
                && h.epoch == self.app_epoch
                && self.foreground_pkg.as_ref() == Some(&h.package)
        })
    }
}

fn nonce() -> Result<String> {
    Ok(hex_encode(random_bytes::<32>()?.as_ref()))
}

impl ManagedVdEntry {
    // A touch followed by release leaves the app and layout unchanged.
    // Keep the revision from before the prompt even after the yield expires.
    pub(crate) fn check_viewer_target(&self, expected: &Self) -> Result<()> {
        ensure!(self.input.help.is_none(), "OWNER_ASSISTANCE");
        ensure!(
            Arc::ptr_eq(&self.input.turn, &expected.input.turn)
                && self.input.revision == expected.input.revision
                && self.input.layout_id == expected.input.layout_id
                && self.foreground_pkg == expected.foreground_pkg
                && self.app_exited == expected.app_exited
                && self.app_epoch == expected.app_epoch,
            "DISPLAY_CHANGED"
        );
        Ok(())
    }
}

impl DaemonState {
    pub(crate) fn supports_help(&self) -> bool {
        self.mode == RuntimeMode::Root && self.is_identity_scoped()
    }

    /// Suggestions never reserve control. The actual handoff revalidates
    /// the current window and permissions under the display's input lock.
    pub(crate) fn input_help(
        &self,
        id: u32,
        expected: Option<&str>,
        reason: Reason,
    ) -> Result<Value, &'static str> {
        if id == 0 || !self.supports_help() {
            return Err("ask_user_to_enter_text");
        }
        let policy = self.identity_policy().map_err(|_| "stop")?;
        self.input_view(id, |vd| {
            let pkg = vd.foreground_pkg.as_deref().ok_or("stop")?;
            if vd.app_exited
                || expected.is_some_and(|p| p != pkg)
                || !policy.rules(self.mode, pkg).allows_help()
            {
                return Err("stop");
            }
            match vd.input.help_result {
                Some("returned") => Err("verify_owner_result"),
                Some(_) => Err("stop"),
                None if vd.input.after_handback => Err("verify_owner_result"),
                None => Ok(json!({"op":"request_help","display_id":id,"reason":reason})),
            }
        })
        .map_err(|_| "stop")?
        .ok_or("stop")?
    }

    // Linearize the final check and the input gate change. Even a frame with
    // no snapshot must still belong to this app, worker and display instance.
    pub(crate) fn observed_screen(
        &self,
        id: u32,
        expected: &DisplayInstance,
    ) -> Result<(), rmcp::ErrorData> {
        let mut all = self.vds.write();
        if let Some(vd) = all.get_mut(&id)
            && self.can_see(&vd.owner)
            && vd.worker_gen == self.android.worker_generation()
            && vd.input.help.is_none()
            && DisplayInstance::from(&*vd) == *expected
        {
            vd.input.needs_observation = false;
            return Ok(());
        }
        Err(rmcp::ErrorData::invalid_request("DISPLAY_CHANGED", None))
    }

    pub(crate) fn help_in_progress(&self, id: u32) -> bool {
        self.vds
            .read()
            .get(&id)
            .is_some_and(|v| self.can_see(&v.owner) && v.input.help.is_some())
    }

    // Called only after the PMV1 handshake. A stream that lost its slot while
    // negotiating must not replace the current viewer.
    pub(crate) fn attach_viewer(&self, id: u32, stream_id: u64, viewer: &ConnectionPermit) {
        if let Some(stream) = self.active_vd_streams.lock().get_mut(&id)
            && stream.stream_id == stream_id
            && !stream.cancel.is_cancelled()
        {
            stream.viewer = Some(viewer.clone());
        }
    }

    fn existing_viewer(&self, id: u32, requester: &ConnectionPermit) -> Option<Viewer> {
        let streams = self.active_vd_streams.lock();
        let stream = streams.get(&id)?;
        let connection = stream.viewer.as_ref()?;
        if stream.cancel.is_cancelled()
            || connection.stop.is_cancelled()
            || connection.same_connection(requester)
            || connection.client.as_ref()?.sha384 != requester.client.as_ref()?.sha384
        {
            return None;
        }
        let value = u32::from_be_bytes(*random_bytes::<4>().ok()?);
        Some(Viewer {
            connection: connection.clone(),
            check: format!("{:06}", value % 1_000_000),
        })
    }

    // Called from the authenticated Manager queue only. The notification and
    // Agent receive independent IDs. Taking control rotates the Manager ID.
    pub(super) fn assistance_cards(&self) -> Vec<Value> {
        let live = self.vds.read();
        let closed = self.vd_tombstones.read();
        live.values()
            .filter_map(|v| {
                let h = v.input.help.as_ref()?;
                if v.worker_gen != self.android.worker_generation()
                    || (h.until.is_some() && !h.valid_pending(v))
                {
                    return None;
                }
                h.card(v.display_id, false)
            })
            .chain(
                closed
                    .iter()
                    .filter_map(|t| t.phone_help()?.card(t.display_id, true)),
            )
            .collect()
    }

    pub(crate) fn phone_help_status(&self, id: u32, access: &ConnectionPermit) -> Option<Value> {
        let tomb = self.recent_vd_tombstone(id)?;
        let mut status = tomb.phone_help()?.status(id, access);
        status["on_phone"] = true.into();
        Some(status)
    }

    pub(super) fn phone_holds_app(&self, pkg: &str) -> bool {
        self.vd_tombstones
            .read()
            .iter()
            .any(|t| t.phone_help().is_some_and(|h| h.package == pkg))
    }

    // Disconnecting a client is not a handback. A revoked pin, changed
    // policy or lost Android worker invalidates the whole recovery instead.
    pub(crate) fn retire_stale_phone_help(&self, clients: &phone_mcp_core::config::AllowedClients) {
        let mut changed = false;
        {
            let mut tombs = self.vd_tombstones.write();
            for tomb in tombs.iter_mut() {
                let Some(help) = tomb.phone_help() else {
                    continue;
                };
                if !help
                    .access
                    .client
                    .as_ref()
                    .is_some_and(|c| c.is_current() && clients.clients.contains(c))
                    || tomb
                        .handoff
                        .as_ref()
                        .is_some_and(|v| v.worker_gen != self.android.worker_generation())
                {
                    tomb.handoff = None;
                    changed = true;
                }
            }
        }
        if changed {
            self.vd_ready_notify.notify_waiters();
            self.approvals_changed();
        }
    }

    fn refresh_help(&self, id: u32) {
        self.vd_ready_notify.notify_waiters();
        self.clear_vd_gate_cache(Some(id));
        self.cancel_vd_stream(id, StreamStopReason::SensitiveOrPaused);
        self.withdraw_display_approvals(id);
        self.approvals_changed();
        let state = self.clone();
        tokio::spawn(async move {
            state.notify_vd_state_changed().await;
        });
    }

    /// Subscribe before observing the display, including on the first pass.
    /// Taking control changes the card, but the same request lasts until handback.
    /// A wait does not own the display turn or prolong the owner's deadline.
    pub(crate) async fn wait_for_help(
        &self,
        id: u32,
        access: &ConnectionPermit,
        timeout: Duration,
        request: Option<&str>,
    ) -> Result<Option<Value>> {
        let deadline = Instant::now() + timeout;
        let mut original = None;
        ensure!(request.is_none_or(|s| s.len() == 64), "HELP_EXPIRED");
        let expected = request.map(|s| sha384(s.as_bytes()));
        loop {
            let changed = self.vd_ready_notify.notified();
            access.check(self)?;
            let live = self.active_vd(id);
            let moved = live.is_none();
            let Some(vd) = live.or_else(|| self.recent_vd_tombstone(id)?.handoff) else {
                ensure!(request.is_none(), "HELP_EXPIRED");
                return Ok(None);
            };
            let ticket = vd
                .input
                .help
                .as_ref()
                .map(|h| sha384(h.id.as_bytes()))
                .or(vd.input.completed_help);
            if let Some(expected) = expected {
                ensure!(
                    ticket == Some(expected)
                        && vd
                            .input
                            .help
                            .as_ref()
                            .is_none_or(|h| h.access.same_connection(access)),
                    "HELP_EXPIRED"
                );
            }
            if let Some((seq, first)) = original {
                ensure!(seq == vd.created_seq, "DISPLAY_CHANGED");
                ensure!(ticket == first, "HELP_EXPIRED");
            }
            let Some(help) = vd.input.help else {
                return Ok(None);
            };
            original.get_or_insert((vd.created_seq, ticket));
            if Instant::now() >= deadline {
                let mut status = help.status(id, access);
                if moved {
                    status["on_phone"] = true.into();
                }
                status["wait_timed_out"] = true.into();
                return Ok(Some(status));
            }
            tokio::select! {
                _ = access.stop.cancelled() => anyhow::bail!("CLIENT_DISCONNECTED"),
                _ = changed => (),
                _ = tokio::time::sleep_until(deadline) => (),
            }
        }
    }

    pub(crate) async fn request_help(
        &self,
        id: u32,
        reason: Reason,
        access: ConnectionPermit,
        commit: ActCommit,
    ) -> Result<Value> {
        ensure!(
            self.supports_help() && access.client.is_some(),
            "PHONE_HELP_UNAVAILABLE"
        );
        access.check(self)?;
        let before = self.active_vd(id).context("INVALID_DISPLAY_ID")?;
        ensure!(before.input.help.is_none(), "HELP_ALREADY_REQUESTED");
        let package = before.foreground_pkg.clone().context("VD_APP_EXITED")?;
        ensure!(!before.app_exited, "VD_APP_EXITED");
        let mut intent = crate::actuation::InputIntent::observe(self, id)?;
        crate::actuation::preflight_act_on_display(self, id, Some(&package))
            .await
            .map_err(|_| anyhow::anyhow!("HELP_TARGET_UNAVAILABLE"))?;
        let _launch = self.launch_lock.lock().await;
        let _lifecycle = self.vd_lifecycle.lock().await;
        let _layout = before.input.layout.clone().write_owned().await;
        let _turn = intent.commit(self)?;
        access.check(self)?;
        let help = commit.run(|| {
            let mut all = self.vds.write();
            // Reserve a slot before accepting a request. New closures can
            // evict ordinary history, never an owner-held application.
            let live = all.values().filter(|v| v.input.help.is_some()).count();
            let moved = self
                .vd_tombstones
                .read()
                .iter()
                .filter(|t| t.phone_help().is_some())
                .count();
            ensure!(
                live + moved < super::MAX_VIRTUAL_DISPLAYS,
                "HELP_CAPACITY_REACHED"
            );
            let vd = all
                .get_mut(&id)
                .filter(|v| {
                    Arc::ptr_eq(&v.input.turn, &before.input.turn)
                        && v.app_epoch == before.app_epoch
                        && v.input.layout_id == before.input.layout_id
                        && v.input.help.is_none()
                        && v.foreground_pkg.as_ref() == Some(&package)
                })
                .context("DISPLAY_CHANGED")?;
            let ticket = nonce()?;
            let card = nonce()?;
            let phone_card = nonce()?;
            vd.invalidate_layout();
            let help = Arc::new(Help {
                viewer: if matches!(reason, Reason::MainScreenInput) {
                    None
                } else {
                    self.existing_viewer(id, &access)
                },
                id: ticket,
                card,
                phone_card,
                access: access.clone(),
                commit: commit.clone(),
                package,
                reason,
                epoch: vd.app_epoch,
                layout: vd.input.layout_id.clone(),
                until: Some(Instant::now() + WAIT),
            });
            vd.input.help = Some(help.clone());
            vd.input.help_result = None;
            vd.input.completed_help = None;
            vd.last_used_ms = now_epoch_ms();
            self.snapshots.clear_display(id);
            Ok(help)
        })?;
        self.refresh_help(id);
        self.wake_approval_ui();
        let state = self.clone();
        let pending = help.clone();
        tokio::spawn(async move {
            state.watch_help(id, pending).await;
        });
        Ok(help.status(id, &access))
    }

    // Pending requests expire. After acceptance only the unlocked owner can
    // end privacy, even if the requester disconnects or loses authorization.
    async fn watch_help(self, id: u32, observed: Arc<Help>) {
        loop {
            tokio::select! {
                _ = observed.access.stop.cancelled() => (),
                _ = observed.commit.policy_changed() => (),
                _ = tokio::time::sleep(Duration::from_millis(400)) => (),
            };
            {
                let all = self.vds.read();
                let Some(vd) = all.get(&id) else { return };
                // Acceptance swaps the Arc. Never expire owner control.
                if !vd
                    .input
                    .help
                    .as_ref()
                    .is_some_and(|h| Arc::ptr_eq(h, &observed))
                {
                    return;
                }
                if vd.worker_gen == self.android.worker_generation() && observed.valid_pending(vd) {
                    continue;
                }
            }
            let _guard = self.vd_lifecycle.lock().await;
            let _ = self.clear_help(id, &observed, "expired");
            return;
        }
    }

    fn clear_help(&self, id: u32, expected: &Arc<Help>, result: &'static str) -> Result<()> {
        {
            let mut all = self.vds.write();
            let vd = all
                .get_mut(&id)
                .filter(|v| {
                    v.input
                        .help
                        .as_ref()
                        .is_some_and(|h| Arc::ptr_eq(h, expected))
                })
                .context("HELP_EXPIRED")?;
            vd.input.help = None;
            vd.input.help_result = Some(result);
            vd.input.completed_help = Some(sha384(expected.id.as_bytes()));
            vd.input.needs_observation = result == "returned";
            vd.last_used_ms = now_epoch_ms();
            vd.invalidate_layout();
            self.snapshots.clear_display(id);
        }
        self.refresh_help(id);
        Ok(())
    }

    pub(crate) async fn cancel_help(
        &self,
        id: u32,
        request: &str,
        access: &ConnectionPermit,
    ) -> Result<()> {
        let _guard = self.vd_lifecycle.lock().await;
        access.check(self)?;
        let vd = self.active_vd(id).context("INVALID_DISPLAY_ID")?;
        let h = vd.input.help.as_ref().context("HELP_EXPIRED")?;
        ensure!(
            h.valid_pending(&vd) && h.id == request && h.access.same_connection(access),
            "HELP_EXPIRED"
        );
        self.clear_help(id, h, "cancelled")
    }

    pub(crate) async fn decide_help(&self, d: Decision) -> Result<()> {
        ensure!(
            self.mode == RuntimeMode::Root && !self.is_identity_scoped(),
            "IPC_CMD_FORBIDDEN"
        );
        let _guard = self.vd_lifecycle.lock().await;
        let moved = self
            .vd_tombstones
            .read()
            .iter()
            .find(|t| t.phone_help().is_some_and(|h| h.phone_card == d.request))
            .cloned();
        if let Some(tomb) = moved {
            return self.return_from_phone(&tomb, &d).await;
        }
        let vd = self
            .active_vds()
            .into_iter()
            .find(|v| v.input.help.as_ref().is_some_and(|h| h.card == d.request))
            .context("HELP_EXPIRED")?;
        let id = vd.display_id;
        let h = vd.input.help.as_ref().context("HELP_EXPIRED")?;
        let client = h.access.client.as_ref().context("HELP_EXPIRED")?;
        ensure!(
            client.sha384 == d.sha384 && vd.owner.as_deref() == Some(client.scope()),
            "APPROVAL_MISMATCH"
        );
        let returning = d.help_action == Action::Return;
        ensure!(returning == h.until.is_none(), "HELP_EXPIRED");
        let _layout = vd.input.layout.clone().write_owned().await;
        let _turn = vd.input.turn.clone().lock_owned().await;
        let agent = self.for_identity(vd.owner.clone());
        if d.help_action != Action::Decline {
            // Recheck the actual foreground before returning the display. A
            // help request never grants access to a different app or window.
            let w = agent.help_window(id).await?;
            ensure!(
                w.foreground_pkg == h.package && w.display_id == id,
                "HELP_TARGET_CHANGED"
            );
            agent.check_window_apps(&w)?;
            if returning && matches!(h.reason, Reason::MainScreenInput) {
                self.check_owner_left_app(&h.package).await?;
            }
        }
        self.check_help_unlocked().await?;
        let dir = std::fs::File::open(&self.paths.pki_dir)?;
        let _lock = crate::authority::PkiLock::acquire(&dir).context("PKI_BUSY")?;
        super::approval::current(&self.paths, client)?;
        let current = self.active_vd(id).context("HELP_EXPIRED")?;
        ensure!(
            current
                .input
                .help
                .as_ref()
                .is_some_and(|v| Arc::ptr_eq(v, h))
                && (returning || h.valid_pending(&current)),
            "HELP_EXPIRED"
        );
        let with_viewer = d.help_action == Action::TakeWithViewer;
        ensure!(with_viewer == d.viewer_check.is_some(), "APPROVAL_MISMATCH");
        if with_viewer {
            let viewer = h.viewer().context("VIEWER_DISCONNECTED")?;
            ensure!(
                d.viewer_check.as_ref() == Some(&viewer.check),
                "APPROVAL_MISMATCH"
            );
            viewer.connection.check(&agent)?;
        }
        match d.help_action {
            Action::Decline => self.clear_help(id, h, "declined"),
            Action::Return => self.clear_help(id, h, "returned"),
            Action::Take | Action::TakeWithViewer => {
                let card = nonce()?;
                h.commit.run(|| {
                    let mut all = self.vds.write();
                    let v = all
                        .get_mut(&id)
                        .filter(|v| {
                            v.input.help.as_ref().is_some_and(|x| Arc::ptr_eq(x, h))
                                && h.valid_pending(v)
                        })
                        .context("HELP_EXPIRED")?;
                    v.input.help = Some(Arc::new(Help {
                        card,
                        viewer: h.viewer.clone().filter(|_| with_viewer),
                        until: None,
                        ..(**h).clone()
                    }));
                    self.snapshots.clear_display(id);
                    Ok(())
                })?;
                self.refresh_help(id);
                Ok(())
            }
        }
    }

    async fn check_help_unlocked(&self) -> Result<()> {
        // Only unit tests with a synthetic window map lack a real Keyguard.
        #[cfg(test)]
        if self.test_window_states.lock().is_some() {
            return Ok(());
        }
        ensure!(!crate::gate::probe_keyguard_locked().await, "PHONE_LOCKED");
        Ok(())
    }

    // Some apps open a second task on the phone. Check the main screen
    // even if the original display has not been retired by Android.
    async fn check_owner_left_app(&self, pkg: &str) -> Result<()> {
        #[cfg(test)]
        let simulated = self
            .test_window_states
            .lock()
            .as_ref()
            .map(|m| m.get(&0).cloned().context("HELP_TARGET_UNAVAILABLE"))
            .transpose()?;
        #[cfg(not(test))]
        let simulated = None;
        let main = match simulated {
            Some(w) => w,
            None => crate::gate::probe_display_window_state(0)
                .await
                .map_err(|_| anyhow::anyhow!("HELP_TARGET_UNAVAILABLE"))?,
        };
        ensure!(
            main.display_id == 0 && !main.locked && main.screen_on && main.ce_unlocked,
            "PHONE_LOCKED"
        );
        ensure!(
            !main.foreground_pkg.is_empty()
                && main
                    .visible_windows
                    .iter()
                    .any(|w| w.display_id == 0 && w.is_on_screen),
            "HELP_TARGET_UNAVAILABLE"
        );
        crate::gate::check_main_display_foreground_conflict(&main, pkg)
            .map_err(|_| anyhow::anyhow!("FOREGROUND_CONFLICT"))
    }

    // Called under vd_lifecycle. The primary display is only used for the
    // anti-steal check. No frame, window or input target is returned to MCP.
    async fn return_from_phone(&self, tomb: &super::VdTombstone, d: &Decision) -> Result<()> {
        let h = tomb.phone_help().context("HELP_EXPIRED")?;
        let client = h.access.client.as_ref().context("HELP_EXPIRED")?;
        ensure!(
            d.help_action == Action::Return
                && d.viewer_check.is_none()
                && h.until.is_none()
                && d.sha384 == client.sha384
                && tomb.owner.as_deref() == Some(client.scope()),
            "APPROVAL_MISMATCH"
        );
        self.check_owner_left_app(&h.package).await?;
        self.check_help_unlocked().await?;
        {
            let dir = std::fs::File::open(&self.paths.pki_dir)?;
            let _lock = crate::authority::PkiLock::acquire(&dir).context("PKI_BUSY")?;
            super::approval::current(&self.paths, client)?;
            ensure!(
                client.policy.can_control() && client.policy.allows(&h.package),
                "APP_NOT_ALLOWED"
            );
            let policy = self.policy.read();
            ensure!(!policy.0.act_paused, "ACT_PAUSED_BY_USER");
            let mut closed = self.vd_tombstones.write();
            let entry = closed
                .iter_mut()
                .find(|t| {
                    t.display_id == tomb.display_id
                        && t.closed_at_ms == tomb.closed_at_ms
                        && t.phone_help().is_some_and(|held| Arc::ptr_eq(held, h))
                })
                .and_then(|t| t.handoff.as_mut())
                .context("HELP_EXPIRED")?;
            ensure!(
                entry.worker_gen == self.android.worker_generation() && entry.movable_help(),
                "HELP_TARGET_CHANGED"
            );
            entry.input.help = None;
            entry.input.help_result = Some("returned");
            entry.input.completed_help = Some(sha384(h.id.as_bytes()));
        }
        // A separate, signed reopen checks the original key and revalidates
        // all window gates. Handback itself must never launch an application.
        self.refresh_help(tomb.display_id);
        Ok(())
    }

    async fn help_window(&self, id: u32) -> Result<crate::gate::DeviceWindowState> {
        #[cfg(test)]
        if let Some(w) = self
            .test_window_states
            .lock()
            .as_ref()
            .and_then(|m| m.get(&id))
            .cloned()
        {
            return match crate::gate::evaluate_display_gate(
                &w,
                Some(id),
                false,
                phone_mcp_core::safety::is_hard_denied_package,
                phone_mcp_core::safety::is_sensitive_activity,
            ) {
                crate::gate::GateDecision::Allow => Ok(w),
                crate::gate::GateDecision::Block { .. } => anyhow::bail!("HELP_TARGET_UNAVAILABLE"),
            };
        }
        crate::gate::check_display_context(id, Some(id), false)
            .await
            .map_err(|_| anyhow::anyhow!("HELP_TARGET_UNAVAILABLE"))
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::{actuation::InputIntent, gate::DeviceWindowState, state::approval::tests::setup};
    use phone_mcp_core::config::AgentApproval;
    use tokio_util::sync::CancellationToken;

    pub(crate) fn phone() -> (
        tempfile::TempDir,
        DaemonState,
        DaemonState,
        ConnectionPermit,
    ) {
        let (tmp, owner, agent, client) = setup(AgentApproval::Phone);
        let (_, _, mut vd) = crate::actuation::tests::test_display();
        vd.owner = agent.identity_scope.clone();
        vd.foreground_pkg = Some("org.example.calculator".into());
        let win = DeviceWindowState {
            display_id: 7,
            screen_on: true,
            locked: false,
            ce_unlocked: true,
            flag_secure: false,
            visible_windows: vec![],
            foreground_pkg: vd.foreground_pkg.clone().unwrap(),
            foreground_activity: "Main".into(),
        };
        *owner.test_window_states.lock() = Some([(7, win)].into());
        owner.insert_vd_entry(vd).unwrap();
        (tmp, owner, agent, client)
    }

    async fn ask(state: &DaemonState, permit: &ConnectionPermit) -> Result<Value> {
        state
            .request_help(
                7,
                Reason::ManualInput,
                permit.clone(),
                state.act_commit(permit.stop.clone())?,
            )
            .await
    }

    fn decision(card: &Value, action: Action) -> Decision {
        Decision {
            request: card["request"].as_str().unwrap().into(),
            sha384: card["sha384"].as_str().unwrap().into(),
            help_action: action,
            viewer_check: None,
        }
    }

    pub(crate) fn main_screen(owner: &DaemonState, pkg: &str, locked: bool) {
        let mut windows = owner.test_window_states.lock();
        let windows = windows.as_mut().unwrap();
        let mut main = windows[&7].clone();
        main.display_id = 0;
        main.foreground_pkg = pkg.into();
        main.locked = locked;
        main.visible_windows = vec![crate::gate::VisibleWindow {
            display_id: 0,
            title: String::new(),
            package: pkg.into(),
            is_on_screen: true,
            flag_secure: false,
        }];
        windows.insert(0, main);
    }

    #[tokio::test]
    async fn lifecycle_changes_never_cancel_or_follow_a_competing_write() {
        let (_tmp, owner, agent, client) = phone();
        main_screen(&owner, "org.example.home", false);
        let before = agent.active_vd(7).unwrap();
        let change = before.prepare_change().unwrap();
        let commit = client.commit(&agent).unwrap();
        let mut other = InputIntent::observe(&agent, 7).unwrap();
        let turn = other.commit(&agent).unwrap();
        let destroy = || {
            agent.destroy_authorized(
                change,
                crate::state::VdCloseReason::ExplicitDestroy,
                &commit,
            )
        };
        assert_eq!(destroy().await.unwrap_err().to_string(), "INPUT_BUSY");
        other.check_held(&agent).unwrap();
        drop(turn);

        assert_eq!(destroy().await.unwrap_err().to_string(), "DISPLAY_CHANGED");
        let create = agent
            .create_authorized(
                Some(&before.name),
                None,
                None,
                None,
                Some((&commit, Some(change))),
            )
            .await;
        assert_eq!(create.unwrap_err().to_string(), "DISPLAY_CHANGED");
        let relaunch = agent
            .relaunch_authorized(7, Some(change), Some(&commit))
            .await;
        assert_eq!(relaunch.unwrap_err().to_string(), "DISPLAY_CHANGED");
        assert_eq!(agent.active_vd(7).unwrap().app_epoch, before.app_epoch);
        other.verify(&agent).unwrap();
    }

    #[tokio::test]
    async fn disconnected_owner_hold_survives_history_eviction_but_not_revocation() {
        let (_tmp, owner, agent, client) = phone();
        let old = agent.active_vd(7).unwrap();
        ask(&agent, &client).await.unwrap();
        let pending = owner.approval_list().pop().unwrap();
        owner
            .decide_help(decision(&pending, Action::Take))
            .await
            .unwrap();
        owner
            .destroy_vd_by_id(Some(7), false, crate::state::VdCloseReason::HandedOffToUser)
            .await
            .unwrap();
        let moved = owner.approval_list().pop().unwrap();
        client.stop.cancel();
        owner.retire_stale_phone_help(
            &phone_mcp_core::config::AllowedClients::load(&owner.paths.allowed_clients_path)
                .unwrap(),
        );
        for id in 10..30 {
            let mut other = old.clone();
            other.owner = Some("other".into());
            other.display_id = id;
            owner.record_vd_tombstone(&other, crate::state::VdCloseReason::ExplicitDestroy);
        }
        assert!(agent.insert_vd_entry(old).is_err());
        assert!(owner.phone_holds_app("org.example.calculator"));
        assert_eq!(owner.approval_list(), vec![moved.clone()]);
        assert_eq!(
            owner.vd_tombstones.read().len(),
            super::super::MAX_VD_TOMBSTONES
        );
        owner.retire_stale_phone_help(&Default::default());
        assert!(!owner.phone_holds_app("org.example.calculator"));
        assert!(owner.approval_list().is_empty());
        assert!(
            owner
                .decide_help(decision(&moved, Action::Return))
                .await
                .is_err()
        );
        assert!(agent.last_phone_handoff().is_none());
    }

    #[tokio::test]
    async fn move_before_takeover_cannot_convert_an_unanswered_request_to_a_return() {
        let (_tmp, owner, agent, client) = phone();
        let ticket = ask(&agent, &client).await.unwrap();
        let pending = owner.approval_list().pop().unwrap();
        owner
            .destroy_vd_by_id(Some(7), false, crate::state::VdCloseReason::HandedOffToUser)
            .await
            .unwrap();
        assert!(owner.approval_list().is_empty());
        assert!(
            owner
                .decide_help(decision(&pending, Action::Take))
                .await
                .is_err()
        );
        assert!(agent.last_phone_handoff().is_none());
        assert!(
            agent
                .wait_for_help(7, &client, Duration::ZERO, ticket["request_id"].as_str())
                .await
                .is_err()
        );
    }

    #[tokio::test(start_paused = true)]
    async fn bounded_wait_survives_takeover_and_completes_only_on_handback() {
        let (_tmp, owner, agent, client) = phone();
        let request = ask(&agent, &client).await.unwrap();
        assert_eq!(
            request["handoff"],
            json!({"op":"wait", "display_id":7,"request_id":request["request_id"]})
        );
        let short = Duration::from_millis(10);
        let timed = agent
            .wait_for_help(7, &client, short, None)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(timed["wait_timed_out"], true);
        assert_eq!(timed["status"], "help_requested");
        let wait = agent.wait_for_help(7, &client, Duration::from_secs(30), None);
        tokio::pin!(wait);
        assert!(tokio::time::timeout(short, &mut wait).await.is_err());
        let card = owner.approval_list().pop().unwrap();
        owner
            .decide_help(decision(&card, Action::Take))
            .await
            .unwrap();
        assert!(tokio::time::timeout(short, &mut wait).await.is_err());
        let held = owner.approval_list().pop().unwrap();
        owner
            .decide_help(decision(&held, Action::Return))
            .await
            .unwrap();
        assert!(
            tokio::time::timeout(short, wait)
                .await
                .unwrap()
                .unwrap()
                .is_none()
        );
        assert!(
            agent
                .wait_for_help(7, &client, short, None)
                .await
                .unwrap()
                .is_none()
        );
        let vd = agent.active_vd(7).unwrap();
        assert_eq!(vd.input.help_result, Some("returned"));
        assert!(vd.input.needs_observation);
    }

    #[tokio::test(start_paused = true)]
    async fn wait_does_not_follow_a_replacement_or_release_owner_on_disconnect() {
        let (_tmp, owner, agent, client) = phone();
        let original = ask(&agent, &client).await.unwrap();
        let short = Duration::from_millis(10);
        let wait = agent.wait_for_help(7, &client, Duration::from_secs(10), None);
        tokio::pin!(wait);
        assert!(tokio::time::timeout(short, &mut wait).await.is_err());
        agent
            .cancel_help(7, original["request_id"].as_str().unwrap(), &client)
            .await
            .unwrap();
        ask(&agent, &client).await.unwrap();
        assert_eq!(wait.await.unwrap_err().to_string(), "HELP_EXPIRED");
        let card = owner.approval_list().pop().unwrap();
        owner
            .decide_help(decision(&card, Action::Take))
            .await
            .unwrap();
        let wait = agent.wait_for_help(7, &client, Duration::from_secs(10), None);
        tokio::pin!(wait);
        assert!(tokio::time::timeout(short, &mut wait).await.is_err());
        client.stop.cancel();
        assert_eq!(wait.await.unwrap_err().to_string(), "CLIENT_DISCONNECTED");
        assert!(agent.help_in_progress(7));
    }

    #[tokio::test]
    async fn owner_can_keep_only_the_previous_live_viewer_and_never_grants_input() {
        use crate::vd_internal::check_internal_vd_gate;
        let (_tmp, owner, agent, client) = phone();
        let viewer =
            ConnectionPermit::new(CancellationToken::new(), client.client.as_deref().cloned());
        let other =
            ConnectionPermit::new(CancellationToken::new(), client.client.as_deref().cloned());
        let (sid, _, _) = agent.register_vd_stream(7);
        agent.attach_viewer(7, sid, &viewer);
        agent.attach_viewer(7, sid + 1, &other);
        let requested = ask(&agent, &client).await.unwrap();
        assert!(requested.get("viewer_check").is_none());
        let card = owner.approval_list().pop().unwrap();
        let check = card["operation"]["viewer_check"].as_str().unwrap();
        assert!(check.len() == 6 && check.bytes().all(|b| b.is_ascii_digit()));
        let vd = agent.active_vd(7).unwrap();
        let pending = vd.input.help.as_ref().unwrap();
        assert_eq!(pending.viewer_check(&viewer, &vd), Some(check));
        assert_eq!(pending.viewer_check(&other, &vd), None);
        assert_eq!(pending.viewer_check(&client, &vd), None);
        assert!(
            check_internal_vd_gate(&agent, 7, None, Some(&viewer))
                .await
                .is_err()
        );
        let mut wrong = decision(&card, Action::TakeWithViewer);
        wrong.viewer_check = Some("invalid".into());
        assert!(owner.decide_help(wrong).await.is_err());
        assert!(
            owner
                .decide_help(decision(&card, Action::TakeWithViewer))
                .await
                .is_err()
        );
        let mut take = decision(&card, Action::TakeWithViewer);
        take.viewer_check = Some(check.into());
        owner.decide_help(take).await.unwrap();
        let held = owner.approval_list().pop().unwrap();
        assert_eq!(held["operation"]["view_only"], true);
        assert!(held["operation"]["viewer_check"].is_null());
        let (current, _, _) = agent.register_vd_stream(7);
        check_internal_vd_gate(&agent, 7, Some(current), Some(&viewer))
            .await
            .unwrap();
        assert!(!agent.is_recent_vd_gate_ok(7));
        assert!(InputIntent::observe(&agent, 7).is_err());
        assert!(crate::ui_query::begin_capture(&agent, 7).await.is_err());
        for unauthorized in [None, Some(&client), Some(&other)] {
            assert!(
                check_internal_vd_gate(&agent, 7, Some(current), unauthorized)
                    .await
                    .is_err()
            );
        }
        owner
            .test_window_states
            .lock()
            .as_mut()
            .unwrap()
            .get_mut(&7)
            .unwrap()
            .flag_secure = true;
        assert!(
            check_internal_vd_gate(&agent, 7, Some(current), Some(&viewer))
                .await
                .is_err()
        );
        owner
            .test_window_states
            .lock()
            .as_mut()
            .unwrap()
            .get_mut(&7)
            .unwrap()
            .flag_secure = false;
        viewer.stop.cancel();
        assert!(
            check_internal_vd_gate(&agent, 7, Some(current), Some(&viewer))
                .await
                .is_err()
        );
        assert!(
            check_internal_vd_gate(&agent, 7, Some(current), Some(&other))
                .await
                .is_err()
        );
        assert!(agent.help_in_progress(7));
        owner
            .decide_help(decision(&held, Action::Return))
            .await
            .unwrap();
        assert!(!agent.help_in_progress(7));
        assert!(InputIntent::observe(&agent, 7).is_err());
    }

    #[tokio::test]
    async fn ordinary_takeover_stays_private_and_stale_viewer_decisions_fail() {
        let (_tmp, owner, agent, client) = phone();
        let viewer =
            ConnectionPermit::new(CancellationToken::new(), client.client.as_deref().cloned());
        let (sid, _, _) = agent.register_vd_stream(7);
        agent.attach_viewer(7, sid, &viewer);
        ask(&agent, &client).await.unwrap();
        let card = owner.approval_list().pop().unwrap();
        let mut take = decision(&card, Action::TakeWithViewer);
        take.viewer_check = Some(card["operation"]["viewer_check"].as_str().unwrap().into());
        viewer.stop.cancel();
        assert!(owner.decide_help(take).await.is_err());
        owner
            .decide_help(decision(&card, Action::Take))
            .await
            .unwrap();
        assert_eq!(owner.approval_list()[0]["operation"]["view_only"], false);
        assert!(
            agent
                .active_vd(7)
                .unwrap()
                .input
                .help
                .unwrap()
                .viewer
                .is_none()
        );
    }

    #[tokio::test]
    async fn private_until_owner_explicitly_returns_and_old_intents_stay_invalid() {
        let (_tmp, owner, agent, client) = phone();
        let old = InputIntent::observe(&agent, 7).unwrap();
        let old_viewer = owner.active_vd(7).unwrap();
        let (_, stream, _) = agent.register_vd_stream(7);
        let request = ask(&agent, &client).await.unwrap();
        assert!(stream.is_cancelled());
        assert!(ask(&agent, &client).await.is_err());
        assert_eq!(request["status"], "help_requested");
        let card = owner.approval_list().pop().unwrap();
        assert_ne!(request["request_id"], card["request"]);
        assert_eq!(card["operation"]["kind"], "help");
        assert!(InputIntent::observe(&agent, 7).is_err());
        assert!(
            crate::ui_query::begin_capture(&agent, 7)
                .await
                .err()
                .unwrap()
                .message
                .contains("OWNER_ASSISTANCE")
        );
        assert!(
            agent
                .decide_help(decision(&card, Action::Take))
                .await
                .is_err()
        );
        let mut bad = decision(&card, Action::Take);
        bad.sha384 = "00".repeat(48);
        assert!(owner.decide_help(bad).await.is_err());
        owner
            .decide_help(decision(&card, Action::Take))
            .await
            .unwrap();
        let held = owner.approval_list().pop().unwrap();
        assert_ne!(card["request"], held["request"]);
        assert_eq!(held["operation"]["kind"], "assisting");
        assert!(
            owner
                .decide_help(decision(&card, Action::Return))
                .await
                .is_err()
        );
        assert!(
            agent
                .cancel_help(7, request["request_id"].as_str().unwrap(), &client)
                .await
                .is_err()
        );
        client.stop.cancel();
        tokio::time::sleep(Duration::from_millis(475)).await;
        assert!(agent.help_in_progress(7));
        assert!(owner.help_in_progress(7));
        assert!(owner.relaunch_checked(7, Some(&old_viewer)).await.is_err());
        assert!(
            owner
                .destroy_checked(
                    Some(7),
                    true,
                    crate::state::VdCloseReason::DismissedByUser,
                    Some(&old_viewer)
                )
                .await
                .is_err()
        );
        assert!(!owner.for_identity(Some("other".into())).help_in_progress(7));
        assert!(
            agent
                .create_or_get_vd(Some("test"), None, None, None)
                .await
                .is_err()
        );
        assert!(
            agent
                .destroy_vd_by_id(Some(7), true, crate::state::VdCloseReason::ExplicitDestroy)
                .await
                .is_err()
        );
        owner
            .test_window_states
            .lock()
            .as_mut()
            .unwrap()
            .get_mut(&7)
            .unwrap()
            .foreground_pkg = "org.example.other".into();
        assert!(
            owner
                .decide_help(decision(&held, Action::Return))
                .await
                .is_err()
        );
        owner
            .test_window_states
            .lock()
            .as_mut()
            .unwrap()
            .get_mut(&7)
            .unwrap()
            .foreground_pkg = "org.example.calculator".into();
        owner
            .decide_help(decision(&held, Action::Return))
            .await
            .unwrap();
        assert!(!agent.help_in_progress(7));
        assert!(owner.relaunch_checked(7, Some(&old_viewer)).await.is_err());
        assert!(
            owner
                .destroy_checked(
                    Some(7),
                    true,
                    crate::state::VdCloseReason::DismissedByUser,
                    Some(&old_viewer)
                )
                .await
                .is_err()
        );
        assert!(old.verify(&agent).is_err());
        assert!(owner.approval_list().is_empty());
        assert!(
            owner
                .decide_help(decision(&held, Action::Return))
                .await
                .is_err()
        );
        let current = agent.active_vd(7).unwrap();
        let observed = DisplayInstance::from(&current);
        let mut different = current.clone();
        different.app_epoch += 1;
        let mut recycled = current.clone();
        recycled.created_seq += 1;
        for stale in [&old_viewer, &different, &recycled] {
            assert!(
                agent
                    .observed_screen(7, &DisplayInstance::from(stale))
                    .is_err()
            );
        }
        assert!(
            owner
                .for_identity(Some("other".into()))
                .observed_screen(7, &observed)
                .is_err()
        );
        assert!(InputIntent::observe(&agent, 7).is_err());
        agent.observed_screen(7, &observed).unwrap();
        let fresh = InputIntent::observe(&agent, 7).unwrap();
        assert!(fresh.coordinates(None).is_err());
        fresh
            .coordinates(agent.active_vd(7).unwrap().input.layout_id.as_deref())
            .unwrap();
    }

    #[tokio::test]
    async fn pending_request_is_scoped_and_expires_on_disconnect_or_reflow() {
        let (_tmp, owner, agent, client) = phone();
        let other =
            ConnectionPermit::new(CancellationToken::new(), client.client.as_deref().cloned());
        let req = ask(&agent, &client).await.unwrap();
        let id = req["request_id"].as_str().unwrap();
        assert!(agent.cancel_help(7, id, &other).await.is_err());
        assert!(agent.cancel_help(7, "wrong", &client).await.is_err());
        let initial = owner.approval_list().pop().unwrap();
        agent.cancel_help(7, id, &client).await.unwrap();
        assert!(owner.approval_list().is_empty());
        ask(&agent, &client).await.unwrap();
        assert!(
            owner
                .decide_help(decision(&initial, Action::Take))
                .await
                .is_err()
        );
        let live = owner.approval_list().pop().unwrap();
        owner
            .decide_help(decision(&live, Action::Decline))
            .await
            .unwrap();
        assert_eq!(
            agent.active_vd(7).unwrap().input.help_result,
            Some("declined")
        );
        ask(&agent, &client).await.unwrap();
        let live = owner.approval_list().pop().unwrap();
        owner.update_vd_dimensions(7, 800, 980, 280);
        assert!(
            owner
                .decide_help(decision(&live, Action::Take))
                .await
                .is_err()
        );
        tokio::time::sleep(Duration::from_millis(500)).await;
        assert!(!agent.help_in_progress(7));
        ask(&agent, &client).await.unwrap();
        client.stop.cancel();
        tokio::time::sleep(Duration::from_millis(500)).await;
        assert!(owner.approval_list().is_empty());
        assert!(!agent.help_in_progress(7));
    }

    #[tokio::test(start_paused = true)]
    async fn deadline_and_pause_retire_unanswered_cards_but_never_hand_back() {
        let (_tmp, owner, agent, client) = phone();
        ask(&agent, &client).await.unwrap();
        let expired = owner.approval_list().pop().unwrap();
        tokio::time::advance(WAIT).await;
        assert!(owner.approval_list().is_empty());
        assert!(
            owner
                .decide_help(decision(&expired, Action::Take))
                .await
                .is_err()
        );
        tokio::time::sleep(Duration::from_secs(1)).await;
        assert_eq!(
            agent.active_vd(7).unwrap().input.help_result,
            Some("expired")
        );
        ask(&agent, &client).await.unwrap();
        let revoked = owner.approval_list().pop().unwrap();
        let initial = owner.kill_switch();
        owner.set_kill_switch(phone_mcp_core::types::KillSwitch {
            act_paused: true,
            ..initial
        });
        owner.set_kill_switch(initial);
        assert!(
            owner
                .decide_help(decision(&revoked, Action::Take))
                .await
                .is_err()
        );
        tokio::task::yield_now().await;
        assert!(!agent.help_in_progress(7));
        ask(&agent, &client).await.unwrap();
        let card = owner.approval_list().pop().unwrap();
        owner
            .decide_help(decision(&card, Action::Take))
            .await
            .unwrap();
        let active = owner.approval_list().pop().unwrap();
        tokio::time::advance(WAIT * 2).await;
        let vd = owner.active_vd(7).unwrap();
        let info = agent.entry_to_vd_info(&vd, Some("org.example.other".into()));
        assert!(info.human_locked && info.foreground_pkg.is_none() && info.icon_sha256.is_none());
        assert!(owner.human_turn(&vd).await.is_ok());
        owner
            .test_window_states
            .lock()
            .as_mut()
            .unwrap()
            .get_mut(&7)
            .unwrap()
            .flag_secure = true;
        assert!(
            owner
                .decide_help(decision(&active, Action::Return))
                .await
                .is_err()
        );
        assert!(agent.help_in_progress(7));
        assert_eq!(owner.approval_list().len(), 1);
    }
}
