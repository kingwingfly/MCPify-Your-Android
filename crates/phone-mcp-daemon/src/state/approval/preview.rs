//! The Manager supplies a pending request and its Act pin, never an app,
//! a display number or a point. Frames never enter the approval inventory.
use super::*;
use crate::{
    actuation::{InputIntent, preflight_act_on_display},
    gate::DeviceWindowState,
    image_som::{OutputImageFormat, process_screenshot},
    ui_action::verify_tap_window,
};
use serde_json::{Value, json};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Selection {
    request: String,
    sha384: String,
}

pub(super) struct Tap {
    intent: InputIntent,
    window: DeviceWindowState,
    point: [u32; 2],
    unidentified: bool,
    outbound: bool,
    sensitive: bool,
}

impl ConnectionPermit {
    pub(crate) fn describe_tap(
        &mut self,
        intent: &InputIntent,
        window: &DeviceWindowState,
        point: [u32; 2],
        target: Target<'_>,
        sensitive: bool,
    ) {
        self.tap = Some(Arc::new(Tap {
            intent: intent.clone(),
            window: window.clone(),
            point,
            unidentified: matches!(target, Target::UnidentifiedTap(..)),
            outbound: matches!(target, Target::App(_, _, true)),
            sensitive,
        }));
    }
}

impl Tap {
    pub(super) fn subscribe(
        &self,
        state: &DaemonState,
    ) -> Result<tokio::sync::watch::Receiver<()>> {
        let id = self.window.display_id;
        let expected = self.intent.target().context("INVALID_DISPLAY_ID")?;
        let rx = state
            .input_view(id, |vd| {
                (VdTarget::from(vd) == *expected).then(|| vd.input.tap_scope.subscribe())
            })?
            .flatten()
            .context("DISPLAY_CHANGED")?;
        self.intent.verify(state)?;
        Ok(rx)
    }

    pub(super) fn details(&self, client: &AllowedClientEntry, op: &Operation) -> Value {
        let pkg = &self.window.foreground_pkg;
        let rules = client.policy.rules(true, pkg);
        let gesture = matches!(
            op,
            Operation::DoubleTap { .. }
                | Operation::Tap {
                    long_press_ms: Some(_),
                    ..
                }
        );
        let reason = if self.outbound {
            "outbound"
        } else if gesture {
            "gesture"
        } else if self.unidentified {
            "unidentified"
        } else if self.sensitive {
            "sensitive"
        } else {
            "policy"
        };
        let mut details = json!({
            "reason":reason, "display_id":self.window.display_id, "package":pkg,
            "x":self.point[0], "y":self.point[1], "tap":rules.tap,
        });
        if self.unidentified {
            details["unidentified_tap"] = json!(rules.unidentified_tap.unwrap_or(Rule::Once));
        }
        if self.outbound {
            details["submit"] = json!(rules.submit);
        }
        details
    }

    async fn check_target(&self, state: &DaemonState) -> Result<()> {
        let id = self.window.display_id;
        ensure!(id > 0 && state.is_identity_scoped(), "PREVIEW_UNAVAILABLE");
        self.intent.verify(state)?;
        let now = preflight_act_on_display(state, id, Some(&self.window.foreground_pkg)).await?;
        ensure!(
            !now.locked && verify_tap_window(&self.window, &now).is_ok(),
            "PREVIEW_CHANGED"
        );
        self.intent.verify(state)
    }

    async fn frame(&self, state: &DaemonState, encode: bool) -> Result<([u8; 48], Value)> {
        let (width, height) = self
            .intent
            .target()
            .context("DISPLAY_CHANGED")?
            .dimensions();
        let [x, y] = self.point;
        ensure!(x < width && y < height, "PREVIEW_UNAVAILABLE");
        self.check_target(state).await?;
        // Only the private-display helper checks the hardware buffer for secure layers.
        let png = state.android.vd_grab_png(self.window.display_id).await?;
        let result = tokio::task::spawn_blocking(move || -> Result<_> {
            let digest = sha384(&png);
            if !encode {
                return Ok((digest, Value::Null));
            }
            let image = process_screenshot(&png, 540, OutputImageFormat::Jpeg, 80, None)?;
            ensure!(
                (image.orig_w, image.orig_h) == (width, height)
                    && image.encoded_bytes <= 384 * 1024,
                "PREVIEW_UNAVAILABLE"
            );
            Ok((
                digest,
                json!({"width":width,"height":height,"x":x,"y":y,"jpeg":image.base64_data}),
            ))
        })
        .await??;
        self.check_target(state).await?;
        Ok(result)
    }
}

impl Pending {
    pub(super) fn matches_preview(&mut self, digest: [u8; 48]) -> bool {
        *self.previewed.get_or_insert(digest) == digest
    }

    fn live_tap(&self, pin: &str) -> Result<&Arc<Tap>> {
        ensure!(self.client.sha384 == pin, "APPROVAL_MISMATCH");
        ensure!(
            self.expires > Instant::now() && !self.response.is_closed(),
            "APPROVAL_EXPIRED"
        );
        self.tap.as_ref().context("PREVIEW_UNAVAILABLE")
    }
}

impl DaemonState {
    pub(crate) async fn preview_tap(&self, payload: Value) -> Result<Value> {
        ensure!(
            self.has_manager() && !self.is_identity_scoped(),
            "IPC_CMD_FORBIDDEN"
        );
        let selection: Selection = serde_json::from_value(payload)?;
        self.capture_pending(&selection.request, &selection.sha384, true)
            .await
            .map(|(_, frame)| frame)
    }

    async fn capture_pending(
        &self,
        request: &str,
        pin: &str,
        encode: bool,
    ) -> Result<([u8; 48], Value)> {
        let (client, tap, until, temporary_apps) = {
            let pending = self.approvals.pending.lock();
            let p = pending.get(request).context("APPROVAL_EXPIRED")?;
            (
                p.client.clone(),
                p.live_tap(pin)?.clone(),
                p.expires,
                p.temporary_apps.clone(),
            )
        };
        current(&self.paths, &client)?;
        ensure!(!crate::gate::probe_keyguard_locked().await, "PHONE_LOCKED");
        let mut state = self.for_identity(Some(client.scope().to_owned()));
        state.temporary_apps = temporary_apps;
        // Never hold a queue, dispatch, or PKI lock during Android calls.
        let result = tokio::time::timeout_at(
            until.min(Instant::now() + Duration::from_secs(4)),
            tap.frame(&state, encode),
        )
        .await;
        ensure!(!crate::gate::probe_keyguard_locked().await, "PHONE_LOCKED");
        let dir = fs::File::open(&self.paths.pki_dir)?;
        let _guard =
            crate::authority::PkiLock::acquire(&dir).map_err(|_| anyhow::anyhow!("PKI_BUSY"))?;
        current(&self.paths, &client)?;
        let mut queue = self.approvals.pending.lock();
        let p = queue.get_mut(request).context("APPROVAL_EXPIRED")?;
        ensure!(Arc::ptr_eq(p.live_tap(pin)?, &tap), "APPROVAL_MISMATCH");
        let Ok(Ok((digest, frame))) = result else {
            queue.remove(request);
            anyhow::bail!("PREVIEW_UNAVAILABLE");
        };
        // Once viewed, the first frame is the only acceptable baseline, even
        // across Activity recreation. Never replace it with an unseen frame.
        if tap.intent.verify(&state).is_err() || !p.matches_preview(digest) {
            queue.remove(request);
            anyhow::bail!("PREVIEW_CHANGED");
        }
        Ok((digest, frame))
    }

    pub(super) async fn recheck_preview(&self, answer: &Decision) -> Result<Option<[u8; 48]>> {
        if !answer.allow {
            return Ok(None);
        }
        let seen = {
            let queue = self.approvals.pending.lock();
            let p = queue.get(&answer.request).context("APPROVAL_EXPIRED")?;
            ensure!(p.client.sha384 == answer.sha384, "APPROVAL_MISMATCH");
            p.previewed.is_some()
        };
        if !seen {
            return Ok(None);
        }
        self.capture_pending(&answer.request, &answer.sha384, false)
            .await
            .map(|(digest, _)| Some(digest))
    }
}
