//! Dedicated read-only projection for an explicit set of notification threads.
//! Never expose the local inbox DTO, global event IDs, search index or totals.
mod cursor;
pub(crate) mod subscriptions;

use super::DbCmd;
use super::{EventStore, StorageActor};
use anyhow::{Result, ensure};
use cursor::{Cursors, Position};
use phone_mcp_core::{config::IdentityPolicy, safety};
use rusqlite::{OptionalExtension, params};
use schemars::JsonSchema;
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::sync::broadcast;
#[cfg(test)]
use tokio::sync::oneshot;

// Filter before pagination, and never widen a prior marked-only grant.
// local_thread already binds notification source, package and normalized key.
// The witness is always an explicitly marked group post, never another guess.
const SHARED_ROWS: &str = "
    FROM inbox_events m LEFT JOIN mem_events witness ON witness.id=m.group_evidence_id
    WHERE m.source='notification' AND m.local_thread=?1 AND m.captured_at_ms<=?3
      AND CASE ?2 WHEN 'g_' THEN m.is_group
                  WHEN 'r_' THEN witness.captured_at_ms<=?3
                  WHEN 'c_' THEN NOT m.chat_group
                  ELSE 0 END";

// A joining consumer starts after a reviewed checkpoint. This is a fixed
// history boundary, independent of future acknowledgements or owner resets.
// Old "from now" grants retain their separate insertion-time restriction.
#[derive(Clone, Copy, serde::Serialize, Deserialize)]
#[serde(untagged)]
enum ReadFloor {
    Inserted(i64),
    Checkpoint { inserted: i64, after: Position },
}

impl ReadFloor {
    fn inserted(self) -> i64 {
        match self {
            Self::Inserted(row) | Self::Checkpoint { inserted: row, .. } => row,
        }
    }

    fn after(self) -> Position {
        match self {
            Self::Inserted(_) => Position::default(),
            Self::Checkpoint { after, .. } => after,
        }
    }

    fn permits(self, pos: Position) -> bool {
        pos.row > self.inserted() && pos > self.after()
    }
}

#[derive(Clone, Default, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct ReadMessages {
    /// Exact opaque ID from list_shared_conversations. Never pass a name here.
    pub conversation_id: String,
    /// Use binding_id from list_shared_conversations when a chat is available in more than one task.
    #[serde(default, deserialize_with = "subscriptions::explicit_value")]
    #[schemars(with = "String", skip_serializing_if = "Option::is_none")]
    pub binding_id: Option<String>,
    /// Optional inclusive lower bound on notification time in UTC epoch milliseconds.
    pub since_ms: Option<i64>,
    /// Optional exclusive upper bound on notification time in UTC epoch milliseconds.
    pub until_ms: Option<i64>,
    /// For older pages, reuse the first page's snapshot_ms.
    pub snapshot_ms: Option<i64>,
    /// Use next_offset from the previous page, keeping the other filters unchanged.
    #[serde(default)]
    pub offset: u32,
    /// Number of messages, default 50 and maximum 100.
    pub limit: Option<u32>,
    /// Case-insensitive literal substring in masked message text only. No wildcards.
    #[schemars(length(min = 1, max = 128))]
    pub query: Option<String>,
    /// Opaque cursor from list_shared_conversations or a previous read of this chat.
    /// Return newly visible captures in order. Do not combine with snapshot_ms or offset.
    pub after_cursor: Option<String>,
    /// With after_cursor, wait this long for a match. Default 0. Timeout never consumes anything.
    #[schemars(range(max = 30000))]
    pub wait_ms: Option<u32>,
}

impl ReadMessages {
    pub(crate) fn validate(&self) -> Result<(), &'static str> {
        if self
            .query
            .as_ref()
            .is_some_and(|q| q.trim().is_empty() || q.chars().count() > 128)
        {
            return Err("query must contain 1 to 128 characters");
        }
        if matches!((self.since_ms, self.until_ms), (Some(a), Some(b)) if a >= b) {
            return Err("since_ms must precede until_ms");
        }
        if self.after_cursor.is_some() && (self.snapshot_ms.is_some() || self.offset != 0) {
            return Err("after_cursor cannot be combined with snapshot_ms or offset");
        }
        let wait = self.wait_ms.unwrap_or(0);
        if wait > 30_000 || (wait > 0 && self.after_cursor.is_none()) {
            return Err("wait_ms requires after_cursor and must not exceed 30000");
        }
        Ok(())
    }
}

// Notifications carry no message content. Lag means re-read the database,
// never assume that an event was delivered or belongs to a particular grant.
pub(crate) struct Arrivals(broadcast::Receiver<String>);

impl Arrivals {
    pub(crate) async fn changed(&mut self, grant: &str) {
        while let Ok(thread) = self.0.recv().await {
            if grant.get(2..) == Some(thread.as_str()) {
                break;
            }
        }
    }
}

impl EventStore {
    pub(crate) fn subscribe_messages(&self) -> Arrivals {
        Arrivals(self.arrivals.subscribe())
    }

    #[cfg(test)]
    pub(crate) async fn shared_messages(
        &self,
        pin: &[u8; 48],
        policy: IdentityPolicy,
        read: Option<ReadMessages>,
    ) -> Result<Value> {
        let (reply, rx) = oneshot::channel();
        self.tx
            .send(DbCmd::Shared {
                pin: *pin,
                policy,
                read,
                reply,
            })
            .map_err(|_| anyhow::anyhow!("storage unavailable"))?;
        rx.await?
    }
}

impl StorageActor {
    #[cfg(test)]
    pub(super) fn shared_messages(
        &self,
        pin: &[u8; 48],
        policy: &IdentityPolicy,
        read: Option<ReadMessages>,
    ) -> Result<Value> {
        policy.validate()?;
        ensure!(!policy.shared_threads.is_empty(), "no shared conversations");
        let cursors = Cursors::new(&self.master_key, pin)?;
        match read {
            None => self.list_shared(&cursors, policy),
            Some(req) => self.read_shared(&cursors, policy, req),
        }
    }

    #[cfg(test)]
    fn list_shared(&self, cursors: &Cursors, policy: &IdentityPolicy) -> Result<Value> {
        self.list_scoped(cursors, policy, &Default::default(), None)
    }

    fn list_scoped(
        &self,
        cursors: &Cursors,
        policy: &IdentityPolicy,
        floors: &std::collections::BTreeMap<String, ReadFloor>,
        binding: Option<&str>,
    ) -> Result<Value> {
        let mut query = self.mem.prepare(&format!(
            "SELECT m.package, COALESCE(witness.mcp_title,m.mcp_title), m.sender, m.posted_at_ms, m.id
             {SHARED_ROWS} AND m.id>?4 AND (max(m.id,coalesce(witness.id,m.id)),m.id)>(?5,?6) ORDER BY m.id DESC LIMIT 1"
        ))?;
        let now = crate::state::now_epoch_ms();
        let mut conversations = Vec::new();
        for id in &policy.shared_threads {
            let (kind, thread) = id.split_at(2);
            let group = kind != "c_";
            let floor = floors.get(id).copied().unwrap_or(ReadFloor::Inserted(0));
            let row = query
                .query_row(
                    params![
                        thread,
                        kind,
                        now,
                        floor.inserted(),
                        floor.after().visible,
                        floor.after().row
                    ],
                    |r| {
                        Ok((
                            r.get::<_, String>(0)?,
                            r.get::<_, String>(1)?,
                            r.get::<_, String>(2)?,
                            r.get::<_, i64>(3)?,
                            r.get::<_, i64>(4)?,
                        ))
                    },
                )
                .optional()?;
            let Some((pkg, title, sender, last_ms, latest)) = row else {
                continue;
            };
            if safety::is_capture_denied_package(&pkg) || !policy.message_allows(&pkg) {
                continue;
            }
            let label = if group
                && !title.is_empty()
                && (sender.trim().is_empty() || !title.contains(sender.trim()))
            {
                safety::redact_sensitive_text(&title)
            } else {
                safety::pseudonymize_sender(&self.anon_key, id, "conversation")
            };
            let context = binding
                .map(|b| format!("{b}/{id}"))
                .unwrap_or_else(|| id.clone());
            conversations.push(
                json!({"conversation_id":id, "title":label, "is_group":group,
                "package":pkg,"last_posted_at_ms":last_ms,
                "binding_id":binding,"cursor":cursors.encode(&context, Position::tail(latest))?}),
            );
        }
        Ok(json!({"conversations": conversations}))
    }

    #[cfg(test)]
    fn read_shared(
        &self,
        cursors: &Cursors,
        policy: &IdentityPolicy,
        req: ReadMessages,
    ) -> Result<Value> {
        self.read_scoped(cursors, policy, req, ReadFloor::Inserted(0), i64::MAX)
    }

    fn read_scoped(
        &self,
        cursors: &Cursors,
        policy: &IdentityPolicy,
        req: ReadMessages,
        floor: ReadFloor,
        through: i64,
    ) -> Result<Value> {
        req.validate().map_err(anyhow::Error::msg)?;
        let id = &req.conversation_id;
        ensure!(
            policy.shared_threads.contains(id),
            "conversation unavailable"
        );
        let (kind, thread) = id.split_at(2);
        let context = req
            .binding_id
            .as_ref()
            .map(|b| format!("{b}/{id}"))
            .unwrap_or_else(|| id.clone());
        let after = req
            .after_cursor
            .as_deref()
            .map(|s| cursors.decode(&context, s))
            .transpose()?;
        let now = crate::state::now_epoch_ms();
        let snapshot = req.snapshot_ms.unwrap_or(now).min(now);
        let limit = req.limit.unwrap_or(50).clamp(1, 100) as usize;
        let check_package = |pkg: &str| {
            ensure!(
                !safety::is_capture_denied_package(pkg) && policy.message_allows(pkg),
                "conversation unavailable"
            );
            Ok::<_, anyhow::Error>(())
        };
        // A watermark belongs to this chat only. It must also advance past
        // non-matching posts so a keyword watch never re-scans the full history.
        let tail = self
            .mem
            .query_row(
                &format!("SELECT m.package,m.id {SHARED_ROWS} AND m.id>?4 AND max(m.id,coalesce(witness.id,m.id))<=?5
                    AND (max(m.id,coalesce(witness.id,m.id)),m.id)>(?6,?7) ORDER BY m.id DESC LIMIT 1"),
                params![thread, kind, snapshot,floor.inserted(),through,floor.after().visible,floor.after().row],
                |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?)),
            )
            .optional()?;
        let latest = if let Some((pkg, row)) = tail {
            check_package(&pkg)?;
            Position::tail(row)
        } else {
            Position::default()
        };
        let start = after.unwrap_or_default();
        let anchor_missing = after.is_some()
            && start.row != 0
            && start != latest
            && floor.permits(start)
            && !self.mem.query_row(
                &format!(
                    "SELECT EXISTS(SELECT 1 {SHARED_ROWS} AND m.id=?4
                    AND max(m.id,coalesce(witness.id,m.id))=?5 AND m.id>?6)"
                ),
                params![
                    thread,
                    kind,
                    snapshot,
                    start.row,
                    start.visible,
                    floor.inserted()
                ],
                |r| r.get::<_, bool>(0),
            )?;
        let mut next = latest;
        let mut messages = Vec::new();
        let mut more = false;
        if after.is_none() || start < latest {
            // A newly marked group post can make earlier rows eligible. Use
            // (first evidence or insertion, row) to break ties across pages.
            let order = match (after, kind) {
                (Some(_), "r_") => {
                    "AND (max(m.id,coalesce(witness.id,m.id)),m.id) > (?6,?7)
                    ORDER BY max(m.id,coalesce(witness.id,m.id)),m.id"
                }
                (Some(_), _) => "AND m.id>?6 ORDER BY m.id",
                (None, _) => "ORDER BY m.id DESC",
            };
            // Ordinary history keeps indexed SQL pagination. Text filtering
            // must happen after masking, so count only matching rows there.
            let needle = req.query.as_ref().map(|q| q.to_lowercase());
            let (sql_limit, sql_offset, mut skip) = if needle.is_some() {
                (-1, 0, req.offset)
            } else {
                (limit as i64 + 1, req.offset, 0)
            };
            let mut query = self.mem.prepare(&format!(
                "SELECT m.package,m.sender,m.text,m.posted_at_ms,m.id,max(m.id,coalesce(witness.id,m.id))
                 {SHARED_ROWS} AND (?4 IS NULL OR m.posted_at_ms>=?4)
                 AND (?5 IS NULL OR m.posted_at_ms<?5) AND m.id>?10 AND max(m.id,coalesce(witness.id,m.id))<=?11
                 AND (max(m.id,coalesce(witness.id,m.id)),m.id)>(?12,?13) {order} LIMIT ?8 OFFSET ?9"
            ))?;
            let mut rows = query.query(params![
                thread,
                kind,
                snapshot,
                req.since_ms,
                req.until_ms,
                start.visible,
                start.row,
                sql_limit,
                sql_offset,
                floor.inserted(),
                through,
                floor.after().visible,
                floor.after().row,
            ])?;
            while let Some(row) = rows.next()? {
                check_package(&row.get::<_, String>(0)?)?;
                // Never match against private sender names or unredacted text.
                let sender = row.get::<_, String>(1)?;
                let sender = sender.trim();
                let alias = safety::pseudonymize_sender(&self.anon_key, id, sender);
                let mut body: String = row.get(2)?;
                if !sender.is_empty() {
                    body = body.replace(sender, &alias);
                }
                let text = safety::redact_sensitive_text(&body);
                if needle
                    .as_ref()
                    .is_some_and(|q| !text.to_lowercase().contains(q))
                {
                    continue;
                }
                if skip != 0 {
                    skip -= 1;
                    continue;
                }
                if messages.len() == limit {
                    more = true;
                    break;
                }
                next = Position {
                    row: row.get(4)?,
                    visible: row.get(5)?,
                };
                messages
                    .push(json!({"posted_at_ms":row.get::<_,i64>(3)?,"sender":alias, "text":text}));
            }
        }
        if after.is_none() {
            messages.reverse();
        }
        if !more || after.is_none() {
            next = latest;
        }
        Ok(json!({
            "conversation_id":id, "messages":messages, "snapshot_ms":snapshot,
            "next_offset":(more && after.is_none()).then(|| req.offset.saturating_add(limit as u32)),
            "binding_id":req.binding_id, "cursor": cursors.encode(&context, next)?, "has_more":more,
            "coverage":{"source":"captured_notifications","chat_history_complete":"unknown",
                "captured_matches_complete":!more && req.offset == 0, "cursor_anchor_missing":anchor_missing}
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    const PIN: [u8; 48] = [19; 48];
    use crate::storage::NewEvent;
    use phone_mcp_core::{ipc::ListInboxPayload, types::EventSource};
    use zeroize::Zeroizing;

    pub(super) fn event(pkg: &str, group: bool, body: &str, time: i64) -> NewEvent {
        NewEvent::builder()
            .source(EventSource::Notification)
            .package(pkg.into())
            .app_label("Test client".into())
            .conv_key(format!("{pkg}:test-channel"))
            .is_group(group)
            .title(if group { "Lab Room" } else { "Fixture Sender" }.into())
            .sender("Fixture Sender".into())
            .text(body.into())
            .posted_at_ms(time)
            .captured_at_ms(time)
            .pseudonymize(false)
            .build()
    }

    pub(super) fn fixture_id(db: &StorageActor, pkg: &str, kind: &str) -> String {
        let thread: String = db
            .mem
            .query_row(
                "SELECT local_thread FROM mem_events WHERE package=?1 LIMIT 1",
                [pkg],
                |r| r.get(0),
            )
            .unwrap();
        format!("{kind}_{thread}")
    }

    #[test]
    fn search_masks_private_fields_before_literal_matching_and_page_limits() {
        let dir = tempfile::tempdir().unwrap();
        let mut db =
            StorageActor::open(&dir.path().join("events.db"), Zeroizing::new([47; 32]), 0).unwrap();
        let pkg = "org.example.chat";
        for (time, body) in [
            (1, "Update: 进度 10%"),
            (2, "Fixture Sender: 验证码 123456"),
            (3, "update: 进度 50%"),
            (4, "unrelated"),
            (5, "UPDATE: 进度 90%"),
        ] {
            db.handle_insert(event(pkg, true, body, time)).unwrap();
        }
        let id = fixture_id(&db, pkg, "g");
        let policy = IdentityPolicy {
            shared_threads: vec![id.clone()],
            ..Default::default()
        };
        let read = |query: &str, offset, since_ms, until_ms| {
            db.shared_messages(
                &PIN,
                &policy,
                Some(ReadMessages {
                    conversation_id: id.clone(),
                    query: Some(query.into()),
                    offset,
                    limit: Some(1),
                    since_ms,
                    until_ms,
                    ..Default::default()
                }),
            )
            .unwrap()
        };
        for needle in ["Fixture Sender", "123456", "%_", "不存在"] {
            assert_eq!(read(needle, 0, None, None)["messages"], json!([]));
        }
        let first = read("UpDaTe", 0, Some(1), Some(5));
        assert_eq!(first["messages"][0]["posted_at_ms"], 3);
        assert_eq!(first["next_offset"], 1);
        assert_eq!(first["has_more"], true);
        assert_eq!(
            read("进度", 1, Some(1), Some(5))["messages"][0]["posted_at_ms"],
            1
        );
        let last = read("进度 50%", 0, Some(3), Some(4));
        assert_eq!(last["messages"][0]["posted_at_ms"], 3);
        assert!(last["next_offset"].is_null());
        assert_eq!(last["coverage"]["captured_matches_complete"], true);
        assert_eq!(last["coverage"]["chat_history_complete"], "unknown");
    }

    #[test]
    fn cursors_are_per_leaf_and_grant_ordered_by_arrival_and_survive_restart() {
        let dir = tempfile::tempdir().unwrap();
        let open = || {
            StorageActor::open(&dir.path().join("events.db"), Zeroizing::new([27; 32]), 0).unwrap()
        };
        let mut db = open();
        let pkg = "org.example.test";
        db.handle_insert(event(pkg, true, "initial", 90)).unwrap();
        let id = fixture_id(&db, pkg, "g");
        let other = fixture_id(&db, pkg, "r");
        let policy = IdentityPolicy {
            shared_threads: vec![id.clone()],
            ..Default::default()
        };
        let list = db.shared_messages(&PIN, &policy, None).unwrap();
        let cursor = list["conversations"][0]["cursor"].as_str().unwrap();
        let req = |grant: &str, after: &str| {
            Some(ReadMessages {
                conversation_id: grant.into(),
                after_cursor: Some(after.into()),
                limit: Some(1),
                ..Default::default()
            })
        };
        assert!(
            db.shared_messages(&[9; 48], &policy, req(&id, cursor))
                .is_err()
        );
        let different_grant = IdentityPolicy {
            shared_threads: vec![other.clone()],
            ..Default::default()
        };
        assert!(
            db.shared_messages(&PIN, &different_grant, req(&other, cursor))
                .is_err()
        );
        assert!(db.shared_messages(&PIN, &policy, req(&id, "bad")).is_err());
        for (body, time) in [("first", 90), ("second", 90), ("late", 4)] {
            db.handle_insert(event(pkg, true, body, time)).unwrap();
        }
        drop(db);
        let mut db = open();
        let mut after = cursor.to_owned();
        for (body, more) in [("first", true), ("second", true), ("late", false)] {
            let page = db.shared_messages(&PIN, &policy, req(&id, &after)).unwrap();
            assert_eq!(page["messages"][0]["text"], body);
            assert_eq!(page["has_more"], more);
            assert!(page["next_offset"].is_null());
            assert_eq!(page["coverage"]["cursor_anchor_missing"], false);
            after = page["cursor"].as_str().unwrap().to_owned();
        }
        assert_eq!(
            db.shared_messages(&PIN, &policy, req(&id, &after)).unwrap()["messages"],
            json!([])
        );
        db.handle_clear_inbox(false).unwrap();
        db.handle_insert(event(pkg, true, "after clearing", 95))
            .unwrap();
        let gap = db.shared_messages(&PIN, &policy, req(&id, &after)).unwrap();
        assert_eq!(gap["coverage"]["cursor_anchor_missing"], true);
        assert_eq!(gap["messages"][0]["text"], "after clearing");
    }

    #[test]
    fn newly_corroborated_group_rows_are_paged_once_at_their_first_evidence() {
        let dir = tempfile::tempdir().unwrap();
        let mut db =
            StorageActor::open(&dir.path().join("events.db"), Zeroizing::new([43; 32]), 0).unwrap();
        let pkg = "org.example.group";
        let post = |who: &str, marked, body, t| {
            let mut e = event(pkg, marked, body, t);
            e.sender = who.into();
            e.title = "Garden".into();
            e
        };
        db.handle_insert(post("A", false, "earlier", 1)).unwrap();
        db.handle_insert(post("B", true, "already shared", 2))
            .unwrap();
        let id = fixture_id(&db, pkg, "r");
        let policy = IdentityPolicy {
            shared_threads: vec![id.clone()],
            ..Default::default()
        };
        let mut cursor =
            db.shared_messages(&PIN, &policy, None).unwrap()["conversations"][0]["cursor"]
                .as_str()
                .unwrap()
                .to_owned();
        db.handle_insert(post("A", true, "marked", 3)).unwrap();
        db.handle_insert(post("A", true, "another", 4)).unwrap();
        for text in ["earlier", "marked", "another"] {
            let page = db
                .shared_messages(
                    &PIN,
                    &policy,
                    Some(ReadMessages {
                        conversation_id: id.clone(),
                        after_cursor: Some(cursor),
                        limit: Some(1),
                        ..Default::default()
                    }),
                )
                .unwrap();
            assert_eq!(page["messages"][0]["text"], text);
            assert_eq!(page["coverage"]["cursor_anchor_missing"], false);
            cursor = page["cursor"].as_str().unwrap().to_owned();
        }
    }

    #[test]
    fn invalid_wait_and_mixed_pagination_are_rejected() {
        for bad in [
            json!({"wait_ms":1}),
            json!({"after_cursor":"x","wait_ms":30001}),
            json!({"after_cursor":"x","snapshot_ms":1}),
            json!({"after_cursor":"x","offset":1}),
            json!({"query":"  "}),
            json!({"query":"z".repeat(129)}),
            json!({"since_ms":9,"until_ms":9}),
        ] {
            let mut request = bad;
            request["conversation_id"] = "fixture".into();
            assert!(
                serde_json::from_value::<ReadMessages>(request)
                    .unwrap()
                    .validate()
                    .is_err()
            );
        }
    }

    #[test]
    fn unread_badge_history_rejoins_the_original_thread_without_transferring_grants() {
        let dir = tempfile::tempdir().unwrap();
        let open = || {
            StorageActor::open(&dir.path().join("events.db"), Zeroizing::new([31; 32]), 0).unwrap()
        };
        let mut db = open();
        let post = |title: &str, body, time| {
            let mut e = event("org.example.chat", true, body, time);
            e.conv_key = format!("{}:{title}", e.package);
            e.title = title.into();
            e.pseudonymize = true;
            e
        };
        let plain = post("测试群", "first", 1);
        let legacy = post("测试群（100条以上新消息）", "second", 2);
        let original_id = |e: &NewEvent| {
            crate::storage::local_thread_id(
                &db.anon_key,
                &e.source,
                &e.package,
                &e.conv_key,
                &e.title,
            )
        };
        let thread = original_id(&plain);
        let retired = original_id(&legacy);
        assert_ne!(thread, retired);
        db.handle_insert(plain).unwrap();
        db.handle_insert(legacy).unwrap();
        drop(db);

        let mut db = open();
        let summaries = db
            .handle_list_inbox(ListInboxPayload {
                group_by_thread: true,
                ..Default::default()
            })
            .unwrap()
            .threads
            .unwrap();
        assert_eq!(summaries.len(), 1);
        assert_eq!(summaries[0].thread_id, thread);
        assert_eq!(summaries[0].latest.title, "测试群");
        assert_eq!((summaries[0].count, summaries[0].unread), (2, 2));
        let grant = |key: &str| IdentityPolicy {
            shared_threads: vec![format!("g_{key}")],
            ..Default::default()
        };
        assert_eq!(
            db.list_shared(
                &Cursors::new(&db.master_key, &PIN).unwrap(),
                &grant(&retired)
            )
            .unwrap()["conversations"],
            json!([])
        );
        assert_eq!(
            db.list_shared(
                &Cursors::new(&db.master_key, &PIN).unwrap(),
                &grant(&thread)
            )
            .unwrap()["conversations"][0]["title"],
            "测试群"
        );
        let active = vec![post("测试群", "second", 2)];
        assert_eq!(db.handle_notification(active, false).unwrap(), 0);
        let replay = vec![post("测试群", "second", 3), post("测试群", "third", 3)];
        assert_eq!(db.handle_notification(replay, true).unwrap(), 1);
        let query = ReadMessages {
            conversation_id: format!("g_{thread}"),
            offset: 0,
            since_ms: None,
            until_ms: None,
            snapshot_ms: None,
            limit: None,
            ..Default::default()
        };
        let result = db
            .read_shared(
                &Cursors::new(&db.master_key, &PIN).unwrap(),
                &grant(&thread),
                query,
            )
            .unwrap();
        assert_eq!(result["messages"].as_array().unwrap().len(), 3);
        assert!(!result.to_string().contains("Fixture Sender"));
    }

    #[tokio::test]
    async fn one_group_card_only_shares_posts_corroborated_by_its_members() {
        let dir = tempfile::tempdir().unwrap();
        let open =
            || EventStore::open(dir.path().join("events.db"), Zeroizing::new([31; 32]), 0).unwrap();
        let store = open();
        let post = |marked, sender: &str, body, time| {
            let mut e = event("org.example.chat", marked, body, time);
            e.title = "Garden".into();
            e.sender = sender.into();
            e.pseudonymize = true;
            e
        };
        for e in [
            post(false, "Pat", "earlier", 1),
            post(true, "Pat", "marked", 2),
            post(false, "Pat", "later", 3),
            post(false, "Other", "unconfirmed", 4),
            post(false, "Garden", "same-name direct", 5),
        ] {
            store.insert_event(e).await.unwrap();
        }
        let summaries = |group| ListInboxPayload {
            group_by_thread: true,
            source: Some(EventSource::Notification),
            is_group: Some(group),
            ..Default::default()
        };
        let groups = store
            .list_inbox(summaries(true))
            .await
            .unwrap()
            .threads
            .unwrap();
        assert_eq!(groups.len(), 1);
        assert_eq!(groups[0].count, 5);
        assert!(groups[0].latest.is_group);
        assert!(
            store
                .list_inbox(summaries(false))
                .await
                .unwrap()
                .threads
                .unwrap()
                .is_empty()
        );
        let thread = &groups[0].thread_id;
        let id = |kind| format!("{kind}_{thread}");
        let grant = |kind| IdentityPolicy {
            shared_threads: vec![id(kind)],
            ..Default::default()
        };
        let read = |kind, snapshot_ms| {
            Some(ReadMessages {
                conversation_id: id(kind),
                offset: 0,
                since_ms: None,
                until_ms: None,
                snapshot_ms: Some(snapshot_ms),
                limit: None,
                ..Default::default()
            })
        };
        for db in [store, open()] {
            let listed = db.shared_messages(&PIN, grant('r'), None).await.unwrap();
            let rows = listed["conversations"].as_array().unwrap();
            assert_eq!(rows.len(), 1);
            assert_eq!(rows[0]["title"], "Garden");
            assert_eq!(rows[0]["last_posted_at_ms"], 3);
            let resolved = db
                .shared_messages(&PIN, grant('r'), read('r', 5))
                .await
                .unwrap();
            let messages = resolved["messages"].as_array().unwrap();
            assert_eq!(
                messages
                    .iter()
                    .map(|m| m["text"].as_str().unwrap())
                    .collect::<Vec<_>>(),
                ["earlier", "marked", "later"]
            );
            assert!(!resolved.to_string().contains("Pat"));
            // A future witness must not add messages to an earlier snapshot.
            let early = db
                .shared_messages(&PIN, grant('r'), read('r', 1))
                .await
                .unwrap();
            assert_eq!(early["messages"], json!([]));
            let old = db
                .shared_messages(&PIN, grant('g'), read('g', 5))
                .await
                .unwrap();
            assert_eq!(old["messages"].as_array().unwrap().len(), 1);
            assert_eq!(old["messages"][0]["text"], "marked");
            assert!(
                db.shared_messages(&PIN, grant('g'), read('r', 5))
                    .await
                    .is_err()
            );
            let contact = db
                .shared_messages(&PIN, grant('c'), read('c', 5))
                .await
                .unwrap();
            assert_eq!(contact["messages"], json!([]));
        }
        let mut duplicate = grant('r');
        duplicate.shared_threads.push(id('g'));
        assert!(duplicate.validate().is_err());
        let db = open();
        db.delete_events(phone_mcp_core::ipc::DeleteEventPayload {
            id: Some(2),
            ..Default::default()
        })
        .await
        .unwrap();
        let lost = db
            .shared_messages(&PIN, grant('r'), read('r', 5))
            .await
            .unwrap();
        assert_eq!(lost["messages"], json!([]));
    }

    #[tokio::test]
    async fn shared_messages_filter_before_pagination_and_force_aliases_across_restart() {
        let dir = tempfile::tempdir().unwrap();
        let open =
            || EventStore::open(dir.path().join("events.db"), Zeroizing::new([37; 32]), 0).unwrap();
        let store = open();
        let pkg = "org.example.chat";
        let mut manual = event(pkg, true, "private-note", 9);
        manual.source = EventSource::ManualNote;
        let mut share = event(pkg, true, "private-share", 8);
        share.source = EventSource::ShareIntent;
        for e in [
            event(pkg, true, "early", 1),
            event(pkg, false, "private-contact", 2),
            event("org.example.other", true, "other-application", 3),
            event(pkg, true, "Fixture Sender: 验证码 123456", 4),
            event("com.icbc", true, "denied-application", 5),
            manual,
            share,
        ] {
            store.insert_event(e).await.unwrap();
        }
        let inbox = store
            .list_inbox(ListInboxPayload {
                group_by_thread: true,
                source: Some(EventSource::Notification),
                is_group: Some(true),
                ..Default::default()
            })
            .await
            .unwrap()
            .threads
            .unwrap();
        let id_for = |pkg: &str| {
            inbox
                .iter()
                .find(|t| t.latest.package == pkg)
                .unwrap()
                .thread_id
                .clone()
        };
        let id = format!("g_{}", id_for(pkg));
        let contact = format!("c_{}", id_for(pkg));
        let denied = format!("g_{}", id_for("com.icbc"));
        let mut policy = IdentityPolicy {
            shared_threads: vec![id.clone(), denied.clone()],
            ..Default::default()
        };
        for store in [store, open()] {
            let before = store.stats().await.unwrap();
            let list = store
                .shared_messages(&PIN, policy.clone(), None)
                .await
                .unwrap();
            assert_eq!(list["conversations"].as_array().unwrap().len(), 1);
            assert_eq!(list["conversations"][0]["title"], "Lab Room");
            assert!(!list.to_string().contains("Fixture Sender"));
            let read = |key: &str, offset| {
                Some(ReadMessages {
                    conversation_id: key.into(),
                    offset,
                    since_ms: None,
                    until_ms: None,
                    snapshot_ms: Some(7),
                    limit: Some(1),
                    ..Default::default()
                })
            };
            for blocked in [
                &contact,
                &denied,
                "Lab Room",
                &format!("g_{}", id_for("org.example.other")),
            ] {
                assert!(
                    store
                        .shared_messages(&PIN, policy.clone(), read(blocked, 0))
                        .await
                        .is_err()
                );
            }
            let page = store
                .shared_messages(&PIN, policy.clone(), read(&id, 0))
                .await
                .unwrap();
            assert_eq!(page["next_offset"], 1);
            let body = page.to_string();
            assert!(body.contains("User_") && body.contains("[REDACTED_OTP]"));
            for raw in [
                "Fixture Sender",
                "123456",
                "conv_key",
                "latest_id",
                "private-",
                "other-application",
            ] {
                assert!(!body.contains(raw));
            }
            let older = store
                .shared_messages(&PIN, policy.clone(), read(&id, 1))
                .await
                .unwrap();
            assert_eq!(older["messages"][0]["text"], "early");
            assert!(older["next_offset"].is_null());
            let no_apps = IdentityPolicy {
                packages: Some(vec![]),
                ..policy.clone()
            };
            assert_eq!(
                store
                    .shared_messages(&PIN, no_apps.clone(), None)
                    .await
                    .unwrap()["conversations"],
                json!([])
            );
            assert!(
                store
                    .shared_messages(&PIN, no_apps, read(&id, 0))
                    .await
                    .is_err()
            );
            let contacts = IdentityPolicy {
                shared_threads: vec![contact.clone()],
                ..Default::default()
            };
            let list = store
                .shared_messages(&PIN, contacts.clone(), None)
                .await
                .unwrap()
                .to_string();
            assert!(list.contains("User_") && !list.contains("Fixture Sender"));
            let direct = store
                .shared_messages(&PIN, contacts, read(&contact, 0))
                .await
                .unwrap();
            assert_eq!(direct["messages"][0]["text"], "private-contact");
            assert!(direct["next_offset"].is_null());
            assert_eq!(
                store.stats().await.unwrap().unread_events,
                before.unread_events
            );
        }
        policy.shared_threads.push(id);
        assert!(policy.validate().is_err());
        policy.shared_threads = vec!["*".into()];
        assert!(policy.validate().is_err());
        assert!(
            serde_json::from_str::<IdentityPolicy>("{}")
                .unwrap()
                .shared_threads
                .is_empty()
        );
    }
}
