use std::collections::HashSet;
#[cfg(test)]
use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::thread;

use anyhow::{Context, Result, anyhow, bail};
use bon::Builder;
use crossbeam_channel as cb;
use phone_mcp_core::pqc::{
    aes256_gcm_open, aes256_gcm_seal, hkdf_sha384_aes256_key, hmac_sha384, random_bytes,
};
use phone_mcp_core::types::{EventSource, StoredEvent};
use rusqlite::{Connection, OptionalExtension, params};
use serde::{Deserialize, Serialize};
use tokio::sync::{broadcast, oneshot};
use zeroize::Zeroizing;

pub(crate) mod approval_history;
pub(crate) mod shared;
use shared::subscriptions;
pub(crate) mod owner_read;
use approval_history::Entry;

const SCHEMA_VER: u32 = 1;
const EVENT_HKDF_INFO: &[u8] = b"phone-mcp:v1:events";
const DEDUP_HKDF_INFO: &[u8] = b"phone-mcp:v1:dedup-hmac";
const ANON_HKDF_INFO: &[u8] = b"phone-mcp:v1:pseudonym-key";

const MAX_DELETE_IDS: usize = 200;
const MAX_DELETE_CONV_KEYS: usize = 50;

#[derive(Debug, Clone, Builder)]
pub struct NewEvent {
    pub source: EventSource,
    pub package: String,
    pub app_label: String,
    pub conv_key: String,
    pub title: String,
    pub sender: String,
    pub text: String,
    pub category: Option<String>,
    #[builder(default)]
    pub is_group: bool,
    pub posted_at_ms: i64,
    pub captured_at_ms: i64,
    #[builder(default)]
    pub silently_dismissed: bool,
    #[builder(default)]
    pub pseudonymize: bool,
}

// Test probes for masked storage projections and retention.
#[cfg(test)]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConversationSummary {
    pub conv_key: String,
    pub package: String,
    pub app_label: String,
    pub title: String,
    pub last_sender: String,
    pub last_preview: String,
    pub unread_count: u64,
    pub last_event_id: i64,
    pub last_ts_ms: i64,
}

#[cfg(test)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConsumeInboxAction {
    MarkRead,
    Archive,
    Delete,
}

#[cfg(test)]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TestConsumption {
    pub affected_count: u64,
    pub watermark_id: Option<i64>,
    pub action: ConsumeInboxAction,
}

#[cfg(test)]
#[derive(Debug, Clone, Default, Builder)]
pub struct EventQuery {
    pub after_id: Option<i64>,
    pub before_id: Option<i64>,
    pub package: Option<String>,
    pub conv_key: Option<String>,
    pub fts_query: Option<String>,
    #[builder(default)]
    pub include_consumed: bool,
    pub since_ms: Option<i64>,
    pub until_ms: Option<i64>,
    #[builder(default = 50)]
    pub limit: u32,
}

use phone_mcp_core::ipc::{
    DeleteEventPayload as InboxDeleteRequest, ListInboxPayload as InboxListRequest,
};

#[derive(Debug, Clone, Serialize)]
pub struct InboxThread {
    pub thread_id: String,
    pub latest: StoredEvent,
    pub count: u64,
    pub unread: u64,
}

#[derive(Debug, Clone, Serialize)]
pub struct InboxListResult {
    pub items: Vec<StoredEvent>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub threads: Option<Vec<InboxThread>>,
    pub has_more: bool,
    pub total_events: u64,
    pub unread_events: u64,
    pub latest_id: i64,
}

#[derive(Debug, Clone, Copy, Serialize)]
pub struct InboxMutationResult {
    pub deleted: u64,
    pub total_events: u64,
    pub unread_events: u64,
}

#[cfg(test)]
#[derive(Debug, Clone)]
pub struct EventQueryResult {
    pub items: Vec<StoredEvent>,
    pub next_after_id: Option<i64>,
    pub has_more: bool,
    pub latest_id: i64,
}

#[cfg(test)]
#[derive(Debug, Clone)]
pub struct ConsumeInboxRequest {
    pub up_to_id: Option<i64>,
    pub ids: Option<Vec<i64>>,
    pub package: Option<String>,
    pub conv_key: Option<String>,
    pub action: ConsumeInboxAction,
}

#[derive(Debug, Clone, Copy, Serialize)]
pub struct StorageStats {
    pub total_events: u64,
    pub unread_events: u64,
    pub latest_id: i64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InsertOutcome {
    Inserted(i64),
    Duplicate(i64),
}

#[derive(Debug, Serialize, Deserialize)]
struct EncryptedEventPayload {
    app_label: String,
    conv_key: String,
    title: String,
    sender: String,
    text: String,
    category: Option<String>,
    is_group: bool,
    #[serde(default)]
    pseudonymize: bool,
}

enum DbCmd {
    Subscription {
        request: Box<subscriptions::Request>,
        reply: oneshot::Sender<Result<serde_json::Value>>,
    },
    OwnerRead {
        request: owner_read::Change,
        reply: oneshot::Sender<Result<u64>>,
    },
    CapturedToday {
        start_ms: i64,
        end_ms: i64,
        reply: oneshot::Sender<Result<u64>>,
    },
    #[cfg(test)]
    Shared {
        pin: [u8; 48],
        policy: phone_mcp_core::config::IdentityPolicy,
        read: Option<shared::ReadMessages>,
        reply: oneshot::Sender<Result<serde_json::Value>>,
    },
    RecordApproval(Entry),
    FinishApproval(std::sync::Arc<()>, approval_history::Lifetime),
    ApprovalHistory {
        clear: bool,
        reply: oneshot::Sender<Result<Vec<Entry>>>,
    },
    Notification {
        events: Vec<NewEvent>,
        rolling: bool,
        reply: oneshot::Sender<Result<usize>>,
    },
    Insert {
        event: NewEvent,
        reply: oneshot::Sender<Result<InsertOutcome>>,
    },
    #[cfg(test)]
    Query {
        query: EventQuery,
        reply: oneshot::Sender<Result<EventQueryResult>>,
    },
    #[cfg(test)]
    ListConversations {
        package: Option<String>,
        only_unread: bool,
        since_ms: Option<i64>,
        limit: u32,
        reply: oneshot::Sender<Result<Vec<ConversationSummary>>>,
    },
    #[cfg(test)]
    GetConversation {
        conv_key: String,
        limit: u32,
        reply: oneshot::Sender<Result<Vec<StoredEvent>>>,
    },
    #[cfg(test)]
    ConsumeInbox {
        permit: crate::state::ActCommit,
        req: ConsumeInboxRequest,
        reply: oneshot::Sender<Result<TestConsumption>>,
    },
    ListInbox {
        req: InboxListRequest,
        reply: oneshot::Sender<Result<InboxListResult>>,
    },
    DeleteEvents {
        req: InboxDeleteRequest,
        reply: oneshot::Sender<Result<InboxMutationResult>>,
    },
    ClearInbox {
        only_consumed: bool,
        reply: oneshot::Sender<Result<InboxMutationResult>>,
    },
    PurgeOlderThan {
        cutoff_ms: i64,
        max_events: u64,
        reply: oneshot::Sender<Result<u64>>,
    },
    Stats {
        reply: oneshot::Sender<Result<StorageStats>>,
    },
    Shutdown,
}

#[derive(Clone)]
pub struct EventStore {
    tx: cb::Sender<DbCmd>,
    arrivals: broadcast::Sender<String>,
}

impl EventStore {
    pub fn open(
        db_path: PathBuf,
        master_key: Zeroizing<[u8; 32]>,
        initial_cutoff_ms: i64,
    ) -> Result<Self> {
        if let Some(parent) = db_path.parent() {
            std::fs::create_dir_all(parent)
                .with_context(|| format!("create db parent dir {}", parent.display()))?;
        }
        let (tx, rx) = cb::unbounded::<DbCmd>();
        let (init_tx, init_rx) = cb::bounded::<Result<broadcast::Sender<String>>>(1);

        thread::Builder::new()
            .name("sqlite-actor".into())
            .spawn(
                move || match StorageActor::open(&db_path, master_key, initial_cutoff_ms) {
                    Ok(mut actor) => {
                        let _ = init_tx.send(Ok(actor.arrivals.clone()));
                        actor.run(rx);
                    }
                    Err(e) => {
                        let _ = init_tx.send(Err(e));
                    }
                },
            )
            .context("spawn sqlite actor thread")?;

        let arrivals = init_rx
            .recv()
            .context("sqlite actor exited during initialization")??;

        Ok(Self { tx, arrivals })
    }

    pub async fn insert_notification(&self, events: Vec<NewEvent>, rolling: bool) -> Result<usize> {
        let (reply, rx) = oneshot::channel();
        self.tx
            .send(DbCmd::Notification {
                events,
                rolling,
                reply,
            })
            .map_err(|_| anyhow!("sqlite actor closed"))?;
        rx.await.context("sqlite actor dropped notification")?
    }

    pub async fn insert_event(&self, event: NewEvent) -> Result<InsertOutcome> {
        let (reply, rx) = oneshot::channel();
        self.tx
            .send(DbCmd::Insert { event, reply })
            .map_err(|_| anyhow!("sqlite actor closed"))?;
        rx.await.context("sqlite actor dropped insert reply")?
    }

    #[cfg(test)]
    pub async fn query_notifications(&self, query: EventQuery) -> Result<EventQueryResult> {
        let (reply, rx) = oneshot::channel();
        self.tx
            .send(DbCmd::Query { query, reply })
            .map_err(|_| anyhow!("sqlite actor closed"))?;
        rx.await.context("sqlite actor dropped query reply")?
    }

    #[cfg(test)]
    pub async fn list_conversations(
        &self,
        package: Option<String>,
        only_unread: bool,
        since_ms: Option<i64>,
        limit: u32,
    ) -> Result<Vec<ConversationSummary>> {
        let (reply, rx) = oneshot::channel();
        self.tx
            .send(DbCmd::ListConversations {
                package,
                only_unread,
                since_ms,
                limit,
                reply,
            })
            .map_err(|_| anyhow!("sqlite actor closed"))?;
        rx.await
            .context("sqlite actor dropped list_conversations reply")?
    }

    #[cfg(test)]
    pub async fn get_conversation(&self, conv_key: String, limit: u32) -> Result<Vec<StoredEvent>> {
        let (reply, rx) = oneshot::channel();
        self.tx
            .send(DbCmd::GetConversation {
                conv_key,
                limit,
                reply,
            })
            .map_err(|_| anyhow!("sqlite actor closed"))?;
        rx.await
            .context("sqlite actor dropped get_conversation reply")?
    }

    #[cfg(test)]
    pub async fn consume_inbox(&self, req: ConsumeInboxRequest) -> Result<TestConsumption> {
        self.consume_with_permit(req, crate::state::ActCommit::for_storage_test())
            .await
    }

    #[cfg(test)]
    pub async fn consume_with_permit(
        &self,
        req: ConsumeInboxRequest,
        permit: crate::state::ActCommit,
    ) -> Result<TestConsumption> {
        let (reply, rx) = oneshot::channel();
        self.tx
            .send(DbCmd::ConsumeInbox { req, permit, reply })
            .map_err(|_| anyhow!("sqlite actor closed"))?;
        rx.await
            .context("sqlite actor dropped consume_inbox reply")?
    }

    pub async fn list_inbox(&self, req: InboxListRequest) -> Result<InboxListResult> {
        let (reply, rx) = oneshot::channel();
        self.tx
            .send(DbCmd::ListInbox { req, reply })
            .map_err(|_| anyhow!("sqlite actor closed"))?;
        rx.await.context("sqlite actor dropped list_inbox reply")?
    }

    pub async fn delete_events(&self, req: InboxDeleteRequest) -> Result<InboxMutationResult> {
        let (reply, rx) = oneshot::channel();
        self.tx
            .send(DbCmd::DeleteEvents { req, reply })
            .map_err(|_| anyhow!("sqlite actor closed"))?;
        rx.await
            .context("sqlite actor dropped delete_events reply")?
    }

    pub async fn clear_inbox(&self, only_consumed: bool) -> Result<InboxMutationResult> {
        let (reply, rx) = oneshot::channel();
        self.tx
            .send(DbCmd::ClearInbox {
                only_consumed,
                reply,
            })
            .map_err(|_| anyhow!("sqlite actor closed"))?;
        rx.await.context("sqlite actor dropped clear_inbox reply")?
    }

    pub async fn purge_older_than(&self, cutoff_ms: i64, max_events: u64) -> Result<u64> {
        let (reply, rx) = oneshot::channel();
        self.tx
            .send(DbCmd::PurgeOlderThan {
                cutoff_ms,
                max_events,
                reply,
            })
            .map_err(|_| anyhow!("sqlite actor closed"))?;
        rx.await.context("sqlite actor dropped purge reply")?
    }

    pub async fn stats(&self) -> Result<StorageStats> {
        let (reply, rx) = oneshot::channel();
        self.tx
            .send(DbCmd::Stats { reply })
            .map_err(|_| anyhow!("sqlite actor closed"))?;
        rx.await.context("sqlite actor dropped stats reply")?
    }

    pub fn shutdown(&self) {
        let _ = self.tx.send(DbCmd::Shutdown);
    }

    pub(crate) fn record_approval(&self, entry: Entry) {
        // The caller can be dropping a cancelled request. Never do I/O there.
        let _ = self.tx.send(DbCmd::RecordApproval(entry));
    }

    pub(crate) fn finish_approval(
        &self,
        marker: std::sync::Arc<()>,
        reason: approval_history::Lifetime,
    ) {
        let _ = self.tx.send(DbCmd::FinishApproval(marker, reason));
    }

    pub(crate) async fn approval_history(&self, clear: bool) -> Result<Vec<Entry>> {
        let (reply, rx) = oneshot::channel();
        self.tx
            .send(DbCmd::ApprovalHistory { clear, reply })
            .map_err(|_| anyhow!("storage closed"))?;
        rx.await.context("storage dropped approval history")?
    }
}

struct StorageActor {
    claims: subscriptions::Claims,
    arrivals: broadcast::Sender<String>,
    approval_file: PathBuf,
    approval_markers: std::collections::VecDeque<Option<std::sync::Arc<()>>>,
    disk: Connection,
    mem: Connection,
    master_key: Zeroizing<[u8; 32]>,
    dedup_key_bytes: Zeroizing<[u8; 32]>,
    anon_key: Zeroizing<[u8; 32]>,
    next_id: i64,
}

impl StorageActor {
    fn open(
        db_path: &Path,
        master_key: Zeroizing<[u8; 32]>,
        initial_cutoff_ms: i64,
    ) -> Result<Self> {
        let disk = Connection::open(db_path)
            .with_context(|| format!("open disk sqlite {}", db_path.display()))?;
        // Dropping the retired consumer ledger is independent of retention.
        // Never run a catch-up purge in the same open as this reset.
        let initial_cutoff_ms = if disk.table_exists(None, "subscription_state")? {
            0
        } else {
            initial_cutoff_ms
        };
        disk.execute_batch(
            "PRAGMA journal_mode = WAL;
             PRAGMA synchronous = NORMAL;
             PRAGMA temp_store = MEMORY;
             PRAGMA secure_delete = ON;
             PRAGMA busy_timeout = 5000;
             DROP TABLE IF EXISTS subscription_state;
             CREATE TABLE IF NOT EXISTS consumer_state (
                 id INTEGER PRIMARY KEY CHECK(id=1),
                 sealed BLOB NOT NULL
             );
             CREATE TABLE IF NOT EXISTS events (
                 id INTEGER PRIMARY KEY AUTOINCREMENT,
                 source TEXT NOT NULL,
                 package TEXT NOT NULL,
                 captured_at_ms INTEGER NOT NULL,
                 posted_at_ms INTEGER NOT NULL,
                 silently_dismissed INTEGER NOT NULL DEFAULT 0,
                 consumed INTEGER NOT NULL DEFAULT 0,
                 archived INTEGER NOT NULL DEFAULT 0,
                 dedup_key BLOB NOT NULL UNIQUE,
                 salt BLOB NOT NULL,
                 nonce BLOB NOT NULL,
                 ciphertext BLOB NOT NULL
             );
             CREATE INDEX IF NOT EXISTS idx_events_captured_at ON events(captured_at_ms);
             CREATE INDEX IF NOT EXISTS idx_events_pkg_id ON events(package, id);",
        )?;

        // Safe schema migration for Phase 1 databases lacking the `archived` column
        let has_archived: bool = {
            let mut stmt = disk.prepare("PRAGMA table_info(events)")?;
            let cols = stmt.query_map([], |r| r.get::<_, String>(1))?;
            let mut found = false;
            for c in cols {
                if c?.eq_ignore_ascii_case("archived") {
                    found = true;
                    break;
                }
            }
            found
        };
        if !has_archived {
            disk.execute_batch(
                "ALTER TABLE events ADD COLUMN archived INTEGER NOT NULL DEFAULT 0;",
            )?;
        }

        let mem = Connection::open_in_memory().context("open :memory: sqlite")?;
        mem.execute_batch(
            "PRAGMA temp_store = MEMORY;
             CREATE TABLE mem_events (
                 id INTEGER PRIMARY KEY,
                 source TEXT NOT NULL,
                 package TEXT NOT NULL,
                 app_label TEXT NOT NULL,
                 conv_key TEXT NOT NULL,
                 title TEXT NOT NULL,
                 sender TEXT NOT NULL,
                 mcp_sender TEXT NOT NULL,
                 mcp_title TEXT NOT NULL,
                 mcp_conv_key TEXT NOT NULL,
                 local_thread TEXT NOT NULL,
                 text TEXT NOT NULL,
                 category TEXT,
                 is_group INTEGER NOT NULL DEFAULT 0,
                 posted_at_ms INTEGER NOT NULL,
                 captured_at_ms INTEGER NOT NULL,
                 silently_dismissed INTEGER NOT NULL,
                 consumed INTEGER NOT NULL,
                 archived INTEGER NOT NULL DEFAULT 0
             );
             CREATE INDEX idx_mem_conv ON mem_events(conv_key, id);
             CREATE INDEX idx_mem_thread ON mem_events(local_thread, id);
             CREATE INDEX idx_mem_thread_post ON mem_events(local_thread, posted_at_ms)
                 WHERE source='notification';
             CREATE INDEX idx_group_members ON mem_events(local_thread, title, sender)
                 WHERE source='notification' AND is_group=1;
             -- The owner sees one chat even when a newer notification lacks
             -- the group flag. That alone never permits sharing the message.
             CREATE VIEW inbox_events AS
             SELECT m.*,
                (m.is_group OR (m.source='notification' AND m.title<>'' AND EXISTS (
                    SELECT 1 FROM mem_events g WHERE g.source='notification' AND g.is_group=1
                     AND g.local_thread=m.local_thread AND g.title=m.title
                ))) AS chat_group,
                -- Capture falls back to the title for an unknown sender.
                -- Only an actual sender also seen in a marked group post
                -- can corroborate membership. Keep the evidence in RAM.
                CASE WHEN m.is_group THEN m.id
                     WHEN m.source='notification' AND trim(m.sender)<>'' AND trim(m.title)<>''
                          AND trim(m.sender)<>trim(m.title)
                          AND instr(m.sender,'[REDACTED_')=0 AND instr(m.title,'[REDACTED_')=0 THEN (
                         SELECT g.id FROM mem_events g
                          WHERE g.source='notification' AND g.is_group=1
                            AND g.local_thread=m.local_thread AND g.title=m.title AND g.sender=m.sender
                          ORDER BY g.id LIMIT 1
                     )
                END AS group_evidence_id
             FROM mem_events m;
             CREATE INDEX idx_mcp_conv ON mem_events(mcp_conv_key, id);
             CREATE INDEX idx_mem_capture ON mem_events(captured_at_ms) WHERE source='notification';
             CREATE INDEX idx_mem_pkg ON mem_events(package, id);
             CREATE VIRTUAL TABLE fts_events USING fts5(
                 event_id UNINDEXED,
                 title,
                 sender,
                 text,
                 tokenize='trigram'
             );",
        )?;

        let dedup_key_bytes =
            hkdf_sha384_aes256_key(master_key.as_ref(), b"phone-mcp-dedup-v1", DEDUP_HKDF_INFO)?;
        let anon_key =
            hkdf_sha384_aes256_key(master_key.as_ref(), b"phone-mcp-anon-v1", ANON_HKDF_INFO)?;

        // Keep the pre-purge thread projection available when an offline
        // subscription may have lost unread messages during the shutdown.
        let track = disk.prepare("SELECT 1 FROM consumer_state")?.exists([])?;
        if initial_cutoff_ms > 0 && !track {
            disk.execute(
                "DELETE FROM events WHERE captured_at_ms < ?1",
                [initial_cutoff_ms],
            )?;
        }

        let max_id: i64 = disk
            .query_row("SELECT COALESCE(MAX(id), 0) FROM events", [], |r| r.get(0))
            .unwrap_or(0);
        let seq_id: i64 = disk
            .query_row(
                "SELECT COALESCE(seq, 0) FROM sqlite_sequence WHERE name = 'events'",
                [],
                |r| r.get(0),
            )
            .optional()?
            .unwrap_or(0);
        let next_id = max_id.max(seq_id) + 1;

        let mut actor = Self {
            claims: Default::default(),
            arrivals: broadcast::channel(128).0,
            approval_file: db_path.with_file_name("approval-history.bin"),
            approval_markers: Default::default(),
            disk,
            mem,
            master_key,
            dedup_key_bytes,
            anon_key,
            next_id,
        };
        actor.hydrate_memory()?;
        if initial_cutoff_ms > 0 && track {
            actor.handle_purge(initial_cutoff_ms, 0)?;
        }
        Ok(actor)
    }

    fn hydrate_memory(&mut self) -> Result<()> {
        let mut stmt = self.disk.prepare(
            "SELECT id, source, package, captured_at_ms, posted_at_ms, silently_dismissed, consumed, archived, salt, nonce, ciphertext
             FROM events ORDER BY id ASC",
        )?;
        let rows = stmt.query_map([], |r| {
            Ok((
                r.get::<_, i64>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
                r.get::<_, i64>(3)?,
                r.get::<_, i64>(4)?,
                r.get::<_, i64>(5)? != 0,
                r.get::<_, i64>(6)? != 0,
                r.get::<_, i64>(7)? != 0,
                r.get::<_, Vec<u8>>(8)?,
                r.get::<_, Vec<u8>>(9)?,
                r.get::<_, Vec<u8>>(10)?,
            ))
        })?;

        let master_key = self.master_key.clone();
        let anon_key = self.anon_key.clone();
        let tx = self.mem.transaction()?;
        for row in rows {
            let (
                id,
                source_str,
                package,
                captured_at_ms,
                posted_at_ms,
                silently_dismissed,
                consumed,
                archived,
                salt,
                nonce,
                ct,
            ) = row?;
            match decrypt_payload_with_key(&master_key, id, &salt, &nonce, &ct) {
                Ok(payload) => {
                    insert_mem_row(
                        &tx,
                        &StoredEvent {
                            id,
                            source: parse_event_source(&source_str),
                            package,
                            app_label: payload.app_label,
                            conv_key: payload.conv_key,
                            title: payload.title,
                            sender: payload.sender,
                            text: payload.text,
                            category: payload.category,
                            is_group: payload.is_group,
                            posted_at_ms,
                            captured_at_ms,
                            silently_dismissed,
                            consumed,
                        },
                        &anon_key,
                        payload.pseudonymize,
                        archived,
                    )?;
                }
                Err(e) => {
                    tracing::warn!(event_id = id, error = %e, "skipping undecryptable event row");
                }
            }
        }
        tx.commit()?;
        Ok(())
    }

    fn run(&mut self, rx: cb::Receiver<DbCmd>) {
        while let Ok(cmd) = rx.recv() {
            match cmd {
                DbCmd::Subscription { request, reply } => {
                    let _ = reply.send(self.subscriptions(*request));
                }
                DbCmd::OwnerRead { request, reply } => {
                    let _ = reply.send(self.owner_read(request));
                }
                DbCmd::CapturedToday {
                    start_ms,
                    end_ms,
                    reply,
                } => {
                    let _ = reply.send(self.captured_today(start_ms, end_ms));
                }
                DbCmd::Notification {
                    events,
                    rolling,
                    reply,
                } => {
                    let _ = reply.send(self.handle_notification(events, rolling));
                }
                DbCmd::Insert { event, reply } => {
                    let _ = reply.send(self.handle_insert(event));
                }
                #[cfg(test)]
                DbCmd::Query { query, reply } => {
                    let _ = reply.send(self.handle_query(query));
                }
                #[cfg(test)]
                DbCmd::Shared {
                    pin,
                    policy,
                    read,
                    reply,
                } => {
                    if !reply.is_closed() {
                        let _ = reply.send(self.shared_messages(&pin, &policy, read));
                    }
                }
                #[cfg(test)]
                DbCmd::ListConversations {
                    package,
                    only_unread,
                    since_ms,
                    limit,
                    reply,
                } => {
                    let _ = reply.send(self.handle_list_conversations(
                        package.as_deref(),
                        only_unread,
                        since_ms,
                        limit,
                    ));
                }
                #[cfg(test)]
                DbCmd::GetConversation {
                    conv_key,
                    limit,
                    reply,
                } => {
                    let _ = reply.send(self.handle_get_conversation(&conv_key, limit));
                }
                #[cfg(test)]
                DbCmd::ConsumeInbox { req, permit, reply } => {
                    if reply.is_closed() {
                        continue;
                    }
                    let result = permit.run(|| self.handle_consume_inbox(req));
                    let _ = reply.send(result);
                }
                DbCmd::ListInbox { req, reply } => {
                    let _ = reply.send(self.handle_list_inbox(req));
                }
                DbCmd::DeleteEvents { req, reply } => {
                    let _ = reply.send(self.handle_delete_events(req));
                }
                DbCmd::ClearInbox {
                    only_consumed,
                    reply,
                } => {
                    let _ = reply.send(self.handle_clear_inbox(only_consumed));
                }
                DbCmd::PurgeOlderThan {
                    cutoff_ms,
                    max_events,
                    reply,
                } => {
                    let _ = reply.send(self.handle_purge(cutoff_ms, max_events));
                }
                DbCmd::Stats { reply } => {
                    let _ = reply.send(self.handle_stats());
                }
                DbCmd::RecordApproval(entry) => {
                    if self.append_approval(entry).is_err() {
                        tracing::warn!("could not persist approval history");
                    }
                }
                DbCmd::FinishApproval(marker, reason) => {
                    if self.finish_approval(&marker, reason).is_err() {
                        tracing::warn!("could not update approval history");
                    }
                }
                DbCmd::ApprovalHistory { clear, reply } => {
                    if !reply.is_closed() {
                        let _ = reply.send(self.read_approvals(clear));
                    }
                }
                DbCmd::Shutdown => break,
            }
        }
    }

    fn compute_dedup_key(&self, e: &NewEvent) -> [u8; 48] {
        // Keep legacy note/share idempotency. Distinct chat posts can be milliseconds apart.
        let stamp = if e.source == EventSource::Notification {
            e.posted_at_ms
        } else {
            e.posted_at_ms / 5000
        }
        .to_be_bytes();
        hmac_sha384(
            self.dedup_key_bytes.as_ref(),
            &[
                e.source.as_str().as_bytes(),
                e.package.as_bytes(),
                e.conv_key.as_bytes(),
                e.sender.as_bytes(),
                e.text.as_bytes(),
                &stamp,
            ],
        )
    }

    fn encrypt_payload(
        &self,
        row_id: i64,
        payload: &EncryptedEventPayload,
    ) -> Result<([u8; 32], [u8; 12], Vec<u8>)> {
        let salt = random_bytes::<32>()?;
        let nonce = random_bytes::<12>()?;
        let row_key =
            hkdf_sha384_aes256_key(self.master_key.as_ref(), salt.as_ref(), EVENT_HKDF_INFO)?;
        let aad = format!("events:{row_id}:v{SCHEMA_VER}");
        let plain = serde_json::to_vec(payload)?;
        let ct = aes256_gcm_seal(&row_key, &nonce, aad.as_bytes(), &plain)?;
        Ok((*salt, *nonce, ct))
    }

    /// MessagingStyle supplies original timestamps. InboxStyle instead repeats
    /// a rolling list with one new post time for every line. Match only a
    /// contiguous suffix in this conversation, never arbitrary equal messages.
    fn handle_notification(&mut self, events: Vec<NewEvent>, rolling: bool) -> Result<usize> {
        let Some(first) = events.first() else {
            return Ok(0);
        };
        let thread = local_thread_id(
            &self.anon_key,
            &first.source,
            &first.package,
            &first.conv_key,
            &first.title,
        );
        let mut skip = 0;
        if rolling && events.len() > 1 {
            let mut stmt = self.mem.prepare(
                "SELECT sender,text FROM mem_events WHERE local_thread=?1
                 AND captured_at_ms>=?2 ORDER BY id DESC LIMIT ?3",
            )?;
            let mut recent = stmt
                .query_map(
                    params![
                        thread,
                        first.captured_at_ms - 86_400_000,
                        events.len() as i64
                    ],
                    |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)),
                )?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            recent.reverse();
            skip = (1..=recent.len())
                .rev()
                .find(|&n| {
                    recent[recent.len() - n..].iter().zip(events.iter()).all(
                        |((sender, text), event)| sender == &event.sender && text == &event.text,
                    )
                })
                .unwrap_or(0);
        }
        let mut added = 0;
        let mut occurrences = std::collections::HashMap::new();
        for (i, ev) in events.into_iter().enumerate() {
            let base = self.compute_dedup_key(&ev);
            let count = occurrences.entry(base).or_insert(0i64);
            *count += 1;
            if i < skip {
                continue;
            }
            // After reconnect, Capture can replay an active notification whose
            // encrypted row still has a dedup key derived from the old badge.
            // Match its exact timestamp and occurrence within the same thread.
            if !rolling
                && self
                    .mem
                    .prepare_cached(
                        "SELECT 1 FROM mem_events WHERE source='notification' AND local_thread=?1
                         AND posted_at_ms=?2 AND sender=?3 AND text=?4 LIMIT 1 OFFSET ?5",
                    )?
                    .exists(params![
                        thread,
                        ev.posted_at_ms,
                        ev.sender,
                        ev.text,
                        *count - 1
                    ])?
            {
                continue;
            }
            let key = if *count == 1 {
                base
            } else {
                hmac_sha384(
                    self.dedup_key_bytes.as_ref(),
                    &[&base, &count.to_be_bytes()],
                )
            };
            if matches!(self.insert_keyed(ev, key)?, InsertOutcome::Inserted(_)) {
                added += 1;
            }
        }
        Ok(added)
    }

    fn handle_insert(&mut self, event: NewEvent) -> Result<InsertOutcome> {
        let dedup_key = self.compute_dedup_key(&event);
        self.insert_keyed(event, dedup_key)
    }

    fn insert_keyed(&mut self, event: NewEvent, dedup_key: [u8; 48]) -> Result<InsertOutcome> {
        if let Some(existing_id) = self
            .disk
            .query_row(
                "SELECT id FROM events WHERE dedup_key = ?1",
                params![&dedup_key[..]],
                |r| r.get::<_, i64>(0),
            )
            .optional()?
        {
            return Ok(InsertOutcome::Duplicate(existing_id));
        }

        let id = self.next_id;
        let payload = EncryptedEventPayload {
            app_label: event.app_label.clone(),
            conv_key: event.conv_key.clone(),
            title: event.title.clone(),
            sender: event.sender.clone(),
            text: event.text.clone(),
            category: event.category.clone(),
            is_group: event.is_group,
            pseudonymize: event.pseudonymize,
        };
        let (salt, nonce, ct) = self.encrypt_payload(id, &payload)?;

        self.disk.execute(
            "INSERT INTO events (id, source, package, captured_at_ms, posted_at_ms, silently_dismissed, consumed, dedup_key, salt, nonce, ciphertext)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, 0, ?7, ?8, ?9, ?10)",
            params![
                id,
                event.source.as_str(),
                event.package,
                event.captured_at_ms,
                event.posted_at_ms,
                if event.silently_dismissed { 1i64 } else { 0i64 },
                &dedup_key[..],
                &salt[..],
                &nonce[..],
                &ct[..],
            ],
        )?;
        self.next_id = id + 1;

        let stored = StoredEvent {
            id,
            source: event.source,
            package: event.package,
            app_label: event.app_label,
            conv_key: event.conv_key,
            title: event.title,
            sender: event.sender,
            text: event.text,
            category: event.category,
            is_group: event.is_group,
            posted_at_ms: event.posted_at_ms,
            captured_at_ms: event.captured_at_ms,
            silently_dismissed: event.silently_dismissed,
            consumed: false,
        };
        let tx = self.mem.transaction()?;
        let thread = insert_mem_row(&tx, &stored, &self.anon_key, event.pseudonymize, false)?;
        tx.commit()?;
        // Signal only committed, newly inserted notifications. Waiters still
        // have to read through the current grant and the redacted projection.
        if stored.source == EventSource::Notification {
            let _ = self.arrivals.send(thread);
        }

        Ok(InsertOutcome::Inserted(id))
    }

    #[cfg(test)]
    fn handle_query(&self, q: EventQuery) -> Result<EventQueryResult> {
        let limit = q.limit.clamp(1, 200) as usize;
        let fetch_limit = (limit + 1) as i64;
        let latest_id: i64 =
            self.mem
                .query_row("SELECT COALESCE(MAX(id), 0) FROM mem_events", [], |r| {
                    r.get(0)
                })?;

        let mut sql = String::from(
            "SELECT m.id, m.source, m.package, m.app_label, m.mcp_conv_key, m.mcp_title, m.mcp_sender, m.text, m.category, m.is_group, m.posted_at_ms, m.captured_at_ms, m.silently_dismissed, m.consumed
             FROM mem_events m ",
        );
        let mut conds: Vec<String> = Vec::new();
        let mut binds: Vec<rusqlite::types::Value> = Vec::new();

        if let Some(ref fts_raw) = q.fts_query {
            let trimmed = fts_raw.trim();
            if !trimmed.is_empty() {
                if trimmed.chars().count() >= 3 {
                    sql.push_str("INNER JOIN fts_events f ON f.event_id = m.id ");
                    let escaped = format!("\"{}\"", trimmed.replace('"', "\"\""));
                    binds.push(rusqlite::types::Value::Text(escaped));
                    conds.push(format!("fts_events MATCH ?{}", binds.len()));
                } else {
                    let like = format!("%{trimmed}%");
                    binds.push(rusqlite::types::Value::Text(like));
                    let p = binds.len();
                    conds.push(format!(
                        "(m.mcp_title LIKE ?{p} OR m.mcp_sender LIKE ?{p} OR m.text LIKE ?{p})"
                    ));
                }
            }
        }

        if let Some(after_id) = q.after_id {
            binds.push(rusqlite::types::Value::Integer(after_id));
            conds.push(format!("m.id > ?{}", binds.len()));
        }
        if let Some(before_id) = q.before_id {
            binds.push(rusqlite::types::Value::Integer(before_id));
            conds.push(format!("m.id < ?{}", binds.len()));
        }
        if let Some(ref pkg) = q.package {
            binds.push(rusqlite::types::Value::Text(pkg.clone()));
            conds.push(format!("m.package = ?{}", binds.len()));
        }
        if let Some(ref ck) = q.conv_key {
            binds.push(rusqlite::types::Value::Text(ck.clone()));
            conds.push(format!("m.mcp_conv_key = ?{}", binds.len()));
        }
        if !q.include_consumed {
            conds.push("m.consumed = 0 AND m.archived = 0".to_string());
        }
        if let Some(since_ms) = q.since_ms {
            binds.push(rusqlite::types::Value::Integer(since_ms));
            conds.push(format!("m.posted_at_ms >= ?{}", binds.len()));
        }
        if let Some(until_ms) = q.until_ms {
            binds.push(rusqlite::types::Value::Integer(until_ms));
            conds.push(format!("m.posted_at_ms <= ?{}", binds.len()));
        }

        if !conds.is_empty() {
            sql.push_str("WHERE ");
            sql.push_str(&conds.join(" AND "));
            sql.push(' ');
        }
        binds.push(rusqlite::types::Value::Integer(fetch_limit));
        sql.push_str(&format!("ORDER BY m.id ASC LIMIT ?{}", binds.len()));

        let mut stmt = self.mem.prepare(&sql)?;
        let rows = stmt.query_map(
            rusqlite::params_from_iter(binds.iter()),
            row_to_stored_event,
        )?;
        let mut items = Vec::with_capacity(limit + 1);
        for r in rows {
            items.push(r?);
        }

        let has_more = items.len() > limit;
        if has_more {
            items.truncate(limit);
        }
        let next_after_id = items.last().map(|e| e.id).or(q.after_id);

        Ok(EventQueryResult {
            items,
            next_after_id,
            has_more,
            latest_id,
        })
    }

    #[cfg(test)]
    fn handle_list_conversations(
        &self,
        package: Option<&str>,
        only_unread: bool,
        since_ms: Option<i64>,
        limit: u32,
    ) -> Result<Vec<ConversationSummary>> {
        let limit = limit.clamp(1, 100) as i64;
        let mut conds: Vec<String> = Vec::new();
        let mut binds: Vec<rusqlite::types::Value> = Vec::new();
        if let Some(pkg) = package {
            binds.push(rusqlite::types::Value::Text(pkg.to_string()));
            conds.push(format!("package = ?{}", binds.len()));
        }
        if only_unread {
            conds.push("consumed = 0 AND archived = 0".to_string());
        }
        if let Some(s) = since_ms {
            binds.push(rusqlite::types::Value::Integer(s));
            conds.push(format!("posted_at_ms >= ?{}", binds.len()));
        }

        let where_clause = if conds.is_empty() {
            String::new()
        } else {
            format!("WHERE {}", conds.join(" AND "))
        };
        binds.push(rusqlite::types::Value::Integer(limit));
        let limit_idx = binds.len();

        let sql = format!(
            "WITH agg AS (
                 SELECT mcp_conv_key AS conv_key,
                        MAX(id) AS last_event_id,
                        SUM(CASE WHEN consumed = 0 THEN 1 ELSE 0 END) AS unread_count
                 FROM mem_events
                 {where_clause}
                 GROUP BY mcp_conv_key
             )
             SELECT a.conv_key, m.package, m.app_label, m.mcp_title, m.mcp_sender, m.text, a.unread_count, a.last_event_id, m.posted_at_ms
             FROM agg a
             INNER JOIN mem_events m ON m.id = a.last_event_id
             ORDER BY a.last_event_id DESC
             LIMIT ?{limit_idx}"
        );

        let mut stmt = self.mem.prepare(&sql)?;
        let rows = stmt.query_map(rusqlite::params_from_iter(binds.iter()), |r| {
            let text: String = r.get(5)?;
            let preview: String = text.chars().take(120).collect();
            Ok(ConversationSummary {
                conv_key: r.get(0)?,
                package: r.get(1)?,
                app_label: r.get(2)?,
                title: r.get(3)?,
                last_sender: r.get(4)?,
                last_preview: preview,
                unread_count: r.get::<_, i64>(6)?.max(0) as u64,
                last_event_id: r.get(7)?,
                last_ts_ms: r.get(8)?,
            })
        })?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r?);
        }
        Ok(out)
    }

    #[cfg(test)]
    fn handle_get_conversation(&self, conv_key: &str, limit: u32) -> Result<Vec<StoredEvent>> {
        let limit = limit.clamp(1, 200) as i64;
        let mut stmt = self.mem.prepare(
            "SELECT id, source, package, app_label, mcp_conv_key, mcp_title, mcp_sender, text, category, is_group, posted_at_ms, captured_at_ms, silently_dismissed, consumed
             FROM mem_events
             WHERE mcp_conv_key = ?1
             ORDER BY id DESC
             LIMIT ?2",
        )?;
        let rows = stmt.query_map(params![conv_key, limit], row_to_stored_event)?;
        let mut deque = VecDeque::new();
        for r in rows {
            deque.push_front(r?);
        }
        Ok(deque.into_iter().collect())
    }

    #[cfg(test)]
    fn handle_consume_inbox(&mut self, req: ConsumeInboxRequest) -> Result<TestConsumption> {
        let has_ids = req.ids.as_ref().is_some_and(|v| !v.is_empty());
        if req.up_to_id.is_none() && !has_ids {
            anyhow::bail!("consume_inbox requires either up_to_id or a non-empty ids list");
        }

        // Resolve target IDs against :memory: index so `conv_key` filtering works transparently
        // even though `conv_key` is encrypted on flash.
        let mut conds: Vec<String> = Vec::new();
        let mut binds: Vec<rusqlite::types::Value> = Vec::new();

        if let Some(up_to) = req.up_to_id {
            binds.push(rusqlite::types::Value::Integer(up_to));
            conds.push(format!("id <= ?{}", binds.len()));
        }
        if let Some(ref ids) = req.ids
            && !ids.is_empty()
        {
            let mut placeholders = Vec::with_capacity(ids.len());
            for &id in ids {
                binds.push(rusqlite::types::Value::Integer(id));
                placeholders.push(format!("?{}", binds.len()));
            }
            conds.push(format!("id IN ({})", placeholders.join(",")));
        }
        if let Some(ref pkg) = req.package {
            binds.push(rusqlite::types::Value::Text(pkg.clone()));
            conds.push(format!("package = ?{}", binds.len()));
        }
        if let Some(ref ck) = req.conv_key {
            binds.push(rusqlite::types::Value::Text(ck.clone()));
            conds.push(format!("mcp_conv_key = ?{}", binds.len()));
        }

        match req.action {
            ConsumeInboxAction::MarkRead => conds.push("consumed = 0".to_string()),
            ConsumeInboxAction::Archive => conds.push("(consumed = 0 OR archived = 0)".to_string()),
            ConsumeInboxAction::Delete => {}
        }

        let select_sql = format!(
            "SELECT id FROM mem_events WHERE {} ORDER BY id ASC",
            conds.join(" AND ")
        );
        let target_ids: Vec<i64> = {
            let mut stmt = self.mem.prepare(&select_sql)?;
            let rows = stmt.query_map(rusqlite::params_from_iter(binds.iter()), |r| r.get(0))?;
            let mut v = Vec::new();
            for r in rows {
                v.push(r?);
            }
            v
        };

        if target_ids.is_empty() {
            return Ok(TestConsumption {
                affected_count: 0,
                watermark_id: req.up_to_id,
                action: req.action,
            });
        }

        let subscriptions = if req.action == ConsumeInboxAction::Delete {
            self.removal_update(&target_ids)?
        } else {
            None
        };
        let max_id = *target_ids.last().unwrap();
        let mut affected = 0u64;

        {
            let dtx = self.disk.transaction()?;
            let mtx = self.mem.transaction()?;
            match req.action {
                ConsumeInboxAction::MarkRead => {
                    for &id in &target_ids {
                        affected += dtx
                            .execute("UPDATE events SET consumed = 1 WHERE id = ?1", params![id])?
                            as u64;
                        mtx.execute(
                            "UPDATE mem_events SET consumed = 1 WHERE id = ?1",
                            params![id],
                        )?;
                    }
                }
                ConsumeInboxAction::Archive => {
                    for &id in &target_ids {
                        affected += dtx.execute(
                            "UPDATE events SET consumed = 1, archived = 1 WHERE id = ?1",
                            params![id],
                        )? as u64;
                        mtx.execute(
                            "UPDATE mem_events SET consumed = 1, archived = 1 WHERE id = ?1",
                            params![id],
                        )?;
                    }
                }
                ConsumeInboxAction::Delete => {
                    for &id in &target_ids {
                        affected +=
                            dtx.execute("DELETE FROM events WHERE id = ?1", params![id])? as u64;
                        mtx.execute("DELETE FROM fts_events WHERE event_id = ?1", params![id])?;
                        mtx.execute("DELETE FROM mem_events WHERE id = ?1", params![id])?;
                    }
                }
            }
            if let Some(data) = subscriptions {
                subscriptions::save(&dtx, &data)?;
            }
            dtx.commit()?;
            mtx.commit()?;
        }

        if req.action == ConsumeInboxAction::Delete && affected > 0 {
            let _ = self.disk.execute_batch("PRAGMA wal_checkpoint(TRUNCATE);");
        }

        Ok(TestConsumption {
            affected_count: affected,
            watermark_id: Some(req.up_to_id.map_or(max_id, |u| u.max(max_id))),
            action: req.action,
        })
    }

    fn handle_list_inbox(&self, req: InboxListRequest) -> Result<InboxListResult> {
        let limit = req.limit.clamp(1, 200) as usize;
        let fetch_limit = (limit + 1) as i64;
        let stats = self.handle_stats()?;

        let mut conds: Vec<String> = Vec::new();
        let mut binds: Vec<rusqlite::types::Value> = Vec::new();

        if let Some(ref q_raw) = req.query {
            let trimmed = q_raw.trim();
            if !trimmed.is_empty() {
                if trimmed.chars().count() >= 3 {
                    let escaped = format!("\"{}\"", trimmed.replace('"', "\"\""));
                    let like = format!("%{trimmed}%");
                    binds.push(rusqlite::types::Value::Text(escaped));
                    let fts_p = binds.len();
                    binds.push(rusqlite::types::Value::Text(like));
                    let like_p = binds.len();
                    conds.push(format!(
                        "(m.id IN (SELECT event_id FROM fts_events WHERE fts_events MATCH ?{fts_p}) OR m.sender LIKE ?{like_p} OR m.title LIKE ?{like_p} OR m.app_label LIKE ?{like_p} OR m.package LIKE ?{like_p})"
                    ));
                } else {
                    let like = format!("%{trimmed}%");
                    binds.push(rusqlite::types::Value::Text(like));
                    let p = binds.len();
                    conds.push(format!(
                        "(m.title LIKE ?{p} OR m.sender LIKE ?{p} OR m.text LIKE ?{p} OR m.app_label LIKE ?{p} OR m.package LIKE ?{p})"
                    ));
                }
            }
        }

        if let Some(pkg) = req
            .package
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            binds.push(rusqlite::types::Value::Text(pkg.to_string()));
            conds.push(format!("m.package = ?{}", binds.len()));
        }
        if let Some(src) = req.source {
            binds.push(rusqlite::types::Value::Text(src.as_str().to_string()));
            conds.push(format!("m.source = ?{}", binds.len()));
        }
        if !req.include_consumed {
            conds.push("m.consumed = 0 AND m.archived = 0".to_string());
        }
        for (condition, value) in [
            ("m.id >", req.after_id),
            ("m.captured_at_ms >=", req.since_ms),
            ("m.captured_at_ms <", req.until_ms),
            ("m.chat_group =", req.is_group.map(i64::from)),
        ] {
            if let Some(v) = value {
                binds.push(v.into());
                conds.push(format!("{condition} ?{}", binds.len()));
            }
        }
        if let Some(key) = req.thread_id {
            binds.push(key.into());
            conds.push(format!("m.local_thread = ?{}", binds.len()));
        }
        let mut having = String::new();
        if let Some(before_id) = req.before_id {
            binds.push(before_id.into());
            // Filtering before grouping would repeat older events from already listed threads.
            if req.group_by_thread {
                having = format!("HAVING MAX(m.id) < ?{}", binds.len());
            } else {
                conds.push(format!("m.id < ?{}", binds.len()));
            }
        }
        let filter = if conds.is_empty() {
            String::new()
        } else {
            format!("WHERE {}", conds.join(" AND "))
        };
        binds.push(fetch_limit.into());
        let n = binds.len();
        let mut items = Vec::new();
        let mut threads = None;
        let has_more;
        if req.group_by_thread {
            let sql = format!(
                "WITH groups AS (
                    SELECT MAX(m.id) AS latest, COUNT(*) AS total, SUM(m.consumed = 0) AS unread
                    FROM inbox_events m {filter} GROUP BY m.local_thread {having}
                    ORDER BY latest DESC LIMIT ?{n}
                 )
                 SELECT m.id, m.source, m.package, m.app_label, m.conv_key, m.title, m.sender,
                        substr(m.text, 1, 180), m.category, m.chat_group, m.posted_at_ms,
                        m.captured_at_ms, m.silently_dismissed, m.consumed, m.local_thread,
                        g.total, g.unread
                 FROM groups g JOIN inbox_events m ON m.id = g.latest ORDER BY g.latest DESC"
            );
            let mut stmt = self.mem.prepare(&sql)?;
            let mut rows = stmt
                .query_map(rusqlite::params_from_iter(binds.iter()), |r| {
                    Ok(InboxThread {
                        latest: row_to_stored_event(r)?,
                        thread_id: r.get(14)?,
                        count: r.get::<_, i64>(15)? as u64,
                        unread: r.get::<_, i64>(16)? as u64,
                    })
                })?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            has_more = rows.len() > limit;
            rows.truncate(limit);
            threads = Some(rows);
        } else {
            let sql = format!(
                "SELECT m.id, m.source, m.package, m.app_label, m.conv_key, m.title, m.sender,
                        m.text, m.category, m.chat_group, m.posted_at_ms, m.captured_at_ms,
                        m.silently_dismissed, m.consumed
                 FROM inbox_events m {filter} ORDER BY m.id DESC LIMIT ?{n}"
            );
            let mut stmt = self.mem.prepare(&sql)?;
            for row in stmt.query_map(
                rusqlite::params_from_iter(binds.iter()),
                row_to_stored_event,
            )? {
                items.push(row?);
            }
            has_more = items.len() > limit;
            items.truncate(limit);
        }
        Ok(InboxListResult {
            items,
            threads,
            has_more,
            total_events: stats.total_events,
            unread_events: stats.unread_events,
            latest_id: stats.latest_id,
        })
    }

    fn handle_delete_events(&mut self, req: InboxDeleteRequest) -> Result<InboxMutationResult> {
        let mut id_set = HashSet::new();
        let mut unique_ids = Vec::new();
        if let Some(single) = req.id
            && id_set.insert(single)
        {
            unique_ids.push(single);
        }
        if let Some(ref list) = req.ids {
            if list.len() > MAX_DELETE_IDS {
                bail!("delete_event accepts at most {MAX_DELETE_IDS} ids per call");
            }
            for &id in list {
                if id_set.insert(id) {
                    unique_ids.push(id);
                }
            }
        }
        if unique_ids.len() > MAX_DELETE_IDS {
            bail!("delete_event accepts at most {MAX_DELETE_IDS} ids per call");
        }
        let clean_pkg = req
            .package
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned);

        let mut ck_set = HashSet::new();
        let mut unique_conv_keys = Vec::new();
        if let Some(single) = req
            .conv_key
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            && ck_set.insert(single.to_string())
        {
            unique_conv_keys.push(single.to_string());
        }
        if let Some(ref list) = req.conv_keys {
            if list.len() > MAX_DELETE_CONV_KEYS {
                bail!("delete_event accepts at most {MAX_DELETE_CONV_KEYS} conv_keys per call");
            }
            for raw in list {
                let ck = raw.trim();
                if !ck.is_empty() && ck_set.insert(ck.to_string()) {
                    unique_conv_keys.push(ck.to_string());
                }
            }
        }
        if unique_conv_keys.len() > MAX_DELETE_CONV_KEYS {
            bail!("delete_event accepts at most {MAX_DELETE_CONV_KEYS} conv_keys per call");
        }

        if unique_ids.is_empty()
            && clean_pkg.is_none()
            && unique_conv_keys.is_empty()
            && req.thread_id.is_none()
        {
            bail!(
                "delete_event requires at least one selector: id, ids, package, thread_id, conv_key, or conv_keys"
            );
        }

        let mut conds: Vec<String> = Vec::new();
        let mut binds: Vec<rusqlite::types::Value> = Vec::new();
        if let Some(through) = req.through_id {
            anyhow::ensure!(
                req.thread_id.is_some() && through > 0,
                "INVALID_THREAD_SNAPSHOT"
            );
            binds.push(through.into());
            conds.push("source = 'notification'".to_owned());
            conds.push(format!("id <= ?{}", binds.len()));
        }
        if let Some(key) = req.thread_id {
            binds.push(key.into());
            conds.push(format!("local_thread = ?{}", binds.len()));
        }
        if !unique_ids.is_empty() {
            let mut placeholders = Vec::with_capacity(unique_ids.len());
            for id in &unique_ids {
                binds.push(rusqlite::types::Value::Integer(*id));
                placeholders.push(format!("?{}", binds.len()));
            }
            conds.push(format!("id IN ({})", placeholders.join(",")));
        }
        if let Some(pkg) = clean_pkg {
            binds.push(rusqlite::types::Value::Text(pkg));
            conds.push(format!("package = ?{}", binds.len()));
        }
        if !unique_conv_keys.is_empty() {
            let mut placeholders = Vec::with_capacity(unique_conv_keys.len());
            for ck in &unique_conv_keys {
                binds.push(rusqlite::types::Value::Text(ck.clone()));
                placeholders.push(format!("?{}", binds.len()));
            }
            conds.push(format!("conv_key IN ({})", placeholders.join(",")));
        }

        let select_sql = format!(
            "SELECT id FROM mem_events WHERE {} ORDER BY id ASC",
            conds.join(" AND ")
        );
        let target_ids: Vec<i64> = {
            let mut stmt = self.mem.prepare(&select_sql)?;
            let rows = stmt.query_map(rusqlite::params_from_iter(binds.iter()), |r| r.get(0))?;
            let mut v = Vec::new();
            for r in rows {
                v.push(r?);
            }
            v
        };

        let mut deleted = 0u64;
        if !target_ids.is_empty() {
            let subscriptions = self.removal_update(&target_ids)?;
            let dtx = self.disk.transaction()?;
            let mtx = self.mem.transaction()?;
            for &id in &target_ids {
                deleted += dtx.execute("DELETE FROM events WHERE id = ?1", params![id])? as u64;
                mtx.execute("DELETE FROM fts_events WHERE event_id = ?1", params![id])?;
                mtx.execute("DELETE FROM mem_events WHERE id = ?1", params![id])?;
            }
            if let Some(data) = subscriptions {
                subscriptions::save(&dtx, &data)?;
            }
            dtx.commit()?;
            mtx.commit()?;
            if deleted > 0 {
                let _ = self.disk.execute_batch("PRAGMA wal_checkpoint(TRUNCATE);");
            }
        }

        let stats = self.handle_stats()?;
        Ok(InboxMutationResult {
            deleted,
            total_events: stats.total_events,
            unread_events: stats.unread_events,
        })
    }

    fn handle_clear_inbox(&mut self, only_consumed: bool) -> Result<InboxMutationResult> {
        let deleted: u64 = if only_consumed {
            let target_ids: Vec<i64> = {
                let mut stmt = self
                    .mem
                    .prepare("SELECT id FROM mem_events WHERE consumed = 1 OR archived = 1")?;
                let rows = stmt.query_map([], |r| r.get(0))?;
                let mut v = Vec::new();
                for r in rows {
                    v.push(r?);
                }
                v
            };
            if target_ids.is_empty() {
                0
            } else {
                let subscriptions = self.removal_update(&target_ids)?;
                let dtx = self.disk.transaction()?;
                let mtx = self.mem.transaction()?;
                let mut count = 0u64;
                for &id in &target_ids {
                    count += dtx.execute("DELETE FROM events WHERE id = ?1", params![id])? as u64;
                    mtx.execute("DELETE FROM fts_events WHERE event_id = ?1", params![id])?;
                    mtx.execute("DELETE FROM mem_events WHERE id = ?1", params![id])?;
                }
                if let Some(data) = subscriptions {
                    subscriptions::save(&dtx, &data)?;
                }
                dtx.commit()?;
                mtx.commit()?;
                count
            }
        } else {
            let ids = self
                .mem
                .prepare("SELECT id FROM mem_events WHERE source='notification'")?
                .query_map([], |r| r.get(0))?
                .collect::<rusqlite::Result<Vec<i64>>>()?;
            let subscriptions = self.removal_update(&ids)?;
            let dtx = self.disk.transaction()?;
            let mtx = self.mem.transaction()?;
            if let Some(data) = subscriptions {
                subscriptions::save(&dtx, &data)?;
            }
            let count = dtx.execute("DELETE FROM events", [])? as u64;
            mtx.execute("DELETE FROM fts_events", [])?;
            mtx.execute("DELETE FROM mem_events", [])?;
            dtx.commit()?;
            mtx.commit()?;
            count
        };

        if deleted > 0 {
            let _ = self.disk.execute_batch("PRAGMA wal_checkpoint(TRUNCATE);");
        }
        let stats = self.handle_stats()?;
        Ok(InboxMutationResult {
            deleted,
            total_events: stats.total_events,
            unread_events: stats.unread_events,
        })
    }

    fn handle_purge(&mut self, cutoff_ms: i64, max_events: u64) -> Result<u64> {
        // Select the same rows for loss reporting and deletion, even if
        // capture timestamps and insertion order differ.
        let last = if max_events > 0 {
            self.disk.query_row(
                "SELECT id FROM events WHERE captured_at_ms>=?1 ORDER BY id DESC LIMIT 1 OFFSET ?2",
                params![cutoff_ms,i64::try_from(max_events).unwrap_or(i64::MAX)], |r|r.get::<_,i64>(0)).optional()?.unwrap_or(0)
        } else {
            0
        };
        let ids = self
            .disk
            .prepare("SELECT id FROM events WHERE captured_at_ms<?1 OR id<=?2")?
            .query_map(params![cutoff_ms, last], |r| r.get(0))?
            .collect::<rusqlite::Result<Vec<i64>>>()?;
        let deleted = ids.len() as u64;
        if deleted > 0 {
            let subscriptions = self.removal_update(&ids)?;
            let dtx = self.disk.transaction()?;
            if let Some(data) = subscriptions {
                subscriptions::save(&dtx, &data)?;
            }
            dtx.execute(
                "DELETE FROM events WHERE captured_at_ms<?1 OR id<=?2",
                params![cutoff_ms, last],
            )?;
            dtx.commit()?;
            let _ = self.disk.execute_batch("PRAGMA wal_checkpoint(TRUNCATE);");
            let tx = self.mem.transaction()?;
            tx.execute("DELETE FROM fts_events", [])?;
            tx.execute("DELETE FROM mem_events", [])?;
            tx.commit()?;
            self.hydrate_memory()?;
        }
        Ok(deleted)
    }

    fn handle_stats(&self) -> Result<StorageStats> {
        let (total, unread, latest): (i64, i64, i64) = self.mem.query_row(
            "SELECT COUNT(*), COALESCE(SUM(CASE WHEN consumed = 0 AND archived = 0 THEN 1 ELSE 0 END), 0), COALESCE(MAX(id), 0) FROM mem_events",
            [],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )?;
        Ok(StorageStats {
            total_events: total.max(0) as u64,
            unread_events: unread.max(0) as u64,
            latest_id: latest,
        })
    }
}

fn decrypt_payload_with_key(
    master_key: &[u8; 32],
    row_id: i64,
    salt: &[u8],
    nonce: &[u8],
    ciphertext: &[u8],
) -> Result<EncryptedEventPayload> {
    let nonce_arr: [u8; 12] = nonce
        .try_into()
        .map_err(|_| anyhow!("invalid nonce length"))?;
    let row_key = hkdf_sha384_aes256_key(master_key, salt, EVENT_HKDF_INFO)?;
    let aad = format!("events:{row_id}:v{SCHEMA_VER}");
    let plain = aes256_gcm_open(&row_key, &nonce_arr, aad.as_bytes(), ciphertext)?;
    let payload: EncryptedEventPayload = serde_json::from_slice(&plain)?;
    Ok(payload)
}

fn parse_event_source(s: &str) -> EventSource {
    match s {
        "share_intent" => EventSource::ShareIntent,
        "manual_note" => EventSource::ManualNote,
        _ => EventSource::Notification,
    }
}

fn compute_mcp_sender(
    anon_key: &[u8; 32],
    conv_key: &str,
    sender: &str,
    pseudonymize: bool,
) -> String {
    if pseudonymize && !sender.trim().is_empty() {
        phone_mcp_core::safety::pseudonymize_sender(anon_key, conv_key, sender)
    } else {
        sender.to_string()
    }
}

// Pins and per-agent grants use this opaque identity. Notes and shares
// each retain a single local history independent of their titles.
fn local_thread_id(
    anon_key: &[u8; 32],
    source: &EventSource,
    package: &str,
    conv_key: &str,
    title: &str,
) -> String {
    let (pkg, key) = if *source == EventSource::Notification {
        (package, if conv_key.is_empty() { title } else { conv_key })
    } else {
        ("", "")
    };
    let thread = hmac_sha384(
        anon_key,
        &[
            b"phone-mcp/local-thread/v1\0",
            source.as_str().as_bytes(),
            b"\0",
            pkg.as_bytes(),
            b"\0",
            key.as_bytes(),
        ],
    );
    phone_mcp_core::pqc::hex_encode(&thread[..16])
}

fn insert_mem_row(
    conn: &Connection,
    e: &StoredEvent,
    anon_key: &[u8; 32],
    pseudonymize: bool,
    archived: bool,
) -> rusqlite::Result<String> {
    // Old Capture versions sometimes included an unread count in both the
    // title and the conversation key. Preserve the original key for exact
    // local deletion, but group and display historical rows like live posts.
    let (title, key) = if e.source == EventSource::Notification {
        let title = crate::bridge_ipc::normalize_notif_title(&e.title);
        let key =
            crate::bridge_ipc::normalize_notif_conv_key(&e.package, &e.title, &title, &e.conv_key);
        (title, key)
    } else {
        (e.title.clone(), e.conv_key.clone())
    };
    let sender = if e.sender == e.title {
        &title
    } else {
        &e.sender
    };
    let local_thread = local_thread_id(anon_key, &e.source, &e.package, &key, &title);
    // Derive the complete remote projection here for both insertion and restart.
    // In direct chats the notification title and key often ARE the sender.
    let mcp_sender = compute_mcp_sender(anon_key, &key, sender, pseudonymize);
    let name = sender.trim();
    let private = pseudonymize
        && (!e.is_group || (!name.is_empty() && (title.contains(name) || key.contains(name))));
    let (mcp_title, mcp_conv_key) = if private {
        let digest = hmac_sha384(
            anon_key,
            &[
                b"phone-mcp/conversation/v1\0",
                e.package.as_bytes(),
                b"\0",
                key.as_bytes(),
            ],
        );
        let key = format!("chat_{}", phone_mcp_core::pqc::hex_encode(&digest[..16]));
        let title = if mcp_sender.is_empty() {
            key.clone()
        } else {
            mcp_sender.clone()
        };
        (title, key)
    } else {
        (title.clone(), key)
    };
    conn.execute(
        "INSERT OR REPLACE INTO mem_events (id, source, package, app_label, conv_key, title, sender, mcp_sender, text, category, is_group, posted_at_ms, captured_at_ms, silently_dismissed, consumed, archived, mcp_title, mcp_conv_key, local_thread)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17, ?18, ?19)",
        params![
            e.id,
            e.source.as_str(),
            e.package,
            e.app_label,
            e.conv_key,
            title,
            sender,
            mcp_sender,
            e.text,
            e.category,
            if e.is_group { 1i64 } else { 0i64 },
            e.posted_at_ms,
            e.captured_at_ms,
            if e.silently_dismissed { 1i64 } else { 0i64 },
            if e.consumed { 1i64 } else { 0i64 },
            if archived { 1i64 } else { 0i64 },
            mcp_title,
            mcp_conv_key,
            local_thread,
        ],
    )?;
    // Index `mcp_sender` (never raw real speaker when pseudonymize=true) so MCP FTS5 queries
    // cannot act as an oracle to deanonymize real group member names.
    conn.execute(
        "INSERT INTO fts_events (event_id, title, sender, text) VALUES (?1, ?2, ?3, ?4)",
        params![e.id, mcp_title, mcp_sender, e.text],
    )?;
    Ok(local_thread)
}

fn row_to_stored_event(r: &rusqlite::Row<'_>) -> rusqlite::Result<StoredEvent> {
    let source_str: String = r.get(1)?;
    Ok(StoredEvent {
        id: r.get(0)?,
        source: parse_event_source(&source_str),
        package: r.get(2)?,
        app_label: r.get(3)?,
        conv_key: r.get(4)?,
        title: r.get(5)?,
        sender: r.get(6)?,
        text: r.get(7)?,
        category: r.get(8)?,
        is_group: r.get::<_, i64>(9)? != 0,
        posted_at_ms: r.get(10)?,
        captured_at_ms: r.get(11)?,
        silently_dismissed: r.get::<_, i64>(12)? != 0,
        consumed: r.get::<_, i64>(13)? != 0,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[tokio::test]
    async fn encrypted_sqlite_ram_fts5_cjk_and_dedup() {
        let dir = tempdir().unwrap();
        let db_path = dir.path().join("events.db");
        let master = Zeroizing::new([0x42u8; 32]);

        let store = EventStore::open(db_path.clone(), master.clone(), 0).unwrap();
        let ev1 = NewEvent {
            source: EventSource::Notification,
            package: "com.tencent.mm".into(),
            app_label: "WeChat".into(),
            conv_key: "com.tencent.mm:tech_group".into(),
            title: "技术交流群".into(),
            sender: "User_a1b2c3d4".into(),
            text: "今天群里讨论了后量子加密方案".into(),
            category: Some("msg".into()),
            is_group: true,
            posted_at_ms: 1_700_000_000_000,
            captured_at_ms: 1_700_000_000_100,
            silently_dismissed: true,
            pseudonymize: false,
        };
        assert_eq!(
            store.insert_event(ev1.clone()).await.unwrap(),
            InsertOutcome::Inserted(1)
        );
        assert_eq!(
            store.insert_event(ev1).await.unwrap(),
            InsertOutcome::Duplicate(1)
        );

        let ev2 = NewEvent {
            source: EventSource::ShareIntent,
            package: "com.weread.app".into(),
            app_label: "WeRead".into(),
            conv_key: "share:weread".into(),
            title: "读书笔记".into(),
            sender: "self".into(),
            text: "Rust 异步运行时设计要点".into(),
            category: Some("share".into()),
            is_group: false,
            posted_at_ms: 1_700_000_010_000,
            captured_at_ms: 1_700_000_010_100,
            silently_dismissed: false,
            pseudonymize: false,
        };
        assert_eq!(
            store.insert_event(ev2).await.unwrap(),
            InsertOutcome::Inserted(2)
        );

        store.shutdown();
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        let raw = std::fs::read(&db_path).unwrap();
        assert!(
            !raw.windows("后量子".len())
                .any(|w| w == "后量子".as_bytes())
        );
        assert!(
            !raw.windows("技术交流群".len())
                .any(|w| w == "技术交流群".as_bytes())
        );

        let store2 = EventStore::open(db_path, master, 0).unwrap();
        let q3 = store2
            .query_notifications(EventQuery {
                fts_query: Some("后量子".into()),
                limit: 50,
                ..Default::default()
            })
            .await
            .unwrap();
        assert!(!q3.has_more);
        assert_eq!(q3.items.len(), 1);
        assert_eq!(q3.items[0].id, 1);

        let q2 = store2
            .query_notifications(EventQuery {
                fts_query: Some("读书".into()),
                limit: 50,
                ..Default::default()
            })
            .await
            .unwrap();
        assert_eq!(q2.items.len(), 1);
        assert_eq!(q2.items[0].id, 2);

        let page = store2
            .query_notifications(EventQuery {
                after_id: Some(1),
                limit: 50,
                ..Default::default()
            })
            .await
            .unwrap();
        assert_eq!(page.items.len(), 1);
        assert_eq!(page.items[0].id, 2);
        assert_eq!(page.next_after_id, Some(2));
        assert_eq!(page.latest_id, 2);

        let convs = store2
            .list_conversations(None, true, None, 20)
            .await
            .unwrap();
        assert_eq!(convs.len(), 2);

        let purged = store2
            .purge_older_than(1_700_000_005_000, 50_000)
            .await
            .unwrap();
        assert_eq!(purged, 1);
        assert_eq!(store2.stats().await.unwrap().total_events, 1);
        store2.shutdown();
    }

    #[tokio::test]
    async fn consume_inbox_mark_read_archive_and_delete_updates_disk_and_fts() {
        let dir = tempdir().unwrap();
        let db_path = dir.path().join("consume.db");
        let master = Zeroizing::new([0x44u8; 32]);
        let store = EventStore::open(db_path.clone(), master.clone(), 0).unwrap();

        for (idx, txt) in ["消息一号后量子", "消息二号后量子", "消息三号后量子"]
            .iter()
            .enumerate()
        {
            store
                .insert_event(NewEvent {
                    source: EventSource::Notification,
                    package: "com.tencent.mm".into(),
                    app_label: "WeChat".into(),
                    conv_key: "chat:1".into(),
                    title: "群".into(),
                    sender: "User_1".into(),
                    text: (*txt).into(),
                    category: None,
                    is_group: true,
                    posted_at_ms: 1_700_000_000_000 + (idx as i64) * 10_000,
                    captured_at_ms: 1_700_000_000_000 + (idx as i64) * 10_000,
                    silently_dismissed: false,
                    pseudonymize: false,
                })
                .await
                .unwrap();
        }

        // 1. MarkRead id 1
        let r1 = store
            .consume_inbox(ConsumeInboxRequest {
                up_to_id: Some(1),
                ids: None,
                package: None,
                conv_key: None,
                action: ConsumeInboxAction::MarkRead,
            })
            .await
            .unwrap();
        assert_eq!(r1.affected_count, 1);
        let unread = store
            .query_notifications(EventQuery {
                limit: 10,
                ..Default::default()
            })
            .await
            .unwrap();
        assert_eq!(unread.items.len(), 2);

        // 2. Archive id 2
        let r2 = store
            .consume_inbox(ConsumeInboxRequest {
                up_to_id: None,
                ids: Some(vec![2]),
                package: Some("com.tencent.mm".into()),
                conv_key: Some("chat:1".into()),
                action: ConsumeInboxAction::Archive,
            })
            .await
            .unwrap();
        assert_eq!(r2.affected_count, 1);

        // 3. Delete id 3 -> disappears from both disk SQLite and :memory: FTS5
        let r3 = store
            .consume_inbox(ConsumeInboxRequest {
                up_to_id: None,
                ids: Some(vec![3]),
                package: None,
                conv_key: None,
                action: ConsumeInboxAction::Delete,
            })
            .await
            .unwrap();
        assert_eq!(r3.affected_count, 1);
        let fts_del = store
            .query_notifications(EventQuery {
                fts_query: Some("三号后量子".into()),
                include_consumed: true,
                limit: 10,
                ..Default::default()
            })
            .await
            .unwrap();
        assert!(fts_del.items.is_empty());

        // Re-open from disk -> id 3 gone, id 1 & 2 persisted as consumed/archived
        store.shutdown();
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        let store2 = EventStore::open(db_path, master, 0).unwrap();
        assert_eq!(store2.stats().await.unwrap().total_events, 2);
        assert_eq!(store2.stats().await.unwrap().unread_events, 0);
        store2.shutdown();
    }

    #[tokio::test]
    async fn rolling_and_timestamped_notifications_keep_distinct_repeats_and_search_bounds() {
        let dir = tempfile::tempdir().unwrap();
        let store =
            EventStore::open(dir.path().join("events.db"), Zeroizing::new([2; 32]), 0).unwrap();
        let event = |text: &str, ms: i64| {
            NewEvent::builder()
                .source(EventSource::Notification)
                .package("example.chat".into())
                .app_label("Chat".into())
                .conv_key("group".into())
                .title("Study".into())
                .sender("Pat".into())
                .text(text.into())
                .is_group(true)
                .posted_at_ms(ms)
                .captured_at_ms(ms)
                .build()
        };
        let set = |list: &[&str], ms| list.iter().map(|s| event(s, ms)).collect();
        assert_eq!(
            store
                .insert_notification(set(&["a", "b", "b"], 1000), true)
                .await
                .unwrap(),
            3
        );
        assert_eq!(
            store
                .insert_notification(set(&["b", "b", "c"], 2000), true)
                .await
                .unwrap(),
            1
        );
        assert_eq!(
            store
                .insert_notification(set(&["b", "b", "c"], 3000), true)
                .await
                .unwrap(),
            0
        );
        assert_eq!(
            store
                .insert_notification(vec![event("c", 2000), event("c", 2010)], false)
                .await
                .unwrap(),
            1
        );
        let q = InboxListRequest {
            since_ms: Some(2000),
            until_ms: Some(2010),
            query: Some("Pat".into()),
            is_group: Some(true),
            ..Default::default()
        };
        let rows = store.list_inbox(q.clone()).await.unwrap().items;
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].id, 4);
        assert!(
            store
                .list_inbox(InboxListRequest {
                    is_group: Some(false),
                    ..q
                })
                .await
                .unwrap()
                .items
                .is_empty()
        );
        let delta = store
            .list_inbox(InboxListRequest {
                after_id: Some(4),
                ..Default::default()
            })
            .await
            .unwrap();
        assert_eq!(delta.items.len(), 1);
        assert_eq!(delta.items[0].id, 5);
        assert_eq!(store.purge_older_than(1500, 1).await.unwrap(), 4);
        assert_eq!(store.stats().await.unwrap().total_events, 1);
        store.shutdown();
    }

    #[tokio::test]
    async fn manager_pages_threads_before_events_and_deletes_only_the_selected_history() {
        let dir = tempdir().unwrap();
        let store =
            EventStore::open(dir.path().join("events.db"), Zeroizing::new([0x78; 32]), 0).unwrap();
        for id in 1..=126_i64 {
            let key = if id == 2 { "second" } else { "first" };
            let event = NewEvent::builder()
                .source(EventSource::Notification)
                .package("example.chat".into())
                .app_label("Messenger".into())
                .conv_key(key.into())
                .title("Shared label".into())
                .sender("sender".into())
                .text(format!("{} {id}", "文".repeat(300)))
                .posted_at_ms(1_700_000_000_000 + id)
                .captured_at_ms(1_700_000_000_000 + id)
                .build();
            store.insert_event(event).await.unwrap();
        }
        let request = InboxListRequest {
            group_by_thread: true,
            limit: 1,
            ..Default::default()
        };
        let first = store.list_inbox(request.clone()).await.unwrap();
        assert!(first.has_more);
        let thread = first.threads.unwrap().pop().unwrap();
        assert_eq!(thread.count, 125);
        assert_eq!(thread.unread, 125);
        assert_eq!(thread.latest.text.chars().count(), 180);
        assert_eq!(thread.thread_id.len(), 32);
        let second = store
            .list_inbox(InboxListRequest {
                before_id: Some(thread.latest.id),
                ..request
            })
            .await
            .unwrap();
        assert!(!second.has_more);
        let second = second.threads.unwrap().pop().unwrap();
        assert_eq!(second.latest.id, 2);
        assert_ne!(thread.thread_id, second.thread_id);
        let history = InboxListRequest {
            thread_id: Some(thread.thread_id.clone()),
            limit: 120,
            ..Default::default()
        };
        let head = store.list_inbox(history.clone()).await.unwrap();
        assert_eq!(head.items.len(), 120);
        assert!(head.has_more);
        assert!(head.items[0].text.chars().count() > 300);
        let rest = store
            .list_inbox(InboxListRequest {
                before_id: Some(head.items.last().unwrap().id),
                ..history
            })
            .await
            .unwrap();
        assert_eq!(rest.items.len(), 5);
        assert!(!rest.has_more);
        assert!(rest.items.iter().all(|ev| ev.id != 2));
        let result = store
            .delete_events(InboxDeleteRequest {
                thread_id: Some(thread.thread_id),
                ..Default::default()
            })
            .await
            .unwrap();
        assert_eq!(result.deleted, 125);
        assert_eq!(
            store.list_inbox(Default::default()).await.unwrap().items[0].id,
            2
        );
        store.shutdown();
    }

    #[tokio::test]
    async fn list_inbox_delete_events_and_clear_inbox_support_filters_and_bon_builders() {
        let dir = tempdir().unwrap();
        let db_path = dir.path().join("inbox_mgmt.db");
        let master = Zeroizing::new([0x47u8; 32]);
        let store = EventStore::open(db_path.clone(), master.clone(), 0).unwrap();

        // Exercise bon::Builder on NewEvent and EventQuery
        let e1 = NewEvent::builder()
            .source(EventSource::Notification)
            .package("com.tencent.mm".into())
            .app_label("微信".into())
            .conv_key("wx:1".into())
            .title("产品群".into())
            .sender("User_1".into())
            .text("下午三点同步 Phase 5 进展".into())
            .posted_at_ms(1_700_000_001_000)
            .captured_at_ms(1_700_000_001_100)
            .build();
        let e2 = NewEvent::builder()
            .source(EventSource::ShareIntent)
            .package("com.weread.app".into())
            .app_label("微信读书".into())
            .conv_key("share:weread".into())
            .title("书摘".into())
            .sender("self".into())
            .text("关于极客工程美学的摘录".into())
            .posted_at_ms(1_700_000_002_000)
            .captured_at_ms(1_700_000_002_100)
            .build();
        let e3 = NewEvent::builder()
            .source(EventSource::ManualNote)
            .package("manual".into())
            .app_label("随手记".into())
            .conv_key("manual:inbox".into())
            .title("备忘".into())
            .sender("self".into())
            .text("买咖啡豆".into())
            .posted_at_ms(1_700_000_003_000)
            .captured_at_ms(1_700_000_003_100)
            .build();

        assert_eq!(
            store.insert_event(e1).await.unwrap(),
            InsertOutcome::Inserted(1)
        );
        assert_eq!(
            store.insert_event(e2).await.unwrap(),
            InsertOutcome::Inserted(2)
        );
        assert_eq!(
            store.insert_event(e3).await.unwrap(),
            InsertOutcome::Inserted(3)
        );

        // Mark event 1 read
        store
            .consume_inbox(ConsumeInboxRequest {
                up_to_id: Some(1),
                ids: None,
                package: None,
                conv_key: None,
                action: ConsumeInboxAction::MarkRead,
            })
            .await
            .unwrap();

        // Newest-first pagination with limit=2 -> [3, 2], has_more=true
        let page1 = store
            .list_inbox(InboxListRequest {
                after_id: None,
                since_ms: None,
                until_ms: None,
                is_group: None,
                group_by_thread: false,
                thread_id: None,
                package: None,
                source: None,
                query: None,
                include_consumed: true,
                before_id: None,
                limit: 2,
            })
            .await
            .unwrap();
        assert_eq!(
            page1.items.iter().map(|e| e.id).collect::<Vec<_>>(),
            vec![3, 2]
        );
        assert!(page1.has_more);
        assert_eq!(page1.total_events, 3);
        assert_eq!(page1.unread_events, 2);
        assert_eq!(page1.latest_id, 3);

        // Next page with before_id=2 -> [1], has_more=false
        let page2 = store
            .list_inbox(InboxListRequest {
                after_id: None,
                since_ms: None,
                until_ms: None,
                is_group: None,
                group_by_thread: false,
                thread_id: None,
                package: None,
                source: None,
                query: None,
                include_consumed: true,
                before_id: Some(2),
                limit: 2,
            })
            .await
            .unwrap();
        assert_eq!(
            page2.items.iter().map(|e| e.id).collect::<Vec<_>>(),
            vec![1]
        );
        assert!(!page2.has_more);

        // Filter by source=ShareIntent & FTS query
        let filtered = store
            .list_inbox(InboxListRequest {
                after_id: None,
                since_ms: None,
                until_ms: None,
                is_group: None,
                group_by_thread: false,
                thread_id: None,
                package: None,
                source: Some(EventSource::ShareIntent),
                query: Some("极客工程".into()),
                include_consumed: true,
                before_id: None,
                limit: 50,
            })
            .await
            .unwrap();
        assert_eq!(filtered.items.len(), 1);
        assert_eq!(filtered.items[0].id, 2);

        // Exercise EventQuery::builder()
        let bq = store
            .query_notifications(
                EventQuery::builder()
                    .fts_query("咖啡".into())
                    .include_consumed(true)
                    .build(),
            )
            .await
            .unwrap();
        assert_eq!(bq.items.len(), 1);
        assert_eq!(bq.items[0].id, 3);

        // DeleteEvent rejects empty selectors, >200 ids, & >50 conv_keys
        assert!(
            store
                .delete_events(InboxDeleteRequest::default())
                .await
                .is_err()
        );
        assert!(
            store
                .delete_events(InboxDeleteRequest {
                    ids: Some((1..=201).collect()),
                    ..Default::default()
                })
                .await
                .is_err()
        );
        assert!(
            store
                .delete_events(InboxDeleteRequest {
                    conv_keys: Some((1..=51).map(|i| format!("pkg:ck_{i}")).collect()),
                    ..Default::default()
                })
                .await
                .is_err()
        );

        // Insert fragmented legacy thread rows + verify delete_events(conv_keys) deletes all & cleans FTS/disk
        for (idx, ck) in [
            "com.tencent.mobileqq:Dev 交流群",
            "com.tencent.mobileqq:Dev 交流群(2条新消息)",
            "com.tencent.mobileqq:Dev 交流群（3条消息）",
        ]
        .into_iter()
        .enumerate()
        {
            store
                .insert_event(
                    NewEvent::builder()
                        .source(EventSource::Notification)
                        .package("com.tencent.mobileqq".into())
                        .app_label("QQ".into())
                        .conv_key(ck.into())
                        .title("Dev 交流群".into())
                        .sender("User_a".into())
                        .text(format!("并行计算消息 #{idx}"))
                        .posted_at_ms(1_700_000_010_000 + idx as i64 * 1000)
                        .captured_at_ms(1_700_000_010_100 + idx as i64 * 1000)
                        .build(),
                )
                .await
                .unwrap();
        }
        let del_thread = store
            .delete_events(InboxDeleteRequest {
                conv_key: Some("com.tencent.mobileqq:Dev 交流群".into()),
                conv_keys: Some(vec![
                    "com.tencent.mobileqq:Dev 交流群(2条新消息)".into(),
                    "com.tencent.mobileqq:Dev 交流群（3条消息）".into(),
                ]),
                ..Default::default()
            })
            .await
            .unwrap();
        assert_eq!(del_thread.deleted, 3);
        assert_eq!(del_thread.total_events, 3);
        let after_del_fts = store
            .query_notifications(
                EventQuery::builder()
                    .fts_query("并行计算".into())
                    .include_consumed(true)
                    .build(),
            )
            .await
            .unwrap();
        assert!(after_del_fts.items.is_empty());

        // Delete event 2 by id -> cleans disk + FTS
        let del2 = store
            .delete_events(InboxDeleteRequest {
                id: Some(2),
                ..Default::default()
            })
            .await
            .unwrap();
        assert_eq!(del2.deleted, 1);
        assert_eq!(del2.total_events, 2);
        assert_eq!(del2.unread_events, 1);

        // Clear only_consumed removes event 1, keeps unread event 3
        let clr_consumed = store.clear_inbox(true).await.unwrap();
        assert_eq!(clr_consumed.deleted, 1);
        assert_eq!(clr_consumed.total_events, 1);
        assert_eq!(clr_consumed.unread_events, 1);

        // Clear all removes remaining event 3 cleanly
        let clr_all = store.clear_inbox(false).await.unwrap();
        assert_eq!(clr_all.deleted, 1);
        assert_eq!(clr_all.total_events, 0);
        assert_eq!(clr_all.unread_events, 0);

        store.shutdown();
    }

    #[tokio::test]
    async fn mcp_read_time_pseudonymization_preserves_real_sender_for_prism_across_restart() {
        let dir = tempdir().unwrap();
        let db_path = dir.path().join("pseudo_read.db");
        let master = Zeroizing::new([0x51u8; 32]);
        let store = EventStore::open(db_path.clone(), master.clone(), 0).unwrap();

        let id1 = match store
            .insert_event(
                NewEvent::builder()
                    .source(EventSource::Notification)
                    .package("com.tencent.mobileqq".into())
                    .app_label("QQ".into())
                    .conv_key("com.tencent.mobileqq:Dev 交流群".into())
                    .title("Dev 交流群".into())
                    .sender("张伟明".into())
                    .text("今天把内核编译优化好了".into())
                    .is_group(true)
                    .posted_at_ms(1_700_000_001_000)
                    .captured_at_ms(1_700_000_001_100)
                    .pseudonymize(true)
                    .build(),
            )
            .await
            .unwrap()
        {
            InsertOutcome::Inserted(id) | InsertOutcome::Duplicate(id) => id,
        };
        assert_eq!(id1, 1);

        // 1. Offline Prism `list_inbox` sees real speaker name AND can search by real speaker name!
        let inbox = store
            .list_inbox(InboxListRequest {
                after_id: None,
                since_ms: None,
                until_ms: None,
                is_group: None,
                group_by_thread: false,
                thread_id: None,
                package: None,
                source: None,
                query: Some("张伟明".into()),
                include_consumed: true,
                before_id: None,
                limit: 20,
            })
            .await
            .unwrap();
        assert_eq!(inbox.items.len(), 1);
        assert_eq!(inbox.items[0].sender, "张伟明");

        // 2. MCP read paths ALL see deterministic `User_xxxxxxxx` and NEVER leak "张伟明"
        let mcp_q = store
            .query_notifications(
                EventQuery::builder()
                    .fts_query("内核编译".into())
                    .include_consumed(true)
                    .build(),
            )
            .await
            .unwrap();
        assert_eq!(mcp_q.items.len(), 1);
        let pseudo = mcp_q.items[0].sender.clone();
        assert!(
            pseudo.starts_with("User_") && pseudo.len() == 13,
            "got {pseudo}"
        );
        assert_ne!(pseudo, "张伟明");

        let mcp_convs = store
            .list_conversations(None, true, None, 20)
            .await
            .unwrap();
        assert_eq!(mcp_convs.len(), 1);
        assert_eq!(mcp_convs[0].last_sender, pseudo);

        let mcp_thread = store
            .get_conversation("com.tencent.mobileqq:Dev 交流群".into(), 20)
            .await
            .unwrap();
        assert_eq!(mcp_thread.len(), 1);
        assert_eq!(mcp_thread[0].sender, pseudo);

        // 3. MCP FTS5 / LIKE search for the real speaker name MUST NOT act as a deanonymization oracle!
        let oracle_3 = store
            .query_notifications(
                EventQuery::builder()
                    .fts_query("张伟明".into())
                    .include_consumed(true)
                    .build(),
            )
            .await
            .unwrap();
        assert!(oracle_3.items.is_empty());
        let oracle_2 = store
            .query_notifications(
                EventQuery::builder()
                    .fts_query("张伟".into())
                    .include_consumed(true)
                    .build(),
            )
            .await
            .unwrap();
        assert!(oracle_2.items.is_empty());

        // 4. Restart & re-hydrate from encrypted SQLite -> preserves BOTH real sender (Prism) AND identical pseudonym (MCP)!
        store.shutdown();
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        let store2 = EventStore::open(db_path, master, 0).unwrap();
        let inbox2 = store2
            .list_inbox(InboxListRequest {
                after_id: None,
                since_ms: None,
                until_ms: None,
                is_group: None,
                group_by_thread: false,
                thread_id: None,
                package: None,
                source: None,
                query: None,
                include_consumed: true,
                before_id: None,
                limit: 20,
            })
            .await
            .unwrap();
        assert_eq!(inbox2.items[0].sender, "张伟明");
        let mcp_q2 = store2
            .query_notifications(EventQuery::builder().include_consumed(true).build())
            .await
            .unwrap();
        assert_eq!(mcp_q2.items[0].sender, pseudo);
        store2.shutdown();
    }
}
