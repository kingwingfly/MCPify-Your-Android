use super::super::tests::{event, fixture_id};
use super::*;
use crate::storage::{InboxDeleteRequest, owner_read::Change as Read};
use phone_mcp_core::types::{EventSource, RuntimeMode};

const PKG: &str = "org.example.synthetic";
struct Lab {
    _dir: tempfile::TempDir,
    db: StorageActor,
    paths: ModePaths,
    clients: AllowedClients,
    id: String,
}

impl Lab {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let paths = ModePaths::for_mode(RuntimeMode::Root, Some(dir.path()));
        paths.ensure_dirs().unwrap();
        std::fs::write(paths.pki_dir.join("authority.json"), b"{}").unwrap();
        let mut db = StorageActor::open(&paths.db_path, Zeroizing::new([33; 32]), 0).unwrap();
        db.handle_insert(event(PKG, true, "first", 10)).unwrap();
        let id = fixture_id(&db, PKG, "r");
        let mut clients = AllowedClients::default();
        for (i, agent) in ["alpha", "beta"].into_iter().enumerate() {
            let act = hex_encode(&[1 + 2 * i as u8; 48]);
            for (j, role) in [ClientRole::Act, ClientRole::Readonly]
                .into_iter()
                .enumerate()
            {
                clients.clients.push(AllowedClientEntry {
                    label: agent.into(),
                    agent_id: Some(act.clone()),
                    enrollment_id: None,
                    expires_at: None,
                    sha384: hex_encode(&[(i * 2 + j + 1) as u8; 48]),
                    role,
                    policy: AgentPolicy {
                        shared_threads: vec![id.clone()],
                        ..Default::default()
                    },
                });
            }
        }
        clients.save(&paths.allowed_clients_path).unwrap();
        Self {
            _dir: dir,
            db,
            paths,
            clients,
            id,
        }
    }
    fn admin(&self, n: usize, mut data: Value) -> Result<Value> {
        data["sha384"] = json!(self.clients.clients[n].sha384);
        self.db.subscriptions(Request::manager(
            &self.paths,
            serde_json::from_value(data)?,
        )?)
    }
    fn create(&self, n: usize, name: &str, start: &str) -> Value {
        self.admin(
            n,
            json!({"op":"create","name":name,"start":start,"threads":[self.id]}),
        )
        .unwrap()
    }
    fn read(&self, n: usize, pull: Option<Pull>) -> Result<Value> {
        let leaf = &self.clients.clients[n];
        self.db.subscriptions(Request::reader(
            &self.paths,
            parse_sha384_hex(&leaf.sha384)?,
            leaf.policy.clone(),
            pull,
        ))
    }
    fn pull(&self, n: usize, name: &str, limit: u32) -> Result<Value> {
        self.read(
            n,
            Some(Pull {
                subscription: name.into(),
                conversation_id: Some(self.id.clone()),
                limit: Some(limit),
            }),
        )
    }
    fn ack(&self, n: usize, name: &str, page: &Value) -> Result<Value> {
        self.db.subscriptions(Request::ack(
            &self.paths,
            &self.clients.clients[n],
            ActCommit::for_storage_test(),
            Ack {
                subscription: name.into(),
                conversation_id: self.id.clone(),
                receipt: page["receipt"].as_str().unwrap().into(),
            },
        )?)
    }
    fn post(&mut self, body: &str, time: i64) {
        self.db.handle_insert(event(PKG, true, body, time)).unwrap();
    }
    fn reopen(&mut self, cutoff: i64) {
        self.db =
            StorageActor::open(&self.paths.db_path, Zeroizing::new([33; 32]), cutoff).unwrap();
    }
}

#[test]
fn named_pull_only_resolves_one_visible_conversation_and_preserves_the_receipt() {
    let mut lab = Lab::new();
    let named = |lab: &Lab, who, args| lab.read(who, Some(serde_json::from_value(args)?));
    let args = json!({"subscription":"alerts","limit":1});
    assert!(named(&lab, 1, args.clone()).is_err());
    let state = lab.create(0, "alerts", "history");
    lab.post("second", 11);
    let batch = named(&lab, 1, args.clone()).unwrap();
    assert_eq!(batch["conversation_id"], lab.id);
    assert_eq!(batch["messages"][0]["text"], "first");
    assert_eq!(batch["has_more"], true);
    assert_eq!(lab.read(1, None).unwrap()["subscriptions"][0]["pending"], 2);
    assert_eq!(lab.db.handle_stats().unwrap().unread_events, 2);
    for invalid in [Value::Null, json!(""), json!("guessed"), json!(9)] {
        assert!(
            named(
                &lab,
                1,
                json!({"subscription":"alerts","conversation_id":invalid})
            )
            .is_err()
        );
    }
    assert!(named(&lab, 1, json!({"subscription":"alerts","limit":0})).is_err());
    assert!(named(&lab, 3, args.clone()).is_err());
    assert!(lab.ack(2, "alerts", &batch).is_err());
    lab.ack(0, "alerts", &batch).unwrap();
    let rest = lab.pull(1, "alerts", 10).unwrap();
    assert_eq!(rest["messages"][0]["text"], "second");
    lab.ack(0, "alerts", &rest).unwrap();
    let empty = named(&lab, 1, args.clone()).unwrap();
    assert_eq!(empty["messages"], json!([]));
    assert!(empty["receipt"].is_null());
    lab.admin(
        0,
        json!({"op":"pause","name":"alerts","revision":state["subscriptions"][0]["revision"]}),
    )
    .unwrap();
    assert!(named(&lab, 1, args).is_err());
}

#[test]
fn named_pull_returns_only_visible_choices_even_with_one_pending_conversation() {
    let mut lab = Lab::new();
    let other_pkg = "org.example.second";
    lab.db
        .handle_insert(event(other_pkg, true, "other", 11))
        .unwrap();
    let other = fixture_id(&lab.db, other_pkg, "r");
    for leaf in &mut lab.clients.clients[..2] {
        leaf.policy.shared_threads.push(other.clone());
    }
    lab.clients.save(&lab.paths.allowed_clients_path).unwrap();
    lab.admin(
        0,
        json!({"op":"create","name":"alerts","start":"now","threads":[lab.id,other]}),
    )
    .unwrap();
    lab.post("new", 12);
    let named = |lab: &Lab| {
        lab.read(
            1,
            Some(serde_json::from_value(json!({"subscription":"alerts"}))?),
        )
    };
    let choices = named(&lab).unwrap();
    assert_eq!(choices["status"], "choose_conversation");
    assert_eq!(
        choices["conversations"],
        lab.read(1, None).unwrap()["subscriptions"][0]["conversations"]
    );
    assert_eq!(choices["conversations"].as_array().unwrap().len(), 2);
    for field in [
        "messages",
        "receipt",
        "conversation_id",
        "coverage",
        "revision",
    ] {
        assert!(choices.get(field).is_none());
    }
    let mut selected = choices["conversations"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|c| c["pending"] == 1);
    let id = &selected.next().unwrap()["conversation_id"];
    assert!(selected.next().is_none());
    let explicit = serde_json::from_value(
        json!({"subscription":choices["subscription"],"conversation_id":id}),
    )
    .unwrap();
    let batch = lab.read(1, Some(explicit)).unwrap();
    assert_eq!(batch["messages"][0]["text"], "new");
    for leaf in &mut lab.clients.clients[..2] {
        leaf.policy.packages = Some(vec![PKG.into()]);
    }
    lab.clients.save(&lab.paths.allowed_clients_path).unwrap();
    let only = named(&lab).unwrap();
    assert_eq!(only["conversation_id"], lab.id);
    assert!(!only.to_string().contains(&other));
    let revoked =
        serde_json::from_value(json!({"subscription":"alerts","conversation_id":other})).unwrap();
    assert!(lab.read(1, Some(revoked)).is_err());
    for leaf in &mut lab.clients.clients[..2] {
        leaf.policy.packages = Some(vec![]);
    }
    lab.clients.save(&lab.paths.allowed_clients_path).unwrap();
    assert!(named(&lab).is_err());
}

#[test]
fn manual_opt_in_independent_subscriptions_and_exact_batch_ack() {
    let mut lab = Lab::new();
    assert_eq!(lab.read(1, None).unwrap()["subscriptions"], json!([]));
    assert!(lab.admin(1, json!({"op":"list"})).is_err());
    assert!(lab.pull(1, "default", 1).is_err());
    let unshared = format!("c_{}", "f".repeat(32));
    let invalid = json!({
        "op": "create", "name": "unshared", "start": "history", "threads": [unshared]
    });
    assert!(lab.admin(0, invalid).is_err());
    lab.create(0, "default", "now");
    lab.create(0, "other", "history");
    lab.create(2, "default", "history");
    assert!(lab.pull(1, "default", 10).unwrap()["receipt"].is_null());
    assert_eq!(
        lab.pull(1, "other", 10).unwrap()["messages"][0]["text"],
        "first"
    );
    lab.post("second", 11);
    lab.post("third", 12);
    let first = lab.pull(1, "default", 1).unwrap();
    let competing = lab.pull(1, "default", 10).unwrap();
    assert_eq!(first["has_more"], true);
    assert!(
        first["messages"][0]["sender"]
            .as_str()
            .unwrap()
            .starts_with("User_")
    );
    assert!(!first.to_string().contains("Fixture Sender"));
    assert!(lab.pull(0, "default", 10).is_err());
    assert!(lab.ack(0, "other", &first).is_err());
    assert!(lab.ack(2, "default", &first).is_err());
    assert!(lab.ack(1, "default", &first).is_err());
    assert!(
        lab.ack(0, "default", &json!({"receipt":"0".repeat(88)}))
            .is_err()
    );
    assert_eq!(
        lab.ack(0, "default", &first).unwrap()["already_acknowledged"],
        false
    );
    assert_eq!(
        lab.ack(0, "default", &first).unwrap()["already_acknowledged"],
        true
    );
    assert!(lab.ack(0, "default", &competing).is_err());
    assert_eq!(lab.db.handle_stats().unwrap().unread_events, 3);
    lab.reopen(0);
    let sub = lab.read(1, None).unwrap();
    assert_eq!(sub["subscriptions"][0]["pending"], 1);
    assert_eq!(sub["subscriptions"][1]["pending"], 3);
    assert_eq!(lab.read(3, None).unwrap()["subscriptions"][0]["pending"], 3);
    assert_eq!(
        lab.pull(1, "default", 10).unwrap()["messages"][0]["text"],
        "third"
    );
    assert!(!sub.to_string().contains("revision"));
    let disk: Vec<u8> = lab
        .db
        .disk
        .query_row("SELECT sealed FROM subscription_state", [], |r| r.get(0))
        .unwrap();
    assert!(!disk.windows(lab.id.len()).any(|w| w == lab.id.as_bytes()));
}

#[test]
fn pause_reset_and_delete_invalidate_receipts_and_stale_manager_cards() {
    let lab = Lab::new();
    let name = "report";
    let state = lab.create(0, name, "history");
    let revision = &state["subscriptions"][0]["revision"];
    let batch = lab.pull(1, name, 10).unwrap();
    let pause = json!({"op":"pause","name":name,"revision":revision});
    let paused = lab.admin(0, pause.clone()).unwrap();
    assert!(lab.admin(0, pause).is_err());
    assert!(lab.pull(1, name, 10).is_err());
    assert!(lab.ack(0, name, &batch).is_err());
    let resumed = lab
        .admin(
            0,
            json!({"op":"resume","name":name,"revision":paused["subscriptions"][0]["revision"]}),
        )
        .unwrap();
    assert!(lab.ack(0, name, &batch).is_err());
    let new = lab.pull(1, name, 10).unwrap();
    let reset = lab
        .admin(
            0,
            json!({
                "op": "reset", "name": name, "revision": resumed["subscriptions"][0]["revision"],
                "start": "now", "threads": [lab.id]
            }),
        )
        .unwrap();
    assert!(lab.ack(0, name, &new).is_err());
    assert!(lab.pull(1, name, 10).unwrap()["receipt"].is_null());
    lab.admin(
        0,
        json!({"op":"delete","name":name,"revision":reset["subscriptions"][0]["revision"]}),
    )
    .unwrap();
    assert_eq!(lab.read(1, None).unwrap()["subscriptions"], json!([]));
    assert_eq!(lab.db.handle_stats().unwrap().total_events, 1);
}

#[test]
fn cleanup_notifies_only_consumers_that_lost_visible_rows() {
    let mut lab = Lab::new();
    lab.create(0, "a", "history");
    lab.create(2, "b", "history");
    let page = lab.pull(1, "a", 10).unwrap();
    lab.ack(0, "a", &page).unwrap();
    lab.db
        .handle_insert(event("org.example.other", true, "other", 11))
        .unwrap();
    lab.db
        .handle_delete_events(InboxDeleteRequest {
            id: Some(2),
            ..Default::default()
        })
        .unwrap();
    assert_eq!(lab.pull(3, "b", 1).unwrap()["coverage"]["gap"], false);
    lab.post("keep", 15);
    lab.reopen(13);
    assert_eq!(lab.pull(3, "b", 1).unwrap()["coverage"]["gap"], true);
    assert_eq!(lab.pull(1, "a", 1).unwrap()["coverage"]["gap"], false);
    lab.post("after", 16);
    lab.db.handle_purge(0, 1).unwrap();
    assert_eq!(lab.pull(1, "a", 1).unwrap()["coverage"]["gap"], true);
    assert_eq!(lab.pull(1, "a", 1).unwrap()["messages"][0]["text"], "after");
}

#[test]
fn phone_owner_marks_only_visible_ids_or_a_bounded_snapshot() {
    let mut lab = Lab::new();
    lab.create(0, "reports", "history");
    lab.post("second", 11);
    let mut other = event("org.example.notes", false, "other", 12);
    other.source = EventSource::ManualNote;
    lab.db.handle_insert(other).unwrap();
    let key = lab.id[2..].to_string();
    assert_eq!(lab.db.captured_today(10, 13).unwrap(), 2);
    assert_eq!(lab.db.captured_today(10, 11).unwrap(), 1);
    assert_eq!(
        lab.db
            .owner_read(Read::Visible {
                thread_id: key.clone(),
                ids: vec![2, 3]
            })
            .unwrap(),
        2
    );
    assert_eq!(lab.db.owner_read(Read::All { through_id: 2 }).unwrap(), 1);
    assert_eq!(
        lab.db
            .owner_read(Read::Thread {
                thread_id: key.clone(),
                read: false,
                through_id: 1
            })
            .unwrap(),
        2
    );
    assert_eq!(
        lab.db
            .owner_read(Read::Thread {
                thread_id: key,
                read: true,
                through_id: 2
            })
            .unwrap(),
        1
    );
    lab.reopen(0);
    assert_eq!(lab.db.handle_stats().unwrap().unread_events, 1);
    assert_eq!(lab.read(1, None).unwrap()["subscriptions"][0]["pending"], 2);
    lab.db.handle_clear_inbox(true).unwrap();
    assert_eq!(lab.pull(1, "reports", 1).unwrap()["coverage"]["gap"], true);
}

#[test]
fn rotation_retains_progress_but_a_new_pairing_never_inherits_it() {
    let mut lab = Lab::new();
    lab.create(0, "daily", "history");
    lab.post("next", 20);
    let first = lab.pull(1, "daily", 1).unwrap();
    lab.ack(0, "daily", &first).unwrap();
    let second = lab.pull(1, "daily", 1).unwrap();
    let old = lab.clients.clients[0].sha384.clone();
    for (i, c) in lab.clients.clients[..2].iter_mut().enumerate() {
        c.enrollment_id = Some(old.clone());
        c.expires_at = Some(i64::MAX);
        c.agent_id = Some("bb".repeat(48));
        c.sha384 = if i == 0 { "bb" } else { "cc" }.repeat(48);
    }
    lab.clients.save(&lab.paths.allowed_clients_path).unwrap();
    assert!(lab.ack(0, "daily", &second).is_err());
    let fresh = lab.pull(1, "daily", 50).unwrap();
    assert_eq!(fresh["messages"].as_array().unwrap().len(), 1);
    assert_eq!(fresh["messages"][0]["text"], "next");
    lab.ack(0, "daily", &fresh).unwrap();
    for c in &mut lab.clients.clients[..2] {
        c.enrollment_id = None;
    }
    lab.clients.save(&lab.paths.allowed_clients_path).unwrap();
    assert_eq!(lab.read(1, None).unwrap()["subscriptions"], json!([]));
}

#[test]
fn restricted_apps_or_changed_membership_block_pending_acknowledgements() {
    let mut lab = Lab::new();
    lab.create(0, "daily", "history");
    let first = lab.pull(1, "daily", 1).unwrap();
    for c in &mut lab.clients.clients[..2] {
        c.policy.packages = Some(Vec::new());
    }
    lab.clients.save(&lab.paths.allowed_clients_path).unwrap();
    assert_eq!(lab.read(1, None).unwrap()["subscriptions"], json!([]));
    assert!(lab.pull(1, "daily", 1).is_err());
    assert!(lab.ack(0, "daily", &first).is_err());
    for c in &mut lab.clients.clients[..2] {
        c.policy.packages = None;
        c.policy.shared_threads.clear();
    }
    lab.clients.save(&lab.paths.allowed_clients_path).unwrap();
    assert!(lab.ack(0, "daily", &first).is_err());
    let state = lab.admin(0, json!({"op":"list"})).unwrap();
    assert_eq!(state["subscriptions"][0]["unavailable"], 1);
    assert!(state["available"].as_array().unwrap().is_empty());
}

#[test]
fn late_group_evidence_does_not_skip_earlier_posts_or_mix_owner_state() {
    let mut lab = Lab::new();
    lab.create(0, "daily", "now");
    let mut earlier = event(PKG, false, "late", 1);
    earlier.title = "Lab Room".into();
    earlier.sender = "Other".into();
    lab.db.handle_insert(earlier).unwrap();
    assert!(lab.pull(1, "daily", 1).unwrap()["receipt"].is_null());
    lab.post("already visible", 12);
    let first = lab.pull(1, "daily", 1).unwrap();
    lab.ack(0, "daily", &first).unwrap();
    let mut proof = event(PKG, true, "proof", 15);
    proof.sender = "Other".into();
    lab.db.handle_insert(proof).unwrap();
    assert_eq!(lab.read(1, None).unwrap()["subscriptions"][0]["pending"], 2);
    for expected in ["late", "proof"] {
        let batch = lab.pull(1, "daily", 1).unwrap();
        assert_eq!(batch["messages"][0]["text"], expected);
        lab.ack(0, "daily", &batch).unwrap();
    }
    assert_eq!(lab.read(1, None).unwrap()["subscriptions"][0]["pending"], 0);
    assert_eq!(lab.db.handle_stats().unwrap().unread_events, 4);
}

#[test]
fn one_subscription_tracks_each_granted_conversation_separately() {
    let mut lab = Lab::new();
    let other = "org.example.contact";
    lab.db
        .handle_insert(event(other, false, "private fixture", 11))
        .unwrap();
    let contact = fixture_id(&lab.db, other, "c");
    let group = lab.id.clone();
    for leaf in &mut lab.clients.clients[..2] {
        leaf.policy.shared_threads.push(contact.clone());
    }
    lab.clients.save(&lab.paths.allowed_clients_path).unwrap();
    let list = lab
        .admin(
            0,
            json!({
                "op": "create", "name": "daily", "start": "history", "threads": [group, contact]
            }),
        )
        .unwrap();
    assert_eq!(list["subscriptions"][0]["pending"], 2);
    let batch = lab.pull(1, "daily", 10).unwrap();
    assert_eq!(batch["messages"].as_array().unwrap().len(), 1);
    lab.id = contact.clone();
    assert!(lab.ack(0, "daily", &batch).is_err());
    let next = lab.pull(1, "daily", 10).unwrap();
    lab.id = group;
    lab.ack(0, "daily", &batch).unwrap();
    lab.reopen(0);
    let status = lab.read(1, None).unwrap();
    let entry = &status["subscriptions"][0];
    assert_eq!(entry["pending"], 1);
    assert!(
        entry["conversations"]
            .as_array()
            .unwrap()
            .iter()
            .any(|chat| { chat["conversation_id"] == contact && chat["pending"] == 1 })
    );
    lab.id = contact;
    lab.ack(0, "daily", &next).unwrap();
    assert_eq!(lab.read(1, None).unwrap()["subscriptions"][0]["pending"], 0);
    assert_eq!(lab.db.handle_stats().unwrap().unread_events, 2);
}
