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
                    act_pin: act.clone(),
                    enrollment_id: None,
                    expires_at: None,
                    sha384: hex_encode(&[(i * 2 + j + 1) as u8; 48]),
                    role,
                    policy: IdentityPolicy {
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
    fn rename(&self, n: usize, row: &Value, new_name: &str) -> Result<Value> {
        self.admin(n, json!({
            "op":"rename","name":row["subscription"],"new_name":new_name,"revision":row["revision"]
        }))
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
                conversation_ids: None,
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
                conversation_id: Some(self.id.clone()),
                receipt: Some(page["receipt"].as_str().unwrap().into()),
                batches: None,
            },
        )?)
    }
    fn ack_batches(&self, n: usize, name: &str, batches: Value) -> Result<Value> {
        self.db.subscriptions(Request::ack(
            &self.paths,
            &self.clients.clients[n],
            ActCommit::for_storage_test(),
            serde_json::from_value(json!({"subscription":name,"batches":batches}))?,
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
fn manager_binding_counts_only_expose_current_act_pins_and_totals() {
    let lab = Lab::new();
    lab.create(0, "daily", "now");
    lab.attach(0, "alerts", "history");
    let command = json!({"op":"binding_counts"});
    assert!(lab.admin(0, command.clone()).is_err());
    let a = &lab.clients.clients[0].sha384;
    let b = &lab.clients.clients[2].sha384;
    assert_eq!(lab.catalog(command).unwrap(), json!({(a):2,(b):0}));
}

#[test]
fn stable_id_follows_renames_and_never_resolves_to_a_reused_name() {
    let mut lab = Lab::new();
    let initial = lab.create(0, "daily", "history");
    let row = &initial["subscriptions"][0];
    let id = row["binding_id"].as_str().unwrap();
    assert!(id.parse::<BindingId>().is_ok());
    assert!(
        id.parse::<phone_mcp_core::types::SubscriptionName>()
            .is_err()
    );
    lab.create(2, "daily", "history");
    assert!(lab.pull(3, id, 10).is_err());
    let before = lab.pull(1, id, 1).unwrap();
    assert_eq!(before["binding_id"], id);
    let changed = lab.rename(0, row, "日报").unwrap();
    assert_eq!(changed["subscriptions"][0]["binding_id"], id);
    lab.reopen(0);
    assert!(lab.ack(0, id, &before).is_err());
    let after = lab.pull(1, id, 1).unwrap();
    assert_eq!(after["subscription"], "日报");
    assert!(lab.ack(2, id, &after).is_err());
    lab.ack(0, id, &after).unwrap();
    assert_eq!(lab.read(1, None).unwrap()["subscriptions"][0]["pending"], 0);
    lab.admin(
        0,
        json!({"op":"delete","name":"日报","revision":changed["subscriptions"][0]["revision"]}),
    )
    .unwrap();
    let replacement = lab.create(0, "日报", "history");
    assert_ne!(replacement["subscriptions"][0]["binding_id"], id);
    assert!(lab.pull(1, id, 1).is_err());
    assert!(lab.ack(0, id, &after).is_err());
    assert_eq!(lab.read(1, None).unwrap()["subscriptions"][0]["pending"], 1);
}

#[test]
fn v2_binding_ids_are_stable_before_first_write_and_ambiguous_ids_fail_closed() {
    let lab = Lab::new();
    lab.create(0, "daily", "history");
    lab.create(0, "alerts", "history");
    let scope = lab.clients.clients[0].scope();
    let mut old = serde_json::to_value(lab.db.ledger().unwrap()).unwrap();
    for item in old["bindings"][scope].as_object_mut().unwrap().values_mut() {
        item.as_object_mut().unwrap().remove("binding_id");
    }
    let raw = [
        b"prism-subscriptions/2\n".as_slice(),
        &serde_json::to_vec(&old).unwrap(),
    ]
    .concat();
    let ledger = Ledger::decode(&raw).unwrap();
    let id = &ledger.bindings[scope]["daily"].binding_id;
    assert_eq!(
        &Ledger::decode(&raw).unwrap().bindings[scope]["daily"].binding_id,
        id
    );
    let mut migrated = Ledger::decode(&ledger.encode().unwrap()).unwrap();
    assert_eq!(&migrated.bindings[scope]["daily"].binding_id, id);
    let entries = migrated.bindings.get_mut(scope).unwrap();
    assert_ne!(entries["alerts"].binding_id, *id);
    entries.get_mut("alerts").unwrap().binding_id = id.clone();
    assert!(Ledger::decode(&migrated.encode().unwrap()).is_err());
}

#[test]
fn rename_preserves_progress_per_identity_and_invalidates_stale_receipts() {
    let mut lab = Lab::new();
    lab.catalog(json!({"op":"define","title":"Private list","threads":[lab.id]}))
        .unwrap();
    lab.attach(0, "daily", "history");
    lab.attach(2, "早报", "history");
    lab.post("second", 11);
    let confirmed = lab.pull(1, "daily", 1).unwrap();
    lab.ack(0, "daily", &confirmed).unwrap();
    let pending = lab.pull(1, "daily", 1).unwrap();
    let other = lab.pull(3, "早报", 10).unwrap();
    let snapshot = lab.admin(0, json!({"op":"list"})).unwrap();
    let row = &snapshot["subscriptions"][0];
    assert_eq!(snapshot["can_rename"], true);
    assert!(lab.read(1, None).unwrap().get("can_rename").is_none());
    let renamed = lab.rename(0, row, "早报").unwrap();
    let new_row = &renamed["subscriptions"][0];
    assert_eq!(new_row["subscription"], "早报");
    assert_eq!(new_row["pending"], 1);
    assert_eq!(new_row["confirmed_batches"], 1);
    assert_ne!(new_row["revision"], row["revision"]);
    assert_eq!(new_row["definition_id"], row["definition_id"]);
    assert_eq!(new_row["last_ack_ms"], row["last_ack_ms"]);
    assert_eq!(renamed["definitions"][0]["title"], "Private list");
    let old = &snapshot["definitions"][0];
    assert!(
        lab.catalog(
            json!({"op":"delete_definition","definition_id":old["id"],"revision":old["revision"]})
        )
        .is_err()
    );
    lab.reopen(0);
    assert_eq!(lab.admin(0, json!({"op":"list"})).unwrap(), renamed);
    assert!(lab.pull(1, "daily", 1).is_err());
    assert_eq!(
        lab.pull(1, "早报", 1).unwrap()["messages"],
        pending["messages"]
    );
    assert!(lab.ack(0, "早报", &pending).is_err());
    assert_eq!(lab.read(3, None).unwrap()["subscriptions"][0]["pending"], 2);
    lab.ack(2, "早报", &other).unwrap();
    lab.rename(0, new_row, "daily").unwrap();
    assert!(lab.rename(0, row, "stale").is_err());
    assert!(lab.ack(0, "daily", &pending).is_err());
    assert!(lab.ack(0, "daily", &confirmed).is_err());
    lab.ack(0, "daily", &lab.pull(1, "daily", 1).unwrap())
        .unwrap();
    assert_eq!(lab.read(1, None).unwrap()["subscriptions"][0]["pending"], 0);
}

#[test]
fn rename_keeps_paused_and_unavailable_sources_with_retention_gaps() {
    let mut lab = Lab::new();
    let created = lab.create(0, "old", "history");
    lab.post("keep", 15);
    lab.reopen(13);
    let paused = lab
        .admin(
            0,
            json!({"op":"pause","name":"old","revision":created["subscriptions"][0]["revision"]}),
        )
        .unwrap();
    let mut restricted = lab.clients.clone();
    for leaf in &mut restricted.clients[..2] {
        leaf.policy.shared_threads.clear();
    }
    restricted.save(&lab.paths.allowed_clients_path).unwrap();
    let result = lab.rename(0, &paused["subscriptions"][0], "新名").unwrap();
    let row = &result["subscriptions"][0];
    assert_eq!(row["paused"], true);
    assert_eq!(row["unavailable"], 1);
    assert_eq!(row["conversations"], json!([]));
    lab.clients.save(&lab.paths.allowed_clients_path).unwrap();
    assert!(lab.pull(1, "新名", 1).is_err());
    lab.admin(
        0,
        json!({"op":"resume","name":"新名","revision":row["revision"]}),
    )
    .unwrap();
    let page = lab.pull(1, "新名", 1).unwrap();
    assert_eq!(page["coverage"]["gap"], true);
    assert_eq!(page["messages"][0]["text"], "keep");
}

#[test]
fn rename_requires_current_act_pin_and_a_free_name_even_at_capacity() {
    let lab = Lab::new();
    lab.create(0, "daily", "history");
    for i in 1..MAX_SUBSCRIPTIONS {
        lab.attach(0, &format!("task{i}"), "now");
    }
    let state = lab.admin(0, json!({"op":"list"})).unwrap();
    let row = &state["subscriptions"][0];
    for invalid in ["", "daily", "task1", "a b", "-bad", &"中".repeat(33)] {
        assert!(lab.rename(0, row, invalid).is_err());
    }
    assert!(lab.rename(1, row, "new").is_err());
    assert!(lab.rename(2, row, "new").is_err());
    assert_eq!(lab.admin(0, json!({"op":"list"})).unwrap(), state);
    let renamed = lab.rename(0, row, "新名字").unwrap();
    assert_eq!(
        renamed["subscriptions"].as_array().unwrap().len(),
        MAX_SUBSCRIPTIONS
    );
    assert_eq!(
        lab.pull(1, "新名字", 1).unwrap()["messages"][0]["text"],
        "first"
    );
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
fn owner_skips_backlog_only_up_to_the_committed_tail_of_one_subscription() {
    let mut lab = Lab::new();
    for i in 1..=2100 {
        lab.post(&format!("synthetic {i}"), 10 + i);
    }
    let first = lab.create(0, "daily", "history");
    assert_eq!(first["subscriptions"][0]["pending"], 2101);
    let revision = &first["subscriptions"][0]["revision"];
    lab.create(0, "other", "history");
    lab.create(2, "daily", "history");
    let outstanding = lab.pull(1, "daily", 100).unwrap();
    assert_eq!(outstanding["has_more"], true);
    let request = json!({
        "op":"reset", "name":"daily", "revision":revision,
        "start":"now", "threads":[lab.id]
    });
    let result = lab.admin(0, request.clone()).unwrap();
    assert_eq!(result["subscriptions"][0]["pending"], 0);
    assert_eq!(result["subscriptions"][1]["pending"], 2101);
    assert_eq!(
        lab.read(3, None).unwrap()["subscriptions"][0]["pending"],
        2101
    );
    assert_eq!(lab.db.handle_stats().unwrap().unread_events, 2101);
    lab.reopen(0);
    lab.post("after reset", 2111);
    assert!(lab.admin(0, request).is_err());
    assert!(lab.ack(0, "daily", &outstanding).is_err());
    let batch = lab.pull(1, "daily", 100).unwrap();
    assert_eq!(batch["messages"].as_array().unwrap().len(), 1);
    assert_eq!(batch["messages"][0]["text"], "after reset");
    assert_eq!(lab.db.handle_stats().unwrap().unread_events, 2102);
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
        c.act_pin = "bb".repeat(48);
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

impl Lab {
    fn catalog(&self, request: Value) -> Result<Value> {
        self.db.subscriptions(Request::manager(
            &self.paths,
            serde_json::from_value(request)?,
        )?)
    }
    fn catalog_snapshot(&self) -> Value {
        self.catalog(json!({"op":"catalog"})).unwrap()
    }
    fn attach(&self, n: usize, name: &str, start: &str) -> Value {
        let row = &self.catalog_snapshot()["definitions"][0];
        self.admin(n,json!({"op":"bind","name":name,"start":start,"definition_id":row["id"],"revision":row["revision"]})).unwrap()
    }
    fn other(&mut self) -> String {
        let pkg = "org.example.second";
        self.db
            .handle_insert(event(pkg, false, "past", 13))
            .unwrap();
        let id = fixture_id(&self.db, pkg, "c");
        for c in &mut self.clients.clients[..2] {
            c.policy.shared_threads.push(id.clone());
        }
        self.clients.save(&self.paths.allowed_clients_path).unwrap();
        id
    }
}

#[test]
fn definition_is_independent_of_agents_and_edits_preserve_existing_progress() {
    let mut lab = Lab::new();
    let second = lab.other();
    for bad in [
        json!([]),
        json!(["t"]),
        json!([lab.id, lab.id]),
        json!(["c_00000000000000000000000000000000"]),
    ] {
        assert!(
            lab.catalog(json!({"op":"define","title":"Test","threads":bad}))
                .is_err()
        );
    }
    let title = "internal manager title";
    let cat = lab
        .catalog(json!({"op":"define","title":title,"threads":[lab.id]}))
        .unwrap();
    assert_eq!(cat["bindings"], json!([]));
    assert_eq!(lab.read(1, None).unwrap()["subscriptions"], json!([]));
    let old = &cat["definitions"][0];
    lab.attach(0, "daily", "history");
    let batch = lab.pull(1, "daily", 1).unwrap();
    lab.ack(0, "daily", &batch).unwrap();
    lab.attach(0, "alerts", "now");
    lab.attach(2, "daily", "history");
    lab.post("next", 14);
    let pending = lab.pull(1, "daily", 1).unwrap();
    let edit = |d: &Value, threads: Value| json!({"op":"edit_definition","title":title,"definition_id":d["id"],"revision":d["revision"],"threads":threads});
    assert!(lab.catalog(edit(old, json!([lab.id, second]))).is_err());
    let row = &lab.catalog_snapshot()["definitions"][0];
    let updated = lab.catalog(edit(row, json!([lab.id, second]))).unwrap();
    assert!(lab.ack(0, "daily", &pending).is_err());
    lab.db
        .handle_insert(event("org.example.second", false, "arrived", 15))
        .unwrap();
    lab.reopen(0);
    let state = lab.read(1, None).unwrap();
    assert_eq!(state["subscriptions"][1]["pending"], 2);
    assert!(!state.to_string().contains(title));
    assert!(!state.to_string().contains("definition_id"));
    let state = lab.read(3, None).unwrap();
    assert_eq!(state["subscriptions"][0]["pending"], 2);
    assert!(!state.to_string().contains(&second));
    let owner = lab.admin(2, json!({"op":"list"})).unwrap();
    assert_eq!(owner["subscriptions"][0]["unavailable"], 1);
    lab.admin(
        2,
        json!({"op":"delete","name":"daily","revision":owner["subscriptions"][0]["revision"]}),
    )
    .unwrap();
    let drop_all = |d: &Value| json!({"op":"delete_definition","definition_id":d["id"],"revision":d["revision"]});
    assert!(lab.catalog(drop_all(&updated["definitions"][0])).is_err());
    assert_eq!(
        lab.catalog_snapshot()["bindings"].as_array().unwrap().len(),
        2
    );
    let removed = lab
        .catalog(edit(
            &lab.catalog_snapshot()["definitions"][0],
            json!([lab.id]),
        ))
        .unwrap();
    assert_eq!(lab.read(1, None).unwrap()["subscriptions"][1]["pending"], 1);
    lab.catalog(drop_all(&removed["definitions"][0])).unwrap();
    assert_eq!(lab.read(1, None).unwrap()["subscriptions"], json!([]));
    assert_eq!(lab.db.handle_stats().unwrap().unread_events, 4);
}

#[test]
fn migration_of_encrypted_v1_never_merges_same_named_bindings() {
    let mut lab = Lab::new();
    let mut legacy = json!({});
    for n in [0, 2] {
        let agent = lab.clients.clients[n].scope();
        legacy[agent] = json!({"daily":{"revision":"123","paused":n==2,"last_ack_ms":102,
            "threads":{(lab.id.clone()):{"package":PKG,"position":{"visible":1,"row":1},"gap":n==2,"last_receipt":null}}}});
    }
    let salt = random_bytes::<32>().unwrap();
    let nonce = random_bytes::<12>().unwrap();
    let key = hkdf_sha384_aes256_key(lab.db.master_key.as_ref(), salt.as_ref(), CONTEXT).unwrap();
    let ciphertext =
        aes256_gcm_seal(&key, &nonce, CONTEXT, &serde_json::to_vec(&legacy).unwrap()).unwrap();
    save(
        &lab.db.disk,
        &[salt.as_slice(), nonce.as_slice(), ciphertext.as_slice()].concat(),
    )
    .unwrap();
    lab.reopen(0);
    let catalog = lab.catalog_snapshot();
    assert_eq!(catalog["definitions"].as_array().unwrap().len(), 2);
    assert_eq!(catalog, lab.catalog_snapshot());
    lab.post("new", 15);
    let page = lab.pull(1, "daily", 10).unwrap();
    assert_eq!(page["messages"].as_array().unwrap().len(), 1);
    lab.ack(0, "daily", &page).unwrap();
    lab.reopen(0);
    assert_eq!(
        lab.catalog_snapshot()["definitions"],
        catalog["definitions"]
    );
    let other = &lab.read(3, None).unwrap()["subscriptions"][0];
    assert_eq!(other["paused"], true);
    assert_eq!(other["last_ack_ms"], 102);
    assert_eq!(other["pending"], 1);
    assert_eq!(other["conversations"][0]["gap"], true);
}

#[test]
fn two_agents_bound_to_one_list_keep_independent_progress_after_reopen() {
    let mut lab = Lab::new();
    let second = lab.other();
    for leaf in &mut lab.clients.clients[2..] {
        leaf.policy.shared_threads.push(second.clone());
        leaf.policy.acknowledge = Some(false);
    }
    lab.clients.save(&lab.paths.allowed_clients_path).unwrap();
    lab.catalog(json!({"op":"define","title":"Lab","threads":[lab.id,second]}))
        .unwrap();
    lab.attach(0, "项目日报_第2组", "now");
    lab.attach(2, "技术交流群提醒-繁體中文綁定", "history");
    let check = |lab: &Lab, daily, alerts, unread| {
        let catalog = lab.catalog_snapshot();
        let bindings = catalog["bindings"].as_array().unwrap();
        assert_eq!(bindings.len(), 2);
        for (reader, name, pending) in [
            (1, "项目日报_第2组", daily),
            (3, "技术交流群提醒-繁體中文綁定", alerts),
        ] {
            let row = bindings.iter().find(|b| b["subscription"] == name).unwrap();
            assert_eq!(row["definition_id"], catalog["definitions"][0]["id"]);
            assert_eq!(row["pending"], pending);
            let status = lab.read(reader, None).unwrap();
            assert_eq!(status["subscriptions"][0]["subscription"], name);
            assert_eq!(status["subscriptions"][0]["pending"], pending);
        }
        assert_eq!(lab.db.handle_stats().unwrap().unread_events, unread);
    };
    check(&lab, 0, 2, 2);
    lab.post("new group message", 14);
    lab.db
        .handle_insert(event(
            "org.example.second",
            false,
            "new contact message",
            15,
        ))
        .unwrap();
    let batch = lab.pull(3, "技术交流群提醒-繁體中文綁定", 10).unwrap();
    assert!(lab.ack(2, "技术交流群提醒-繁體中文綁定", &batch).is_err());
    let page = lab
        .read(
            1,
            Some(
                serde_json::from_value(json!({
                    "subscription":"项目日报_第2组", "conversation_ids":[lab.id,second]
                }))
                .unwrap(),
            ),
        )
        .unwrap();
    let receipts = batch_receipts(&page);
    assert_eq!(receipts.len(), 2);
    check(&lab, 2, 4, 4);
    lab.ack_batches(0, "项目日报_第2组", json!(receipts))
        .unwrap();
    lab.reopen(0);
    check(&lab, 0, 4, 4);
}

fn batch_receipts(page: &Value) -> Vec<Value> {
    page["batches"]
        .as_array()
        .unwrap()
        .iter()
        .map(|b| json!({"conversation_id":b["conversation_id"],"receipt":b["receipt"]}))
        .collect()
}

#[test]
fn cross_chat_receipts_commit_once_or_not_at_all() {
    let mut lab = Lab::new();
    let second = lab.other();
    lab.admin(
        0,
        json!({"op":"create","name":"daily","start":"history","threads":[lab.id,second]}),
    )
    .unwrap();
    lab.post("extra", 19);
    let pull = |args: Value| lab.read(1, Some(serde_json::from_value(args)?));
    for bad in [
        json!([]),
        json!(null),
        json!([lab.id, lab.id]),
        json!([lab.id, "guessed"]),
    ] {
        assert!(pull(json!({"subscription":"daily","conversation_ids":bad})).is_err());
    }
    assert!(pull(json!({"subscription":"daily","conversation_ids":[lab.id,second],"conversation_id":lab.id})).is_err());
    let page =
        pull(json!({"subscription":"daily","conversation_ids":[lab.id,second],"limit":2})).unwrap();
    let first = &page["batches"][0];
    assert_eq!(first["has_more"], true);
    assert_eq!(first["messages"].as_array().unwrap().len(), 1);
    let ack = |batches| lab.ack_batches(0, "daily", batches);
    let mut receipts = batch_receipts(&page);
    let good = json!(receipts);
    receipts[1]["receipt"] = receipts[0]["receipt"].clone();
    assert!(ack(json!(receipts)).is_err());
    assert!(ack(json!([receipts[0], receipts[0]])).is_err());
    assert_eq!(lab.read(1, None).unwrap()["subscriptions"][0]["pending"], 3);
    assert_eq!(ack(good.clone()).unwrap()["already_acknowledged"], false);
    assert_eq!(ack(good).unwrap()["already_acknowledged"], true);
    let owner = lab.admin(0, json!({"op":"list"})).unwrap();
    assert_eq!(owner["subscriptions"][0]["confirmed_batches"], 2);
    assert!(
        !lab.read(1, None)
            .unwrap()
            .to_string()
            .contains("confirmed_batches")
    );
    assert_eq!(lab.read(1, None).unwrap()["subscriptions"][0]["pending"], 1);
    assert_eq!(lab.db.handle_stats().unwrap().unread_events, 3);
}

impl Lab {
    fn edit(&self, n: usize, revision: &str, mut args: Value) -> Result<Value> {
        args["sha384"] = json!(self.clients.clients[n].sha384);
        args["name"] = json!(self.clients.clients[n].label);
        args["policy_revision"] = json!(revision);
        self.db.subscriptions(Request::policy(&self.paths, args)?)
    }
}

#[test]
fn manager_policy_changes_are_versioned_per_pair_and_never_rebased() {
    let mut lab = Lab::new();
    let second = lab.other();
    let old = json!({"policy":{"approval":"phone","packages":null,"display_access":"control",
        "auto_renew":true,"shared_threads":[lab.id,second],"acknowledge":true}});
    lab.create(0, "work", "history");
    let batch = lab.pull(1, "work", 1).unwrap();
    let remove = json!({"chats":{"add":[],"remove":[second]}});
    let dir = File::open(&lab.paths.pki_dir).unwrap();
    let lock = crate::authority::PkiLock::acquire(&dir).unwrap();
    assert_eq!(
        lab.edit(0, "0", remove.clone()).unwrap_err().to_string(),
        "PKI_BUSY"
    );
    drop(lock);
    assert!(lab.edit(1, "0", remove.clone()).is_err());
    lab.edit(0, "0", remove).unwrap();
    assert_eq!(
        lab.edit(0, "0", old.clone()).unwrap_err().to_string(),
        "POLICY_CHANGED"
    );
    let snapshot = AllowedClients::load(&lab.paths.allowed_clients_path).unwrap();
    assert_eq!(snapshot.clients[0].policy, snapshot.clients[1].policy);
    assert_eq!(snapshot.clients[0].policy.shared_threads, [lab.id.clone()]);
    assert_eq!(snapshot.clients[0].policy.revision(), 1);
    assert_eq!(snapshot.clients[2..], lab.clients.clients[2..]);
    assert!(lab.ack(0, "work", &batch).is_err());
    lab.edit(0, "1", json!({"chats":{"add":[second],"remove":[]}}))
        .unwrap();
    assert!(lab.edit(0, "0", old.clone()).is_err());
    lab.edit(0, "2", old).unwrap();
    lab.edit(0, "3", json!({"chats":{"add":[],"remove":[lab.id,second]}}))
        .unwrap();
    let saved = AllowedClients::load(&lab.paths.allowed_clients_path).unwrap();
    let policy = &saved.clients[0].policy;
    assert!(policy.shared_threads.is_empty() && !policy.can_ack());
    assert!(policy.auto_renew && policy.can_control());
    assert_eq!(policy.revision(), 4);
    assert_eq!(&saved.clients[1].policy, policy);
    assert_eq!(saved.clients[2..], lab.clients.clients[2..]);
    lab.edit(0, "4", json!({"chats":{"add":[second],"remove":[]}}))
        .unwrap();
    assert!(
        !AllowedClients::load(&lab.paths.allowed_clients_path)
            .unwrap()
            .clients[0]
            .policy
            .can_ack()
    );
}

#[test]
fn binding_adds_only_live_sources_from_the_reviewed_definition() {
    let mut lab = Lab::new();
    let second = lab.other();
    let first = lab
        .catalog(json!({"op":"define","title":"Example","threads":[second]}))
        .unwrap();
    let def = &first["definitions"][0];
    let delta = |row: &Value, id: &str| {
        json!({"chats":{"add":[id],"remove":[],"subscription":{
        "definition_id":row["id"],"revision":row["revision"]}}})
    };
    let stale = delta(def, &second);
    lab.attach(0, "work", "history");
    assert_eq!(
        lab.edit(2, "0", stale).unwrap_err().to_string(),
        "DEFINITION_CHANGED"
    );
    let current = lab.catalog_snapshot();
    let def = &current["definitions"][0];
    assert!(
        lab.edit(2, "0", delta(def, &format!("c_{}", "e".repeat(32))))
            .is_err()
    );
    for invalid in [
        json!({"chats":{"add":[second,second],"remove":[]}}),
        json!({"chats":{"add":[second],"remove":[second]}}),
        json!({"chats":{"add":["r_bad"],"remove":[]}}),
        json!({"policy":{"shared_threads":[]}}),
        json!({"chats":{"add":[second],"remove":[]},"policy":{}}),
    ] {
        assert!(lab.edit(2, "0", invalid).is_err());
    }
    let add = delta(def, &second);
    let mut blocked = lab.clients.clone();
    for leaf in &mut blocked.clients[2..] {
        leaf.policy.packages = Some(vec![PKG.into()]);
    }
    blocked.save(&lab.paths.allowed_clients_path).unwrap();
    assert!(lab.edit(2, "0", add.clone()).is_err());
    lab.clients.save(&lab.paths.allowed_clients_path).unwrap();
    lab.db
        .handle_delete_events(InboxDeleteRequest {
            thread_id: Some(second[2..].into()),
            ..Default::default()
        })
        .unwrap();
    assert!(lab.edit(2, "0", add.clone()).is_err());
    lab.db
        .handle_insert(event("org.example.second", false, "again", 26))
        .unwrap();
    lab.edit(2, "0", add).unwrap();
    let saved = AllowedClients::load(&lab.paths.allowed_clients_path).unwrap();
    assert_eq!(saved.clients[2].policy.shared_threads, [lab.id, second]);
    assert_eq!(saved.clients[2].policy, saved.clients[3].policy);
    assert_eq!(saved.clients[..2], lab.clients.clients[..2]);
}

#[test]
fn chat_details_are_per_source_and_do_not_grant_or_consume_messages() {
    let mut lab = Lab::new();
    let second = lab.other();
    lab.catalog(json!({"op":"define","title":"Test list","threads":[lab.id,second]}))
        .unwrap();
    lab.attach(0, "same", "now");
    lab.attach(2, "same", "history");
    lab.post("private sample", 20);
    lab.db
        .handle_insert(event("org.example.second", false, "unrelated", 30))
        .unwrap();
    let request = json!({"op":"chat_access","thread_id":&lab.id[2..]});
    assert!(lab.admin(0, request.clone()).is_err());
    assert!(
        lab.catalog(json!({"op":"chat_access","thread_id":"bogus"}))
            .is_err()
    );
    let before = lab.db.handle_stats().unwrap().unread_events;
    let view = lab.catalog(request.clone()).unwrap();
    assert_eq!(view["grants"].as_array().unwrap().len(), 2);
    assert_eq!(view["count"], 2);
    let source = &view["sources"][0];
    assert_eq!(source["bindings"][0]["pending"], 1);
    assert_eq!(source["bindings"][1]["pending"], 2);
    assert_eq!(lab.read(1, None).unwrap()["subscriptions"][0]["pending"], 2);
    for value in ["private sample", "unrelated", &second] {
        assert!(!view.to_string().contains(value));
    }
    assert_eq!(lab.db.handle_stats().unwrap().unread_events, before);
    let detach = json!({"op":"remove_source","definition_id":source["id"],
        "revision":source["revision"],"conversation_id":lab.id});
    lab.edit(2, "0", json!({"chats":{"add":[],"remove":[lab.id]}}))
        .unwrap();
    let view = lab.catalog(request.clone()).unwrap();
    assert_eq!(view["grants"].as_array().unwrap().len(), 1);
    assert!(view["sources"][0]["bindings"][1]["pending"].is_null());
    assert_eq!(view["sources"][0]["bindings"][0]["pending"], 1);
    lab.catalog(detach.clone()).unwrap();
    assert!(lab.catalog(detach).is_err());
    let view = lab.catalog(request).unwrap();
    assert_eq!(view["sources"], json!([]));
    assert_eq!(view["grants"].as_array().unwrap().len(), 1);
    assert_eq!(lab.read(1, None).unwrap()["subscriptions"][0]["pending"], 1);
    let only = &lab.catalog_snapshot()["definitions"][0];
    assert!(
        lab.catalog(
            json!({"op":"remove_source","definition_id":only["id"],"revision":only["revision"],
        "conversation_id":second})
        )
        .is_err()
    );
    assert_eq!(lab.db.handle_stats().unwrap().unread_events, before);
}

#[test]
fn deleting_observed_chat_history_preserves_new_arrivals_sources_and_grants() {
    let mut lab = Lab::new();
    lab.create(0, "daily", "history");
    let thread = lab.id[2..].to_owned();
    let req = json!({"op":"chat_access","thread_id":thread});
    let view = lab.catalog(req.clone()).unwrap();
    lab.post("new arrival", 25);
    let deleted = lab
        .db
        .handle_delete_events(InboxDeleteRequest {
            thread_id: Some(thread),
            through_id: view["through_id"].as_i64(),
            ..Default::default()
        })
        .unwrap();
    assert_eq!(deleted.deleted, 1);
    let after = lab.catalog(req).unwrap();
    assert_eq!(after["grants"], view["grants"]);
    assert_eq!(after["count"], 1);
    assert_eq!(after["sources"][0]["bindings"][0]["pending"], 1);
    assert_eq!(after["sources"][0]["bindings"][0]["gap"], true);
    assert_eq!(
        lab.pull(1, "daily", 5).unwrap()["messages"][0]["text"],
        "new arrival"
    );
    assert_eq!(
        AllowedClients::load(&lab.paths.allowed_clients_path).unwrap(),
        lab.clients
    );
}

#[test]
fn progress_rules_follow_stable_bindings_and_remain_independent_of_apps() {
    use phone_mcp_core::config::{AgentApproval, DisplayAccess};
    use phone_mcp_core::permissions::{Permissions, Rule};
    let mut lab = Lab::new();
    let created = lab.create(0, "daily", "history");
    let id = created["subscriptions"][0]["binding_id"]
        .as_str()
        .unwrap()
        .to_owned();
    let mut scopes = Permissions::closed();
    scopes.bindings.insert(id.clone(), Rule::Auto);
    let mut policy = lab.clients.clients[0].policy.clone();
    policy.permissions = Some(scopes);
    policy.approval = AgentApproval::Phone;
    policy.acknowledge = Some(true);
    policy.display_access = Some(DisplayAccess::Off);
    policy.packages = Some(vec![]);
    lab.edit(0, "0", json!({"policy":policy})).unwrap();
    lab.clients = AllowedClients::load(&lab.paths.allowed_clients_path).unwrap();
    let page = lab.pull(1, "daily", 10).unwrap();
    assert!(lab.ack(0, "daily", &page).is_ok());
    let row = &lab.admin(0, json!({"op":"list"})).unwrap()["subscriptions"][0];
    lab.rename(0, row, "新名称").unwrap();
    lab.create(0, "daily", "history");
    let reused = lab.pull(1, "daily", 10).unwrap();
    assert!(lab.ack(0, "daily", &reused).is_err());
    let resolve = |label: &str| {
        lab.db.subscriptions(
            Request::resolve_ack(&lab.paths, &lab.clients.clients[0], label.into()).unwrap(),
        )
    };
    assert_eq!(resolve("新名称").unwrap(), id);
    assert!(resolve("daily").is_err());
    let listing = lab.admin(0, json!({"op":"list"})).unwrap();
    let renamed = listing["subscriptions"]
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["subscription"] == "新名称")
        .unwrap();
    lab.admin(
        0,
        json!({"op":"delete","name":"新名称","revision":renamed["revision"]}),
    )
    .unwrap();
    let mut edit = json!({"policy":lab.clients.clients[0].policy});
    edit["policy"].as_object_mut().unwrap().remove("revision");
    let mut incomplete = edit.clone();
    incomplete["policy"]["permissions"]
        .as_object_mut()
        .unwrap()
        .remove("message_packages");
    assert!(lab.edit(0, "1", incomplete).is_err());
    let mut bad = edit.clone();
    bad["policy"]["permissions"]["bindings"][&id] = json!("once");
    assert!(lab.edit(0, "1", bad).is_err());
    lab.edit(0, "1", edit).unwrap();
    let saved = AllowedClients::load(&lab.paths.allowed_clients_path).unwrap();
    let updated = &saved.clients[0].policy;
    assert!(updated.permissions.as_ref().unwrap().bindings.is_empty());
    assert!(!updated.can_ack());
    assert_eq!(lab.db.handle_stats().unwrap().unread_events, 1);
}
