//! Dedicated read-only projection for an explicit set of notification threads.
//! Never expose the local inbox DTO, global event IDs, search index or totals.
use super::{DbCmd, EventStore, StorageActor};
use anyhow::{Result, ensure};
use phone_mcp_core::{config::AgentPolicy, safety};
use rusqlite::{OptionalExtension, params};
use schemars::JsonSchema;
use serde::Deserialize;
use serde_json::{Value, json};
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

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct ReadMessages {
    /// Exact opaque ID from list_shared_conversations. Never pass a name here.
    pub conversation_id: String,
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
}

impl EventStore {
    pub(crate) async fn shared_messages(
        &self,
        policy: AgentPolicy,
        read: Option<ReadMessages>,
    ) -> Result<Value> {
        let (reply, rx) = oneshot::channel();
        self.tx
            .send(DbCmd::Shared {
                policy,
                read,
                reply,
            })
            .map_err(|_| anyhow::anyhow!("storage unavailable"))?;
        rx.await?
    }
}

impl StorageActor {
    pub(super) fn shared_messages(
        &self,
        policy: &AgentPolicy,
        read: Option<ReadMessages>,
    ) -> Result<Value> {
        policy.validate()?;
        ensure!(!policy.shared_threads.is_empty(), "no shared conversations");
        match read {
            None => self.list_shared(policy),
            Some(req) => self.read_shared(policy, req),
        }
    }

    fn list_shared(&self, policy: &AgentPolicy) -> Result<Value> {
        let mut query = self.mem.prepare(&format!(
            "SELECT m.package, COALESCE(witness.mcp_title,m.mcp_title), m.sender, m.posted_at_ms
             {SHARED_ROWS} ORDER BY m.id DESC LIMIT 1"
        ))?;
        let now = crate::state::now_epoch_ms();
        let mut conversations = Vec::new();
        for id in &policy.shared_threads {
            let (kind, thread) = id.split_at(2);
            let group = kind != "c_";
            let row = query
                .query_row(params![thread, kind, now], |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        r.get::<_, String>(1)?,
                        r.get::<_, String>(2)?,
                        r.get::<_, i64>(3)?,
                    ))
                })
                .optional()?;
            let Some((pkg, title, sender, last_ms)) = row else {
                continue;
            };
            if safety::is_capture_denied_package(&pkg) || !policy.allows(&pkg) {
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
            conversations.push(
                json!({"conversation_id":id, "title":label, "is_group":group,
                "package":pkg,"last_posted_at_ms":last_ms}),
            );
        }
        Ok(json!({"conversations": conversations}))
    }

    fn read_shared(&self, policy: &AgentPolicy, req: ReadMessages) -> Result<Value> {
        let id = &req.conversation_id;
        ensure!(
            policy.shared_threads.contains(id),
            "conversation unavailable"
        );
        let (kind, thread) = id.split_at(2);
        let now = crate::state::now_epoch_ms();
        let snapshot = req.snapshot_ms.unwrap_or(now).min(now);
        let limit = req.limit.unwrap_or(50).clamp(1, 100);
        let mut query = self.mem.prepare(&format!(
            "SELECT m.package, m.sender, m.text, m.posted_at_ms {SHARED_ROWS}
               AND (?4 IS NULL OR m.posted_at_ms>=?4) AND (?5 IS NULL OR m.posted_at_ms<?5)
             ORDER BY m.id DESC LIMIT ?6 OFFSET ?7"
        ))?;
        let mut rows = query.query(params![
            thread,
            kind,
            snapshot,
            req.since_ms,
            req.until_ms,
            limit + 1,
            req.offset
        ])?;
        let mut messages = Vec::new();
        while let Some(row) = rows.next()? {
            let pkg: String = row.get(0)?;
            ensure!(
                !safety::is_capture_denied_package(&pkg) && policy.allows(&pkg),
                "conversation unavailable"
            );
            // Mask sender metadata even when the owner's own MCP projection uses real names.
            let sender: String = row.get(1)?;
            let sender = sender.trim();
            let alias = safety::pseudonymize_sender(&self.anon_key, id, sender);
            let mut body: String = row.get(2)?;
            if !sender.is_empty() {
                body = body.replace(sender, &alias);
            }
            messages.push(json!({"posted_at_ms":row.get::<_,i64>(3)?,"sender":alias,
                "text": safety::redact_sensitive_text(&body)}));
        }
        let more = messages.len() > limit as usize;
        messages.truncate(limit as usize);
        messages.reverse();
        Ok(
            json!({"conversation_id":id, "messages":messages, "snapshot_ms":snapshot,
            "next_offset":more.then(|| req.offset.saturating_add(limit))}),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::storage::NewEvent;
    use phone_mcp_core::{ipc::ListInboxPayload, types::EventSource};
    use zeroize::Zeroizing;

    fn event(pkg: &str, group: bool, body: &str, time: i64) -> NewEvent {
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
        let grant = |key: &str| AgentPolicy {
            shared_threads: vec![format!("g_{key}")],
            ..Default::default()
        };
        assert_eq!(
            db.list_shared(&grant(&retired)).unwrap()["conversations"],
            json!([])
        );
        assert_eq!(
            db.list_shared(&grant(&thread)).unwrap()["conversations"][0]["title"],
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
        };
        let result = db.read_shared(&grant(&thread), query).unwrap();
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
        let grant = |kind| AgentPolicy {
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
            })
        };
        for db in [store, open()] {
            let listed = db.shared_messages(grant('r'), None).await.unwrap();
            let rows = listed["conversations"].as_array().unwrap();
            assert_eq!(rows.len(), 1);
            assert_eq!(rows[0]["title"], "Garden");
            assert_eq!(rows[0]["last_posted_at_ms"], 3);
            let resolved = db.shared_messages(grant('r'), read('r', 5)).await.unwrap();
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
            let early = db.shared_messages(grant('r'), read('r', 1)).await.unwrap();
            assert_eq!(early["messages"], json!([]));
            let old = db.shared_messages(grant('g'), read('g', 5)).await.unwrap();
            assert_eq!(old["messages"].as_array().unwrap().len(), 1);
            assert_eq!(old["messages"][0]["text"], "marked");
            assert!(db.shared_messages(grant('g'), read('r', 5)).await.is_err());
            let contact = db.shared_messages(grant('c'), read('c', 5)).await.unwrap();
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
        let lost = db.shared_messages(grant('r'), read('r', 5)).await.unwrap();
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
        let mut policy = AgentPolicy {
            shared_threads: vec![id.clone(), denied.clone()],
            ..Default::default()
        };
        for store in [store, open()] {
            let before = store.stats().await.unwrap();
            let list = store.shared_messages(policy.clone(), None).await.unwrap();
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
                        .shared_messages(policy.clone(), read(blocked, 0))
                        .await
                        .is_err()
                );
            }
            let page = store
                .shared_messages(policy.clone(), read(&id, 0))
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
                .shared_messages(policy.clone(), read(&id, 1))
                .await
                .unwrap();
            assert_eq!(older["messages"][0]["text"], "early");
            assert!(older["next_offset"].is_null());
            let no_apps = AgentPolicy {
                packages: Some(vec![]),
                ..policy.clone()
            };
            assert_eq!(
                store.shared_messages(no_apps.clone(), None).await.unwrap()["conversations"],
                json!([])
            );
            assert!(store.shared_messages(no_apps, read(&id, 0)).await.is_err());
            let contacts = AgentPolicy {
                shared_threads: vec![contact.clone()],
                ..Default::default()
            };
            let list = store
                .shared_messages(contacts.clone(), None)
                .await
                .unwrap()
                .to_string();
            assert!(list.contains("User_") && !list.contains("Fixture Sender"));
            let direct = store
                .shared_messages(contacts, read(&contact, 0))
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
            serde_json::from_str::<AgentPolicy>("{}")
                .unwrap()
                .shared_threads
                .is_empty()
        );
    }
}
