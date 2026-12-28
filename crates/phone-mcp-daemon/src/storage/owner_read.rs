//! Only the phone owner and the legacy owner endpoint use events.consumed.
//! Background prefetch and delegated acknowledgements never change this flag.
use super::{DbCmd, EventStore, StorageActor};
use anyhow::{Context, Result, ensure};
use rusqlite::params;
use serde::Deserialize;
use tokio::sync::oneshot;

#[derive(Deserialize)]
#[serde(tag = "op", rename_all = "snake_case", deny_unknown_fields)]
pub(crate) enum Change {
    Visible {
        thread_id: String,
        ids: Vec<i64>,
    },
    Thread {
        thread_id: String,
        through_id: i64,
        read: bool,
    },
    All {
        through_id: i64,
    },
}

impl EventStore {
    pub(crate) async fn set_inbox_read(&self, request: Change) -> Result<u64> {
        let (reply, rx) = oneshot::channel();
        self.tx
            .send(DbCmd::OwnerRead { request, reply })
            .map_err(|_| anyhow::anyhow!("storage closed"))?;
        rx.await.context("storage closed")?
    }

    pub(crate) async fn captured_today(&self, start_ms: i64, end_ms: i64) -> Result<u64> {
        let now = crate::state::now_epoch_ms();
        ensure!(
            (start_ms..end_ms).contains(&now) && end_ms.saturating_sub(start_ms) <= 27 * 3_600_000,
            "invalid local day"
        );
        let (reply, rx) = oneshot::channel();
        self.tx
            .send(DbCmd::CapturedToday {
                start_ms,
                end_ms,
                reply,
            })
            .map_err(|_| anyhow::anyhow!("storage closed"))?;
        rx.await.context("storage closed")?
    }
}

impl StorageActor {
    pub(super) fn captured_today(&self, start_ms: i64, end_ms: i64) -> Result<u64> {
        Ok(self.mem.query_row("SELECT count(*) FROM mem_events WHERE source='notification' AND captured_at_ms >= ?1 AND captured_at_ms < ?2",
            params![start_ms,end_ms], |row| row.get::<_,i64>(0))? as u64)
    }

    pub(super) fn owner_read(&mut self, request: Change) -> Result<u64> {
        let (key, through, visible, read) = match request {
            Change::Visible { thread_id, ids } => {
                ensure!(
                    (1..=200).contains(&ids.len()) && ids.iter().all(|&id| id > 0),
                    "invalid visible messages"
                );
                (Some(thread_id), i64::MAX, Some(ids), true)
            }
            Change::Thread {
                thread_id,
                through_id,
                read,
            } => (Some(thread_id), through_id, None, read),
            Change::All { through_id } => (None, through_id, None, true),
        };
        ensure!(
            through > 0
                && key
                    .as_ref()
                    .is_none_or(|id| id.len() == 32 && id.bytes().all(|c| c.is_ascii_hexdigit())),
            "invalid selection"
        );

        // Resolve private thread IDs only in RAM. Never let a delayed tap
        // mark arrivals beyond the list snapshot that was on screen.
        let disk = self.disk.transaction()?;
        let mem = self.mem.transaction()?;
        if key.is_none() {
            disk.execute(
                "UPDATE events SET consumed=1 WHERE id<=?1 AND consumed=0 AND archived=0",
                [through],
            )?;
            mem.execute(
                "UPDATE mem_events SET consumed=1 WHERE id<=?1 AND consumed=0 AND archived=0",
                [through],
            )?;
        } else {
            let ids = if let Some(ids) = visible {
                ids
            } else {
                mem.prepare("SELECT id FROM mem_events WHERE local_thread=?1 AND id<=?2 AND consumed<>?3 AND archived=0")?
                  .query_map(params![key,through,read], |r|r.get::<_,i64>(0))?.collect::<rusqlite::Result<Vec<_>>>()?
            };
            let mut update_mem=mem.prepare("UPDATE mem_events SET consumed=?1 WHERE id=?2 AND local_thread=?3 AND consumed<>?1 AND archived=0")?;
            let mut update_disk = disk.prepare("UPDATE events SET consumed=?1 WHERE id=?2")?;
            for id in ids {
                if update_mem.execute(params![read, id, key])? == 1 {
                    ensure!(
                        update_disk.execute(params![read, id])? == 1,
                        "missing event"
                    );
                }
            }
        }
        disk.commit()?;
        mem.commit()?;
        Ok(self.handle_stats()?.unread_events)
    }
}
