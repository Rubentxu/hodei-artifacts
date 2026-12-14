//! The intents: what a reaction WANTS to do, said before doing it.
//!
//! The seam is the one the trust work needs: **planning is reading and
//! saying; executing is touching**. A plan that already touches is not a
//! plan, and an execution without a plan cannot be reconciled. So the
//! reaction is split in two phases:
//!
//! - the behaviour **plans**: it reads through its authorized ports and
//!   it returns intents, and it does not touch a single sink;
//! - the runtime **records the plan first** and only then hands the
//!   intents to the executor, which is the one that touches.
//!
//! A crash between recording and touching leaves an intent that is said
//! and not done: exactly what the recovery needs to reconcile. This is
//! the seam that the durable execution store builds on.
//!
//! The legacy `Behavior` (whose `act` reads and touches in one go) keeps
//! working and keeps being traced by `ReactiveRuntime::dispatch`: it is
//! the **transitional** path while the reactions migrate, and both paths
//! leave their record, so neither is silent.

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

use crate::behavior::{BehaviorError, Effect, GuardOutcome};
use crate::events::{Event, Subscription};

/// The authorized read scope: what a behaviour may look at while it
/// plans, and nothing else.
///
/// The runtime hands it over; a behaviour that invents its own context is
/// deciding without an authority.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReadScope {
    /// The tenant the plan serves. It is the adapter's own, and it is
    /// NOT the tenant a caller claims: a claim is not an
    /// identity.
    pub tenant: String,
    /// The event the plan is for, and its causation chain.
    pub origin: EventOrigin,
    /// The moment of the observation.
    pub at: DateTime<Utc>,
}

/// Where something comes from: the event that set it off and its
/// causation chain.
///
/// The event and the chain always travel TOGETHER --one without the
/// other does not say where it came from--, so they are said together.
/// A work that receives the event and the chain as two loose arguments
/// can be handed the chain of one event and the id of another without
/// anybody noticing.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EventOrigin {
    /// The event that set it off.
    pub event_id: String,
    /// The causation chain of the event, oldest first.
    pub causation: Vec<String>,
}

impl EventOrigin {
    /// The origin of an event.
    pub fn new(event_id: impl Into<String>, causation: Vec<String>) -> Self {
        Self {
            event_id: event_id.into(),
            causation,
        }
    }
}

/// Where an intent comes from.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct IntentOrigin {
    /// The behaviour that planned it.
    pub behavior: String,
    /// The event it comes from.
    pub event: EventOrigin,
}

impl IntentOrigin {
    /// The origin of an intent, said the way the reactions say it: the
    /// behaviour that planned it, the event it comes from and that
    /// event's causation chain.
    pub fn of(behavior: &str, event: &Event, causation: &[String]) -> Self {
        Self {
            behavior: behavior.to_string(),
            event: EventOrigin::new(event.id.clone(), causation.to_vec()),
        }
    }
}

/// An intent: ONE external effect, said before it is done.
///
/// Everything it carries is what makes it **reconcilable**: a stable
/// identity that a restart can rebuild, the key that makes it once-only,
/// the tenant it serves, where it came from, what it was computed from,
/// and the kind of effect it is. The payload is data. **It does not
/// carry secrets**: an intent is persisted and read, and a secret that is
/// persisted is a secret that leaks.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Intent {
    /// The stable identity: deterministic, so a restart rebuilds the same
    /// one and no uuid nobody can reconstruct.
    pub identity: String,
    /// The key that makes the effect once-only.
    pub idempotency_key: String,
    /// The tenant the intent serves.
    pub tenant: String,
    /// Where the intent comes from.
    pub origin: IntentOrigin,
    /// The version or observation of the input it was computed from: an
    /// intent computed from stale input says so.
    pub input_version: String,
    /// The kind of effect it wants.
    pub kind: String,
    /// What the effect carries. Data, never secrets.
    pub payload: serde_json::Value,
}

impl Intent {
    /// An intent, with everything that makes it reconcilable.
    ///
    /// The origin comes as ONE piece --the behaviour and the event it
    /// comes from--because that is how it travels: they are the same
    /// fact, said two ways, and a caller that could give one of them
    /// from one event and the other from another would be saying a
    /// thing nobody did.
    pub fn new(
        origin: IntentOrigin,
        tenant: impl Into<String>,
        kind: impl Into<String>,
        idempotency_key: impl Into<String>,
        input_version: impl Into<String>,
        payload: serde_json::Value,
    ) -> Self {
        let idempotency_key = idempotency_key.into();
        let identity = format!(
            "intent:{}:{}:{}",
            origin.behavior, origin.event.event_id, idempotency_key
        );
        Self {
            identity,
            idempotency_key,
            tenant: tenant.into(),
            origin,
            input_version: input_version.into(),
            kind: kind.into(),
            payload,
        }
    }

    /// The intent, said as the effect the runtime already knows how to
    /// apply once-only. Same key, same payload: one effect, whatever the
    /// path that carries it.
    pub fn as_effect(&self) -> Effect {
        Effect::new(
            self.kind.clone(),
            self.idempotency_key.clone(),
            self.payload.clone(),
        )
    }
}

/// The plan of a reaction: the intents it wants and the events it causes.
///
/// A plan does NOT touch: touching belongs to the executor. The events
/// are not external effects -- they stay in the runtime's own chain --
/// so a planning behaviour may cause them without breaking the rule.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Plan {
    /// The intents the reaction wants.
    pub intents: Vec<Intent>,
    /// The events the reaction causes.
    pub events: Vec<Event>,
}

/// The executor of intents: the one that TOUCHES.
///
/// The runtime records the plan first and calls the executor after; the
/// executor is the only place where an external effect happens. Its
/// answer is a [`Receipt`], because "what happened" is a fact about the
/// world, and the three answers -- it landed, it did not, nobody knows --
/// are not the same and do not lead to the same next step.
#[async_trait::async_trait]
pub trait IntentExecutor: Send + Sync {
    /// Applies one intent. The once-only guarantee lives in the key: the
    /// runtime asks before calling, and the executor says what became of
    /// the effect with a receipt, NOT with a bare error: a failure that
    /// can be retried, one that cannot, and what nobody knows are three
    /// different things.
    async fn apply(&self, intent: &Intent) -> Receipt;
}

/// What an effect turned out to be, when it came back.
///
/// The `Unknown` receipt is the honest one: the executor sent the effect
/// and does not know whether it landed. An unknown receipt is NOT a
/// failure to retry -- re-executing on an uncertain result is the same as
/// repeating the effect, and repeating it is what the idempotency key
/// forbade. The uncertain is reconciled, and only then is it
/// tried again.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum Receipt {
    /// The effect landed, and the receipt says so.
    Applied,
    /// The effect did not land, and it may be tried again.
    Failed {
        /// What went wrong.
        reason: String,
        /// Whether trying again can work.
        retryable: bool,
    },
    /// The effect was sent and nobody knows where it landed.
    Unknown {
        /// What is known about the sending.
        reason: String,
    },
}

/// The outbox of intents: where a plan WAITS between being said and
/// being done.
///
/// The states are explicit, because a state that is guessed is a state
/// that lies: `pending` (said, waiting for a worker), `claimed` (a
/// worker took it, with a lease), `applied` (the receipt says it
/// landed), `failed` (the receipt says it did not, and a retryable
/// failure returns to `pending`), `unknown` (the receipt says nobody
/// knows, and ONLY an explicit reconciliation returns it to `pending`).
///
/// The claim is a compare-and-set: two workers ask for the same intent
/// and ONE wins. The lease is how a dead worker's intent becomes
/// somebody else's: when the lease expires, the intent is claimable
/// again.
#[async_trait::async_trait]
pub trait IntentOutbox: Send + Sync {
    /// Says an intent: it goes in as `pending`, with everything that
    /// makes it reconcilable. Saying it twice is the same as saying it
    /// once.
    async fn put_pending(&self, intent: &Intent) -> Result<(), String>;

    /// Reads one persisted intent and its receipt without claiming it.
    /// Unsupported stores return an error, never a false absence.
    async fn status(&self, _identity: &str) -> Result<Option<IntentStatus>, String> {
        Err("point intent status is unsupported by this outbox".to_string())
    }

    /// Tries to take an intent from `pending` (or from an expired lease)
    /// to `claimed`. One worker wins, and the loser knows it lost.
    async fn claim(
        &self,
        identity: &str,
        lease_owner: &str,
        lease_until: DateTime<Utc>,
        now: DateTime<Utc>,
    ) -> Result<Option<Intent>, String>;

    /// Writes the receipt of a claimed intent. From `claimed`, and only
    /// from `claimed`: a receipt for an intent that nobody claimed is a
    /// receipt nobody can explain. A repeated receipt changes nothing.
    async fn record_receipt(&self, identity: &str, receipt: &Receipt) -> Result<(), String>;

    /// The intents that are waiting: `pending`, and the claimed ones
    /// whose lease expired. The ones with an `unknown` receipt are NOT
    /// here: the uncertain is not re-executed, it is reconciled.
    async fn recover_pending(&self, now: DateTime<Utc>) -> Result<Vec<Intent>, String>;

    /// Returns an `unknown` intent to `pending`, explicitly: the
    /// reconciliation happened, somebody looked at the real world, and
    /// NOW the intent may be tried again.
    async fn reconcile(&self, identity: &str) -> Result<(), String>;
}

/// One intent as an operator reads it: the intent itself plus what the
/// outbox knows about its progress.
///
/// It is a **read model**: nothing here can change the outbox. The intent
/// still carries its payload, because the owner of an intent is derived
/// from it; whoever exposes a row is responsible for not exposing the
/// payload (HSP-323 AC3).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IntentStatus {
    /// The intent as it was said.
    pub intent: Intent,
    /// Its state: `pending`, `claimed`, `applied`, `failed` or `unknown`.
    pub state: String,
    /// How many times a worker claimed it. A durable store counts the
    /// claims in the lease generation; a store without one says `0`.
    pub attempts: u64,
    /// The last receipt written for it, when there is one.
    pub receipt: Option<Receipt>,
}

/// A bounded read of the outbox.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct IntentScan {
    /// The rows read, ordered by identity.
    pub rows: Vec<IntentStatus>,
    /// Whether the outbox holds more rows than the bound allowed to read.
    pub truncated: bool,
}

/// The read side of the outbox: what became of what was said.
#[async_trait::async_trait]
pub trait IntentStatusSource: Send + Sync {
    /// Reads at most `limit` intents of every tenant, ordered by
    /// identity. The caller filters by owner: the store cannot, because
    /// the intent's `tenant` is the composition mark of the runtime and
    /// not the account of the subject.
    async fn scan_intents(&self, limit: usize) -> Result<IntentScan, String>;
}

/// The outbox of intents, in memory.
///
/// The reference material of the port, for the tests and the processes
/// that do not outlive their own memory: the same states, the same
/// compare-and-set, the same receipts. What the durable store keeps in
/// SurrealDB, this one keeps in the process, with the SAME rules.
#[derive(Debug, Clone, Default)]
pub struct InMemoryIntentOutbox {
    inner: std::sync::Arc<std::sync::Mutex<std::collections::HashMap<String, OutboxRow>>>,
}

/// The row of an intent in the memory outbox.
#[derive(Debug, Clone)]
struct OutboxRow {
    generation: u64,
    state: String,
    lease_owner: Option<String>,
    lease_until: Option<DateTime<Utc>>,
    receipt: Option<Receipt>,
    intent: Intent,
}

impl InMemoryIntentOutbox {
    /// An outbox with nothing in it.
    pub fn empty() -> Self {
        Self::default()
    }

    /// The state of one intent, for the reader that asks what became of
    /// what was said.
    pub fn state_of(&self, identity: &str) -> Option<String> {
        self.inner
            .lock()
            .expect("the outbox is not poisoned")
            .get(identity)
            .map(|row| row.state.clone())
    }

    /// The receipt of one intent, when there is one.
    pub fn receipt_of(&self, identity: &str) -> Option<Receipt> {
        self.inner
            .lock()
            .expect("the outbox is not poisoned")
            .get(identity)
            .and_then(|row| row.receipt.clone())
    }

    /// Every intent and its state, sorted by identity.
    pub fn states(&self) -> Vec<(String, String)> {
        let mut states: Vec<(String, String)> = self
            .inner
            .lock()
            .expect("the outbox is not poisoned")
            .iter()
            .map(|(identity, row)| (identity.clone(), row.state.clone()))
            .collect();
        states.sort();
        states
    }
}

#[async_trait::async_trait]
impl IntentOutbox for InMemoryIntentOutbox {
    async fn status(&self, identity: &str) -> Result<Option<IntentStatus>, String> {
        let inner = self
            .inner
            .lock()
            .map_err(|_| "the outbox is poisoned".to_string())?;
        Ok(inner.get(identity).map(|row| IntentStatus {
            intent: row.intent.clone(),
            state: row.state.clone(),
            attempts: row.generation,
            receipt: row.receipt.clone(),
        }))
    }


    async fn put_pending(&self, intent: &Intent) -> Result<(), String> {
        let mut inner = self.inner.lock().expect("the outbox is not poisoned");
        inner
            .entry(intent.identity.clone())
            .or_insert_with(|| OutboxRow {
                generation: 0,
                state: "pending".to_string(),
                lease_owner: None,
                lease_until: None,
                receipt: None,
                intent: intent.clone(),
            });
        Ok(())
    }

    async fn claim(
        &self,
        identity: &str,
        lease_owner: &str,
        lease_until: DateTime<Utc>,
        now: DateTime<Utc>,
    ) -> Result<Option<Intent>, String> {
        let mut inner = self.inner.lock().expect("the outbox is not poisoned");
        let Some(row) = inner.get_mut(identity) else {
            return Ok(None);
        };
        // The compare-and-set: pending, or a lease that died.
        let claimable = row.state == "pending"
            || (row.state == "claimed" && row.lease_until.is_some_and(|until| until <= now));
        if !claimable {
            return Ok(None);
        }
        row.generation = row
            .generation
            .checked_add(1)
            .ok_or_else(|| "the claim generation overflowed".to_string())?;
        row.state = "claimed".to_string();
        row.lease_owner = Some(lease_owner.to_string());
        row.lease_until = Some(lease_until);
        Ok(Some(row.intent.clone()))
    }

    async fn record_receipt(&self, identity: &str, receipt: &Receipt) -> Result<(), String> {
        let mut inner = self.inner.lock().expect("the outbox is not poisoned");
        let Some(row) = inner.get_mut(identity) else {
            return Err(format!(
                "the intent {identity} is not in the outbox, so nobody can receive this receipt"
            ));
        };
        // The receipt that says what is ALREADY true changes nothing.
        let already_true = match receipt {
            Receipt::Applied => row.state == "applied",
            Receipt::Failed {
                retryable: true, ..
            } => row.state == "pending",
            Receipt::Failed { .. } => row.state == "failed",
            Receipt::Unknown { .. } => row.state == "unknown",
        };
        if already_true {
            return Ok(());
        }
        if row.state != "claimed" {
            return Err(format!(
                "the intent {identity} is not claimed, so nobody can receive this receipt"
            ));
        }
        let (state, lease) = match receipt {
            Receipt::Applied => ("applied", (None, None)),
            Receipt::Failed {
                retryable: true, ..
            } => ("pending", (None, None)),
            Receipt::Failed { .. } => ("failed", (None, None)),
            Receipt::Unknown { .. } => ("unknown", (None, None)),
        };
        row.state = state.to_string();
        row.lease_owner = lease.0;
        row.lease_until = lease.1;
        row.receipt = Some(receipt.clone());
        Ok(())
    }

    async fn recover_pending(&self, now: DateTime<Utc>) -> Result<Vec<Intent>, String> {
        let mut inner = self.inner.lock().expect("the outbox is not poisoned");
        let mut pending: Vec<Intent> = Vec::new();
        for row in inner.values_mut() {
            if row.state == "claimed" && row.lease_until.is_some_and(|until| until <= now) {
                // The lease that died goes back to the market.
                row.state = "pending".to_string();
                row.lease_owner = None;
                row.lease_until = None;
            }
            if row.state == "pending" {
                pending.push(row.intent.clone());
            }
        }
        pending.sort_by(|left, right| left.identity.cmp(&right.identity));
        Ok(pending)
    }

    async fn reconcile(&self, identity: &str) -> Result<(), String> {
        let mut inner = self.inner.lock().expect("the outbox is not poisoned");
        let Some(row) = inner.get_mut(identity) else {
            return Err(format!(
                "the intent {identity} is not in the outbox, so there is nothing to reconcile"
            ));
        };
        if row.state != "unknown" {
            return Err(format!(
                "the intent {identity} is not unknown, so there is nothing to reconcile"
            ));
        }
        row.state = "pending".to_string();
        row.receipt = None;
        row.lease_owner = None;
        row.lease_until = None;
        Ok(())
    }
}

/// A behaviour that PLANS: it reads and it says, without touching.
///
/// The legacy `Behavior::act` reads and touches in one go; this trait is
/// the separation of the two. The runtime hands over the authorized read
/// scope, the behaviour returns intents, and the sinks are only touched
/// by the executor, after the plan is recorded.
#[async_trait::async_trait]
pub trait PlanningBehavior: Send + Sync {
    /// The name of the behaviour, in the trace.
    fn name(&self) -> &str;

    /// What the behaviour is interested in.
    fn subscription(&self) -> Subscription;

    /// Whether the condition of the behaviour holds.
    fn guard(&self, event: &Event) -> GuardOutcome;

    /// The plan: what the behaviour WANTS, said before it is done.
    ///
    /// A behaviour that calls a sink here has broken the seam: the plan
    /// is reading and saying, and the failure modes are exactly the ones
    /// the spy tests ask for -- a validation failure, a preparation
    /// failure and an exhausted budget leave the sinks untouched.
    async fn plan(&self, event: &Event, scope: &ReadScope) -> Result<Plan, BehaviorError>;
}
