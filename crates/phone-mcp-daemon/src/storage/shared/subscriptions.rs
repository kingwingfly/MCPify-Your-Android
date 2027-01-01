//! One durable checkpoint per subscription and exact grant, owned by the
//! SQLite actor. Pulls are observations. Only a signed Act request can advance
//! progress, and only the phone owner can create, rename, reset or remove a binding.
mod catalog;
mod policy;
pub(crate) use policy::discard_legacy_grants;
mod claims;
use super::{
    Cursors, DbCmd, EventStore, Position, ReadFloor, ReadMessages, SHARED_ROWS, StorageActor,
};
use crate::state::ActCommit;
use anyhow::{Context, Result, bail, ensure};
use catalog::Ledger;
pub(crate) use claims::{Claim, Claims, Consumer};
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

const CONTEXT: &[u8] = b"phone-mcp:v1:consumer-state";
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
    CreateGroup {
        definition_id: String,
        revision: String,
        title: String,
        start: Start,
    },
    CopyGroup {
        definition_id: String,
        revision: String,
        group_id: String,
        group_revision: String,
        title: String,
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
        membership: BindOptions,
        definition_id: String,
        revision: String,
        name: String,
        start: Start,
    },
    ManageGroup {
        group_id: String,
        revision: String,
        action: GroupAction,
    },
    List,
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

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct BindOptions {
    group_id: Option<String>,
    group_revision: Option<String>,
    policy_revision: String,
    threads: Vec<String>,
    rule: phone_mcp_core::permissions::Rule,
}

#[derive(Deserialize)]
#[serde(rename_all = "snake_case")]
enum GroupAction {
    Pause,
    Resume,
    Delete,
    Skip,
}

#[derive(Deserialize, Clone, Copy)]
#[serde(rename_all = "snake_case")]
enum Start {
    Now,
    History,
    Checkpoint,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct Pull {
    /// For a work batch, copy the opaque lease from claim_shared_messages. Do not change the selection.
    #[serde(default, deserialize_with = "explicit_value")]
    #[schemars(with = "String", skip_serializing_if = "Option::is_none")]
    pub lease: Option<String>,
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
pub(super) fn explicit_value<'de, D: serde::Deserializer<'de>, T: Deserialize<'de>>(
    value: D,
) -> Result<Option<T>, D::Error> {
    T::deserialize(value).map(Some)
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct Ack {
    /// Opaque lease returned by claim_shared_messages on this Act session.
    pub lease: String,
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
    History(Option<ReadMessages>),
    Claim(Box<(Consumer, ActCommit, Claim)>),
    ResolveAck(String),
    Ack(Box<(Consumer, ActCommit, Ack)>),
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
                | Change::ManageGroup { .. }
                | Change::BindingCounts
                | Change::ChatAccess { .. }
                | Change::RemoveSource { .. }
                | Change::Define { .. }
                | Change::CreateGroup { .. }
                | Change::CopyGroup { .. }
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
    pub(crate) fn history(
        paths: &ModePaths,
        pin: [u8; 48],
        policy: IdentityPolicy,
        read: Option<ReadMessages>,
    ) -> Self {
        Self {
            action: Action::History(read),
            ..Self::reader(paths, pin, policy, None)
        }
    }
    pub(crate) fn claim(
        paths: &ModePaths,
        client: &AllowedClientEntry,
        owner: Consumer,
        permit: ActCommit,
        claim: Claim,
    ) -> Result<Self> {
        Ok(Self {
            action: Action::Claim(Box::new((owner, permit, claim))),
            ..Self::resolve_ack(paths, client, String::new())?
        })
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
        owner: Consumer,
        permit: ActCommit,
        ack: Ack,
    ) -> Result<Self> {
        ensure!(client.role == ClientRole::Act, "AGENT_REQUIRED");
        Ok(Self {
            paths: paths.clone(),
            pin: Some(parse_sha384_hex(&client.sha384)?),
            expected: Some(client.policy.clone()),
            action: Action::Ack(Box::new((owner, permit, ack))),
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
    #[serde(default)]
    inserted_after: i64,
    gap: bool,
    last_receipt: Option<String>,
}

#[derive(Serialize, Deserialize, Clone)]
struct Member {
    epoch: String,
    binding_id: String,
    group_id: String,
    paused: bool,
    // Per-member access never follows a reset or another member's grant.
    floors: BTreeMap<String, ReadFloor>,
}

#[derive(Serialize, Deserialize)]
struct Subscription {
    // The revision protects owner forms. Only an edit to shared work
    // changes this epoch; other members can rename or leave independently.
    epoch: String,
    title: String,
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
    busy: bool,
}

type Entries = BTreeMap<String, Member>;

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

fn active<'a>(
    ledger: &'a Ledger,
    scope: &str,
    name: &str,
) -> Result<(&'a Member, &'a Subscription)> {
    ledger
        .bindings
        .get(scope)
        .and_then(|e| e.get(name))
        .filter(|m| !m.paused)
        .and_then(|m| {
            ledger
                .groups
                .get(&m.group_id)
                .filter(|g| !g.paused)
                .map(|g| (m, g))
        })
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
    lease: &str,
    thread: &str,
    sub: &Subscription,
    progress: &Progress,
) -> Result<String> {
    Ok(serde_json::to_string(&(
        "consumer-v1",
        id.scope,
        id.policy,
        lease,
        thread,
        &sub.epoch,
        progress.position,
        progress.gap,
    ))?)
}

impl StorageActor {
    fn ledger(&self) -> Result<Ledger> {
        let bytes: Option<Vec<u8>> = self
            .disk
            .query_row("SELECT sealed FROM consumer_state WHERE id=1", [], |row| {
                row.get(0)
            })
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
        let reader = matches!(
            req.action,
            Action::Status | Action::Pull(_) | Action::History(_)
        );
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
        // Revocation is published by the authority independently of SQLite.
        // Remove absent enrollments from the live view even before the next edit.
        ledger.prune_members(&clients);
        self.claims.sweep(&ledger, &clients);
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
                clients = self.publish_membership(&mut ledger, paths, &clients, None)?;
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
        let entries = ledger.bindings.get(scope);
        let resolve_name =
            |s: &mut String| resolve(entries.context("SUBSCRIPTION_UNAVAILABLE")?, s);
        match req.action {
            Action::Catalog(_) | Action::Policy(_) => unreachable!(),
            Action::Status => self.subscription_status(&ledger, &identity, None),
            Action::History(read) => self.member_history(&ledger, &identity, read),
            Action::Pull(mut p) => {
                resolve_name(&mut p.subscription)?;
                self.pull(&ledger, &identity, p)
            }
            Action::Manage(change) => {
                if !matches!(change, Change::List) {
                    let grant = self.change_binding(&mut ledger, &identity, change)?;
                    let updated = self.publish_membership(
                        &mut ledger,
                        paths,
                        &clients,
                        grant.map(|(id, options)| (leaf.scope(), id, options)),
                    )?;
                    let latest = updated
                        .find_by_sha384(&req.pin.context("AGENT_REQUIRED")?)
                        .context("AGENT_INACTIVE")?;
                    drop(lock);
                    return self.subscription_status(
                        &ledger,
                        &Identity {
                            policy: &latest.policy,
                            ..identity
                        },
                        Some(&updated),
                    );
                }
                drop(lock);
                self.subscription_status(&ledger, &identity, Some(&clients))
            }
            Action::ResolveAck(mut selector) => {
                resolve_name(&mut selector)?;
                let (m, g) = active(&ledger, scope, &selector)?;
                ensure!(
                    leaf.policy.progress_rule(&m.binding_id)
                        != phone_mcp_core::permissions::Rule::Deny,
                    "ACK_NOT_ALLOWED"
                );
                Ok(json!({"binding_id":m.binding_id,"revision":g.revision}))
            }
            Action::Claim(args) => {
                let (owner, permit, mut p) = *args;
                resolve_name(&mut p.subscription)?;
                self.claim_batch(&ledger, &identity, owner, permit, p)
            }
            Action::Ack(args) => {
                let (owner, permit, mut ack) = *args;
                resolve_name(&mut ack.subscription)?;
                self.commit_batch(&mut ledger, &identity, owner, permit, ack)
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

    fn pending_count(&self, id: &str, p: &Progress, now: i64) -> Result<i64> {
        self.pending_since(id, p, now, ReadFloor::Inserted(0))
    }
    fn pending_since(&self, id: &str, p: &Progress, now: i64, floor: ReadFloor) -> Result<i64> {
        let start = p.position.max(floor.after());
        let (kind, thread) = id.split_at(2);
        let mut count=self.mem.prepare_cached(&format!(
            "SELECT COUNT(*) {SHARED_ROWS} AND m.package=?4 AND (max(m.id,coalesce(witness.id,m.id)),m.id)>(?5,?6) AND m.id>?7"
        ))?;
        Ok(count.query_row(
            params![
                thread,
                kind,
                now,
                p.package,
                start.visible,
                start.row,
                floor.inserted().max(p.inserted_after)
            ],
            |r| r.get(0),
        )?)
    }

    fn conversation_status<'a>(
        &self,
        sub: &'a Subscription,
        member: &Member,
        policy: &IdentityPolicy,
    ) -> Result<Vec<ConversationStatus<'a>>> {
        let now = crate::state::now_epoch_ms();
        let mut threads = Vec::new();
        for (id, p) in &sub.threads {
            let Some(floor) = member.floors.get(id) else {
                continue;
            };
            if !p.readable(id, policy) {
                continue;
            }
            let pending = self.pending_since(id, p, now, *floor)?;
            threads.push(ConversationStatus {
                conversation_id: id,
                pending,
                gap: p.gap,
                busy: pending > 0 && self.claims.busy(&member.group_id, &sub.epoch, id),
            });
        }
        Ok(threads)
    }

    fn subscription_status(
        &self,
        ledger: &Ledger,
        who: &Identity<'_>,
        manager: Option<&AllowedClients>,
    ) -> Result<Value> {
        let mut list = Vec::new();
        for (name, m) in ledger.bindings.get(who.scope).into_iter().flatten() {
            let sub = &ledger.groups[&m.group_id];
            let threads = self.conversation_status(sub, m, who.policy)?;
            if manager.is_none() && threads.is_empty() {
                continue;
            }
            let pending: i64 = threads.iter().map(|t| t.pending).sum();
            let report_all = manager.is_some()
                || threads.len() == sub.threads.len()
                    && m.floors
                        .values()
                        .all(|f| f.inserted() == 0 && f.after() == Position::default());
            let last_ack_ms = sub.last_ack_ms.filter(|_| report_all);
            let mut item = json!({"binding_id":m.binding_id,"subscription":name,"paused":sub.paused||m.paused,"pending":pending,
                "can_claim":who.policy.progress_rule(&m.binding_id)!=phone_mcp_core::permissions::Rule::Deny,
                "last_ack_ms":last_ack_ms,"conversations":threads});
            if manager.is_some() {
                item["group_id"] = json!(m.group_id);
                item["group_paused"] = json!(sub.paused);
                item["member_paused"] = json!(m.paused);
                item["members"] = json!(
                    ledger
                        .bindings
                        .values()
                        .flatten()
                        .filter(|(_, item)| item.group_id == m.group_id)
                        .count()
                );
                item["confirmed_batches"] = json!(sub.confirmed_batches);
                item["definition_id"] = json!(&sub.definition_id);
                item["revision"] = json!(&sub.revision);
                item["unavailable"] = json!(sub.threads.len() - threads.len());
            }
            list.push(item);
        }
        let mut out = json!({"subscriptions":list});
        if let Some(clients) = manager {
            let mut available = Vec::new();
            for id in &who.policy.shared_threads {
                if let Some((package, app, title)) = self.available_thread(id, who.policy)? {
                    available.push(
                        json!({"conversation_id":id,"package":package,"app":app,"title":title}),
                    );
                }
            }
            out["definitions"] = json!(ledger.summaries());
            out["groups"] = json!(self.owner_groups(ledger, clients)?);
            out["policy_revision"] = json!(who.policy.revision().to_string());
            out["available"] = json!(available);
            out["limit"] = json!(MAX_SUBSCRIPTIONS);
            out["can_rename"] = json!(true);
        }
        Ok(out)
    }

    fn member_history(
        &self,
        ledger: &Ledger,
        who: &Identity<'_>,
        read: Option<ReadMessages>,
    ) -> Result<Value> {
        let codec = Cursors::new(&self.master_key, &who.reader)?;
        let mut conversations = Vec::new();
        let mut selected = None;
        for (_, m) in ledger.bindings.get(who.scope).into_iter().flatten() {
            let group = &ledger.groups[&m.group_id];
            if m.paused || group.paused {
                continue;
            }
            if let Some(req) = &read {
                if req.binding_id.as_ref().is_some_and(|b| b != &m.binding_id) {
                    continue;
                }
                if let Some(floor) = m.floors.get(&req.conversation_id) {
                    ensure!(
                        selected.replace((m.binding_id.clone(), *floor)).is_none(),
                        "BINDING_REQUIRED"
                    );
                }
            } else {
                let mut policy = who.policy.clone();
                policy.shared_threads.retain(|k| m.floors.contains_key(k));
                let mut result =
                    self.list_scoped(&codec, &policy, &m.floors, Some(&m.binding_id))?;
                conversations.append(
                    result["conversations"]
                        .as_array_mut()
                        .context("invalid projection")?,
                );
            }
        }
        if let Some(mut req) = read {
            let (id, floor) = selected.context("SUBSCRIPTION_UNAVAILABLE")?;
            req.binding_id = Some(id);
            return self.read_scoped(&codec, who.policy, req, floor, i64::MAX);
        }
        Ok(json!({"conversations":conversations}))
    }
}

pub(in crate::storage) fn save(db: &Connection, sealed: &[u8]) -> Result<()> {
    db.execute(
        "INSERT OR REPLACE INTO consumer_state (id,sealed) VALUES (1,?1)",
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
        if ledger.groups.is_empty() {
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
             AND m.id>?7 AND (m.id IN removing OR (?2='r_' AND witness.id IN removing)) LIMIT 1"
        ))?;
        let mut changed = false;
        for sub in ledger.groups.values_mut() {
            let mut invalidate = false;
            for (grant, progress) in &mut sub.threads {
                let (kind, thread) = grant.split_at(2);
                if affected.exists(params![
                    thread,
                    kind,
                    i64::MAX,
                    progress.package,
                    progress.position.visible,
                    progress.position.row,
                    progress.inserted_after
                ])? {
                    progress.gap = true;
                    invalidate = true;
                    changed = true;
                }
            }
            if invalidate {
                sub.invalidate()?;
            }
        }
        self.mem.execute("DELETE FROM removing", [])?;
        changed.then(|| self.seal_ledger(&ledger)).transpose()
    }
}
