use super::super::tests::{event, fixture_id};
use super::*;
use crate::storage::{InboxDeleteRequest, owner_read::Change as Read};
use phone_mcp_core::types::{EventSource, RuntimeMode};

const PKG: &str = "org.example.synthetic";

// Only the disposable x86 AVD test binary can prepare this empty store.
// There is no seeding RPC, and the running service never accepts test data
// or grants through a side channel.
#[cfg(all(target_arch = "x86_64", target_env = "musl"))]
#[test]
#[ignore = "requires two freshly enrolled identities in a disposable Android guest"]
fn seed_delivery_guest() -> Result<()> {
    let paths = crate::android::guest_paths();
    ensure!(!paths.db_path.try_exists()? && !paths.master_key_path.try_exists()?);
    let mut clients = AllowedClients::load(&paths.allowed_clients_path)?;
    ensure!(clients.clients.len() == 4);
    for leaf in &mut clients.clients {
        ensure!(matches!(leaf.label.as_str(), "queue-a" | "queue-b"));
        leaf.policy = closed_policy();
    }
    clients.save(&paths.allowed_clients_path)?;
    let key = crate::load_or_create_master_key(&paths.master_key_path)?;
    let mut db = StorageActor::open(&paths.db_path, key, 0)?;
    let now = crate::state::now_epoch_ms();
    for (index, body) in [
        "First delivery",
        "After disconnect",
        "After restart",
        "After revocation",
        "模拟观测站将于周五进行天线检修。",
        "模拟展览的集合地点改到青松厅。",
    ]
    .iter()
    .enumerate()
    {
        db.handle_insert(event(PKG, true, body, now - 10000 + index as i64 * 1000))?;
    }
    let id = fixture_id(&db, PKG, "r");
    let manage = |request: Value| {
        db.subscriptions(Request::manager(&paths, serde_json::from_value(request)?)?)
    };
    let mut catalog = manage(json!({"op":"define","title":"Synthetic","threads":[id]}))?;
    let d = &catalog["definitions"][0];
    manage(
        json!({"op":"create_group","title":"daily","start":"history",
        "definition_id":d["id"],"revision":d["revision"]}),
    )?;
    for leaf in clients.clients.iter().filter(|c| c.role == ClientRole::Act) {
        catalog = manage(json!({"op":"catalog"}))?;
        let d = &catalog["definitions"][0];
        let g = &catalog["groups"][0];
        manage(
            json!({"op":"bind","name":"daily","start":"checkpoint","sha384":leaf.sha384,
            "definition_id":d["id"],"revision":d["revision"],
            "membership":{"policy_revision":leaf.policy.revision().to_string(),"threads":[id],
            "group_id":g["group_id"],"group_revision":g["revision"],"rule":"auto"}}),
        )?;
    }
    let catalog = manage(json!({"op":"catalog"}))?;
    ensure!(
        catalog["groups"][0]["pending"] == 6 && catalog["bindings"].as_array().unwrap().len() == 2
    );
    Ok(())
}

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
        // Seed an independent queue on top of a hand-built policy fixture.
        // Live membership edits use the full Manager API below.
        if data["op"] == "create" || (data["op"] == "bind" && data.get("membership").is_none()) {
            let mut ledger = self.db.ledger()?;
            let leaf = &self.clients.clients[n];
            ensure!(leaf.role == ClientRole::Act, "AGENT_REQUIRED");
            let id = if data["op"] == "create" {
                let sources = self
                    .db
                    .source_set(serde_json::from_value(data["threads"].clone())?, None)?;
                ledger.insert(data["name"].as_str().unwrap().into(), sources)?
            } else {
                data["definition_id"].as_str().unwrap().into()
            };
            let row = ledger
                .summaries()
                .into_iter()
                .find(|d| d["id"] == id)
                .unwrap();
            let keys = row["threads"]
                .as_array()
                .unwrap()
                .iter()
                .filter(|k| leaf.policy.shared_threads.iter().any(|t| *k == t))
                .collect::<Vec<_>>();
            let change = serde_json::from_value(
                json!({"op":"bind","definition_id":id,"revision":row["revision"],"name":data["name"],"start":data["start"],
                "membership":{"policy_revision":leaf.policy.revision().to_string(),"threads":keys,"rule":"deny"}}),
            )?;
            self.db.change_binding(
                &mut ledger,
                &Identity {
                    scope: leaf.scope(),
                    policy: &leaf.policy,
                    reader: [0; 48],
                },
                change,
            )?;
            save(&self.db.disk, &self.db.seal_ledger(&ledger)?)?;
            return self.admin(n, json!({"op":"list"}));
        }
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
    fn session(s: &str) -> Consumer {
        Consumer::new(std::sync::Weak::new(), s.as_bytes())
    }
    fn claim_request(&self, n: usize, s: &str, args: Value) -> Result<Request> {
        let leaf = &self.clients.clients[n];
        let mut claim: Claim = serde_json::from_value(args)?;
        if claim.needs_review() {
            let plan = Request::claim(
                &self.paths,
                leaf,
                Self::session(s),
                ActCommit::for_storage_test(),
                claim.clone(),
            )?;
            let reply = self.db.subscriptions(plan)?;
            ensure!(claim.prepare(reply)?.is_none(), "NO_BATCH");
        }
        Request::claim(
            &self.paths,
            leaf,
            Self::session(s),
            ActCommit::for_storage_test(),
            claim,
        )
    }
    fn claim(&self, n: usize, s: &str, args: Value) -> Result<Value> {
        let mut claim: Claim = serde_json::from_value(args)?;
        let request = |p| {
            Request::claim(
                &self.paths,
                &self.clients.clients[n],
                Self::session(s),
                ActCommit::for_storage_test(),
                p,
            )
        };
        if claim.needs_review() {
            let reply = self.db.subscriptions(request(claim.clone())?)?;
            if let Some(reply) = claim.prepare(reply)? {
                return Ok(reply);
            }
        }
        self.db.subscriptions(request(claim)?)
    }
    fn read(&self, n: usize, pull: Option<Pull>) -> Result<Value> {
        if n % 2 == 1
            && let Some(p) = &pull
            && p.lease.is_none()
            && self.clients.clients[n].policy.can_ack()
        {
            let mut args = json!({"subscription":p.subscription,"limit":p.limit});
            if let Some(i) = &p.conversation_id {
                args["conversation_id"] = json!(i);
            }
            if let Some(i) = &p.conversation_ids {
                args["conversation_ids"] = json!(i);
            }
            match self.claim(n - 1, "first", args) {
                Ok(result) if result["status"] == "claimed" => {
                    let mut page = self.preview(
                        n,
                        Some(serde_json::from_value(
                            json!({"subscription":p.subscription,"lease":result["lease"]}),
                        )?),
                    )?;
                    page["lease"] = result["lease"].clone();
                    return Ok(page);
                }
                Ok(result) if result["status"] != "empty" => return Ok(result),
                Err(e) if e.to_string() != "ACK_NOT_ALLOWED" => return Err(e),
                _ => {}
            }
        }
        self.preview(n, pull)
    }
    fn preview(&self, n: usize, pull: Option<Pull>) -> Result<Value> {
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
                lease: None,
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
            Self::session("first"),
            ActCommit::for_storage_test(),
            Ack {
                lease: page["lease"].as_str().context("no lease")?.into(),
                subscription: name.into(),
                conversation_id: Some(self.id.clone()),
                receipt: Some(page["receipt"].as_str().context("no receipt")?.into()),
                batches: None,
            },
        )?)
    }
    fn ack_batches(&self, n: usize, name: &str, lease: &Value, batches: Value) -> Result<Value> {
        self.db.subscriptions(Request::ack(
            &self.paths,
            &self.clients.clients[n],
            Self::session("first"),
            ActCommit::for_storage_test(),
            serde_json::from_value(json!({"subscription":name,"lease":lease,"batches":batches}))?,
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
    let batch = lab.preview(1, Some(explicit)).unwrap();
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
    assert_eq!(competing["status"], "busy");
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
        .query_row("SELECT sealed FROM consumer_state", [], |r| r.get(0))
        .unwrap();
    assert!(!disk.windows(lab.id.len()).any(|w| w == lab.id.as_bytes()));
}

#[test]
fn identity_rename_keeps_binding_progress_with_the_enrollment_not_the_name() {
    let mut lab = Lab::new();
    let initial = lab.create(0, "daily", "history");
    let id = initial["subscriptions"][0]["binding_id"].as_str().unwrap();
    let page = lab.pull(1, id, 1).unwrap();
    lab.ack(0, id, &page).unwrap();
    lab.post("second", 11);
    let scope = lab.clients.clients[0].scope().to_owned();
    let pin = hex_encode(&[5; 48]);
    for (i, row) in lab.clients.clients[..2].iter_mut().enumerate() {
        row.enrollment_id = Some(scope.clone());
        row.expires_at = Some(i64::MAX);
        row.act_pin = pin.clone();
        row.label = "renamed".into();
        row.sha384 = hex_encode(&[5 + i as u8; 48]);
    }
    for row in &mut lab.clients.clients[2..] {
        row.label = "alpha".into();
    }
    lab.clients.save(&lab.paths.allowed_clients_path).unwrap();
    lab.reopen(0);
    let next = lab.pull(1, id, 10).unwrap();
    assert_eq!(next["messages"].as_array().unwrap().len(), 1);
    assert_eq!(next["messages"][0]["text"], "second");
    assert!(lab.pull(3, id, 10).is_err());
    assert_eq!(lab.catalog(json!({"op":"binding_counts"})).unwrap()[pin], 1);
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
fn duplicate_member_ids_and_old_envelopes_fail_closed() {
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
    assert!(Ledger::decode(&raw).is_err());
    let mut migrated = lab.db.ledger().unwrap();
    let id = migrated.bindings[scope]["daily"].binding_id.clone();
    let entries = migrated.bindings.get_mut(scope).unwrap();
    assert_ne!(entries["alerts"].binding_id, id);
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
    // Renaming this membership fences only its own batch. Reopening must
    // drop the other member's in-memory work while preserving every checkpoint.
    let mut durable = renamed.clone();
    for group in durable["groups"].as_array_mut().unwrap() {
        let expected = if group["group_id"] == new_row["group_id"] {
            json!([])
        } else {
            json!(["beta"])
        };
        assert_eq!(group["working"], expected);
        group["working"] = json!([]);
    }
    lab.reopen(0);
    assert_eq!(lab.admin(0, json!({"op":"list"})).unwrap(), durable);
    assert!(lab.pull(1, "daily", 1).is_err());
    assert_eq!(
        lab.pull(1, "早报", 1).unwrap()["messages"],
        pending["messages"]
    );
    assert!(lab.ack(0, "早报", &pending).is_err());
    assert_eq!(lab.read(3, None).unwrap()["subscriptions"][0]["pending"], 2);
    assert!(lab.ack(2, "早报", &other).is_err());
    lab.ack(2, "早报", &lab.pull(3, "早报", 10).unwrap())
        .unwrap();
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
    assert!(
        lab.admin(
            0,
            json!({"op":"pause","name":"old","revision":created["subscriptions"][0]["revision"]})
        )
        .is_err()
    );
    let created = lab.admin(0, json!({"op":"list"})).unwrap();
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
    let after = lab.pull(1, "a", 1).unwrap();
    assert_eq!(after["coverage"]["gap"], true);
    assert_eq!(after["messages"][0]["text"], "after");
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
    assert!(lab.ack(0, "daily", &next).is_err());
    lab.ack(0, "daily", &lab.pull(1, "daily", 10).unwrap())
        .unwrap();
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
    assert_eq!(state["subscriptions"][1]["pending"], 1);
    assert!(!state.to_string().contains(&second));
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
fn reset_drops_only_retired_queue_and_grants() {
    use phone_mcp_core::config::{AgentApproval, DisplayAccess};
    use phone_mcp_core::permissions::{AppRules, Permissions, Rule};
    let mut lab = Lab::new();
    // Exercise the full per-app policy as well as the unsplit second pair.
    let mut permissions = Permissions::closed();
    let calculator = "org.example.calculator".to_owned();
    let mut app_rules = AppRules::uniform(Rule::Deny);
    app_rules.tap = Rule::Once;
    app_rules.launch = Rule::Session;
    permissions.apps.insert(calculator.clone(), app_rules);
    permissions.viewer = DisplayAccess::View;
    permissions.progress = Rule::Session;
    permissions
        .bindings
        .insert(format!("b:{}", "a".repeat(32)), Rule::Auto);
    for c in &mut lab.clients.clients[..2] {
        c.policy.permissions = Some(permissions.clone());
        c.policy.display_access = Some(DisplayAccess::Control);
        c.policy.approval = AgentApproval::Phone;
        c.policy.acknowledge = Some(true);
        c.policy.auto_renew = true;
        c.policy.packages = Some(vec![calculator.clone()]);
    }
    lab.clients.save(&lab.paths.allowed_clients_path).unwrap();
    assert!(!discard_legacy_grants(&lab.paths).unwrap());
    lab.post("unread", 11);
    lab.db.owner_read(Read::All { through_id: 1 }).unwrap();
    let snapshot = |db: &StorageActor| {
        db.disk.prepare("SELECT id,consumed,archived,hex(salt),hex(nonce),hex(ciphertext) FROM events ORDER BY id")
        .unwrap().query_map([],|r|Ok((r.get::<_,i64>(0)?,r.get::<_,bool>(1)?,r.get::<_,bool>(2)?,r.get::<_,String>(3)?,r.get::<_,String>(4)?,r.get::<_,String>(5)?)))
        .unwrap().collect::<rusqlite::Result<Vec<_>>>().unwrap()
    };
    let before = snapshot(&lab.db);
    lab.db.disk.execute_batch("DROP TABLE consumer_state; CREATE TABLE subscription_state(id INTEGER PRIMARY KEY,sealed BLOB); INSERT INTO subscription_state VALUES(1,x'bad0');").unwrap();
    assert!(discard_legacy_grants(&lab.paths).unwrap());
    let once = AllowedClients::load(&lab.paths.allowed_clients_path).unwrap();
    // Simulate an interrupted startup between policy reset and opening the store.
    assert!(discard_legacy_grants(&lab.paths).unwrap());
    assert_eq!(
        AllowedClients::load(&lab.paths.allowed_clients_path).unwrap(),
        once
    );
    lab.reopen(100);
    assert!(!discard_legacy_grants(&lab.paths).unwrap());
    assert_eq!(before, snapshot(&lab.db));
    assert_eq!(lab.db.handle_stats().unwrap().unread_events, 1);
    assert_eq!(lab.catalog_snapshot()["definitions"], json!([]));
    assert!(
        !lab.db
            .disk
            .table_exists(None, "subscription_state")
            .unwrap()
    );
    let after = AllowedClients::load(&lab.paths.allowed_clients_path).unwrap();
    assert_eq!(after.clients.len(), 4);
    for (old, c) in lab.clients.clients.iter().zip(&after.clients) {
        assert_eq!(c.sha384, old.sha384);
        assert_eq!(c.scope(), old.scope());
        assert_eq!(c.policy.display(), old.policy.display());
        assert_eq!(c.policy.packages, old.policy.packages);
        assert_eq!(c.policy.auto_renew, old.policy.auto_renew);
        assert_eq!(c.policy.viewer_access(), old.policy.viewer_access());
        assert_eq!(
            c.policy.rules(RuntimeMode::Root, &calculator),
            old.policy.rules(RuntimeMode::Root, &calculator)
        );
        assert!(c.policy.shared_threads.is_empty() && !c.policy.can_ack());
        if let Some(rules) = &c.policy.permissions {
            assert_eq!(rules.progress, Rule::Deny);
            assert!(rules.bindings.is_empty());
        }
    }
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
    assert_eq!(
        page["ack_arguments"],
        json!({"subscription":page["binding_id"],"lease":page["lease"],"batches":receipts})
    );
    check(&lab, 2, 4, 4);
    lab.ack_batches(0, "项目日报_第2组", &page["lease"], json!(receipts))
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
    let first = page["batches"]
        .as_array()
        .unwrap()
        .iter()
        .find(|b| b["conversation_id"] == lab.id)
        .unwrap();
    assert_eq!(first["has_more"], true);
    assert_eq!(first["messages"].as_array().unwrap().len(), 1);
    let ack = |batches| lab.ack_batches(0, "daily", &page["lease"], batches);
    let mut receipts = batch_receipts(&page);
    let good = json!(receipts);
    receipts[1]["receipt"] = receipts[0]["receipt"].clone();
    assert!(ack(json!(receipts)).is_err());
    assert!(ack(json!([receipts[0], receipts[0]])).is_err());
    assert!(ack(json!([receipts[0]])).is_err());
    assert_eq!(lab.read(1, None).unwrap()["subscriptions"][0]["pending"], 3);
    assert_eq!(ack(good.clone()).unwrap()["already_acknowledged"], false);
    assert_eq!(ack(good).unwrap()["already_acknowledged"], true);
    let owner = lab.admin(0, json!({"op":"list"})).unwrap();
    assert_eq!(owner["subscriptions"][0]["confirmed_batches"], 1);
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
    assert!(
        lab.edit(0, "1", json!({"chats":{"add":[second],"remove":[]}}))
            .is_err()
    );
    assert!(lab.edit(0, "1", old.clone()).is_err());
    let mut app_edit = old;
    app_edit["policy"]["shared_threads"] = json!([lab.id]);
    lab.edit(0, "1", app_edit).unwrap();
    lab.edit(0, "2", json!({"chats":{"add":[],"remove":[lab.id]}}))
        .unwrap();
    let saved = AllowedClients::load(&lab.paths.allowed_clients_path).unwrap();
    let policy = &saved.clients[0].policy;
    assert!(policy.shared_threads.is_empty() && !policy.can_ack());
    assert!(policy.auto_renew && policy.can_control());
    assert_eq!(policy.revision(), 3);
    assert_eq!(&saved.clients[1].policy, policy);
    assert_eq!(saved.clients[2..], lab.clients.clients[2..]);
    assert!(
        lab.edit(0, "3", json!({"chats":{"add":[second],"remove":[]}}))
            .is_err()
    );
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
        json!({"op":"bind","definition_id":row["id"],"revision":row["revision"],
        "name":"daily","start":"history","membership":{"policy_revision":"0","threads":[id],"rule":"deny"}})
    };
    let stale = delta(def, &second);
    lab.attach(0, "work", "history");
    assert_eq!(
        lab.admin(2, stale).unwrap_err().to_string(),
        "DEFINITION_CHANGED"
    );
    let current = lab.catalog_snapshot();
    let def = &current["definitions"][0];
    assert!(
        lab.admin(2, delta(def, &format!("c_{}", "e".repeat(32))))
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
    assert!(lab.admin(2, add.clone()).is_err());
    lab.clients.save(&lab.paths.allowed_clients_path).unwrap();
    lab.db
        .handle_delete_events(InboxDeleteRequest {
            thread_id: Some(second[2..].into()),
            ..Default::default()
        })
        .unwrap();
    assert!(lab.admin(2, add.clone()).is_err());
    lab.db
        .handle_insert(event("org.example.second", false, "again", 26))
        .unwrap();
    lab.admin(2, add).unwrap();
    let saved = AllowedClients::load(&lab.paths.allowed_clients_path).unwrap();
    assert_eq!(saved.clients[2].policy.shared_threads, [second]);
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
    assert!(lab.catalog(detach.clone()).is_err());
    let mut fresh = detach;
    fresh["revision"] = view["sources"][0]["revision"].clone();
    lab.catalog(fresh).unwrap();
    let view = lab.catalog(request).unwrap();
    assert_eq!(view["sources"], json!([]));
    assert!(view["grants"].as_array().unwrap().is_empty());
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
    assert_eq!(resolve("新名称").unwrap()["binding_id"], id);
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
    assert!(lab.edit(0, "1", edit).is_err());
    let saved = AllowedClients::load(&lab.paths.allowed_clients_path).unwrap();
    let updated = &saved.clients[0].policy;
    assert!(updated.permissions.as_ref().unwrap().bindings.is_empty());
    assert!(!updated.can_ack());
    assert_eq!(lab.db.handle_stats().unwrap().unread_events, 1);
}

fn closed_policy() -> IdentityPolicy {
    IdentityPolicy {
        packages: Some(vec![]),
        display_access: Some(phone_mcp_core::config::DisplayAccess::Off),
        approval: phone_mcp_core::config::AgentApproval::ReadOnly,
        permissions: Some(phone_mcp_core::permissions::Permissions::closed()),
        acknowledge: Some(false),
        ..Default::default()
    }
}
impl Lab {
    fn empty_catalog() -> Self {
        let mut lab = Lab::new();
        for leaf in &mut lab.clients.clients {
            leaf.policy = closed_policy();
        }
        lab.clients.save(&lab.paths.allowed_clients_path).unwrap();
        lab.catalog(json!({"op":"define","title":"Private","threads":[lab.id]}))
            .unwrap();
        lab
    }
    fn queue(second_start: &str) -> Self {
        let mut lab = Self::empty_catalog();
        for (n, name, start) in [(0, "日报", "history"), (2, "news", second_start)] {
            let catalog = lab.catalog_snapshot();
            let def = &catalog["definitions"][0];
            let group = &catalog["groups"][0];
            let output=lab.admin(n,json!({"op":"bind","name":name,"start":start,
                "revision":def["revision"],"definition_id":def["id"],
                "membership":{"policy_revision":"0","group_id":group["group_id"],"group_revision":group["revision"],"threads":[lab.id],"rule":"session"}})).unwrap();
            assert_eq!(output["policy_revision"], "1");
            lab.clients = AllowedClients::load(&lab.paths.allowed_clients_path).unwrap();
            assert!(lab.clients.clients[n].policy.can_ack());
            assert!(!lab.clients.clients[n].policy.can_control());
        }
        let cat = lab.catalog_snapshot();
        assert_eq!(cat["groups"].as_array().unwrap().len(), 1);
        assert_eq!(cat["groups"][0]["pending"], 1);
        assert_eq!(cat["bindings"].as_array().unwrap().len(), 2);
        lab
    }
    fn history(&self, n: usize) -> Result<Value> {
        let c = &self.clients.clients[n];
        self.db.subscriptions(Request::history(
            &self.paths,
            parse_sha384_hex(&c.sha384)?,
            c.policy.clone(),
            Some(ReadMessages {
                conversation_id: self.id.clone(),
                ..Default::default()
            }),
        ))
    }
    fn create_binding(&self, start: &str) -> Result<Value> {
        let d = &self.catalog_snapshot()["definitions"][0];
        self.catalog(json!({"op":"create_group","title":"digest","definition_id":d["id"],"revision":d["revision"],"start":start}))
    }
    fn join_binding(&mut self, n: usize) -> Result<Value> {
        let catalog = self.catalog_snapshot();
        let d = &catalog["definitions"][0];
        let g = &catalog["groups"][0];
        let reply=self.admin(n,json!({"op":"bind","name":"digest","start":"checkpoint",
            "revision":d["revision"],"definition_id":d["id"],
            "membership":{"policy_revision":self.clients.clients[n].policy.revision().to_string(),
            "group_id":g["group_id"],"group_revision":g["revision"],"threads":[self.id],"rule":"session"}}))?;
        self.clients = AllowedClients::load(&self.paths.allowed_clients_path)?;
        Ok(reply)
    }

    fn group_op(&self, action: &str) -> Result<Value> {
        let g = &self.catalog_snapshot()["groups"][0];
        self.catalog(json!({"op":"manage_group","group_id":g["group_id"],"revision":g["revision"],"action":action}))
    }
}

#[test]
fn first_class_binding_and_join_do_not_expose_acknowledged_history() {
    let mut lab = Lab::empty_catalog();
    assert!(lab.create_binding("checkpoint").is_err());
    assert!(lab.join_binding(0).is_err());
    let initial = lab.create_binding("history").unwrap();
    assert_eq!(initial["groups"][0]["pending"], 1);
    assert_eq!(initial["bindings"], json!([]));
    assert!(lab.create_binding("now").is_err());
    let a = lab.join_binding(0).unwrap();
    let first = lab.pull(1, "digest", 1).unwrap();
    lab.ack(0, "digest", &first).unwrap();
    lab.post("later", 12);
    let b = lab.join_binding(2).unwrap();
    assert!(lab.join_binding(2).is_err());
    assert_eq!(b["subscriptions"][0]["pending"], 1);
    assert_ne!(
        a["subscriptions"][0]["binding_id"],
        b["subscriptions"][0]["binding_id"]
    );
    assert_eq!(
        lab.history(1).unwrap()["messages"]
            .as_array()
            .unwrap()
            .len(),
        2
    );
    let history = lab.history(3).unwrap();
    assert_eq!(history["messages"].as_array().unwrap().len(), 1);
    assert_eq!(history["messages"][0]["text"], "later");
    let batch = lab.pull(3, "digest", 1).unwrap();
    assert_eq!(lab.pull(1, "digest", 1).unwrap()["status"], "busy");
    lab.ack(2, "digest", &batch).unwrap();
    assert_eq!(lab.read(1, None).unwrap()["subscriptions"][0]["pending"], 0);
    // The member's history boundary is fixed. Confirming work never expands or erases it.
    assert_eq!(lab.history(3).unwrap()["messages"], history["messages"]);
    assert_eq!(lab.db.handle_stats().unwrap().unread_events, 2);
}

#[test]
fn join_between_rows_with_the_same_witness_uses_the_full_checkpoint() {
    let mut lab = Lab::empty_catalog();
    lab.create_binding("now").unwrap();
    let mut earlier = event(PKG, false, "late", 11);
    earlier.title = "Lab Room".into();
    earlier.sender = "Other".into();
    lab.db.handle_insert(earlier).unwrap();
    lab.post("already visible", 12);
    let mut proof = event(PKG, true, "proof", 15);
    proof.sender = "Other".into();
    lab.db.handle_insert(proof).unwrap();
    lab.join_binding(0).unwrap();
    for expected in ["already visible", "late"] {
        let batch = lab.pull(1, "digest", 1).unwrap();
        assert_eq!(batch["messages"][0]["text"], expected);
        lab.ack(0, "digest", &batch).unwrap();
    }
    lab.join_binding(2).unwrap();
    let page = lab.history(3).unwrap();
    assert_eq!(page["messages"].as_array().unwrap().len(), 1);
    assert_eq!(page["messages"][0]["text"], "proof");
    let batch = lab.pull(3, "digest", 1).unwrap();
    assert_eq!(batch["messages"], page["messages"]);
    lab.ack(2, "digest", &batch).unwrap();
    assert_eq!(lab.catalog_snapshot()["groups"][0]["pending"], 0);
}

#[test]
fn copying_progress_is_a_snapshot_without_grants_or_leases() {
    let mut lab = Lab::queue("history");
    let cat = lab.catalog_snapshot();
    let g = &cat["groups"][0];
    let d = &cat["definitions"][0];
    let req = json!({"op":"copy_group","definition_id":d["id"],"revision":d["revision"],
        "group_id":g["group_id"],"group_revision":g["revision"],"title":"Independent"});
    let batch = lab.pull(1, "日报", 1).unwrap();
    lab.post("not leased", 16);
    let identities = std::fs::read(&lab.paths.allowed_clients_path).unwrap();
    let mut stale = req.clone();
    stale["group_revision"] = json!("stale");
    assert!(lab.catalog(stale).is_err());
    let copied = lab.catalog(req.clone()).unwrap();
    assert!(lab.catalog(req).is_err());
    let members = copied["bindings"].as_array().unwrap();
    assert_eq!(members.len(), 2);
    assert!(members.iter().all(|row| row["group_id"] == g["group_id"]));
    let copy = copied["groups"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["group_id"] != g["group_id"])
        .unwrap();
    assert_eq!(copy["definition_id"], g["definition_id"]);
    assert_eq!(copy["title"], "Independent");
    assert_eq!(copy["members"], json!([]));
    assert_eq!(copy["working"], json!([]));
    assert_eq!(copy["pending"], 2);
    assert_eq!(
        identities,
        std::fs::read(&lab.paths.allowed_clients_path).unwrap()
    );
    lab.ack(0, "日报", &batch).unwrap();
    let latest = lab.catalog_snapshot();
    for row in latest["groups"].as_array().unwrap() {
        assert_eq!(
            row["pending"],
            if row["group_id"] == g["group_id"] {
                1
            } else {
                2
            }
        );
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn concurrent_actors_reserve_only_one_interval() {
    let lab = Lab::queue("history");
    let pending = (0..24)
        .map(|n| {
            let selector = if n % 2 == 0 { "日报" } else { "news" };
            lab.claim_request(
                2 * (n % 2),
                &n.to_string(),
                json!({"subscription":selector}),
            )
            .unwrap()
        })
        .collect::<Vec<_>>();
    let store = EventStore::open(lab.paths.db_path.clone(), Zeroizing::new([33; 32]), 0).unwrap();
    let barrier = std::sync::Arc::new(tokio::sync::Barrier::new(pending.len()));
    let mut tasks = tokio::task::JoinSet::new();
    for request in pending {
        let gate = barrier.clone();
        let db = store.clone();
        tasks.spawn(async move {
            gate.wait().await;
            db.subscriptions(request).await.unwrap()
        });
    }
    let mut wins = 0;
    while let Some(result) = tasks.join_next().await {
        let result = result.unwrap();
        assert!(result.get("messages").is_none());
        if result["status"] == "claimed" {
            wins += 1;
        } else {
            assert_eq!(result["status"], "busy");
        }
    }
    assert_eq!(wins, 1);
}

#[tokio::test(start_paused = true)]
async fn shared_fencing_session_expiration_release_and_resume() {
    let mut lab = Lab::queue("history");
    let preview = lab
        .preview(
            1,
            Some(serde_json::from_value(json!({"subscription":"日报"})).unwrap()),
        )
        .unwrap();
    assert!(preview["receipt"].is_null());
    let first = lab.pull(1, "日报", 2).unwrap();
    let op = |action: &str| json!({"subscription":"日报","action":action,"lease":first["lease"]});
    assert!(lab.claim(0, "other", op("release")).is_err());
    assert!(lab.claim(0, "other", op("renew")).is_err());
    assert_eq!(
        lab.claim(0, "first", op("renew")).unwrap()["status"],
        "claimed"
    );
    assert_eq!(lab.pull(3, "news", 10).unwrap()["status"], "busy");
    assert!(
        lab.preview(
            3,
            Some(
                serde_json::from_value(json!({"subscription":"news","lease":first["lease"]}))
                    .unwrap()
            )
        )
        .is_err()
    );
    assert!(lab.ack(2, "news", &first).is_err());
    let replay=Request::ack(&lab.paths,&lab.clients.clients[0],Lab::session("other"),ActCommit::for_storage_test(),
        serde_json::from_value(json!({"subscription":"日报","conversation_id":lab.id,"lease":first["lease"],"receipt":first["receipt"]})).unwrap()).unwrap();
    assert!(lab.db.subscriptions(replay).is_err());
    tokio::time::advance(std::time::Duration::from_secs(181)).await;
    let other = lab.pull(3, "news", 10).unwrap();
    assert_eq!(other["messages"], first["messages"]);
    assert!(lab.ack(0, "日报", &first).is_err());
    lab.claim(
        2,
        "first",
        json!({"subscription":"news","action":"release","lease":other["lease"]}),
    )
    .unwrap();
    let again = lab.pull(1, "日报", 2).unwrap();
    assert_ne!(again["lease"], first["lease"]);
    assert!(lab.ack(2, "news", &other).is_err());
    lab.post("second", 16);
    let fixed = lab
        .preview(
            1,
            Some(
                serde_json::from_value(json!({"subscription":"日报","lease":again["lease"]}))
                    .unwrap(),
            ),
        )
        .unwrap();
    assert_eq!(fixed["messages"], again["messages"]);
    lab.ack(0, "日报", &again).unwrap();
    assert_eq!(
        lab.claim(
            0,
            "first",
            json!({"subscription":"日报","action":"status","lease":again["lease"]})
        )
        .unwrap()["status"],
        "committed"
    );
    lab.reopen(0);
    let b = lab.pull(3, "news", 10).unwrap();
    assert_eq!(b["messages"][0]["text"], "second");
    lab.ack(2, "news", &b).unwrap();
    assert_eq!(lab.read(1, None).unwrap()["subscriptions"][0]["pending"], 0);
    assert_eq!(lab.db.handle_stats().unwrap().unread_events, 2);
}

#[test]
fn disconnect_returns_work_without_admitting_a_late_commit() {
    let lab = Lab::queue("history");
    let req = lab
        .claim_request(0, "first", json!({"subscription":"日报"}))
        .unwrap();
    let Action::Claim(args) = &req.action else {
        unreachable!()
    };
    let permit = args.1.clone();
    let lease = lab.db.subscriptions(req).unwrap()["lease"].clone();
    let mut page = lab
        .preview(
            1,
            Some(
                serde_json::from_value(json!({
                    "subscription":"日报","lease":lease
                }))
                .unwrap(),
            ),
        )
        .unwrap();
    page["lease"] = lease;
    assert_eq!(lab.pull(3, "news", 1).unwrap()["status"], "busy");
    permit.disconnect_for_test();
    let next = lab.pull(3, "news", 1).unwrap();
    assert_eq!(next["messages"], page["messages"]);
    assert_ne!(next["lease"], page["lease"]);
    assert!(lab.ack(0, "日报", &page).is_err());
    lab.ack(2, "news", &next).unwrap();
    assert_eq!(lab.read(1, None).unwrap()["subscriptions"][0]["pending"], 0);
}

#[tokio::test(start_paused = true)]
async fn renewals_do_not_exceed_the_original_hold_limit() {
    let lab = Lab::queue("history");
    let page = lab.pull(1, "日报", 1).unwrap();
    for _ in 0..8 {
        tokio::time::advance(std::time::Duration::from_secs(100)).await;
        let reply = lab
            .claim(
                0,
                "first",
                json!({"subscription":"日报","action":"renew","lease":page["lease"]}),
            )
            .unwrap();
        assert_eq!(reply["status"], "claimed");
    }
    tokio::time::advance(std::time::Duration::from_secs(101)).await;
    assert!(lab.ack(0, "日报", &page).is_err());
    assert_eq!(
        lab.pull(3, "news", 1).unwrap()["messages"],
        page["messages"]
    );
}

#[test]
fn floors_deny_hidden_prefix_and_stale_approval_cannot_claim() {
    let mut lab = Lab::queue("now");
    lab.post("new", 16);
    let posts = lab.history(3).unwrap();
    assert_eq!(posts["messages"].as_array().unwrap().len(), 1);
    assert_eq!(posts["messages"][0]["text"], "new");
    assert_eq!(
        lab.pull(3, "news", 20).unwrap_err().to_string(),
        "EARLIER_ACCESS_REQUIRED"
    );
    let stale = lab
        .claim_request(0, "first", json!({"subscription":"日报"}))
        .unwrap();
    let state = lab.admin(0, json!({"op":"list"})).unwrap();
    let row = &state["subscriptions"][0];
    assert!(lab.admin(0,json!({"op":"reset","name":"日报","start":"now","threads":[lab.id],"revision":row["revision"]})).is_err());
    lab.group_op("pause").unwrap();
    assert!(lab.history(3).is_err());
    lab.group_op("resume").unwrap();
    assert!(lab.db.subscriptions(stale).is_err());
    let first = lab.pull(1, "日报", 1).unwrap();
    lab.ack(0, "日报", &first).unwrap();
    let later = lab.pull(3, "news", 10).unwrap();
    assert_eq!(later["messages"][0]["text"], "new");
    lab.group_op("skip").unwrap();
    assert!(lab.ack(2, "news", &later).is_err());
    assert_eq!(lab.catalog_snapshot()["groups"][0]["pending"], 0);
    lab.group_op("delete").unwrap();
    lab.clients = AllowedClients::load(&lab.paths.allowed_clients_path).unwrap();
    assert!(
        lab.clients
            .clients
            .iter()
            .all(|c| c.policy.shared_threads.is_empty() && !c.policy.can_ack())
    );
    assert!(lab.history(1).is_err());
    assert_eq!(lab.db.handle_stats().unwrap().unread_events, 2);
}

#[test]
fn membership_pause_fences_only_the_affected_participant() {
    let lab = Lab::queue("history");
    let a = lab.pull(1, "日报", 10).unwrap();
    assert_eq!(
        lab.catalog_snapshot()["groups"][0]["working"],
        json!(["alpha"])
    );
    let b_view = lab.read(3, None).unwrap();
    assert_eq!(b_view["subscriptions"][0]["conversations"][0]["busy"], true);
    assert!(!b_view.to_string().contains("alpha"));
    let b = lab.admin(2, json!({"op":"list"})).unwrap();
    let paused = lab
        .admin(
            2,
            json!({"op":"pause","name":"news","revision":b["subscriptions"][0]["revision"]}),
        )
        .unwrap();
    assert!(lab.history(3).is_err());
    lab.ack(0, "日报", &a).unwrap();
    lab.admin(
        2,
        json!({"op":"resume","name":"news","revision":paused["subscriptions"][0]["revision"]}),
    )
    .unwrap();
    assert_eq!(lab.read(3, None).unwrap()["subscriptions"][0]["pending"], 0);
}

#[test]
fn approval_cannot_consume_a_replacement_or_a_later_arrival() {
    let mut lab = Lab::queue("history");
    let delayed = lab
        .claim_request(0, "first", json!({"subscription":"日报"}))
        .unwrap();
    let second = lab
        .claim_request(2, "first", json!({"subscription":"news"}))
        .unwrap();
    lab.post("arrived during approval", 17);
    let first = lab.db.subscriptions(delayed).unwrap();
    let mut page = lab
        .preview(
            1,
            Some(
                serde_json::from_value(json!({"subscription":"日报","lease":first["lease"]}))
                    .unwrap(),
            ),
        )
        .unwrap();
    assert_eq!(page["messages"].as_array().unwrap().len(), 1);
    page["lease"] = first["lease"].clone();
    lab.ack(0, "日报", &page).unwrap();
    assert!(lab.db.subscriptions(second).is_err());
    let next = lab.pull(3, "news", 20).unwrap();
    assert_eq!(next["messages"][0]["text"], "arrived during approval");
}

#[test]
fn two_queues_for_one_chat_never_mix_history_or_cursors() {
    let mut lab = Lab::queue("history");
    let catalog = lab.catalog_snapshot();
    let def = &catalog["definitions"][0];
    let make = |lab: &Lab| {
        lab.admin(
            0,
            json!({
                "op":"bind", "name":"recent", "start":"now",
                "definition_id":def["id"], "revision":def["revision"],
                "membership":{"policy_revision":"1","threads":[lab.id],"rule":"deny"}
            }),
        )
    };
    let state = make(&lab).unwrap();
    assert!(make(&lab).is_err());
    lab.clients = AllowedClients::load(&lab.paths.allowed_clients_path).unwrap();
    lab.post("recent", 15);
    let rows = state["subscriptions"].as_array().unwrap();
    let id_for = |name: &str| {
        rows.iter().find(|r| r["subscription"] == name).unwrap()["binding_id"]
            .as_str()
            .unwrap()
            .to_owned()
    };
    let client = &lab.clients.clients[1];
    let read = |binding: String, cursor: Option<String>| {
        lab.db.subscriptions(Request::history(
            &lab.paths,
            parse_sha384_hex(&client.sha384).unwrap(),
            client.policy.clone(),
            Some(ReadMessages {
                conversation_id: lab.id.clone(),
                binding_id: Some(binding),
                after_cursor: cursor,
                ..Default::default()
            }),
        ))
    };
    assert_eq!(lab.history(1).unwrap_err().to_string(), "BINDING_REQUIRED");
    let full = read(id_for("日报"), None).unwrap();
    let limited = read(id_for("recent"), None).unwrap();
    assert_eq!(full["messages"].as_array().unwrap().len(), 2);
    assert_eq!(limited["messages"].as_array().unwrap().len(), 1);
    assert_eq!(limited["messages"][0]["text"], "recent");
    assert!(
        read(
            id_for("recent"),
            Some(full["cursor"].as_str().unwrap().to_owned())
        )
        .is_err()
    );
    assert!(
        lab.claim(0, "first", json!({"subscription":"recent"}))
            .is_err()
    );
    let page = lab.pull(1, "日报", 2).unwrap();
    lab.ack(0, "日报", &page).unwrap();
    assert_eq!(lab.read(3, None).unwrap()["subscriptions"][0]["pending"], 0);
    let recent = lab.read(1, None).unwrap();
    assert_eq!(
        recent["subscriptions"]
            .as_array()
            .unwrap()
            .iter()
            .find(|r| r["subscription"] == "recent")
            .unwrap()["pending"],
        1
    );
}

#[test]
fn revoking_one_member_while_busy_releases_only_its_work() {
    let mut lab = Lab::queue("history");
    let old = lab.pull(1, "日报", 1).unwrap();
    let current = lab.admin(0, json!({"op":"list"})).unwrap();
    let row = &current["subscriptions"][0];
    lab.admin(
        0,
        json!({"op":"delete","name":"日报","revision":row["revision"]}),
    )
    .unwrap();
    assert!(lab.ack(0, "日报", &old).is_err());
    lab.clients = AllowedClients::load(&lab.paths.allowed_clients_path).unwrap();
    assert!(lab.history(1).is_err());
    assert_eq!(
        lab.catalog_snapshot()["groups"][0]["members"],
        json!(["beta"])
    );
    let replacement = lab.pull(3, "news", 1).unwrap();
    assert_eq!(replacement["messages"], old["messages"]);
    lab.ack(2, "news", &replacement).unwrap();
    let row = &lab.admin(2, json!({"op":"list"})).unwrap()["subscriptions"][0];
    lab.admin(
        2,
        json!({"op":"delete","name":"news","revision":row["revision"]}),
    )
    .unwrap();
    lab.reopen(0);
    let cat = lab.catalog_snapshot();
    assert_eq!(cat["bindings"], json!([]));
    assert_eq!(cat["groups"][0]["members"], json!([]));
    assert_eq!(cat["groups"][0]["pending"], 0);
    assert_eq!(lab.db.handle_stats().unwrap().unread_events, 1);
}

#[test]
fn app_policy_and_queue_edits_share_one_revision_without_sharing_rights() {
    use crate::app_policies::manage;
    use phone_mcp_core::permissions::{AppRules, Rule};
    let mut lab = Lab::queue("history");
    let first = lab.pull(1, "日报", 1).unwrap();
    lab.ack(0, "日报", &first).unwrap();
    let north = &lab.clients.clients[0];
    let change = json!({"op":"create","title":"Tools","apps":{"org.example.calc":AppRules::uniform(Rule::Session)},"sha384":north.sha384});
    let snapshot = manage(&lab.paths, json!({"op":"list"})).unwrap();
    let preview = manage(
        &lab.paths,
        json!({"op":"preview","revision":snapshot["revision"],"change":change}),
    )
    .unwrap();
    let mut draft = serde_json::to_value(&north.policy).unwrap();
    draft.as_object_mut().unwrap().remove("revision");
    let mut bypass = draft.clone();
    bypass["packages"] = Value::Null;
    bypass["display_access"] = "control".into();
    assert_eq!(
        lab.edit(0, "1", json!({"policy":bypass}))
            .unwrap_err()
            .to_string(),
        "MANAGE_APP_POLICIES"
    );
    let commit = json!({"op":"commit","revision":snapshot["revision"],"review":preview["review"],"change":change});
    manage(&lab.paths, commit).unwrap();
    assert_eq!(
        lab.edit(0, "1", json!({"policy":draft}))
            .unwrap_err()
            .to_string(),
        "POLICY_CHANGED"
    );
    let mut fresh = AllowedClients::load(&lab.paths.allowed_clients_path).unwrap();
    assert_eq!(
        fresh.clients[0].policy.shared_threads,
        north.policy.shared_threads
    );
    assert!(fresh.clients[0].policy.can_ack() && fresh.clients[0].policy.can_control());
    assert_eq!(fresh.clients[2].policy, lab.clients.clients[2].policy);
    let snapshot = manage(&lab.paths, json!({"op":"list"})).unwrap();
    let change = json!({"op":"assign","policies":[],"paused":false,"sha384":north.sha384});
    let preview = manage(
        &lab.paths,
        json!({"op":"preview","revision":snapshot["revision"],"change":change}),
    )
    .unwrap();
    lab.clients = fresh;
    assert_eq!(lab.catalog_snapshot()["groups"][0]["pending"], 0);
    assert!(lab.history(1).is_ok() && lab.history(3).is_ok());
    lab.edit(0, "2", json!({"chats":{"add":[],"remove":[lab.id]}}))
        .unwrap();
    assert!(manage(&lab.paths,json!({"op":"commit","revision":snapshot["revision"],"change":change,"review":preview["review"]})).is_err());
    fresh = AllowedClients::load(&lab.paths.allowed_clients_path).unwrap();
    assert!(fresh.clients[0].policy.can_control() && !fresh.clients[0].policy.can_ack());
    assert_eq!(fresh.app_catalog, lab.clients.app_catalog);
    assert_eq!(lab.db.handle_stats().unwrap().unread_events, 1);
}
