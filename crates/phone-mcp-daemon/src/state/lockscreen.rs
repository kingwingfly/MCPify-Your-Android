//! Reconfigure only live, safe displays during a phone-initiated policy change.
//! The old display IDs, input permissions and screenshots are never reused.
use super::{DaemonState, ManagedVdEntry, now_epoch_ms};
use crate::{actuation, gate};
use anyhow::{Result, ensure};
use phone_mcp_core::{config::AllowedClients, types::ClientRole};
use std::time::Duration;
use tokio_util::sync::CancellationToken;

fn eligible(entry: &ManagedVdEntry, now: i64) -> bool {
    entry.display_id > 0
        && entry.input.help.is_none()
        && !entry.app_exited
        && !entry.human_locked
        && now >= entry.human_yield_until_ms
        && entry
            .foreground_pkg
            .as_deref()
            .is_some_and(|pkg| actuation::validate_launch_target(false, pkg, None).is_ok())
}

impl DaemonState {
    fn owner_authorized(&self) -> bool {
        AllowedClients::load(&self.paths.allowed_clients_path).is_ok_and(|clients| {
            clients.clients.iter().any(|client| {
                client.role == ClientRole::Act
                    && client.is_current()
                    && Some(client.scope()) == self.identity_scope.as_deref()
            })
        })
    }

    /// The pool has been detached under the lifecycle lock. The worker's old
    /// surfaces are still available for this last check, but no client can use them.
    pub(super) async fn can_restore_display(&self, entry: &ManagedVdEntry) -> bool {
        if !eligible(entry, now_epoch_ms()) || entry.worker_gen != self.android.worker_generation()
        {
            return false;
        }
        let id = entry.display_id;
        let Ok(Ok(live)) = tokio::time::timeout(
            Duration::from_millis(500),
            gate::check_display_context(id, Some(id), false),
        )
        .await
        else {
            return false;
        };
        entry.foreground_pkg.as_deref() == Some(live.foreground_pkg.as_str())
            && live
                .visible_windows
                .iter()
                .any(|w| w.display_id == id && w.is_on_screen && w.package == live.foreground_pkg)
    }

    /// Caller holds launch_lock then vd_lifecycle. Revalidate the owner against
    /// the phone's current pins even when the original MCP client disconnected.
    pub(super) async fn restore_display(
        &self,
        entry: &ManagedVdEntry,
        permit: &CancellationToken,
        commit: Option<&super::ActCommit>,
    ) -> Result<u32> {
        let scoped = self.for_identity(entry.owner.clone());
        let valid = || {
            commit.is_none_or(|c| c.check_lifecycle(&scoped).is_ok())
                && !permit.is_cancelled()
                && entry.worker_gen == scoped.android.worker_generation()
                && scoped.owner_authorized()
        };
        ensure!(valid(), "display owner or policy changed");
        let pkg = entry.foreground_pkg.as_deref().unwrap_or_default();
        scoped.check_app(pkg)?;
        actuation::validate_launch_target(scoped.kill_switch().act_paused, pkg, None)?;
        scoped.check_tracked_vd_app_conflict(pkg, None)?;
        let worker_name = scoped.worker_vd_name(&entry.name)?;
        let allow = scoped.kill_switch().allow_lockscreen_vd;
        let response = scoped
            .android
            .vd_create(&worker_name, entry.width, entry.height, entry.dpi, allow)
            .await?;
        let id = response.display_id.unwrap_or_default();
        ensure!(
            response.created && id > 0,
            "expected a fresh virtual display"
        );
        let launch: Result<()> = async {
            ensure!(id != entry.display_id, "old display ID reused");
            let others = scoped.all_vd_ids_for_conflict_check();
            gate::probe_and_check_launch_conflicts(pkg, id, &others).await?;
            let (ce, locked) =
                tokio::join!(gate::probe_ce_unlocked(), gate::probe_keyguard_locked());
            ensure!(ce && !locked && valid(), "display access changed");
            scoped.android.launch_app(pkg, None, id).await?;
            ensure!(valid(), "display owner or policy changed during launch");
            scoped.insert_vd_entry(ManagedVdEntry {
                display_id: id,
                allow_lockscreen_vd: response.allow_lockscreen,
                app_epoch: entry.app_epoch.wrapping_add(1),
                created_seq: 0,
                input: super::InputState {
                    needs_observation: entry.input.needs_observation,
                    after_handback: entry.input.help_result == Some("returned"),
                    ..Default::default()
                },
                last_used_ms: now_epoch_ms(),
                ..entry.clone()
            })
        }
        .await;
        if launch.is_err() {
            let _ = scoped.android.vd_destroy_one(id, true).await;
        }
        launch.map(|()| id)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::state::VdCloseReason;
    use phone_mcp_core::{
        config::{DaemonConfig, ModePaths},
        types::RuntimeMode,
    };
    use zeroize::Zeroizing;

    fn phone() -> (tempfile::TempDir, DaemonState) {
        let dir = tempfile::tempdir().unwrap();
        let paths = ModePaths::for_mode(RuntimeMode::Shell, Some(dir.path()));
        paths.ensure_dirs().unwrap();
        let config = DaemonConfig {
            vdhost_package: String::new(),
            ..Default::default()
        };
        let phone = DaemonState::new(
            RuntimeMode::Shell,
            paths,
            config,
            Zeroizing::new([0x45; 32]),
            vec![],
        )
        .unwrap();
        let mut clients = AllowedClients::default();
        clients.add_pair(
            "alpha",
            &"ba".repeat(48),
            &"ab".repeat(48),
            Default::default(),
            None,
            None,
        );
        clients.save(&phone.paths.allowed_clients_path).unwrap();
        (dir, phone)
    }

    #[test]
    fn restore_excludes_closed_sensitive_and_human_controlled_apps() {
        let mut entry = ManagedVdEntry {
            display_id: 5,
            owner: Some("alpha".into()),
            name: "default".into(),
            width: 720,
            height: 1280,
            dpi: 300,
            allow_lockscreen_vd: true,
            foreground_pkg: Some("com.android.calculator2".into()),
            app_label: None,
            icon_sha256: None,
            icon_png_b64: None,
            input: Default::default(),
            human_yield_until_ms: 0,
            human_locked: false,
            app_exited: false,
            app_epoch: 1,
            last_used_ms: 0,
            worker_gen: 1,
            created_seq: 1,
        };
        assert!(eligible(&entry, 10));
        entry.app_exited = true;
        assert!(!eligible(&entry, 10));
        entry.app_exited = false;
        entry.human_locked = true;
        assert!(!eligible(&entry, 10));
        entry.human_locked = false;
        entry.human_yield_until_ms = 20;
        assert!(!eligible(&entry, 10));
        entry.foreground_pkg = Some("io.local.vdhost".into());
        assert!(!eligible(&entry, 30));
        entry.foreground_pkg = None;
        assert!(!eligible(&entry, 30));
    }

    #[tokio::test]
    async fn restore_checks_current_act_pin_and_cancels_on_pause() {
        let (_dir, state) = phone();
        let alpha = state.for_identity(Some("ab".repeat(48)));
        assert!(alpha.owner_authorized());
        assert!(!state.owner_authorized());
        assert!(!state.for_identity(Some("cd".repeat(48))).owner_authorized());
        AllowedClients::default()
            .save(&state.paths.allowed_clients_path)
            .unwrap();
        assert!(!alpha.owner_authorized());
        let permit = alpha.act_permit().unwrap();
        state.set_kill_switch(phone_mcp_core::types::KillSwitch {
            act_paused: true,
            ..Default::default()
        });
        assert!(permit.is_cancelled());
        state.store.shutdown();
    }

    #[tokio::test]
    #[ignore = "requires unlocked Android, standalone sibling DEX and Calculator; replaces temporary displays"]
    async fn android_rebuilds_calculator_on_both_policy_changes() {
        let (_dir, state) = phone();
        let agent = state.for_identity(Some("ab".repeat(48)));
        let cancel = CancellationToken::new();
        state.spawn_shell_event_consumer(cancel.clone());
        let result: Result<()> = async {
            let pkg = "com.android.calculator2";
            ensure!(gate::probe_ce_unlocked().await && !gate::probe_keyguard_locked().await);
            gate::probe_and_check_launch_conflicts(pkg, 0, &[]).await?;
            let (vd, _, _) = agent
                .create_or_get_vd(Some("test"), Some(720), Some(1280), Some(300))
                .await?;
            let mut id = vd.display_id.unwrap();
            agent.android.launch_app(pkg, None, id).await?;
            ensure!(
                agent
                    .wait_for_vd_app_ready(id, pkg, Duration::from_secs(3))
                    .await
            );
            for allow in [true, false, true] {
                tokio::time::sleep(Duration::from_millis(450)).await;
                let permit = agent.act_permit()?;
                state.set_kill_switch(phone_mcp_core::types::KillSwitch {
                    allow_lockscreen_vd: allow,
                    ..Default::default()
                });
                ensure!(permit.is_cancelled());
                state
                    .destroy_all_vds(true, VdCloseReason::LockscreenPolicyChanged)
                    .await?;
                ensure!(!agent.is_active_vd(id));
                ensure!(
                    agent
                        .format_inactive_vd_error(id)
                        .contains("VD_POLICY_CHANGED")
                );
                let list = agent.active_vds();
                ensure!(list.len() == 1, "no replacement after allow={allow}");
                let vd = &list[0];
                id = vd.display_id;
                ensure!(vd.name == "test" && (vd.width, vd.height, vd.dpi) == (720, 1280, 300));
                ensure!(vd.allow_lockscreen_vd == allow);
                ensure!(
                    !state
                        .for_identity(Some("cd".repeat(48)))
                        .can_access_display(id)
                );
            }
            tokio::time::sleep(Duration::from_millis(450)).await;
            ensure!(
                gate::check_display_context(id, Some(id), true)
                    .await?
                    .foreground_pkg
                    == pkg
            );
            Ok(())
        }
        .await;
        let _ = state
            .destroy_all_vds(true, VdCloseReason::ExplicitDestroy)
            .await;
        cancel.cancel();
        state.android.shutdown().await;
        state.store.shutdown();
        result.unwrap();
    }
}
