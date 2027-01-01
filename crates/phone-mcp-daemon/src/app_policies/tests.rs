use super::*;
use tempfile::TempDir;

const APP: &str = "org.example.calculator";
const CLOCK: &str = "org.example.clock";
fn pin(s: &str) -> String {
    s.repeat(48)
}

struct Lab {
    _dir: TempDir,
    paths: ModePaths,
}
impl Lab {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let paths = ModePaths::for_mode(RuntimeMode::Root, Some(dir.path()));
        paths.ensure_dirs().unwrap();
        let mut clients = AllowedClients::default();
        let base = project(&IdentityPolicy::default(), Apps::new()).unwrap();
        clients.add_pair("north", &pin("01"), &pin("11"), base.clone(), None, None);
        clients.add_pair("south", &pin("02"), &pin("22"), base, None, None);
        clients.save(&paths.allowed_clients_path).unwrap();
        Self { _dir: dir, paths }
    }
    fn load(&self) -> AllowedClients {
        AllowedClients::load(&self.paths.allowed_clients_path).unwrap()
    }
    fn list(&self) -> Value {
        manage(&self.paths, json!({"op":"list"})).unwrap()
    }
    fn prepare(&self, change: Value) -> Result<Value> {
        let rev = &self.list()["revision"];
        let preview = manage(
            &self.paths,
            json!({"op":"preview","change":change,"revision":rev}),
        )?;
        Ok(json!({"op":"commit","change":change,"revision":rev,"review":preview["review"]}))
    }
    fn apply(&self, change: Value) -> Value {
        let payload = self.prepare(change).unwrap();
        manage(&self.paths, payload).unwrap()
    }
    fn create(&self, title: &str, app: &str, pin: &str) -> String {
        let result=self.apply(json!({"op":"create","title":title,"apps":{(app):AppRules::uniform(Rule::Session)},"sha384":pin}));
        result["policies"]
            .as_object()
            .unwrap()
            .iter()
            .find(|(_, v)| v["title"] == title)
            .unwrap()
            .0
            .clone()
    }
}
fn assign(who: &str, ids: &[&str], paused: bool) -> Value {
    json!({"op":"assign","sha384":pin(who),"policies":ids,"paused":paused})
}
fn edit(id: &str, rule: Rule) -> Value {
    json!({"op":"edit","id":id,"title":"测试","apps":{(APP):AppRules::uniform(rule)}})
}

#[test]
fn share_revise_and_fork_keep_live_grants_separate() {
    let lab = Lab::new();
    let id = lab.create("测试", APP, &pin("11"));
    let stale = lab.prepare(edit(&id, Rule::Auto)).unwrap();
    lab.apply(assign("22", &[&id], false));
    assert!(
        manage(&lab.paths, stale)
            .unwrap_err()
            .to_string()
            .contains("POLICY_CHANGED")
    );
    let old = lab.load();
    let preview = manage(
        &lab.paths,
        json!({"op":"preview","revision":lab.list()["revision"],"change":edit(&id,Rule::Deny)}),
    )
    .unwrap();
    assert_eq!(preview["affected"].as_array().unwrap().len(), 2);
    assert_eq!(lab.load(), old);
    lab.apply(edit(&id, Rule::Deny));
    let view = lab.load();
    for (a, b) in view.clients.iter().zip(&old.clients) {
        assert_eq!(a.policy.display(), DisplayAccess::View);
        assert_eq!(a.policy.viewer_access(), DisplayAccess::Off);
        assert!(!a.policy.allows(CLOCK));
        assert_eq!(a.policy.revision(), b.policy.revision() + 1);
        assert_eq!(a.scope(), b.scope());
    }
    let copy = json!({"op":"copy","id":id,"title":"独立","sha384":pin("11")});
    let impact = manage(
        &lab.paths,
        json!({"op":"preview","revision":lab.list()["revision"],"change":copy}),
    )
    .unwrap();
    assert_eq!(impact["before"], impact["after"]);
    lab.apply(copy);
    let forked = lab.load();
    assert_eq!(forked.clients[2], view.clients[2]);
    assert_ne!(forked.clients[1], view.clients[1]);
    lab.apply(edit(&id, Rule::Auto));
    let updated = lab.load();
    assert_eq!(updated.clients[1], forked.clients[1]);
    assert_eq!(
        updated.clients[3].policy.rules(RuntimeMode::Root, APP).tap,
        Rule::Auto
    );
    assert_ne!(updated.clients[1].scope(), updated.clients[3].scope());
    assert_eq!(
        updated.clients[3]
            .policy
            .rules(RuntimeMode::Root, CLOCK)
            .tap,
        Rule::Deny
    );
}

#[test]
fn conflict_checks_cover_paused_and_other_identities_and_reject_whole_edit() {
    let lab = Lab::new();
    let a = lab.create("团队", APP, &pin("11"));
    let b = lab.create("额外", CLOCK, &pin("22"));
    lab.apply(assign("22", &[&a, &b], true));
    let old = lab.load();
    let collision =
        json!({"op":"edit","id":a,"title":"重叠","apps":{(CLOCK):AppRules::uniform(Rule::Auto)}});
    let err = lab.prepare(collision).unwrap_err().to_string();
    assert!(err.contains("APP_POLICY_OVERLAP") && err.contains(CLOCK) && err.contains("south"));
    for change in [
        json!({"op":"delete","id":a}),
        assign("01", &[&a], false),
        assign("11", &["bad"], false),
        json!({"op":"create","title":"团队","apps":{(CLOCK):AppRules::uniform(Rule::Once)}}),
        json!({"op":"create","title":"invalid","apps":{"*":AppRules::uniform(Rule::Auto)}}),
        json!({"op":"create","title":"self","apps":{"io.local.phonebridge":AppRules::uniform(Rule::Auto)}}),
        json!({"op":"copy","title":"未关联","id":b,"sha384":pin("11")}),
        json!({"op":"assign","sha384":pin("11"),"policies":[a],"paused":false,"viewer":"control"}),
    ] {
        assert!(lab.prepare(change).is_err());
    }
    assert_eq!(lab.load(), old);
    assert_eq!(old.clients[3].policy.display(), DisplayAccess::Off);
    assert!(!old.clients[3].policy.allows(APP));
    lab.apply(assign("22", &[&a, &b], false));
    assert!(lab.load().clients[3].policy.allows(CLOCK));
    lab.apply(assign("22", &[], false));
    lab.apply(json!({"op":"delete","id":b}));
    assert_eq!(lab.load().app_catalog.policies.len(), 1);
}

#[test]
fn concurrent_publishes_have_one_winner() {
    let lab = Lab::new();
    let id = lab.create("团队", APP, &pin("11"));
    lab.apply(assign("22", &[&id], false));
    let a = lab.prepare(edit(&id, Rule::Once)).unwrap();
    let b = lab.prepare(edit(&id, Rule::Auto)).unwrap();
    let mut swapped = a.clone();
    swapped["review"] = b["review"].clone();
    assert!(manage(&lab.paths, swapped).is_err());
    let gate = std::sync::Barrier::new(2);
    let apply = |request| {
        gate.wait();
        manage(&lab.paths, request)
    };
    let (x, y) = std::thread::scope(|s| {
        let other = s.spawn(|| apply(a));
        (apply(b), other.join().unwrap())
    });
    assert_ne!(x.is_ok(), y.is_ok());
    let saved = lab.load();
    assert!(
        saved
            .clients
            .iter()
            .all(|c| c.policy == saved.clients[0].policy)
    );
    assert_eq!(saved.app_catalog.version, 3);
    let mut corrupt = saved;
    corrupt.clients[0].policy.packages = Some(vec![]);
    assert!(corrupt.save(&lab.paths.allowed_clients_path).is_err());
}

#[test]
fn revoked_then_restored_rules_never_revive_an_old_snapshot() {
    let lab = Lab::new();
    let id = lab.create("测试", APP, &pin("11"));
    let old = lab.load();
    let edit = lab.prepare(edit(&id, Rule::Auto)).unwrap();
    lab.apply(assign("11", &[], false));
    lab.apply(assign("11", &[&id], false));
    assert!(manage(&lab.paths, edit).is_err());
    let saved = lab.load();
    assert_eq!(
        old.clients[1].policy.packages,
        saved.clients[1].policy.packages
    );
    assert_ne!(old.clients[1], saved.clients[1]);
    assert_eq!(old.clients[3], saved.clients[3]);
}

#[test]
fn replacing_a_cli_scope_cannot_restore_it_by_unlinking_or_resuming() {
    let lab = Lab::new();
    let mut clients = lab.load();
    for leaf in &mut clients.clients {
        leaf.policy = IdentityPolicy {
            approval: AgentApproval::Phone,
            ..Default::default()
        };
    }
    clients.save(&lab.paths.allowed_clients_path).unwrap();
    initialize(&lab.paths).unwrap();
    assert_eq!(lab.load(), clients);
    let policy = lab.create("工具", APP, &pin("11"));
    assert!(lab.load().clients[1].policy.allows(APP));
    assert!(!lab.load().clients[1].policy.allows(CLOCK));
    assert_eq!(lab.load().clients[3], clients.clients[3]);
    let pause = assign("22", &[], true);
    let impact = manage(
        &lab.paths,
        json!({"op":"preview","revision":lab.list()["revision"],"change":pause}),
    )
    .unwrap();
    assert_eq!(impact["affected"][0]["was_unrestricted"], true);
    lab.apply(pause);
    lab.apply(assign("22", &[], false));
    lab.apply(assign("11", &[], false));
    lab.apply(json!({"op":"delete","id":policy}));
    initialize(&lab.paths).unwrap();
    for leaf in &lab.load().clients {
        assert_eq!(leaf.policy.display(), DisplayAccess::Off);
        assert_eq!(leaf.policy.viewer_access(), DisplayAccess::Off);
        assert!(!leaf.policy.allows(APP) && !leaf.policy.allows(CLOCK));
    }
}

#[test]
fn explicit_lists_start_independent_and_unknown_apps_stay_denied() {
    let lab = Lab::new();
    let mut old = lab.load();
    for leaf in &mut old.clients {
        let mut p = project(
            &leaf.policy,
            Apps::from([(APP.into(), AppRules::uniform(Rule::Once))]),
        )
        .unwrap();
        p.auto_renew = true;
        let r = p.permissions.as_mut().unwrap();
        r.viewer = DisplayAccess::Control;
        r.viewer_destroy = true;
        r.bindings
            .insert(format!("b:{}", "a".repeat(32)), Rule::Session);
        p.shared_threads = vec![format!("c_{}", "a".repeat(32))];
        p.acknowledge = Some(true);
        if leaf.label == "south" {
            p.packages = None;
        }
        leaf.policy = p;
    }
    old.save(&lab.paths.allowed_clients_path).unwrap();
    initialize(&lab.paths).unwrap();
    let once = lab.load();
    initialize(&lab.paths).unwrap();
    assert_eq!(once, lab.load());
    assert_eq!(once.app_catalog.policies.len(), 2);
    assert!(once.clients.iter().all(|l| !l.policy.allows(CLOCK)));
    let id = once.app_catalog.assignments[&pin("11")]
        .policies
        .first()
        .unwrap();
    lab.apply(assign("11", &[id], true));
    let updated = lab.load();
    let p = &updated.clients[1].policy;
    assert!(p.can_ack() && p.auto_renew && !p.can_control());
    assert_eq!(p.viewer_access(), DisplayAccess::Off);
    assert!(!p.permissions.as_ref().unwrap().viewer_destroy);
    assert_eq!(p.shared_threads, old.clients[1].policy.shared_threads);
    assert_eq!(
        p.permissions.as_ref().unwrap().bindings,
        old.clients[1].policy.permissions.as_ref().unwrap().bindings
    );
}
