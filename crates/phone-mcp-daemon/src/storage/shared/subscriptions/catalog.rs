//! Owner-only subscription definitions. A binding is addressed by its local
//! name or opaque ID under a stable enrollment. No definition metadata goes to MCP.
use super::*;

const MAX_DEFINITIONS: usize = 128;
const HEADER: &[u8] = b"prism-consumers/1\n";
type Sources = BTreeMap<String, String>;

#[derive(Serialize, Deserialize)]
struct Definition {
    title: String,
    revision: String,
    sources: Sources,
}

#[derive(Default, Serialize, Deserialize)]
pub(super) struct Ledger {
    definitions: BTreeMap<String, Definition>,
    pub(super) bindings: BTreeMap<String, Entries>,
    pub(super) groups: BTreeMap<String, Subscription>,
}

impl Ledger {
    pub(super) fn decode(bytes: &[u8]) -> Result<Self> {
        let ledger: Self = serde_json::from_slice(
            bytes
                .strip_prefix(HEADER)
                .context("invalid consumer state")?,
        )?;
        for group in ledger.groups.values() {
            ensure!(
                ledger
                    .definitions
                    .get(&group.definition_id)
                    .is_some_and(|d| d.sources.keys().eq(group.threads.keys())),
                "invalid queue"
            );
        }
        for entries in ledger.bindings.values() {
            let mut seen = std::collections::HashSet::new();
            let mut joined = std::collections::HashSet::new();
            for m in entries.values() {
                let g = ledger.groups.get(&m.group_id).context("missing queue")?;
                ensure!(
                    m.binding_id.parse::<BindingId>().is_ok()
                        && seen.insert(&m.binding_id)
                        && joined.insert(&m.group_id)
                        && m.floors.iter().all(|(id, n)| n.inserted() >= 0
                            && n.after().row >= 0
                            && n.after().row <= n.after().visible
                            && g.threads.contains_key(id)),
                    "invalid membership"
                );
            }
        }
        Ok(ledger)
    }

    pub(super) fn prune_members(&mut self, clients: &AllowedClients) {
        self.bindings.retain(|scope, entries| {
            !entries.is_empty() && clients.clients.iter().any(|leaf| leaf.scope() == scope)
        });
    }

    pub(super) fn groups_for_owner(&self, clients: &AllowedClients) -> Vec<Value> {
        self.groups.iter().map(|(id,g)|json!({
            "group_id":id,"definition_id":g.definition_id,"title":g.title,
            "revision":g.revision,"paused":g.paused,
            "members":clients.clients.iter().filter(|leaf|leaf.role==ClientRole::Act&&
                self.bindings.get(leaf.scope()).is_some_and(|entries|entries.values().any(|m| &m.group_id==id)))
                .map(|leaf|&leaf.label).collect::<Vec<_>>()
        })).collect()
    }

    pub(super) fn encode(&self) -> Result<Zeroizing<Vec<u8>>> {
        let mut buf = Zeroizing::new(HEADER.to_vec());
        serde_json::to_writer(&mut *buf, self)?;
        Ok(buf)
    }

    fn lookup(&self, id: &str, rev: &str) -> Result<&Definition> {
        self.definitions
            .get(id)
            .filter(|d| d.revision == rev)
            .context("DEFINITION_CHANGED")
    }

    pub(super) fn insert(&mut self, title: String, sources: Sources) -> Result<String> {
        ensure!(self.definitions.len() < MAX_DEFINITIONS, "DEFINITION_LIMIT");
        let id = revision()?;
        self.definitions.insert(
            id.clone(),
            Definition {
                title,
                revision: revision()?,
                sources,
            },
        );
        Ok(id)
    }

    fn add_group(&mut self, group: Subscription) -> Result<()> {
        validate_binding_name(&group.title)?;
        ensure!(
            self.groups.len() < MAX_DEFINITIONS * MAX_SUBSCRIPTIONS,
            "SUBSCRIPTION_LIMIT"
        );
        ensure!(
            !self
                .groups
                .values()
                .any(|g| g.definition_id == group.definition_id && g.title == group.title),
            "SUBSCRIPTION_EXISTS"
        );
        self.touch(&group.definition_id)?;
        self.groups.insert(revision()?, group);
        Ok(())
    }

    pub(super) fn summaries(&self) -> Vec<Value> {
        self.definitions
            .iter()
            .map(|(id, d)| {
                json!({
                    "id":id,"title":d.title,"revision":d.revision,
                    "threads":d.sources.keys().collect::<Vec<_>>()
                })
            })
            .collect()
    }

    pub(super) fn touch(&mut self, id: &str) -> Result<()> {
        self.definitions
            .get_mut(id)
            .context("DEFINITION_CHANGED")?
            .revision = revision()?;
        Ok(())
    }
}

fn validate_title(title: &str) -> Result<()> {
    ensure!(
        !title.trim().is_empty()
            && title.trim() == title
            && title.chars().count() <= 48
            && !title.chars().any(char::is_control),
        "INVALID_TITLE"
    );
    Ok(())
}

fn validate_binding_name(name: &str) -> Result<()> {
    ensure!(
        name.parse::<phone_mcp_core::types::SubscriptionName>()
            .is_ok(),
        "INVALID_SUBSCRIPTION_NAME"
    );
    Ok(())
}

impl Progress {
    fn start(package: &str, position: Position) -> Self {
        Self {
            package: package.into(),
            position,
            inserted_after: position.row,
            gap: false,
            last_receipt: None,
        }
    }
}

impl Subscription {
    pub(super) fn invalidate(&mut self) -> Result<()> {
        self.revision = revision()?;
        self.epoch = revision()?;
        for p in self.threads.values_mut() {
            p.last_receipt = None;
        }
        Ok(())
    }

    fn bind(id: String, title: String, sources: &Sources, position: Position) -> Result<Self> {
        Ok(Self {
            epoch: revision()?,
            definition_id: id,
            title,
            revision: revision()?,
            paused: false,
            last_ack_ms: None,
            confirmed_batches: 0,
            threads: sources
                .iter()
                .map(|(k, pkg)| (k.clone(), Progress::start(pkg, position)))
                .collect(),
        })
    }
}

impl StorageActor {
    // Validate the opaque IDs before splitting them, including duplicate
    // marked/resolved aliases. Keep unavailable existing sources on edits.
    pub(super) fn source_set(
        &self,
        threads: Vec<String>,
        old: Option<&Sources>,
    ) -> Result<Sources> {
        ensure!(!threads.is_empty(), "SELECT_SHARED_CHATS");
        let selection = IdentityPolicy {
            shared_threads: threads,
            ..Default::default()
        };
        selection.validate()?;
        let mut sources = Sources::new();
        for id in &selection.shared_threads {
            let pkg = if let Some(pkg) = old.and_then(|s| s.get(id)) {
                pkg.clone()
            } else {
                self.available_thread(id, &selection)?
                    .context("SOURCE_UNAVAILABLE")?
                    .0
            };
            sources.insert(id.clone(), pkg);
        }
        Ok(sources)
    }

    fn start_position(&self, start: Start) -> Result<Position> {
        match start {
            Start::Now => Ok(Position::tail(self.next_id - 1)),
            Start::History => Ok(Position::default()),
            Start::Checkpoint => bail!("EXISTING_BINDING_REQUIRED"),
        }
    }

    // Narrow summary for a single local notification thread. A thread can
    // contain several grant kinds. Never derive one grant from another.
    pub(super) fn chat_access(
        &self,
        thread: &str,
        ledger: &Ledger,
        clients: &AllowedClients,
    ) -> Result<Value> {
        ensure!(
            thread.len() == 32 && thread.bytes().all(|c| c.is_ascii_hexdigit()),
            "INVALID_THREAD"
        );
        let (count, through_id): (i64, Option<i64>) = self.mem.query_row(
            "SELECT count(*),max(id) FROM mem_events WHERE source='notification' AND local_thread=?1",
            [thread], |r| Ok((r.get(0)?, r.get(1)?)),
        )?;
        let through_id = through_id.context("SOURCE_UNAVAILABLE")?;
        let ids = ["r_", "g_", "c_"].map(|kind| format!("{kind}{thread}"));
        let now = crate::state::now_epoch_ms();
        let mut grants = Vec::new();
        let mut sources = Vec::new();
        let identities: Vec<_> = clients
            .clients
            .iter()
            .filter(|c| c.role == ClientRole::Act)
            .collect();
        for id in ids {
            let app: Option<String> = self
                .mem
                .prepare_cached(&format!("SELECT m.package {SHARED_ROWS} LIMIT 1"))?
                .query_row(params![thread, &id[..2], now], |r| r.get(0))
                .optional()?;
            for leaf in &identities {
                if !leaf.policy.shared_threads.contains(&id)
                    || !ledger
                        .bindings
                        .get(leaf.scope())
                        .is_some_and(|entries| entries.values().any(|m| m.floors.contains_key(&id)))
                {
                    continue;
                }
                let active = leaf.is_current();
                let readable = active
                    && ledger.bindings[leaf.scope()].values().any(|m| {
                        m.floors.contains_key(&id)
                            && !m.paused
                            && !ledger.groups[&m.group_id].paused
                    })
                    && app.as_ref().is_some_and(|pkg| {
                        leaf.policy.message_allows(pkg) && !safety::is_capture_denied_package(pkg)
                    });
                grants.push(json!({"name":leaf.label,"sha384":leaf.sha384,"policy_revision":leaf.policy.revision().to_string(),
                    "conversation_id":id,"active":active,"readable":readable,
                    "ends_ack":leaf.policy.shared_threads.len()==1 && leaf.policy.can_ack()}));
            }
            for (key, def) in ledger
                .definitions
                .iter()
                .filter(|(_, d)| d.sources.contains_key(&id))
            {
                let mut bindings = Vec::new();
                for leaf in &identities {
                    let Some(entries) = ledger.bindings.get(leaf.scope()) else {
                        continue;
                    };
                    for (name, m) in entries {
                        let sub = &ledger.groups[&m.group_id];
                        if sub.definition_id != *key {
                            continue;
                        }
                        let progress = sub.threads.get(&id).context("SOURCE_UNAVAILABLE")?;
                        let pending = if leaf.is_current()
                            && m.floors.contains_key(&id)
                            && progress.readable(&id, &leaf.policy)
                        {
                            Some(self.pending_since(&id, progress, now, m.floors[&id])?)
                        } else {
                            None
                        };
                        bindings.push(
                            json!({"name":name,"identity":leaf.label,"paused":sub.paused||m.paused,
                           "pending":pending,"gap":progress.gap}),
                        );
                    }
                }
                sources.push(json!({"id":key,"revision":def.revision,"title":def.title,
                    "conversation_id":id,"source_count":def.sources.len(),"bindings":bindings}));
            }
        }
        Ok(json!({"grants":grants,"sources":sources,"count":count,"through_id":through_id}))
    }

    pub(super) fn catalog(&self, ledger: &Ledger, clients: &AllowedClients) -> Result<Value> {
        let mut bindings = Vec::new();
        for leaf in clients.clients.iter().filter(|c| c.role == ClientRole::Act) {
            let Some(entries) = ledger.bindings.get(leaf.scope()) else {
                continue;
            };
            for (name, m) in entries {
                let sub = &ledger.groups[&m.group_id];
                let threads = if leaf.is_current() {
                    self.conversation_status(sub, m, &leaf.policy)?
                } else {
                    vec![]
                };
                let pending: i64 = threads.iter().map(|c| c.pending).sum();
                bindings.push(json!({"definition_id":sub.definition_id,"subscription":name,
                    "sha384":leaf.sha384,"agent":leaf.label,"group_id":m.group_id,"paused":sub.paused||m.paused,"last_ack_ms":sub.last_ack_ms,
                    "chats":threads.len(),"can_claim":leaf.is_current() && leaf.policy.progress_rule(&m.binding_id)!=phone_mcp_core::permissions::Rule::Deny,
                    "pending":pending,"gap":threads.iter().any(|c|c.gap),"unavailable":sub.threads.len()-threads.len()}));
            }
        }
        let groups = self.owner_groups(ledger, clients)?;
        Ok(
            json!({"definitions":ledger.summaries(),"bindings":bindings,"groups":groups,"limit":MAX_DEFINITIONS}),
        )
    }
    pub(super) fn owner_groups(
        &self,
        ledger: &Ledger,
        clients: &AllowedClients,
    ) -> Result<Vec<Value>> {
        let mut groups = ledger.groups_for_owner(clients);
        for item in &mut groups {
            let id = item["group_id"].as_str().context("group")?;
            let group = &ledger.groups[id];
            item["working"] = json!(self.claims.working_members(id, clients));
            let now = crate::state::now_epoch_ms();
            item["pending"] = json!(
                group
                    .threads
                    .iter()
                    .map(|(id, p)| self.pending_count(id, p, now))
                    .sum::<Result<i64>>()?
            );
        }
        Ok(groups)
    }

    pub(super) fn change_catalog(&self, ledger: &mut Ledger, change: Change) -> Result<()> {
        match change {
            Change::ManageGroup {
                group_id,
                revision: rev,
                action,
            } => {
                let group = ledger
                    .groups
                    .get_mut(&group_id)
                    .filter(|g| g.revision == rev)
                    .context("SUBSCRIPTION_CHANGED")?;
                let definition = group.definition_id.clone();
                match action {
                    GroupAction::Delete => {
                        ledger.groups.remove(&group_id);
                        for entries in ledger.bindings.values_mut() {
                            entries.retain(|_, m| m.group_id != group_id);
                        }
                    }
                    op => {
                        match op {
                            GroupAction::Skip => {
                                for p in group.threads.values_mut() {
                                    p.position = self.start_position(Start::Now)?;
                                    p.inserted_after = p.position.row;
                                    p.gap = false;
                                }
                                group.confirmed_batches = 0;
                                group.last_ack_ms = None;
                            }
                            GroupAction::Pause => group.paused = true,
                            GroupAction::Resume => group.paused = false,
                            GroupAction::Delete => unreachable!(),
                        }
                        group.invalidate()?;
                    }
                }
                ledger.touch(&definition)?;
            }
            Change::Define { title, threads } => {
                validate_title(&title)?;
                ledger.insert(title, self.source_set(threads, None)?)?;
            }
            Change::CreateGroup {
                definition_id,
                revision: rev,
                title,
                start,
            } => {
                let def = ledger.lookup(&definition_id, &rev)?;
                let group = Subscription::bind(
                    definition_id,
                    title,
                    &def.sources,
                    self.start_position(start)?,
                )?;
                ledger.add_group(group)?;
            }
            Change::CopyGroup {
                definition_id,
                revision: rev,
                group_id,
                group_revision,
                title,
            } => {
                let def = ledger.lookup(&definition_id, &rev)?;
                let source = ledger
                    .groups
                    .get(&group_id)
                    .filter(|g| g.definition_id == definition_id && g.revision == group_revision)
                    .context("SUBSCRIPTION_CHANGED")?;
                // Serialized with ack. Copy only committed positions, never
                // in-flight work, leases, receipts, member access or statistics.
                let mut copy =
                    Subscription::bind(definition_id, title, &def.sources, Position::default())?;
                for (key, lane) in &mut copy.threads {
                    let p = &source.threads[key];
                    lane.position = p.position;
                    lane.inserted_after = p.inserted_after;
                    lane.gap = p.gap;
                }
                ledger.add_group(copy)?;
            }
            Change::RemoveSource {
                definition_id,
                revision,
                conversation_id,
            } => {
                let old = ledger.lookup(&definition_id, &revision)?;
                ensure!(
                    old.sources.contains_key(&conversation_id),
                    "SOURCE_UNAVAILABLE"
                );
                ensure!(old.sources.len() > 1, "LAST_SOURCE");
                let threads = old
                    .sources
                    .keys()
                    .filter(|id| **id != conversation_id)
                    .cloned()
                    .collect();
                let title = old.title.clone();
                return self.change_catalog(
                    ledger,
                    Change::EditDefinition {
                        definition_id,
                        revision,
                        title,
                        threads,
                    },
                );
            }
            Change::EditDefinition {
                definition_id: id,
                revision: rev,
                title,
                threads,
            } => {
                validate_title(&title)?;
                let old = ledger.lookup(&id, &rev)?;
                let sources = self.source_set(threads, Some(&old.sources))?;
                if old.sources != sources {
                    let tail = self.start_position(Start::Now)?;
                    for m in ledger.bindings.values_mut().flat_map(|e| e.values_mut()) {
                        if ledger.groups[&m.group_id].definition_id == id {
                            m.floors.retain(|k, _| sources.contains_key(k));
                        }
                    }
                    for sub in ledger.groups.values_mut().filter(|s| s.definition_id == id) {
                        sub.threads.retain(|grant, _| sources.contains_key(grant));
                        for (k, pkg) in &sources {
                            sub.threads
                                .entry(k.clone())
                                .or_insert_with(|| Progress::start(pkg, tail));
                        }
                        sub.invalidate()?;
                    }
                }
                ledger.definitions.insert(
                    id,
                    Definition {
                        title,
                        revision: revision()?,
                        sources,
                    },
                );
            }
            Change::DeleteDefinition {
                definition_id,
                revision,
            } => {
                ledger.lookup(&definition_id, &revision)?;
                for entries in ledger.bindings.values_mut() {
                    entries
                        .retain(|_, m| ledger.groups[&m.group_id].definition_id != definition_id);
                }
                ledger
                    .groups
                    .retain(|_, g| g.definition_id != definition_id);
                ledger.definitions.remove(&definition_id);
            }
            _ => bail!("invalid catalog change"),
        }
        Ok(())
    }

    pub(super) fn change_binding(
        &self,
        ledger: &mut Ledger,
        who: &Identity<'_>,
        change: Change,
    ) -> Result<Option<(String, BindOptions)>> {
        let scope = who.scope;
        match change {
            Change::Bind {
                name,
                start,
                definition_id: definition,
                revision: rev,
                membership: options,
            } => {
                ledger.lookup(&definition, &rev)?;
                ledger.touch(&definition)?;
                validate_binding_name(&name)?;
                let entries = ledger.bindings.entry(scope.to_owned()).or_default();
                ensure!(
                    entries.len() < MAX_SUBSCRIPTIONS && !entries.contains_key(&name),
                    "SUBSCRIPTION_EXISTS_OR_LIMIT"
                );
                let sources = &ledger.definitions[&definition].sources;
                let mut floors = BTreeMap::new();
                ensure!(
                    options.policy_revision == who.policy.revision().to_string(),
                    "POLICY_CHANGED"
                );
                for id in &options.threads {
                    let pkg = sources.get(id).context("SOURCE_UNAVAILABLE")?;
                    let floor = match start {
                        Start::Checkpoint => {
                            let progress = options
                                .group_id
                                .as_ref()
                                .and_then(|k| ledger.groups.get(k))
                                .and_then(|group| group.threads.get(id))
                                .context("EXISTING_BINDING_REQUIRED")?;
                            ReadFloor::Checkpoint {
                                inserted: progress.inserted_after,
                                after: progress.position,
                            }
                        }
                        _ => ReadFloor::Inserted(self.start_position(start)?.row),
                    };
                    ensure!(
                        self.available_thread(id, who.policy)?
                            .is_some_and(|r| r.0 == *pkg)
                            && floors.insert(id.clone(), floor).is_none(),
                        "SOURCE_UNAVAILABLE"
                    );
                }
                ensure!(!floors.is_empty(), "SHARING_CHANGED");
                let group_id = if let Some(id) = options.group_id.as_ref() {
                    let group = ledger
                        .groups
                        .get_mut(id)
                        .filter(|g| {
                            g.definition_id == definition
                                && options.group_revision.as_ref() == Some(&g.revision)
                        })
                        .context("SUBSCRIPTION_CHANGED")?;
                    ensure!(
                        !entries.values().any(|m| &m.group_id == id),
                        "ALREADY_JOINED"
                    );
                    group.revision = revision()?;
                    id.clone()
                } else {
                    ensure!(options.group_revision.is_none(), "SUBSCRIPTION_CHANGED");
                    ensure!(
                        ledger.groups.len() < MAX_DEFINITIONS * MAX_SUBSCRIPTIONS,
                        "SUBSCRIPTION_LIMIT"
                    );
                    let id = revision()?;
                    ledger.groups.insert(
                        id.clone(),
                        Subscription::bind(
                            definition,
                            name.clone(),
                            sources,
                            self.start_position(start)?,
                        )?,
                    );
                    id
                };
                let binding_id = format!("b:{}", revision()?);
                entries.insert(
                    name,
                    Member {
                        epoch: revision()?,
                        binding_id: binding_id.clone(),
                        group_id,
                        paused: false,
                        floors,
                    },
                );
                return Ok(Some((binding_id, options)));
            }
            c => {
                let (name, rev) = match &c {
                    Change::Rename { name, revision, .. }
                    | Change::Reset { name, revision, .. }
                    | Change::Pause { name, revision }
                    | Change::Resume { name, revision }
                    | Change::Delete { name, revision } => (name, revision),
                    _ => bail!("invalid membership change"),
                };
                if matches!(c, Change::Reset { .. }) {
                    let m = ledger
                        .bindings
                        .get(scope)
                        .and_then(|e| e.get(name))
                        .context("SUBSCRIPTION_CHANGED")?;
                    ensure!(
                        ledger
                            .bindings
                            .values()
                            .flatten()
                            .filter(|(_, other)| other.group_id == m.group_id)
                            .count()
                            == 1,
                        "SHARED_PROGRESS"
                    );
                }
                let entries = ledger
                    .bindings
                    .get_mut(scope)
                    .context("SUBSCRIPTION_CHANGED")?;
                let member = entries.get(name).context("SUBSCRIPTION_CHANGED")?;
                let group = ledger
                    .groups
                    .get_mut(&member.group_id)
                    .filter(|g| &g.revision == rev)
                    .context("SUBSCRIPTION_CHANGED")?;
                let definition = group.definition_id.clone();
                match c {
                    Change::Rename { name, new_name, .. } => {
                        validate_binding_name(&new_name)?;
                        ensure!(!entries.contains_key(&new_name), "SUBSCRIPTION_EXISTS");
                        let mut m = entries.remove(&name).context("SUBSCRIPTION_CHANGED")?;
                        m.epoch = revision()?;
                        entries.insert(new_name, m);
                    }
                    Change::Reset {
                        mut threads, start, ..
                    } => {
                        threads.sort();
                        ensure!(
                            threads.iter().eq(group.threads.keys())
                                && group
                                    .threads
                                    .iter()
                                    .all(|(id, p)| member.floors.contains_key(id)
                                        && p.readable(id, who.policy)),
                            "SHARING_CHANGED"
                        );
                        for p in group.threads.values_mut() {
                            p.position = self.start_position(start)?;
                            p.inserted_after = p.position.row;
                            p.gap = false;
                        }
                        group.confirmed_batches = 0;
                        group.last_ack_ms = None;
                        group.invalidate()?;
                    }
                    Change::Delete { name, .. } => {
                        entries.remove(&name);
                    }
                    Change::Pause { .. } | Change::Resume { .. } => {
                        let paused = matches!(c, Change::Pause { .. });
                        ensure!(member.paused != paused, "SUBSCRIPTION_CHANGED");
                        let m = entries.get_mut(name).context("SUBSCRIPTION_CHANGED")?;
                        m.paused = paused;
                        m.epoch = revision()?;
                    }
                    _ => unreachable!(),
                }
                group.revision = revision()?;
                ledger.touch(&definition)?;
            }
        }
        Ok(None)
    }
}
