//! The daemon serializes Bubble geometry and task insets with gesture
//! dispatch, display replacement and destruction.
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
            !self.is_identity_scoped()
        } else {
            displays.get(&snapshot.display_id).is_some_and(|vd| {
                self.can_see(&vd.owner)
                    && vd.input.help.is_none()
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

    fn check_bubble(&self, expected: &ManagedVdEntry, clearing: bool) -> Result<()> {
        let policy = self.kill_switch();
        ensure!(
            clearing || (!policy.act_paused && policy.vd_bubble_enabled),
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

    pub(crate) async fn resize_bubble(&self, request: VdResizePayload) -> Result<()> {
        self.reflow_bubble(request, false).await
    }

    // The helper resolves the actual visible task again on its command FIFO.
    // Neither a callback nor a launch argument can nominate a task or a size.
    pub(crate) async fn sync_task_top(&self, id: u32) -> Result<()> {
        ensure!(id > 0, "INVALID_DISPLAY_ID");
        let lifecycle = self.vd_lifecycle.lock().await;
        let expected = self.active_vd(id).context("INVALID_DISPLAY_ID")?;
        let layout = expected.input.layout.write().await;
        // An old hint can be a no-op. Let an in-flight gesture finish.
        let turn = expected.input.turn.lock().await;
        let changed = self
            .android
            .vd_sync_top(id, || {
                ensure!(
                    self.active_vd(id).is_some_and(|vd| Arc::ptr_eq(
                        &vd.input.turn,
                        &expected.input.turn
                    ) && vd.input.layout_id
                        == expected.input.layout_id),
                    "DISPLAY_CHANGED"
                );
                Ok(())
            })
            .await?;
        if changed {
            self.commit_layout(&expected, None)?;
            drop(turn);
            drop(layout);
            drop(lifecycle);
            self.notify_vd_state_changed().await;
            let _ = self.write_health_file().await;
        }
        Ok(())
    }

    fn commit_layout(&self, expected: &ManagedVdEntry, size: Option<(u32, u32)>) -> Result<()> {
        let id = expected.display_id;
        let mut displays = self.vds.write();
        let current = displays
            .get_mut(&id)
            .filter(|vd| Arc::ptr_eq(&vd.input.turn, &expected.input.turn))
            .context("DISPLAY_CHANGED")?;
        if let Some((width, height)) = size {
            current.update_layout(width, height, expected.dpi);
        } else {
            current.invalidate_layout();
        }
        self.snapshots.clear_display(id);
        self.clear_vd_gate_cache(Some(id));
        Ok(())
    }

    pub(super) async fn reflow_bubble(
        &self,
        mut request: VdResizePayload,
        detached_only: bool,
    ) -> Result<()> {
        let id = request.display_id;
        ensure!(
            !self.is_identity_scoped() && id > 0 && request.attach_token > 0,
            "INVALID_DISPLAY_ID"
        );
        let lifecycle = self.vd_lifecycle.lock().await;
        let expected = self.active_vd(id).context("INVALID_DISPLAY_ID")?;
        self.check_bubble(&expected, request.ime_bottom == Some(0))?;
        if let Some(bottom) = request.ime_bottom {
            // Detach can race a resize. Only the helper can identify the
            // original attachment and remove the source it actually owns.
            ensure!(
                bottom == 0
                    || (!expected.app_exited
                        && expected.foreground_pkg.is_some()
                        && (expected.width, expected.height) == (request.width, request.height)
                        && bottom <= expected.height.saturating_sub(240)),
                "INVALID_VIEWPORT"
            );
        } else {
            (request.width, request.height) = fit_viewport(request.width, request.height)?;
            if (expected.width, expected.height) == (request.width, request.height) {
                return Ok(());
            }
        }
        // Interrupt only this display. A gesture's actor holds its turn until
        // Android has acknowledged CANCEL, even when its MCP session is gone.
        let layout = expected.input.layout.write().await;
        let turn = self.human_turn(&expected).await?;
        self.clear_vd_gate_cache(Some(id));
        if !self
            .apply_viewport(&expected, request, detached_only)
            .await?
        {
            return Ok(());
        }
        let size = request
            .ime_bottom
            .is_none()
            .then_some((request.width, request.height));
        self.commit_layout(&expected, size)?;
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
        detached_only: bool,
    ) -> Result<bool> {
        #[cfg(test)]
        if let Some(log) = self.test_vd_input_log.lock().as_mut() {
            let kind = if request.ime_bottom.is_some() {
                "Inset"
            } else {
                "Resize"
            };
            log.push((request.display_id, kind.into()));
            return Ok(true);
        }
        self.android
            .vd_resize(
                request,
                expected.foreground_pkg.as_deref(),
                detached_only,
                || self.check_bubble(expected, request.ime_bottom == Some(0)),
            )
            .await
    }
}

#[cfg(test)]
mod tests {
    use super::fit_viewport;

    #[tokio::test]
    async fn top_inset_changes_retire_layout_only_on_the_original_display() {
        assert_eq!(crate::android::TOP_INSET_PACKAGES, &["com.tencent.mm"]);
        let (_dir, state, display) = crate::actuation::tests::test_display();
        state.insert_vd_entry(display).unwrap();
        let before = state.active_vd(7).unwrap();
        let original = crate::screen_tree::make_snapshot(
            "before-top".into(),
            0,
            7,
            "example.clock".into(),
            600,
            960,
            vec![],
        );
        state.publish_snapshot(original.clone()).unwrap();
        state.record_vd_gate_ok(7);
        state.commit_layout(&before, None).unwrap();
        let installed = state.active_vd(7).unwrap();
        assert!(!state.is_recent_vd_gate_ok(7));
        assert!(state.snapshots.get("before-top").is_none());
        assert!(state.publish_snapshot(original).is_err());
        assert_ne!(before.input.layout_id, installed.input.layout_id);
        state.commit_layout(&installed, None).unwrap();
        let removed = state.active_vd(7).unwrap();
        assert_ne!(installed.input.layout_id, removed.input.layout_id);
        assert_eq!(
            (removed.width, removed.height, removed.dpi),
            (600, 960, 280)
        );
        let mut replaced = removed.clone();
        replaced.input = Default::default();
        assert!(state.commit_layout(&replaced, None).is_err());
        assert_eq!(
            removed.input.layout_id,
            state.active_vd(7).unwrap().input.layout_id
        );
        assert!(state.sync_task_top(0).await.is_err());
    }

    #[tokio::test]
    async fn keyboard_reflows_retire_coordinates_without_resizing_the_display() {
        let (_dir, state, display) = crate::actuation::tests::test_display();
        state.insert_vd_entry(display).unwrap();
        *state.test_vd_input_log.lock() = Some(Vec::new());
        let mut request = super::VdResizePayload {
            display_id: 7,
            width: 600,
            height: 960,
            attach_token: 8,
            ime_bottom: Some(721),
        };
        assert!(state.resize_bubble(request).await.is_err());
        request.ime_bottom = Some(400);
        request.height = 962;
        assert!(state.resize_bubble(request).await.is_err());
        request.height = 960;
        request.attach_token = 0;
        assert!(state.resize_bubble(request).await.is_err());
        request.attach_token = 8;
        let original = crate::screen_tree::make_snapshot(
            "before-ime".into(),
            0,
            7,
            "example.clock".into(),
            600,
            960,
            vec![],
        );
        state.publish_snapshot(original.clone()).unwrap();
        state.record_vd_gate_ok(7);
        state.resize_bubble(request).await.unwrap();
        assert!(!state.is_recent_vd_gate_ok(7));
        assert!(state.snapshots.get("before-ime").is_none());
        let inset = state.active_vd(7).unwrap();
        assert!(inset.input.layout_id.is_some());
        let mut pending = original.clone();
        pending.layout_id = inset.input.layout_id.clone();
        state
            .handle_shell_event(crate::android::ShellHelperEvent::VdInsetDetached {
                display_id: 7,
                attach_token: 8,
            })
            .await;
        let restored = state.active_vd(7).unwrap();
        assert_ne!(inset.input.layout_id, restored.input.layout_id);
        assert!(state.publish_snapshot(original).is_err());
        assert!(state.publish_snapshot(pending).is_err());
        for vd in [inset, restored] {
            assert_eq!((vd.width, vd.height, vd.dpi), (600, 960, 280));
        }
        assert_eq!(state.test_vd_input_log.lock().as_ref().unwrap().len(), 2);
    }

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
