//! One durable checkpoint per subscription and exact grant, owned by the
//! SQLite actor. Pulls are observations. Only a signed Act request can advance
//! progress, and only the phone owner can create, rename, reset or remove a binding.
mod catalog;
mod policy;
use super::{Cursors, DbCmd, EventStore, Position, ReadMessages, SHARED_ROWS, StorageActor};
use crate::state::ActCommit;
use anyhow::{Context, Result, bail, ensure};
use catalog::Ledger;
use phone_mcp_core::{
    config::{AllowedClientEntry, AllowedClients, IdentityPolicy, ModePaths},
    pqc::{
        aes256_gcm_open, aes256_gcm_seal, hex_encode, hkdf_sha384_aes256_key, parse_sha384_hex,
        random_bytes, sha384_hex,
    },
    safety,
    types::{BindingId, ClientRole},
};
use rusqlite::{Connection, OptionalExtension, params};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{collections::BTreeMap, fs::File};
use tokio::sync::oneshot;
use zeroize::Zeroizing;

#[cfg(test)]
#[path = "subscription_tests.rs"]
mod tests;

const CONTEXT: &[u8] = b"phone-mcp:v1:subscription-state";
const MAX_SUBSCRIPTIONS: usize = 8;
const MAX_STATE: usize = 16 * 1024 * 1024;

#[derive(Deserialize)]
pub(crate) struct Management {
    sha384: Option<String>,
    #[serde(flatten)]
    action: Change,
}

#[derive(Deserialize)]
#[serde(tag = "op", rename_all = "snake_case", deny_unknown_fields)]
enum Change {
    Catalog,
    BindingCounts,
    ChatAccess {
        thread_id: String,
    },
    RemoveSource {
        definition_id: String,
        revision: String,
        conversation_id: String,
    },
    Define {
        title: String,
        threads: Vec<String>,
    },
    EditDefinition {
        definition_id: String,
        revision: String,
        title: String,
        threads: Vec<String>,
    },
    DeleteDefinition {
        definition_id: String,
        revision: String,
    },
    Bind {
        definition_id: String,
        revision: String,
        name: String,
        start: Start,
    },
    List,
    Create {
        name: String,
        start: Start,
        threads: Vec<String>,
    },
    Pause {
        name: String,
        revision: String,
    },
    Resume {
        name: String,
        revision: String,
    },
    Rename {
        name: String,
        new_name: String,
        revision: String,
    },
    Reset {
        name: String,
        revision: String,
        start: Start,
        threads: Vec<String>,
    },
    Delete {
        name: String,
        revision: String,
    },
}

#[derive(Deserialize, Clone, Copy)]
#[serde(rename_all = "snake_case")]
enum Start {
    Now,
    History,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct Pull {
    /// Use the exact binding_id (b:…) or the current binding name from list_message_subscriptions.
    pub subscription: String,
    /// Omit for a named subscription. If prompted, copy a returned conversation_id exactly.
    #[serde(default, deserialize_with = "explicit_value")]
    #[schemars(with = "String", skip_serializing_if = "Option::is_none")]
    pub conversation_id: Option<String>,
    /// For a multi-chat report, supply 1 to 8 distinct IDs from choose_conversation instead of conversation_id.
    #[serde(default, deserialize_with = "explicit_value")]
    #[schemars(
        with = "Vec<String>",
        length(min = 1, max = 8),
        skip_serializing_if = "Option::is_none"
    )]
    pub conversation_ids: Option<Vec<String>>,
    /// Total message budget for all selected chats. Defaults to 50, at least one per chat.
    #[schemars(range(min = 1, max = 100))]
    pub limit: Option<u32>,
}

// Only omission requests selection by name. A supplied null must not change
// an explicitly targeted read into an implicit read.
fn explicit_value<'de, D: serde::Deserializer<'de>, T: Deserialize<'de>>(
    value: D,
) -> Result<Option<T>, D::Error> {
    T::deserialize(value).map(Some)
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct Ack {
    /// Prefer the exact binding_id from the pull. A current binding name is also accepted.
    pub subscription: String,
    /// One completed chat. Use this with receipt or pass batches instead.
    #[serde(default, deserialize_with = "explicit_value")]
    #[schemars(with = "String", skip_serializing_if = "Option::is_none")]
    pub conversation_id: Option<String>,
    #[serde(default, deserialize_with = "explicit_value")]
    #[schemars(with = "String", skip_serializing_if = "Option::is_none")]
    pub receipt: Option<String>,
    /// Confirm all completed chats in one transaction. One receipt per distinct ID.
    #[serde(default, deserialize_with = "explicit_value")]
    #[schemars(
        with = "Vec<BatchReceipt>",
        length(min = 1, max = 8),
        skip_serializing_if = "Option::is_none"
    )]
    pub batches: Option<Vec<BatchReceipt>>,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct BatchReceipt {
    pub conversation_id: String,
    /// Opaque receipt from a completed pull_shared_messages batch. Never use a history cursor.
    pub receipt: String,
}

enum Action {
    Catalog(Change),
    Manage(Change),
    Policy(Box<policy::Edit>),
    Status,
    Pull(Pull),
    ResolveAck(String),
    Ack(ActCommit, Ack),
}

pub(crate) struct Request {
    paths: ModePaths,
    pin: Option<[u8; 48]>,
    expected: Option<IdentityPolicy>,
    action: Action,
}

impl Request {
    pub(crate) fn manager(paths: &ModePaths, m: Management) -> Result<Self> {
        Ok(Self {
            paths: paths.clone(),
            pin: m.sha384.as_deref().map(parse_sha384_hex).transpose()?,
            expected: None,
            action: match m.action {
                Change::Catalog
                | Change::BindingCounts
                | Change::ChatAccess { .. }
                | Change::RemoveSource { .. }
                | Change::Define { .. }
                | Change::EditDefinition { .. }
                | Change::DeleteDefinition { .. } => Action::Catalog(m.action),
                _ => Action::Manage(m.action),
            },
        })
    }
    pub(crate) fn reader(
        paths: &ModePaths,
        pin: [u8; 48],
        policy: IdentityPolicy,
        pull: Option<Pull>,
    ) -> Self {
        Self {
            paths: paths.clone(),
            pin: Some(pin),
            expected: Some(policy),
            action: pull.map_or(Action::Status, Action::Pull),
        }
    }
    pub(crate) fn resolve_ack(
        paths: &ModePaths,
        client: &AllowedClientEntry,
        selector: String,
    ) -> Result<Self> {
        ensure!(
            client.role == ClientRole::Act && client.policy.can_ack(),
            "ACK_NOT_ALLOWED"
        );
        Ok(Self {
            paths: paths.clone(),
            pin: Some(parse_sha384_hex(&client.sha384)?),
            expected: Some(client.policy.clone()),
            action: Action::ResolveAck(selector),
        })
    }
    pub(crate) fn ack(
        paths: &ModePaths,
        client: &AllowedClientEntry,
        permit: ActCommit,
        ack: Ack,
    ) -> Result<Self> {
        ensure!(client.role == ClientRole::Act, "AGENT_REQUIRED");
        Ok(Self {
            paths: paths.clone(),
            pin: Some(parse_sha384_hex(&client.sha384)?),
            expected: Some(client.policy.clone()),
            action: Action::Ack(permit, ack),
        })
    }
}

impl EventStore {
    pub(crate) async fn subscriptions(&self, request: Request) -> Result<Value> {
        let (reply, rx) = oneshot::channel();
        self.tx
            .send(DbCmd::Subscription {
                request: Box::new(request),
                reply,
            })
            .map_err(|_| anyhow::anyhow!("storage closed"))?;
        rx.await.context("subscription storage closed")?
    }
}

#[derive(Serialize, Deserialize)]
struct Progress {
    package: String,
    position: Position,
    gap: bool,
    last_receipt: Option<String>,
}

#[derive(Serialize, Deserialize)]
struct Subscription {
    #[serde(default)]
    binding_id: String,
    #[serde(default)]
    definition_id: String,
    revision: String,
    paused: bool,
    last_ack_ms: Option<i64>,
    #[serde(default)]
    confirmed_batches: u64,
    threads: BTreeMap<String, Progress>,
}

#[derive(Serialize)]
struct ConversationStatus<'a> {
    conversation_id: &'a str,
    pending: i64,
    gap: bool,
}

type Entries = BTreeMap<String, Subscription>;

struct Identity<'a> {
    scope: &'a str,
    policy: &'a IdentityPolicy,
    reader: [u8; 48],
}

impl Progress {
    fn readable(&self, grant: &str, policy: &IdentityPolicy) -> bool {
        policy.shared_threads.iter().any(|id| id == grant)
            && policy.message_allows(&self.package)
            && !safety::is_capture_denied_package(&self.package)
    }
}

fn revision() -> Result<String> {
    Ok(hex_encode(random_bytes::<16>()?.as_ref()))
}

// Resolve inside the actor, after selecting this enrollment. A missing ID
// must never fall through to lookup by name, even when a label was reused.
fn resolve(entries: &Entries, selector: &mut String) -> Result<()> {
    if selector.starts_with("b:") {
        let (name, _) = entries
            .iter()
            .find(|(_, sub)| sub.binding_id == *selector)
            .context("SUBSCRIPTION_UNAVAILABLE")?;
        selector.clone_from(name);
    }
    Ok(())
}

fn active<'a>(entries: &'a Entries, name: &str) -> Result<&'a Subscription> {
    entries
        .get(name)
        .filter(|s| !s.paused)
        .context("SUBSCRIPTION_UNAVAILABLE")
}

fn progress<'a>(sub: &'a Subscription, id: &str, who: &Identity<'_>) -> Result<&'a Progress> {
    sub.threads
        .get(id)
        .filter(|p| p.readable(id, who.policy))
        .context("SUBSCRIPTION_UNAVAILABLE")
}

// Authenticate both ends of a contiguous batch. A competing confirmation
// changes the start position and invalidates every overlapping receipt.
fn binding(
    id: &Identity<'_>,
    name: &str,
    thread: &str,
    sub: &Subscription,
    progress: &Progress,
) -> Result<String> {
    Ok(serde_json::to_string(&(
        "subscription-v1",
        id.scope,
        id.policy,
        name,
        thread,
        &sub.revision,
        progress.position,
        progress.gap,
    ))?)
}

impl StorageActor {
    fn ledger(&self) -> Result<Ledger> {
        let bytes: Option<Vec<u8>> = self
            .disk
            .query_row(
                "SELECT sealed FROM subscription_state WHERE id=1",
                [],
                |row| row.get(0),
            )
            .optional()?;
        let Some(bytes) = bytes else {
            return Ok(Ledger::default());
        };
        ensure!(
            (60..=MAX_STATE).contains(&bytes.len()),
            "invalid subscription state"
        );
        let key = hkdf_sha384_aes256_key(self.master_key.as_ref(), &bytes[..32], CONTEXT)?;
        let plain = Zeroizing::new(aes256_gcm_open(
            &key,
            bytes[32..44].try_into()?,
            CONTEXT,
            &bytes[44..],
        )?);
        Ledger::decode(&plain)
    }

    fn seal_ledger(&self, ledger: &Ledger) -> Result<Vec<u8>> {
        let salt = random_bytes::<32>()?;
        let nonce = random_bytes::<12>()?;
        let key = hkdf_sha384_aes256_key(self.master_key.as_ref(), salt.as_ref(), CONTEXT)?;
        let plain = ledger.encode()?;
        ensure!(plain.len() + 60 <= MAX_STATE, "SUBSCRIPTION_LIMIT");
        let sealed = aes256_gcm_seal(&key, &nonce, CONTEXT, &plain)?;
        Ok([salt.as_slice(), nonce.as_slice(), sealed.as_slice()].concat())
    }

    pub(in crate::storage) fn subscriptions(&self, req: Request) -> Result<Value> {
        let paths = &req.paths;
        ensure!(
            paths.pki_dir.join("authority.json").is_file(),
            "MANAGED_AGENT_REQUIRED"
        );
        let reader = matches!(req.action, Action::Status | Action::Pull(_));
        let dir = File::open(&paths.pki_dir)?;
        let lock = (!reader)
            .then(|| crate::authority::PkiLock::acquire(&dir))
            .transpose()
            .context("PKI_BUSY")?;
        let mut clients =
            AllowedClients::load(&paths.allowed_clients_path).context("AGENT_UNAVAILABLE")?;
        if let Action::Policy(edit) = req.action {
            self.apply_policy_locked(paths, &mut clients, *edit)?;
            return Ok(Value::Null);
        }
        let mut ledger = self.ledger()?;
        if let Action::Catalog(change) = req.action {
            ensure!(req.pin.is_none(), "INVALID_CATALOG_TARGET");
            if let Change::ChatAccess { thread_id } = &change {
                drop(lock);
                return self.chat_access(thread_id, &ledger, &clients);
            }
            if matches!(change, Change::BindingCounts) {
                // The unlocked Manager's identity list needs counts only.
                // Avoid reading message rows or sending names and sources.
                let mut counts = serde_json::Map::new();
                for leaf in clients.clients.iter().filter(|c| c.role == ClientRole::Act) {
                    let count = ledger.bindings.get(leaf.scope()).map_or(0, Entries::len);
                    counts.insert(leaf.sha384.clone(), count.into());
                }
                return Ok(Value::Object(counts));
            }
            if !matches!(change, Change::Catalog) {
                self.change_catalog(&mut ledger, change)?;
                self.save_subscriptions(&mut ledger, &clients)?;
            }
            drop(lock);
            return self.catalog(&ledger, &clients);
        }
        let leaf = clients
            .find_by_sha384(&req.pin.context("AGENT_REQUIRED")?)
            .context("AGENT_INACTIVE")?;
        ensure!(
            leaf.role
                == if reader {
                    ClientRole::Readonly
                } else {
                    ClientRole::Act
                },
            "AGENT_UNAVAILABLE"
        );
        let scope = leaf.scope();
        if let Some(policy) = &req.expected {
            ensure!(
                !policy.shared_threads.is_empty() && *policy == leaf.policy,
                "AGENT_AUTHORIZATION_CHANGED"
            );
        }
        let pair = clients
            .clients
            .iter()
            .find(|c| c.scope() == scope && c.role == ClientRole::Readonly && c.is_current())
            .context("AGENT_INACTIVE")?;
        let identity = Identity {
            scope,
            policy: &leaf.policy,
            reader: parse_sha384_hex(&pair.sha384)?,
        };
        let entries = ledger.bindings.entry(scope.to_owned()).or_default();
        match req.action {
            Action::Catalog(_) | Action::Policy(_) => unreachable!(),
            Action::Status => self.subscription_status(entries, &identity, false),
            Action::Pull(mut p) => {
                resolve(entries, &mut p.subscription)?;
                self.pull(entries, &identity, p)
            }
            Action::Manage(change) => {
                if !matches!(change, Change::List) {
                    self.change_binding(&mut ledger, &identity, change)?;
                    self.save_subscriptions(&mut ledger, &clients)?;
                }
                drop(lock);
                let mut result = self.subscription_status(
                    ledger.bindings.get(scope).unwrap_or(&Entries::new()),
                    &identity,
                    true,
                )?;
                result["definitions"] = json!(ledger.summaries());
                Ok(result)
            }
            Action::ResolveAck(mut selector) => {
                resolve(entries, &mut selector)?;
                let sub = active(entries, &selector)?;
                ensure!(
                    leaf.policy.progress_rule(&sub.binding_id)
                        != phone_mcp_core::permissions::Rule::Deny,
                    "ACK_NOT_ALLOWED"
                );
                Ok(json!(sub.binding_id))
            }
            Action::Ack(permit, mut ack) => {
                ensure!(leaf.policy.can_ack(), "AGENT_READ_ONLY");
                resolve(entries, &mut ack.subscription)?;
                ensure!(
                    leaf.policy
                        .progress_rule(&active(entries, &ack.subscription)?.binding_id)
                        != phone_mcp_core::permissions::Rule::Deny,
                    "ACK_NOT_ALLOWED"
                );
                let advanced = self.acknowledge(entries, &identity, ack)?;
                if advanced {
                    let sealed = self.seal_ledger(&ledger)?;
                    permit.run(|| save(&self.disk, &sealed))?;
                }
                Ok(json!({"acknowledged":true,"already_acknowledged":!advanced}))
            }
        }
    }

    // Only the signed Manager receives local names. Limit the list to exact
    // live grants, without querying message bodies or unshared chats.
    fn available_thread(
        &self,
        grant: &str,
        policy: &IdentityPolicy,
    ) -> Result<Option<(String, String, String)>> {
        let (kind, thread) = grant.split_at(2);
        let row: Option<(String, String, String)> = self
            .mem
            .prepare_cached(&format!(
            "SELECT m.package,substr(m.app_label,1,80),substr(coalesce(witness.title,m.title),1,140)
             {SHARED_ROWS} ORDER BY m.id DESC LIMIT 1"
        ))?
            .query_row(params![thread, kind, crate::state::now_epoch_ms()], |r| {
                Ok((r.get(0)?, r.get(1)?, r.get(2)?))
            })
            .optional()?;
        Ok(row
            .filter(|(p, _, _)| policy.message_allows(p) && !safety::is_capture_denied_package(p)))
    }

    fn save_subscriptions(&self, ledger: &mut Ledger, clients: &AllowedClients) -> Result<()> {
        ledger.bindings.retain(|scope, entries| {
            !entries.is_empty() && clients.clients.iter().any(|c| c.scope() == scope)
        });
        save(&self.disk, &self.seal_ledger(ledger)?)
    }

    fn pending_count(&self, id: &str, p: &Progress, now: i64) -> Result<i64> {
        let (kind, thread) = id.split_at(2);
        let mut count=self.mem.prepare_cached(&format!(
            "SELECT COUNT(*) {SHARED_ROWS} AND m.package=?4 AND (max(m.id,coalesce(witness.id,m.id)),m.id)>(?5,?6)"
        ))?;
        Ok(count.query_row(
            params![
                thread,
                kind,
                now,
                p.package,
                p.position.visible,
                p.position.row
            ],
            |r| r.get(0),
        )?)
    }

    fn conversation_status<'a>(
        &self,
        sub: &'a Subscription,
        policy: &IdentityPolicy,
    ) -> Result<Vec<ConversationStatus<'a>>> {
        let now = crate::state::now_epoch_ms();
        let mut threads = Vec::new();
        for (id, p) in &sub.threads {
            if !p.readable(id, policy) {
                continue;
            }
            let pending = self.pending_count(id, p, now)?;
            threads.push(ConversationStatus {
                conversation_id: id,
                pending,
                gap: p.gap,
            });
        }
        Ok(threads)
    }

    fn subscription_status(
        &self,
        entries: &Entries,
        who: &Identity<'_>,
        manager: bool,
    ) -> Result<Value> {
        let mut list = Vec::new();
        for (name, sub) in entries {
            let threads = self.conversation_status(sub, who.policy)?;
            if !manager && threads.is_empty() {
                continue;
            }
            let pending: i64 = threads.iter().map(|t| t.pending).sum();
            let mut item = json!({"binding_id":sub.binding_id,"subscription":name,"paused":sub.paused,"pending":pending,"last_ack_ms":sub.last_ack_ms,"conversations":threads});
            if manager {
                item["confirmed_batches"] = json!(sub.confirmed_batches);
                item["definition_id"] = json!(&sub.definition_id);
                item["revision"] = json!(&sub.revision);
                item["unavailable"] = json!(sub.threads.len() - threads.len());
            }
            list.push(item);
        }
        let mut out = json!({"subscriptions":list});
        if manager {
            let mut available = Vec::new();
            for id in &who.policy.shared_threads {
                if let Some((package, app, title)) = self.available_thread(id, who.policy)? {
                    available.push(
                        json!({"conversation_id":id,"package":package,"app":app,"title":title}),
                    );
                }
            }
            out["available"] = json!(available);
            out["limit"] = json!(MAX_SUBSCRIPTIONS);
            out["can_rename"] = json!(true);
        }
        Ok(out)
    }

    fn pull(&self, entries: &Entries, who: &Identity<'_>, req: Pull) -> Result<Value> {
        ensure!(
            (1..=100).contains(&req.limit.unwrap_or(50)),
            "invalid limit"
        );
        let sub = active(entries, &req.subscription)?;
        if let Some(ids) = req.conversation_ids {
            let total = req.limit.unwrap_or(50) as usize;
            ensure!(
                req.conversation_id.is_none() && (1..=8).contains(&ids.len()) && total >= ids.len(),
                "INVALID_BATCH"
            );
            let mut batches = Vec::with_capacity(ids.len());
            for (i, id) in ids.iter().enumerate() {
                ensure!(!ids[..i].contains(id), "DUPLICATE_CONVERSATION");
                let quota = total / ids.len() + usize::from(i < total % ids.len());
                batches.push(self.pull_one(sub, who, &req.subscription, id, Some(quota as u32))?);
            }
            return Ok(
                json!({"binding_id":sub.binding_id,"subscription":req.subscription,"batches":batches}),
            );
        }
        let id = match req.conversation_id.as_deref() {
            Some(id) => id,
            None => {
                // Resolve on the storage actor under the same policy as the
                // batch. Never pick the first of several visible conversations.
                let threads = self.conversation_status(sub, who.policy)?;
                match threads.as_slice() {
                    [] => bail!("SUBSCRIPTION_UNAVAILABLE"),
                    [only] => only.conversation_id,
                    _ => {
                        return Ok(json!({
                            "status":"choose_conversation","binding_id":sub.binding_id,"subscription":req.subscription,
                            "conversations":threads,
                            "next":"Call pull_shared_messages with this subscription and up to 8 requested pending IDs in conversation_ids. Report any gaps."
                        }));
                    }
                }
            }
        };
        self.pull_one(sub, who, &req.subscription, id, req.limit)
    }

    fn pull_one(
        &self,
        sub: &Subscription,
        who: &Identity<'_>,
        name: &str,
        id: &str,
        limit: Option<u32>,
    ) -> Result<Value> {
        let progress = progress(sub, id, who)?;
        let codec = Cursors::new(&self.master_key, &who.reader)?;
        // Use the same redaction, membership checks and first-visibility order
        // as a watch. No free-form filters can skip unprocessed rows.
        let mut page = self.read_shared(
            &codec,
            who.policy,
            ReadMessages {
                conversation_id: id.to_owned(),
                limit,
                after_cursor: Some(codec.encode(id, progress.position)?),
                ..Default::default()
            },
        )?;
        let receipt = if page["messages"].as_array().is_some_and(|m| !m.is_empty()) {
            let end = codec.decode(id, page["cursor"].as_str().context("missing cursor")?)?;
            ensure!(end > progress.position, "invalid batch");
            Some(codec.encode(&binding(who, name, id, sub, progress)?, end)?)
        } else {
            None
        };
        Ok(
            json!({"binding_id":sub.binding_id,"subscription":name,"conversation_id":id,"messages":page["messages"].take(),
            "has_more":page["has_more"],"receipt":receipt,
            "coverage":{"source":"captured_notifications","chat_history_complete":"unknown","gap":progress.gap}}),
        )
    }

    fn acknowledge(&self, entries: &mut Entries, who: &Identity<'_>, req: Ack) -> Result<bool> {
        let batches = match (req.conversation_id, req.receipt, req.batches) {
            (Some(conversation_id), Some(receipt), None) => vec![BatchReceipt {
                conversation_id,
                receipt,
            }],
            (None, None, Some(items)) if (1..=8).contains(&items.len()) => items,
            _ => bail!("INVALID_BATCH"),
        };
        // entries belongs to a request-local ledger. No partial mutation can
        // reach disk if any item fails the grant, position or receipt check.
        let mut advanced = false;
        for (i, item) in batches.iter().enumerate() {
            ensure!(
                !batches[..i]
                    .iter()
                    .any(|prior| prior.conversation_id == item.conversation_id),
                "DUPLICATE_CONVERSATION"
            );
            advanced |= self.acknowledge_one(entries, who, &req.subscription, item)?;
        }
        Ok(advanced)
    }

    fn acknowledge_one(
        &self,
        entries: &mut Entries,
        who: &Identity<'_>,
        name: &str,
        req: &BatchReceipt,
    ) -> Result<bool> {
        let id = &req.conversation_id;
        let sub = active(entries, name)?;
        let p = progress(sub, id, who)?;
        ensure!(req.receipt.len() == 88, "invalid receipt");
        let digest = sha384_hex(req.receipt.as_bytes());
        if p.last_receipt.as_ref() == Some(&digest) {
            return Ok(false);
        }
        let end = Cursors::new(&self.master_key, &who.reader)?
            .decode(&binding(who, name, id, sub, p)?, &req.receipt)?;
        ensure!(end > p.position, "stale receipt");
        let sub = entries.get_mut(name).context("missing subscription")?;
        let p = sub.threads.get_mut(id).context("missing thread")?;
        p.position = end;
        p.last_receipt = Some(digest);
        sub.confirmed_batches = sub.confirmed_batches.saturating_add(1);
        sub.last_ack_ms = Some(crate::state::now_epoch_ms());
        Ok(true)
    }
}

fn current<'a>(
    entries: &'a mut Entries,
    name: &str,
    revision: &str,
) -> Result<&'a mut Subscription> {
    entries
        .get_mut(name)
        .filter(|s| s.revision == revision)
        .context("SUBSCRIPTION_CHANGED")
}

pub(in crate::storage) fn save(db: &Connection, sealed: &[u8]) -> Result<()> {
    db.execute(
        "INSERT OR REPLACE INTO subscription_state (id,sealed) VALUES (1,?1)",
        [sealed],
    )?;
    Ok(())
}

impl StorageActor {
    // Called before a removal while group evidence is still available in RAM.
    // Commit the gap and the removal in the same disk transaction. A gap only
    // concerns this exact grant, never an unrelated chat or a global ID jump.
    pub(in crate::storage) fn removal_update(&self, ids: &[i64]) -> Result<Option<Vec<u8>>> {
        if ids.is_empty() {
            return Ok(None);
        }
        let mut ledger = self.ledger()?;
        if ledger.bindings.is_empty() {
            return Ok(None);
        }
        self.mem.execute_batch("CREATE TEMP TABLE IF NOT EXISTS removing (id INTEGER PRIMARY KEY); DELETE FROM removing;")?;
        {
            let mut add = self.mem.prepare("INSERT INTO removing VALUES (?1)")?;
            for id in ids {
                add.execute([id])?;
            }
        }
        let mut affected = self.mem.prepare_cached(&format!(
            "SELECT 1 {SHARED_ROWS} AND m.package=?4
             AND (max(m.id,coalesce(witness.id,m.id)),m.id)>(?5,?6)
             AND (m.id IN removing OR (?2='r_' AND witness.id IN removing)) LIMIT 1"
        ))?;
        let mut changed = false;
        for sub in ledger
            .bindings
            .values_mut()
            .flat_map(|entries| entries.values_mut())
        {
            for (grant, progress) in &mut sub.threads {
                let (kind, thread) = grant.split_at(2);
                if !progress.gap
                    && affected.exists(params![
                        thread,
                        kind,
                        i64::MAX,
                        progress.package,
                        progress.position.visible,
                        progress.position.row
                    ])?
                {
                    progress.gap = true;
                    changed = true;
                }
            }
        }
        self.mem.execute("DELETE FROM removing", [])?;
        changed.then(|| self.seal_ledger(&ledger)).transpose()
    }
}
