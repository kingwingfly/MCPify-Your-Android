//! One durable checkpoint per subscription and exact grant, owned by the
//! SQLite actor. Pulls are observations. Only a signed Act request can advance
//! progress, and only the phone owner can create, reset or remove a subscription.
use super::{Cursors, DbCmd, EventStore, Position, ReadMessages, SHARED_ROWS, StorageActor};
use crate::state::ActCommit;
use anyhow::{Context, Result, bail, ensure};
use phone_mcp_core::{
    config::{AgentPolicy, AllowedClientEntry, AllowedClients, ModePaths},
    pqc::{
        aes256_gcm_open, aes256_gcm_seal, hex_encode, hkdf_sha384_aes256_key, parse_sha384_hex,
        random_bytes, sha384_hex,
    },
    safety,
    types::ClientRole,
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
    sha384: String,
    #[serde(flatten)]
    action: Change,
}

#[derive(Deserialize)]
#[serde(tag = "op", rename_all = "snake_case", deny_unknown_fields)]
enum Change {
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
    /// Exact owner-created subscription name. Use list_message_subscriptions if unknown.
    pub subscription: String,
    /// Omit for a named subscription. If prompted, copy a returned conversation_id exactly.
    #[serde(default, deserialize_with = "explicit_conversation")]
    #[schemars(with = "String", skip_serializing_if = "Option::is_none")]
    pub conversation_id: Option<String>,
    /// Oldest pending messages first. Defaults to 50.
    #[schemars(range(min = 1, max = 100))]
    pub limit: Option<u32>,
}

// Only omission requests selection by name. A supplied null must not change
// an explicitly targeted read into an implicit read.
fn explicit_conversation<'de, D: serde::Deserializer<'de>>(
    value: D,
) -> Result<Option<String>, D::Error> {
    String::deserialize(value).map(Some)
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct Ack {
    pub subscription: String,
    pub conversation_id: String,
    /// Opaque receipt from a completed pull_shared_messages batch. Never use a history cursor.
    pub receipt: String,
}

enum Action {
    Manage(Change),
    Status,
    Pull(Pull),
    Ack(ActCommit, Ack),
}

pub(crate) struct Request {
    paths: ModePaths,
    pin: [u8; 48],
    expected: Option<AgentPolicy>,
    action: Action,
}

impl Request {
    pub(crate) fn manager(paths: &ModePaths, m: Management) -> Result<Self> {
        Ok(Self {
            paths: paths.clone(),
            pin: parse_sha384_hex(&m.sha384)?,
            expected: None,
            action: Action::Manage(m.action),
        })
    }
    pub(crate) fn reader(
        paths: &ModePaths,
        pin: [u8; 48],
        policy: AgentPolicy,
        pull: Option<Pull>,
    ) -> Self {
        Self {
            paths: paths.clone(),
            pin,
            expected: Some(policy),
            action: pull.map_or(Action::Status, Action::Pull),
        }
    }
    pub(crate) fn ack(
        paths: &ModePaths,
        client: &AllowedClientEntry,
        permit: ActCommit,
        ack: Ack,
    ) -> Result<Self> {
        ensure!(
            client.role == ClientRole::Act && client.scope().is_some(),
            "AGENT_REQUIRED"
        );
        Ok(Self {
            paths: paths.clone(),
            pin: parse_sha384_hex(&client.sha384)?,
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
    revision: String,
    paused: bool,
    last_ack_ms: Option<i64>,
    threads: BTreeMap<String, Progress>,
}

#[derive(Serialize)]
struct ConversationStatus<'a> {
    conversation_id: &'a str,
    pending: i64,
    gap: bool,
}

type Entries = BTreeMap<String, Subscription>;
type Ledger = BTreeMap<String, Entries>;

struct Identity<'a> {
    scope: &'a str,
    policy: &'a AgentPolicy,
    reader: [u8; 48],
}

impl Identity<'_> {
    fn permits(&self, grant: &str, progress: &Progress) -> bool {
        self.policy.shared_threads.iter().any(|id| id == grant)
            && self.policy.allows(&progress.package)
            && !safety::is_capture_denied_package(&progress.package)
    }
}

fn revision() -> Result<String> {
    Ok(hex_encode(random_bytes::<16>()?.as_ref()))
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
        .filter(|p| who.permits(id, p))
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
            return Ok(Ledger::new());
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
        Ok(serde_json::from_slice(&plain)?)
    }

    fn seal_ledger(&self, ledger: &Ledger) -> Result<Vec<u8>> {
        let salt = random_bytes::<32>()?;
        let nonce = random_bytes::<12>()?;
        let key = hkdf_sha384_aes256_key(self.master_key.as_ref(), salt.as_ref(), CONTEXT)?;
        let plain = Zeroizing::new(serde_json::to_vec(ledger)?);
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
        let lock = File::open(&paths.pki_dir)?;
        if !reader {
            lock.try_lock().context("PKI_BUSY")?;
        }
        let clients =
            AllowedClients::load(&paths.allowed_clients_path).context("AGENT_UNAVAILABLE")?;
        let leaf = clients.find_by_sha384(&req.pin).context("AGENT_INACTIVE")?;
        ensure!(
            leaf.role
                == if reader {
                    ClientRole::Readonly
                } else {
                    ClientRole::Act
                },
            "AGENT_UNAVAILABLE"
        );
        let scope = leaf.scope().context("AGENT_UNAVAILABLE")?;
        if let Some(policy) = &req.expected {
            ensure!(
                !policy.shared_threads.is_empty() && *policy == leaf.policy,
                "AGENT_AUTHORIZATION_CHANGED"
            );
        }
        let pair = clients
            .clients
            .iter()
            .find(|c| c.scope() == Some(scope) && c.role == ClientRole::Readonly && c.is_current())
            .context("AGENT_INACTIVE")?;
        let identity = Identity {
            scope,
            policy: &leaf.policy,
            reader: parse_sha384_hex(&pair.sha384)?,
        };
        let mut ledger = self.ledger()?;
        let entries = ledger.entry(scope.to_owned()).or_default();
        match req.action {
            Action::Status => self.subscription_status(entries, &identity, false),
            Action::Pull(p) => self.pull(entries, &identity, p),
            Action::Manage(change) => {
                if !matches!(change, Change::List) {
                    self.change_subscription(entries, &identity, change)?;
                    ledger.retain(|scope, entries| {
                        !entries.is_empty()
                            && clients.clients.iter().any(|c| c.scope() == Some(scope))
                    });
                    save(&self.disk, &self.seal_ledger(&ledger)?)?;
                }
                drop(lock);
                self.subscription_status(
                    ledger.get(scope).unwrap_or(&Entries::new()),
                    &identity,
                    true,
                )
            }
            Action::Ack(permit, ack) => {
                ensure!(
                    leaf.policy.approval != phone_mcp_core::config::AgentApproval::ReadOnly,
                    "AGENT_READ_ONLY"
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
        policy: &AgentPolicy,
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
        Ok(row.filter(|(p, _, _)| policy.allows(p) && !safety::is_capture_denied_package(p)))
    }

    fn change_subscription(
        &self,
        entries: &mut Entries,
        who: &Identity<'_>,
        change: Change,
    ) -> Result<()> {
        let (name, start, grants, paused) = match change {
            Change::Create {
                name,
                start,
                threads,
            } => {
                ensure!(
                    entries.len() < MAX_SUBSCRIPTIONS && !entries.contains_key(&name),
                    "SUBSCRIPTION_EXISTS_OR_LIMIT"
                );
                ensure!(
                    name.parse::<phone_mcp_core::types::SubscriptionName>()
                        .is_ok(),
                    "INVALID_SUBSCRIPTION_NAME"
                );
                (name, start, threads, false)
            }
            Change::Reset {
                name,
                revision,
                start,
                threads,
            } => {
                let old = current(entries, &name, &revision)?;
                (name, start, threads, old.paused)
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
                sub.revision = revision()?;
                for thread in sub.threads.values_mut() {
                    thread.last_receipt = None;
                }
                return Ok(());
            }
            Change::Delete { name, revision } => {
                current(entries, &name, &revision)?;
                entries.remove(&name);
                return Ok(());
            }
            Change::List => bail!("invalid change"),
        };
        ensure!(
            !grants.is_empty() && grants.len() <= 64,
            "SELECT_SHARED_CHATS"
        );
        let position = match start {
            Start::History => Position::default(),
            Start::Now => Position::tail(self.next_id - 1),
        };
        let mut threads = BTreeMap::new();
        for grant in grants {
            ensure!(
                who.policy.shared_threads.contains(&grant) && !threads.contains_key(&grant),
                "SHARING_CHANGED"
            );
            let (package, _, _) = self
                .available_thread(&grant, who.policy)?
                .context("SHARING_CHANGED")?;
            threads.insert(
                grant,
                Progress {
                    package,
                    position,
                    gap: false,
                    last_receipt: None,
                },
            );
        }
        entries.insert(
            name,
            Subscription {
                revision: revision()?,
                paused,
                last_ack_ms: None,
                threads,
            },
        );
        Ok(())
    }

    fn conversation_status<'a>(
        &self,
        sub: &'a Subscription,
        who: &Identity<'_>,
    ) -> Result<Vec<ConversationStatus<'a>>> {
        let mut count=self.mem.prepare_cached(&format!(
            "SELECT COUNT(*) {SHARED_ROWS} AND m.package=?4 AND (max(m.id,coalesce(witness.id,m.id)),m.id)>(?5,?6)"
        ))?;
        let now = crate::state::now_epoch_ms();
        let mut threads = Vec::new();
        for (id, p) in &sub.threads {
            if !who.permits(id, p) {
                continue;
            }
            let (kind, thread) = id.split_at(2);
            let pending = count.query_row(
                params![
                    thread,
                    kind,
                    now,
                    p.package,
                    p.position.visible,
                    p.position.row
                ],
                |r| r.get(0),
            )?;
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
            let threads = self.conversation_status(sub, who)?;
            if !manager && threads.is_empty() {
                continue;
            }
            let pending: i64 = threads.iter().map(|t| t.pending).sum();
            let mut item = json!({"subscription":name,"paused":sub.paused,"pending":pending,"last_ack_ms":sub.last_ack_ms,"conversations":threads});
            if manager {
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
        }
        Ok(out)
    }

    fn pull(&self, entries: &Entries, who: &Identity<'_>, req: Pull) -> Result<Value> {
        ensure!(
            (1..=100).contains(&req.limit.unwrap_or(50)),
            "invalid limit"
        );
        let sub = active(entries, &req.subscription)?;
        let id = match req.conversation_id.as_deref() {
            Some(id) => id,
            None => {
                // Resolve on the storage actor under the same policy as the
                // batch. Never pick the first of several visible conversations.
                let threads = self.conversation_status(sub, who)?;
                match threads.as_slice() {
                    [] => bail!("SUBSCRIPTION_UNAVAILABLE"),
                    [only] => only.conversation_id,
                    _ => {
                        return Ok(json!({
                            "status":"choose_conversation","subscription":req.subscription,
                            "conversations":threads,
                            "next":"Call pull_shared_messages with this subscription and each requested pending conversation_id. Report any gaps."
                        }));
                    }
                }
            }
        };
        let progress = progress(sub, id, who)?;
        let codec = Cursors::new(&self.master_key, &who.reader)?;
        // Use the same redaction, membership checks and first-visibility order
        // as a watch. No free-form filters can skip unprocessed rows.
        let mut page = self.read_shared(
            &codec,
            who.policy,
            ReadMessages {
                conversation_id: id.to_owned(),
                limit: req.limit,
                after_cursor: Some(codec.encode(id, progress.position)?),
                ..Default::default()
            },
        )?;
        let receipt = if page["messages"].as_array().is_some_and(|m| !m.is_empty()) {
            let end = codec.decode(id, page["cursor"].as_str().context("missing cursor")?)?;
            ensure!(end > progress.position, "invalid batch");
            Some(codec.encode(&binding(who, &req.subscription, id, sub, progress)?, end)?)
        } else {
            None
        };
        Ok(
            json!({"subscription":req.subscription,"conversation_id":id,"messages":page["messages"].take(),
            "has_more":page["has_more"],"receipt":receipt,
            "coverage":{"source":"captured_notifications","chat_history_complete":"unknown","gap":progress.gap}}),
        )
    }

    fn acknowledge(&self, entries: &mut Entries, who: &Identity<'_>, req: Ack) -> Result<bool> {
        let id = &req.conversation_id;
        let sub = active(entries, &req.subscription)?;
        let p = progress(sub, id, who)?;
        ensure!(req.receipt.len() == 88, "invalid receipt");
        let digest = sha384_hex(req.receipt.as_bytes());
        if p.last_receipt.as_ref() == Some(&digest) {
            return Ok(false);
        }
        let end = Cursors::new(&self.master_key, &who.reader)?
            .decode(&binding(who, &req.subscription, id, sub, p)?, &req.receipt)?;
        ensure!(end > p.position, "stale receipt");
        let sub = entries
            .get_mut(&req.subscription)
            .context("missing subscription")?;
        let p = sub.threads.get_mut(id).context("missing thread")?;
        p.position = end;
        p.last_receipt = Some(digest);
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
        if ledger.is_empty() {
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
        for sub in ledger.values_mut().flat_map(|entries| entries.values_mut()) {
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
