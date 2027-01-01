//! Bounded, owner-only phone decisions. Never enter the notification DB or MCP search.
use super::StorageActor;
use anyhow::{Result, ensure};
use phone_mcp_core::pqc::{
    aes256_gcm_open, aes256_gcm_seal, hkdf_sha384_aes256_key, random_bytes, write_secret_file,
};
use serde::{Deserialize, Serialize};
use std::{fs, io::ErrorKind, sync::Arc};
use zeroize::Zeroizing;

const CONTEXT: &[u8] = b"phone-mcp:v1:approval-history";
const LIMIT: usize = 100;

#[derive(Clone, Copy, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Outcome {
    Allowed,
    Denied,
    TimedOut,
    Cancelled,
}

#[derive(Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub(crate) enum Action {
    Session { tool: String },
    Viewer,
    Once { tool: String, viewer: bool },
    Tap,
    DoubleTap,
    Swipe,
    Input,
}

/// The owner's selection, never an active grant or a connection identifier.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum GrantDuration {
    Minutes(u16),
    UntilDisconnect,
}

#[derive(Clone, Copy, Serialize, Deserialize, Debug, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Source {
    Manager,
    Notification,
}

#[derive(Clone, Copy, Serialize, Deserialize, Debug, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Lifetime {
    Active,
    Expired,
    EndedByOwner,
    Disconnected,
    PolicyChanged,
    DisplayChanged,
    ServiceStopped,
}

#[derive(Serialize, Deserialize)]
pub(crate) struct Entry {
    pub name: String,
    pub fingerprint: String,
    pub at_ms: i64,
    pub action: Action,
    pub outcome: Outcome,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub duration: Option<GrantDuration>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<Source>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lifetime: Option<Lifetime>,
    // Only an in-memory link to a position in this actor's bounded history.
    // Never persist or return a request, session or revocation handle.
    #[serde(skip)]
    pub marker: Option<Arc<()>>,
}

impl StorageActor {
    pub(super) fn read_approvals(&mut self, clear: bool) -> Result<Vec<Entry>> {
        if clear {
            if let Err(e) = fs::remove_file(&self.approval_file)
                && e.kind() != ErrorKind::NotFound
            {
                return Err(e.into());
            }
            self.approval_markers.clear();
            return Ok(Vec::new());
        }
        let bytes = match fs::read(&self.approval_file) {
            Err(e) if e.kind() == ErrorKind::NotFound => return Ok(Vec::new()),
            result => result?,
        };
        ensure!(
            (60..=256 * 1024).contains(&bytes.len()),
            "invalid history size"
        );
        let key = hkdf_sha384_aes256_key(self.master_key.as_ref(), &bytes[..32], CONTEXT)?;
        let plain = Zeroizing::new(aes256_gcm_open(
            &key,
            bytes[32..44].try_into()?,
            CONTEXT,
            &bytes[44..],
        )?);
        let mut rows: Vec<Entry> = serde_json::from_slice(&plain)?;
        ensure!(rows.len() <= LIMIT, "invalid history size");
        // Old records have no known lifetime. An active row from before a
        // restart cannot represent live access in this process.
        for row in rows.iter_mut().skip(self.approval_markers.len()) {
            if row.lifetime == Some(Lifetime::Active) {
                row.lifetime = Some(Lifetime::ServiceStopped);
            }
        }
        Ok(rows)
    }

    pub(super) fn append_approval(&mut self, mut entry: Entry) -> Result<()> {
        let mut rows = self.read_approvals(false)?;
        let marker = entry.marker.take();
        rows.insert(0, entry);
        rows.truncate(LIMIT);
        self.save_approvals(&rows)?;
        self.approval_markers.push_front(marker);
        self.approval_markers.truncate(rows.len());
        Ok(())
    }

    pub(super) fn finish_approval(&mut self, marker: &Arc<()>, reason: Lifetime) -> Result<()> {
        let Some(index) = self
            .approval_markers
            .iter()
            .position(|slot| slot.as_ref().is_some_and(|item| Arc::ptr_eq(marker, item)))
        else {
            return Ok(()); // Cleared or aged out. Never recreate a deleted row.
        };
        let mut rows = self.read_approvals(false)?;
        let Some(row) = rows.get_mut(index) else {
            return Ok(());
        };
        if row.lifetime == Some(Lifetime::Active) {
            row.lifetime = Some(reason);
            self.save_approvals(&rows)?;
        }
        self.approval_markers[index] = None;
        Ok(())
    }

    fn save_approvals(&self, rows: &[Entry]) -> Result<()> {
        let salt = random_bytes::<32>()?;
        let nonce = random_bytes::<12>()?;
        let key = hkdf_sha384_aes256_key(self.master_key.as_ref(), salt.as_ref(), CONTEXT)?;
        let plain = Zeroizing::new(serde_json::to_vec(&rows)?);
        let sealed = aes256_gcm_seal(&key, &nonce, CONTEXT, &plain)?;
        let bytes = [salt.as_slice(), nonce.as_slice(), sealed.as_slice()].concat();
        write_secret_file(&self.approval_file, &bytes)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::storage::EventStore;

    #[tokio::test]
    async fn grant_history_survives_restart_but_handles_do_not() {
        let dir = tempfile::tempdir().unwrap();
        let open = || {
            EventStore::open(dir.path().join("events.db"), Zeroizing::new([0x67; 32]), 0).unwrap()
        };
        let store = open();
        let first = Arc::new(());
        let active = |marker| Entry {
            name: "demo".into(),
            fingerprint: "00".repeat(6),
            action: Action::Viewer,
            at_ms: 123,
            outcome: Outcome::Allowed,
            duration: Some(GrantDuration::UntilDisconnect),
            source: Some(Source::Manager),
            lifetime: Some(Lifetime::Active),
            marker: Some(marker),
        };
        store.record_approval(active(first.clone()));
        assert!(store.approval_history(true).await.unwrap().is_empty());
        store.record_approval(active(Arc::new(())));
        store.finish_approval(first, Lifetime::Disconnected);
        let rows = store.approval_history(false).await.unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].lifetime, Some(Lifetime::Active));
        store.shutdown();
        let store = open();
        assert_eq!(
            store.approval_history(false).await.unwrap()[0].lifetime,
            Some(Lifetime::ServiceStopped)
        );
        store.shutdown();
    }

    #[tokio::test]
    async fn private_bounded_history_survives_restart_and_clears_independently() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("events.db");
        let path = dir.path().join("approval-history.bin");
        let open = || EventStore::open(db.clone(), Zeroizing::new([0x66; 32]), 0).unwrap();
        let store = open();
        for i in 0..=LIMIT {
            store.record_approval(Entry {
                name: "test-device".into(),
                at_ms: i as i64,
                fingerprint: "a1".repeat(6),
                action: Action::Viewer,
                duration: None,
                source: None,
                lifetime: None,
                marker: None,
                outcome: Outcome::Allowed,
            });
        }
        assert_eq!(store.stats().await.unwrap().total_events, 0);
        store.shutdown();
        let mut bytes = fs::read(&path).unwrap();
        assert_eq!(
            fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o600
        );
        assert!(!bytes.windows(11).any(|w| w == b"test-device"));
        let store = open();
        let rows = store.approval_history(false).await.unwrap();
        assert_eq!(rows.len(), LIMIT);
        assert_eq!(rows.first().unwrap().at_ms, LIMIT as i64);
        assert_eq!(rows.last().unwrap().at_ms, 1);
        bytes[50] ^= 1;
        fs::write(&path, bytes).unwrap();
        assert!(store.approval_history(false).await.is_err());
        assert!(store.approval_history(true).await.unwrap().is_empty());
        assert!(!path.exists());
        assert!(store.approval_history(false).await.unwrap().is_empty());
        store.shutdown();
    }
}
