//! The Bubble supplies its viewport. The daemon owns geometry changes, in the
//! same order as gesture dispatch, display replacement and destruction.
use super::{DaemonState, ManagedVdEntry};
use crate::screen_tree::CachedSnapshot;
use anyhow::{Context, Result, ensure};
use phone_mcp_core::ipc::VdResizePayload;
use std::sync::Arc;

// Keep the aspect ratio on tablets and in landscape. The video encoder needs
// even dimensions. Ignore transient tiny windows during expansion/collapse.
fn fit_viewport(w: u32, h: u32) -> Result<(u32, u32)> {
    ensure!(
        (240..=16384).contains(&w) && (240..=16384).contains(&h),
        "INVALID_VIEWPORT"
    );
    let scale = (2160.0 / f64::from(w)).min(4096.0 / f64::from(h)).min(1.0);
    let even = |n| (f64::from(n) * scale).round() as u32 & !1;
    let (width, height) = (even(w), even(h));
    ensure!(width >= 240 && height >= 240, "INVALID_VIEWPORT");
    Ok((width, height))
}

impl DaemonState {
    // A gate probe must not observe a half-reconfigured window and incorrectly
    // stop the desktop stream. Readers share this lock only for a single probe,
    // never while awaiting approval or waiting for a predicate to become true.
    pub(crate) async fn read_layout(
        &self,
        id: u32,
    ) -> Option<tokio::sync::OwnedRwLockReadGuard<()>> {
        let layout = self
            .vds
            .read()
            .get(&id)
            .filter(|vd| self.can_see(&vd.owner))
            .map(|vd| vd.input.layout.clone())?;
        Some(layout.read_owned().await)
    }

    // Linearize cache publication with layout changes. A completed tree may
    // still be in the reader task when the resize clears older snapshots.
    pub(crate) fn publish_snapshot(&self, snapshot: CachedSnapshot) -> Result<(), rmcp::ErrorData> {
        let displays = self.vds.read();
        let valid = if snapshot.display_id == 0 {
            !self.is_agent()
        } else {
            displays.get(&snapshot.display_id).is_some_and(|vd| {
                self.can_see(&vd.owner)
                    && vd.worker_gen == self.android.worker_generation()
                    && vd.input.layout_id == snapshot.layout_id
                    && (vd.width, vd.height) == (snapshot.display_w, snapshot.display_h)
            })
        };
        if !valid {
            return Err(rmcp::ErrorData::invalid_request("DISPLAY_CHANGED", None));
        }
        self.snapshots.insert(snapshot);
        Ok(())
    }

    fn check_bubble(&self, expected: &ManagedVdEntry) -> Result<()> {
        let policy = self.kill_switch();
        ensure!(
            !policy.act_paused && policy.vd_bubble_enabled,
            "BUBBLE_DISABLED"
        );
        ensure!(
            self.active_vd(expected.display_id)
                .is_some_and(|vd| Arc::ptr_eq(&vd.input.turn, &expected.input.turn)
                    && vd.input.layout_id == expected.input.layout_id
                    && vd.app_epoch == expected.app_epoch),
            "DISPLAY_CHANGED"
        );
        Ok(())
    }

    pub(crate) async fn resize_bubble(&self, mut request: VdResizePayload) -> Result<()> {
        let id = request.display_id;
        ensure!(
            !self.is_agent() && id > 0 && request.attach_token > 0,
            "INVALID_DISPLAY_ID"
        );
        (request.width, request.height) = fit_viewport(request.width, request.height)?;
        let expected = self.active_vd(id).context("INVALID_DISPLAY_ID")?;
        let lifecycle = self.vd_lifecycle.lock().await;
        self.check_bubble(&expected)?;
        if (expected.width, expected.height) == (request.width, request.height) {
            return Ok(());
        }
        // Interrupt only this display. A gesture's actor holds its turn until
        // Android has acknowledged CANCEL, even when its MCP session is gone.
        let layout = expected.input.layout.write().await;
        let turn = self.human_turn(&expected).await?;
        self.clear_vd_gate_cache(Some(id));
        self.apply_viewport(&expected, request).await?;
        {
            let mut displays = self.vds.write();
            let current = displays
                .get_mut(&id)
                .filter(|vd| Arc::ptr_eq(&vd.input.turn, &expected.input.turn))
                .context("DISPLAY_CHANGED")?;
            current.update_layout(request.width, request.height, expected.dpi);
            self.snapshots.clear_display(id);
            self.clear_vd_gate_cache(Some(id));
        }
        drop(turn);
        drop(layout);
        drop(lifecycle);
        self.notify_vd_state_changed().await;
        let _ = self.write_health_file().await;
        Ok(())
    }

    async fn apply_viewport(
        &self,
        expected: &ManagedVdEntry,
        request: VdResizePayload,
    ) -> Result<()> {
        #[cfg(test)]
        if let Some(log) = self.test_vd_input_log.lock().as_mut() {
            log.push((request.display_id, "Resize".into()));
            return Ok(());
        }
        self.android
            .vd_resize(request, || self.check_bubble(expected))
            .await
    }
}

#[cfg(test)]
mod tests {
    use super::fit_viewport;

    #[tokio::test]
    async fn returning_to_original_size_cannot_resurrect_an_unpublished_tree() {
        let (_dir, state, display) = crate::actuation::tests::test_display();
        let snapshot = crate::screen_tree::make_snapshot(
            "retired".into(),
            0,
            display.display_id,
            "example.clock".into(),
            display.width,
            display.height,
            vec![],
        );
        state.insert_vd_entry(display).unwrap();
        state.publish_snapshot(snapshot.clone()).unwrap();
        assert!(state.update_vd_dimensions(7, 960, 600, 280));
        assert!(state.update_vd_dimensions(7, 600, 960, 280));
        assert!(state.publish_snapshot(snapshot).is_err());
        assert!(state.snapshots.get("retired").is_none());
    }

    #[test]
    fn viewport_preserves_ratio_and_skips_animation_sizes() {
        assert_eq!(fit_viewport(992, 1748).unwrap(), (992, 1748));
        assert_eq!(fit_viewport(1749, 993).unwrap(), (1748, 992));
        assert_eq!(fit_viewport(2880, 1440).unwrap(), (2160, 1080));
        assert!(fit_viewport(120, 420).is_err());
        assert!(fit_viewport(4096, 240).is_err());
    }
}
