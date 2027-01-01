//! Work reservations live only on the storage actor. No SQLite guard outlives
//! a turn. Durable progress is published before a reservation is retired.
use super::*;
use phone_mcp_core::permissions::Rule;
use std::{cell::RefCell, sync::Weak, time::Duration};
use tokio::time::Instant;

const TTL: Duration = Duration::from_secs(180);
const MAX_HOLD: Duration = Duration::from_secs(900);

#[derive(Clone, Deserialize, JsonSchema, Default, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Mode {
    #[default]
    Claim,
    Renew,
    Release,
    Status,
}

#[derive(Clone, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct Claim {
    /// Stable binding_id or name from list_message_subscriptions.
    pub subscription: String,
    #[serde(skip)]
    #[schemars(skip)]
    review: Option<Review>,
    /// Omit to claim. Renew, release and status require the original lease.
    #[serde(default)]
    action: Mode,
    #[serde(default, deserialize_with = "explicit_value")]
    #[schemars(with = "String", skip_serializing_if = "Option::is_none")]
    lease: Option<String>,
    #[serde(default, deserialize_with = "explicit_value")]
    #[schemars(with = "String", skip_serializing_if = "Option::is_none")]
    conversation_id: Option<String>,
    #[serde(default, deserialize_with = "explicit_value")]
    #[schemars(
        with = "Vec<String>",
        length(min = 1, max = 8),
        skip_serializing_if = "Option::is_none"
    )]
    conversation_ids: Option<Vec<String>>,
    /// Maximum messages across all selected conversations.
    #[schemars(range(min = 1, max = 100))]
    limit: Option<u32>,
}
// This is strictly internal to the two actor turns surrounding approval.
// The MCP schema and deserializer never accept a client-provided plan.
#[derive(Clone, Serialize, Deserialize, PartialEq)]
struct Review {
    epoch: String,
    member_epoch: String,
    through: i64,
    lanes: BTreeMap<String, Lane>,
}
impl Claim {
    pub(crate) fn needs_review(&self) -> bool {
        self.claiming() && self.review.is_none()
    }
    pub(crate) fn prepare(&mut self, result: Value) -> Result<Option<Value>> {
        ensure!(self.needs_review(), "INVALID_BATCH");
        match result["status"].as_str() {
            Some("busy" | "empty" | "choose_conversation") => Ok(Some(result)),
            Some("review") => {
                self.subscription = result["binding_id"]
                    .as_str()
                    .context("missing membership")?
                    .to_owned();
                self.review = Some(serde_json::from_value(result["review"].clone())?);
                Ok(None)
            }
            _ => bail!("INVALID_BATCH"),
        }
    }

    pub(crate) fn claiming(&self) -> bool {
        self.action == Mode::Claim
    }
}

// The Arc comes from the authenticated transport, not the client's request.
// Keep only a weak reference, so an idle lease never retains a client.
#[derive(Clone)]
pub(crate) struct Consumer {
    transport: Weak<AllowedClientEntry>,
    session: [u8; 48],
}
impl Consumer {
    pub(crate) fn new(transport: Weak<AllowedClientEntry>, session: &[u8]) -> Self {
        Self {
            transport,
            session: phone_mcp_core::pqc::sha384(session),
        }
    }
    fn same(&self, rhs: &Self) -> bool {
        self.transport.ptr_eq(&rhs.transport) && self.session == rhs.session
    }
}

#[derive(Clone, Serialize, Deserialize, PartialEq)]
struct Lane {
    start: Position,
    end: Position,
    count: u32,
}
struct Lease {
    owner: Consumer,
    permit: ActCommit,
    scope: String,
    reader: [u8; 48],
    policy_revision: u64,
    member: String,
    member_epoch: String,
    group: String,
    revision: String,
    deadline: Instant,
    maximum: Instant,
    through: i64,
    lanes: BTreeMap<String, Lane>,
    multi: bool,
    committed: bool,
}
impl Lease {
    fn live(&self) -> bool {
        self.deadline > Instant::now() && self.permit.run(|| Ok(())).is_ok()
    }
    fn matches(&self, who: &Identity<'_>, m: &Member, g: &Subscription) -> bool {
        self.live()
            && self.scope == who.scope
            && self.member == m.binding_id
            && self.group == m.group_id
            && self.revision == g.epoch
            && self.member_epoch == m.epoch
            && self.reader == who.reader
            && self.policy_revision == who.policy.revision()
    }
}

#[derive(Default)]
pub(crate) struct Claims(RefCell<BTreeMap<String, Lease>>);
impl Claims {
    pub(super) fn sweep(&self, ledger: &Ledger, clients: &AllowedClients) {
        self.0.borrow_mut().retain(|_, l| {
            l.live()
                && ledger
                    .groups
                    .get(&l.group)
                    .is_some_and(|g| g.epoch == l.revision && !g.paused)
                && ledger.bindings.get(&l.scope).is_some_and(|e| {
                    e.values()
                        .any(|m| m.binding_id == l.member && m.epoch == l.member_epoch && !m.paused)
                })
                && clients.find_by_sha384(&l.reader).is_some_and(|c| {
                    c.scope() == l.scope && c.policy.revision() == l.policy_revision
                })
        });
    }
    // Only the unlocked Manager may resolve holders to identity names.
    pub(super) fn working_members<'a>(
        &self,
        group: &str,
        clients: &'a AllowedClients,
    ) -> Vec<&'a str> {
        let leases = self.0.borrow();
        clients
            .clients
            .iter()
            .filter(|entry| {
                entry.role == ClientRole::Act
                    && leases.values().any(|l| {
                        !l.committed && l.group == group && l.scope == entry.scope() && l.live()
                    })
            })
            .map(|entry| entry.label.as_str())
            .collect()
    }

    pub(super) fn busy(&self, group: &str, rev: &str, id: &str) -> bool {
        self.0.borrow().values().any(|l| {
            !l.committed
                && l.group == group
                && l.revision == rev
                && l.lanes.contains_key(id)
                && l.live()
        })
    }
}

fn checked_selection(
    id: Option<String>,
    ids: Option<Vec<String>>,
    limit: Option<u32>,
) -> Result<Option<Vec<String>>> {
    let limit = limit.unwrap_or(50);
    ensure!((1..=100).contains(&limit), "INVALID_BATCH");
    let ids = match (id, ids) {
        (Some(id), None) => vec![id],
        (None, Some(ids)) => ids,
        (None, None) => return Ok(None),
        _ => bail!("INVALID_BATCH"),
    };
    ensure!(
        (1..=8).contains(&ids.len())
            && ids.len() <= limit as usize
            && ids.iter().collect::<std::collections::HashSet<_>>().len() == ids.len(),
        "INVALID_BATCH"
    );
    Ok(Some(ids))
}

fn choose(m: &Member, name: &str, threads: Vec<ConversationStatus<'_>>) -> Value {
    json!({"status":"choose_conversation","binding_id":m.binding_id,"subscription":name,
        "conversations":threads,"next":"Select up to eight visible pending conversation_ids for this binding."})
}

impl StorageActor {
    fn plan_lane(
        &self,
        id: &str,
        p: &Progress,
        floor: ReadFloor,
        quota: u32,
        through: i64,
    ) -> Result<Option<Lane>> {
        let (kind, key) = id.split_at(2);
        let mut sql = self.mem.prepare_cached(&format!(
            "SELECT max(m.id,coalesce(witness.id,m.id)),m.id {SHARED_ROWS}
            AND m.package=?4 AND (max(m.id,coalesce(witness.id,m.id)),m.id)>(?5,?6)
            AND max(m.id,coalesce(witness.id,m.id))<=?8 AND m.id>?9 ORDER BY 1,2 LIMIT ?7"
        ))?;
        let mut rows = sql.query(params![
            key,
            kind,
            crate::state::now_epoch_ms(),
            p.package,
            p.position.visible,
            p.position.row,
            quota,
            through,
            p.inserted_after
        ])?;
        let mut end = p.position;
        let mut count = 0;
        while let Some(row) = rows.next()? {
            let pos = Position {
                visible: row.get(0)?,
                row: row.get(1)?,
            };
            // Skipping a hidden prefix would consume it for another member.
            ensure!(floor.permits(pos), "EARLIER_ACCESS_REQUIRED");
            end = pos;
            count += 1;
        }
        Ok((count > 0).then_some(Lane {
            start: p.position,
            end,
            count,
        }))
    }

    pub(super) fn claim_batch(
        &self,
        ledger: &Ledger,
        who: &Identity<'_>,
        owner: Consumer,
        permit: ActCommit,
        req: Claim,
    ) -> Result<Value> {
        let (m, g) = active(ledger, who.scope, &req.subscription)?;
        ensure!(
            who.policy.progress_rule(&m.binding_id) != Rule::Deny,
            "ACK_NOT_ALLOWED"
        );
        let multi = req.conversation_ids.is_some();
        let ids = checked_selection(req.conversation_id, req.conversation_ids, req.limit)?;
        if req.action != Mode::Claim {
            ensure!(ids.is_none() && req.limit.is_none(), "INVALID_BATCH");
            let ticket = req.lease.context("LEASE_REQUIRED")?;
            let mut leases = self.claims.0.borrow_mut();
            let lease = leases
                .get_mut(&ticket)
                .filter(|l| l.matches(who, m, g) && l.owner.same(&owner))
                .context("LEASE_UNAVAILABLE")?;
            // The same policy lock may also have a pending writer. Do not
            // recursively acquire it through the reservation's permit.
            permit.run(|| Ok(()))?;
            if lease.committed {
                return Ok(json!({"status":"committed"}));
            }
            if req.action == Mode::Release {
                leases.remove(&ticket);
                return Ok(json!({"status":"released"}));
            }
            return lease.permit.run(|| {
                let now = Instant::now();
                ensure!(lease.deadline > now, "LEASE_EXPIRED");
                if req.action == Mode::Renew {
                    lease.deadline = (now + TTL).min(lease.maximum);
                }
                let remaining = lease.deadline.saturating_duration_since(now).as_secs();
                Ok(json!({"status":"claimed","lease_seconds":remaining}))
            });
        }
        ensure!(req.lease.is_none(), "INVALID_BATCH");
        let ids = if let Some(ids) = ids {
            ids
        } else {
            let threads = self.conversation_status(g, m, who.policy)?;
            match threads.as_slice() {
                [] => bail!("SUBSCRIPTION_UNAVAILABLE"),
                [one] => vec![one.conversation_id.to_owned()],
                _ => return Ok(choose(m, &req.subscription, threads)),
            }
        };
        let through = req.review.as_ref().map_or(self.next_id - 1, |r| r.through);
        let limit = req.limit.unwrap_or(50);
        let mut lanes = BTreeMap::new();
        let mut busy = false;
        for (i, id) in ids.iter().enumerate() {
            let floor = m.floors.get(id).context("SUBSCRIPTION_UNAVAILABLE")?;
            let p = progress(g, id, who)?;
            busy |= self.claims.busy(&m.group_id, &g.epoch, id);
            let quota = limit / ids.len() as u32 + u32::from((i as u32) < limit % ids.len() as u32);
            if let Some(lane) = self.plan_lane(id, p, *floor, quota, through)? {
                lanes.insert(id.clone(), lane);
            }
        }
        if busy {
            return Ok(json!({"status":"busy","retry_after_ms":3000}));
        }
        if lanes.is_empty() && req.review.is_none() {
            return Ok(json!({"status":"empty"}));
        }
        let plan = Review {
            epoch: g.epoch.clone(),
            member_epoch: m.epoch.clone(),
            through,
            lanes,
        };
        let Some(reviewed) = req.review else {
            return Ok(json!({"status":"review","binding_id":m.binding_id,"review":plan}));
        };
        ensure!(reviewed == plan, "SUBSCRIPTION_CHANGED");
        let now = Instant::now();
        // A fresh nonce is the fence, even after release followed by the same
        // owner immediately reacquiring exactly the same interval.
        let ticket = revision()?;
        let claim = Lease {
            owner,
            permit: permit.clone(),
            scope: who.scope.to_owned(),
            reader: who.reader,
            policy_revision: who.policy.revision(),
            member: m.binding_id.clone(),
            group: m.group_id.clone(),
            member_epoch: m.epoch.clone(),
            revision: g.epoch.clone(),
            deadline: now + TTL,
            maximum: now + MAX_HOLD,
            through,
            lanes: plan.lanes,
            multi,
            committed: false,
        };
        permit.run(|| {
            let mut leases = self.claims.0.borrow_mut();
            const MAX_LEASES: usize = 512;
            if leases.len() >= MAX_LEASES
                && let Some(oldest) = leases
                    .iter()
                    .filter(|(_, l)| l.committed)
                    .min_by_key(|(_, l)| l.deadline)
                    .map(|(k, _)| k.clone())
            {
                leases.remove(&oldest);
            }
            ensure!(
                leases.len() < MAX_LEASES && !leases.contains_key(&ticket),
                "LEASE_LIMIT"
            );
            leases.insert(ticket.clone(), claim);
            Ok(json!({"status":"claimed","binding_id":m.binding_id,"lease":ticket,"lease_seconds":TTL.as_secs(),
                "pull_arguments":{"subscription":m.binding_id,"lease":ticket}}))
        })
    }

    pub(super) fn pull(&self, ledger: &Ledger, who: &Identity<'_>, req: Pull) -> Result<Value> {
        let (m, g) = active(ledger, who.scope, &req.subscription)?;
        let multi = req.conversation_ids.is_some();
        let ids = checked_selection(req.conversation_id, req.conversation_ids, req.limit)?;
        let leases = self.claims.0.borrow();
        let held = if let Some(ticket) = &req.lease {
            ensure!(ids.is_none() && req.limit.is_none(), "INVALID_BATCH");
            Some((
                ticket,
                leases
                    .get(ticket)
                    .filter(|l| l.matches(who, m, g) && !l.committed)
                    .context("LEASE_UNAVAILABLE")?,
            ))
        } else {
            None
        };
        let (ids, multi) = match held {
            Some((_, l)) => (l.lanes.keys().cloned().collect(), l.multi),
            None => {
                if let Some(ids) = ids {
                    (ids, multi)
                } else {
                    let threads = self.conversation_status(g, m, who.policy)?;
                    match threads.as_slice() {
                        [] => bail!("SUBSCRIPTION_UNAVAILABLE"),
                        [one] => (vec![one.conversation_id.to_owned()], false),
                        _ => return Ok(choose(m, &req.subscription, threads)),
                    }
                }
            }
        };
        if held.is_none()
            && ids.iter().any(|id| {
                m.floors.contains_key(id)
                    && g.threads[id].readable(id, who.policy)
                    && self.claims.busy(&m.group_id, &g.epoch, id)
            })
        {
            return Ok(json!({"status":"busy","retry_after_ms":3000}));
        }
        let codec = Cursors::new(&self.master_key, &who.reader)?;
        let mut batches = Vec::new();
        let total = req.limit.unwrap_or(50);
        for (i, id) in ids.iter().enumerate() {
            let floor = *m.floors.get(id).context("SUBSCRIPTION_UNAVAILABLE")?;
            let p = progress(g, id, who)?;
            let quota = total / ids.len() as u32 + u32::from((i as u32) < total % ids.len() as u32);
            let (quota, through) =
                held.map_or((quota, i64::MAX), |(_, l)| (l.lanes[id].count, l.through));
            let mut page = self.read_scoped(
                &codec,
                who.policy,
                ReadMessages {
                    conversation_id: id.clone(),
                    limit: Some(quota),
                    after_cursor: Some(codec.encode(id, p.position)?),
                    ..Default::default()
                },
                ReadFloor::Checkpoint {
                    inserted: floor.inserted().max(p.inserted_after),
                    after: floor.after(),
                },
                through,
            )?;
            let receipt = if let Some((ticket, l)) = held {
                let lane = &l.lanes[id];
                let end = codec.decode(id, page["cursor"].as_str().context("missing cursor")?)?;
                ensure!(
                    lane.start == p.position
                        && lane.end == end
                        && page["messages"]
                            .as_array()
                            .is_some_and(|a| a.len() == lane.count as usize),
                    "LEASE_CHANGED"
                );
                Some(codec.encode(&binding(who, ticket, id, g, p)?, end)?)
            } else {
                None
            };
            batches.push(json!({"binding_id":m.binding_id,"subscription":req.subscription,"conversation_id":id,
                "messages":page["messages"].take(),"has_more":page["has_more"],"receipt":receipt,
                "coverage":{"source":"captured_notifications","chat_history_complete":"unknown","gap":p.gap}}));
        }
        if let Some((_, l)) = held {
            ensure!(l.live(), "LEASE_UNAVAILABLE");
        }
        let mut result = if multi {
            json!({"binding_id":m.binding_id,"subscription":req.subscription,"batches":batches})
        } else {
            batches.pop().context("INVALID_BATCH")?
        };
        // Only a leased pull can prepare a confirmation. Use the canonical
        // member and the exact actor-issued receipts, never message content.
        if let Some((ticket, _)) = held {
            let pair = |row: &Value| json!({"conversation_id":row["conversation_id"],"receipt":row["receipt"]});
            let mut args = if multi {
                let rows = result["batches"].as_array().context("INVALID_BATCH")?;
                json!({"batches":rows.iter().map(pair).collect::<Vec<_>>()})
            } else {
                pair(&result)
            };
            args["subscription"] = json!(m.binding_id);
            args["lease"] = json!(ticket);
            result["ack_arguments"] = args;
        }
        Ok(result)
    }

    pub(super) fn commit_batch(
        &self,
        ledger: &mut Ledger,
        who: &Identity<'_>,
        owner: Consumer,
        permit: ActCommit,
        req: Ack,
    ) -> Result<Value> {
        let (m, g) = active(ledger, who.scope, &req.subscription)?;
        ensure!(
            who.policy.progress_rule(&m.binding_id) != Rule::Deny,
            "ACK_NOT_ALLOWED"
        );
        let batches = match (req.conversation_id, req.receipt, req.batches) {
            (Some(conversation_id), Some(receipt), None) => vec![BatchReceipt {
                conversation_id,
                receipt,
            }],
            (None, None, Some(v)) if (1..=8).contains(&v.len()) => v,
            _ => bail!("INVALID_BATCH"),
        };
        let ids = batches
            .iter()
            .map(|b| &b.conversation_id)
            .collect::<std::collections::BTreeSet<_>>();
        ensure!(ids.len() == batches.len(), "DUPLICATE_CONVERSATION");
        let mut leases = self.claims.0.borrow_mut();
        let lease = leases
            .get_mut(&req.lease)
            .filter(|l| l.matches(who, m, g) && l.owner.same(&owner) && l.lanes.keys().eq(ids))
            .context("LEASE_UNAVAILABLE")?;
        let codec = Cursors::new(&self.master_key, &who.reader)?;
        let mut changes = Vec::new();
        for b in &batches {
            let id = &b.conversation_id;
            let p = progress(g, id, who)?;
            ensure!(b.receipt.len() == 88, "INVALID_RECEIPT");
            let digest = sha384_hex(b.receipt.as_bytes());
            if lease.committed {
                ensure!(p.last_receipt.as_ref() == Some(&digest), "STALE_RECEIPT");
                continue;
            }
            let lane = &lease.lanes[id];
            let end = codec.decode(&binding(who, &req.lease, id, g, p)?, &b.receipt)?;
            ensure!(
                p.position == lane.start && end == lane.end && end > p.position,
                "STALE_RECEIPT"
            );
            changes.push((id, end, digest));
        }
        if !lease.committed {
            let group = ledger
                .groups
                .get_mut(&lease.group)
                .context("SUBSCRIPTION_UNAVAILABLE")?;
            for (id, end, digest) in changes {
                let p = group
                    .threads
                    .get_mut(id)
                    .context("SUBSCRIPTION_UNAVAILABLE")?;
                p.position = end;
                p.last_receipt = Some(digest);
            }
            group.last_ack_ms = Some(crate::state::now_epoch_ms());
            group.confirmed_batches = group.confirmed_batches.saturating_add(1);
            let sealed = self.seal_ledger(ledger)?;
            permit.run(|| Ok(()))?;
            // The original approval binds this batch, deadline and transport.
            lease.permit.run(|| {
                ensure!(lease.deadline > Instant::now(), "LEASE_EXPIRED");
                save(&self.disk, &sealed)
            })?;
            lease.committed = true;
            return Ok(json!({"acknowledged":true,"already_acknowledged":false}));
        }
        Ok(json!({"acknowledged":true,"already_acknowledged":true}))
    }
}
