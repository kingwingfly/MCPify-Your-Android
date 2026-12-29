//! Owner-only subscription definitions. A binding is addressed by its local
//! name or opaque ID under a stable enrollment. No definition metadata goes to MCP.
use super::*;

const MAX_DEFINITIONS: usize = 128;
const V2: &[u8] = b"prism-subscriptions/2\n";
const HEADER: &[u8] = b"prism-subscriptions/3\n";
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
}

impl Ledger {
    pub(super) fn decode(bytes: &[u8]) -> Result<Self> {
        let mut ledger: Self = if let Some(v3) = bytes.strip_prefix(HEADER) {
            serde_json::from_slice(v3)?
        } else if let Some(v2) = bytes.strip_prefix(V2) {
            serde_json::from_slice(v2)?
        } else {
            Self::from_v1(bytes)?
        };
        // Read-only calls never write. Two readers and the first writer must
        // agree on each migrated ID, including if that write renames it.
        for (scope, entries) in &mut ledger.bindings {
            let mut seen = std::collections::BTreeSet::new();
            for (name, sub) in entries {
                if !bytes.starts_with(HEADER) {
                    let seed = serde_json::to_vec(&("binding-v1", scope, name, &sub.revision))?;
                    sub.binding_id = format!("b:{}", &sha384_hex(&seed)[..32]);
                }
                ensure!(
                    sub.binding_id.parse::<BindingId>().is_ok() && seen.insert(&sub.binding_id),
                    "invalid or duplicate binding ID"
                );
            }
        }
        Ok(ledger)
    }

    fn from_v1(bytes: &[u8]) -> Result<Self> {
        // v1 has one source set per binding. Preserve even identically named
        // subscriptions independently. Stable IDs across reads until next save.
        let mut bindings: BTreeMap<String, Entries> = serde_json::from_slice(bytes)?;
        let mut definitions = BTreeMap::new();
        for (scope, entries) in &mut bindings {
            for (name, sub) in entries {
                let id = sha384_hex(&serde_json::to_vec(&(scope, name, &sub.revision))?)[..32]
                    .to_owned();
                sub.definition_id = id.clone();
                let sources = sub
                    .threads
                    .iter()
                    .map(|(k, p)| (k.clone(), p.package.clone()))
                    .collect();
                definitions.insert(
                    id,
                    Definition {
                        title: name.clone(),
                        revision: sub.revision.clone(),
                        sources,
                    },
                );
            }
        }
        Ok(Self {
            definitions,
            bindings,
        })
    }

    pub(super) fn encode(&self) -> Result<Zeroizing<Vec<u8>>> {
        let mut buf = Zeroizing::new(HEADER.to_vec());
        serde_json::to_writer(&mut *buf, self)?;
        Ok(buf)
    }

    pub(super) fn check_sources(&self, id: &str, rev: &str, additions: &[String]) -> Result<()> {
        let definition = self.lookup(id, rev)?;
        ensure!(
            additions
                .iter()
                .all(|grant| definition.sources.contains_key(grant)),
            "SOURCE_UNAVAILABLE"
        );
        Ok(())
    }

    fn lookup(&self, id: &str, rev: &str) -> Result<&Definition> {
        self.definitions
            .get(id)
            .filter(|d| d.revision == rev)
            .context("DEFINITION_CHANGED")
    }

    fn insert(&mut self, title: String, sources: Sources) -> Result<String> {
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

    fn touch(&mut self, id: &str) -> Result<()> {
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
            gap: false,
            last_receipt: None,
        }
    }
}

impl Subscription {
    fn invalidate(&mut self) -> Result<()> {
        self.revision = revision()?;
        for p in self.threads.values_mut() {
            p.last_receipt = None;
        }
        Ok(())
    }

    fn bind(id: String, sources: &Sources, position: Position) -> Result<Self> {
        Ok(Self {
            definition_id: id,
            binding_id: format!("b:{}", revision()?),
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
    fn source_set(&self, threads: Vec<String>, old: Option<&Sources>) -> Result<Sources> {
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

    fn start_position(&self, start: Start) -> Position {
        match start {
            Start::Now => Position::tail(self.next_id - 1),
            Start::History => Position::default(),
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
                if !leaf.policy.shared_threads.contains(&id) {
                    continue;
                }
                let active = leaf.is_current();
                let readable = active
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
                    for (name, sub) in entries.iter().filter(|(_, s)| s.definition_id == *key) {
                        let progress = sub.threads.get(&id).context("SOURCE_UNAVAILABLE")?;
                        let pending = if leaf.is_current() && progress.readable(&id, &leaf.policy) {
                            Some(self.pending_count(&id, progress, now)?)
                        } else {
                            None
                        };
                        bindings.push(
                            json!({"name":name,"identity":leaf.label,"paused":sub.paused,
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
            for (name, sub) in entries {
                let threads = if leaf.is_current() {
                    self.conversation_status(sub, &leaf.policy)?
                } else {
                    vec![]
                };
                let pending: i64 = threads.iter().map(|c| c.pending).sum();
                bindings.push(json!({"definition_id":sub.definition_id,"subscription":name,
                    "sha384":leaf.sha384,"agent":leaf.label,"paused":sub.paused,"last_ack_ms":sub.last_ack_ms,
                    "pending":pending,"gap":threads.iter().any(|c|c.gap),"unavailable":sub.threads.len()-threads.len()}));
            }
        }
        Ok(json!({"definitions":ledger.summaries(),"bindings":bindings,"limit":MAX_DEFINITIONS}))
    }

    pub(super) fn change_catalog(&self, ledger: &mut Ledger, change: Change) -> Result<()> {
        match change {
            Change::Define { title, threads } => {
                validate_title(&title)?;
                ledger.insert(title, self.source_set(threads, None)?)?;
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
                    let tail = self.start_position(Start::Now);
                    for sub in ledger
                        .bindings
                        .values_mut()
                        .flat_map(|e| e.values_mut())
                        .filter(|s| s.definition_id == id)
                    {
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
                    entries.retain(|_, sub| sub.definition_id != definition_id);
                }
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
    ) -> Result<()> {
        let entries = ledger.bindings.entry(who.scope.into()).or_default();
        match change {
            Change::Create { .. } | Change::Bind { .. } => {
                let (id, name, start) = match change {
                    Change::Create {
                        name,
                        start,
                        threads,
                    } => {
                        ensure!(
                            threads
                                .iter()
                                .all(|id| who.policy.shared_threads.contains(id)),
                            "SHARING_CHANGED"
                        );
                        let sources = self.source_set(threads, None)?;
                        ensure!(
                            sources.values().all(|pkg| who.policy.message_allows(pkg)),
                            "SHARING_CHANGED"
                        );
                        (ledger.insert(name.clone(), sources)?, name, start)
                    }
                    Change::Bind {
                        name,
                        start,
                        definition_id,
                        revision: rev,
                    } => {
                        ledger.lookup(&definition_id, &rev)?;
                        ledger.touch(&definition_id)?;
                        (definition_id, name, start)
                    }
                    _ => unreachable!(),
                };
                let sources = &ledger.definitions[&id].sources;
                let sub = Subscription::bind(id, sources, self.start_position(start))?;
                ensure!(
                    sub.threads.iter().any(|(k, p)| p.readable(k, who.policy)),
                    "SHARING_CHANGED"
                );
                let entries = ledger
                    .bindings
                    .get_mut(who.scope)
                    .context("missing agent")?;
                ensure!(
                    entries.len() < MAX_SUBSCRIPTIONS && !entries.contains_key(&name),
                    "SUBSCRIPTION_EXISTS_OR_LIMIT"
                );
                validate_binding_name(&name)?;
                entries.insert(name, sub);
            }
            Change::Rename {
                name,
                new_name,
                revision,
            } => {
                validate_binding_name(&new_name)?;
                ensure!(!entries.contains_key(&new_name), "SUBSCRIPTION_EXISTS");
                // Preserve the checkpoint even if a chat is currently unavailable.
                // Invalidate outstanding receipts even if the owner later renames back.
                current(entries, &name, &revision)?.invalidate()?;
                let sub = entries.remove(&name).context("SUBSCRIPTION_CHANGED")?;
                let id = sub.definition_id.clone();
                entries.insert(new_name, sub);
                ledger.touch(&id)?;
            }
            Change::Reset {
                name,
                revision,
                threads,
                start,
            } => {
                let sub = current(entries, &name, &revision)?;
                let mut ids = threads;
                ids.sort();
                ensure!(
                    ids.iter().eq(sub.threads.keys())
                        && sub.threads.iter().all(|(k, p)| p.readable(k, who.policy)),
                    "SHARING_CHANGED"
                );
                let position = self.start_position(start);
                for progress in sub.threads.values_mut() {
                    progress.position = position;
                    progress.gap = false;
                }
                sub.last_ack_ms = None;
                sub.confirmed_batches = 0;
                sub.invalidate()?;
            }
            Change::Pause {
                ref name,
                revision: ref rev,
            }
            | Change::Resume {
                ref name,
                revision: ref rev,
            } => {
                let paused = matches!(change, Change::Pause { .. });
                let sub = current(entries, name, rev)?;
                ensure!(sub.paused != paused, "SUBSCRIPTION_CHANGED");
                sub.paused = paused;
                sub.invalidate()?;
            }
            Change::Delete { name, revision } => {
                let id = current(entries, &name, &revision)?.definition_id.clone();
                entries.remove(&name);
                ledger.touch(&id)?;
            }
            _ => bail!("invalid binding change"),
        }
        Ok(())
    }
}
