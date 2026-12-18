//! The outbox: where the event waits between being stated and being delivered.
//!
//! The outbox is the piece that makes the event and the mutation that causes it
//! share **a single commit boundary**. The publisher writes
//! the outbox row inside the same transaction that publishes; the one that
//! delivers takes it afterwards.
//!
//! # States are explicit, because a guessed state is a state
//! that lies
//!
//! - `pending`: stated, waiting for someone to carry it.
//! - `claimed`: a worker holds it, with a **lease**. When the lease
//!   expires, the event becomes claimable again: that is what ensures that a
//!   worker's death does not lose the event.
//! - `delivered`: the sink said that the delivery happened.
//!
//! There is no "delivered" state for what was not delivered. An event whose
//! sink failed goes back to `pending` with its attempt counter and its last
//! error: **observable**, which is what makes it possible to reconcile it.
//!
//! # The claim is a compare-and-set
//!
//! Two workers ask for the same event and **one** wins. The one that arrives
//! second sees that there is nothing left to claim, and does not deliver: a
//! concurrent redelivery is not two deliveries.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use chrono::{DateTime, Utc};

use crate::event::AuditEvent;
use crate::sink::{AuditError, AuditQueryPermit};

/// The state an event is in within the outbox.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EntryState {
    /// Stated, waiting.
    Pending,
    /// Claimed by a worker, with a lease.
    Claimed,
    /// Delivered: the sink said so.
    Delivered,
}

impl EntryState {
    /// The name of the state, for the text and for the database.
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Pending => "pending",
            Self::Claimed => "claimed",
            Self::Delivered => "delivered",
        }
    }
}

/// An event in the outbox, with its state.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AuditEntry {
    /// The event.
    pub event: AuditEvent,
    /// The state it is in.
    pub state: EntryState,
    /// How many delivery attempts it has had.
    pub attempts: u32,
    /// The worker that holds it, while the lease lasts.
    pub lease_owner: Option<String>,
    /// When the lease expires.
    pub lease_until: Option<DateTime<Utc>>,
    /// Why it was not delivered, the last time.
    pub last_error: Option<String>,
    /// When it was delivered.
    pub delivered_at: Option<DateTime<Utc>>,
}

impl AuditEntry {
    /// A pending entry, just stated.
    pub fn pending(event: AuditEvent) -> Self {
        Self {
            event,
            state: EntryState::Pending,
            attempts: 0,
            lease_owner: None,
            lease_until: None,
            last_error: None,
            delivered_at: None,
        }
    }
}

/// The audit outbox.
///
/// The port does not say "store the event": it says **what happens to it**. Whoever
/// implements it decides where it is stored; what cannot change is what
/// the port promises:
///
/// - `put_pending` states an event, and stating it twice is stating it once.
/// - `claim` is a compare-and-set: two workers, one wins.
/// - `mark_delivered` marks what the sink said it delivered.
/// - `mark_undelivered` returns the event to the market with its error and its
///   attempt counted.
/// - `pending` lets you **see** what is waiting.
///
/// # What the port promises, and what it does not
///
/// Exclusivity is given by `claim`: two workers ask for the same event and
/// one wins. But the outbox delivers **at least once**, not exactly
/// once. Between the sink receiving the event and the mark being written
/// there is a window in which the event **was already delivered** and still
/// looks pending: if the process dies there, it is delivered again.
///
/// For that reason `event_id` is the idempotency key and the `AuditSink` has
/// to treat it as such. **A logical effect is the sink's business**: what the
/// outbox guarantees is that redelivery carries **the same** `event_id`, so
/// that a conforming sink recognizes it and does not count it twice.
///
/// # Marks belong to the worker that holds the claim
///
/// The condition of the marks is `lease_owner`, not `lease_until`. That is:
/// whoever marks is **the owner of the claim**, not the owner of a live
/// lease. A worker whose lease expired and whom nobody has reclaimed yet
/// can still mark, and must be able to: the sink told it the delivery
/// happened, and lying about a fact that happened is worse than a
/// redundancy. As soon as **another** worker claims the event, the first one
/// can no longer write: the event is no longer its own.
#[async_trait]
pub trait AuditOutbox: Send + Sync {
    /// States the event: it enters as `pending`.
    ///
    /// Stating it twice is stating it once: an entry that is already delivered
    /// does not go back to pending, because the fact that the delivery happened
    /// is not undone by stating the event again.
    ///
    /// But if the identifier is already used by a **different** event,
    /// that is not the same fact stated twice: it is a contradiction, and
    /// a contradiction that is silenced is a fact that is lost. The port
    /// returns it as an error, so that it is visible.
    async fn put_pending(&self, event: &AuditEvent) -> Result<(), AuditError>;

    /// Claims the event: from `pending`, or from a lease that expired.
    ///
    /// Returns `None` when another worker took it first, or when the
    /// event is not in the outbox.
    async fn claim(
        &self,
        event_id: &str,
        worker: &str,
        lease_until: DateTime<Utc>,
        now: DateTime<Utc>,
    ) -> Result<Option<AuditEntry>, AuditError>;

    /// Marks the event as delivered.
    ///
    /// Only from `claimed` **and only by the worker that holds the claim**:
    /// a mark on an entry that nobody claimed is a mark that nobody
    /// can explain, and a mark from a worker whose event was claimed by another
    /// is a mark on an event that is no longer its own.
    async fn mark_delivered(
        &self,
        event_id: &str,
        worker: &str,
        at: DateTime<Utc>,
    ) -> Result<(), AuditError>;

    /// Returns the event to the market: the delivery did not happen.
    ///
    /// The attempt is counted and the error is written: an event that is not
    /// delivered has to be **inspectable**. Only the worker that holds it
    /// can return it: if its lease expired and another worker claimed it, the
    /// event is no longer its own.
    async fn mark_undelivered(
        &self,
        event_id: &str,
        worker: &str,
        detail: &str,
    ) -> Result<(), AuditError>;

    /// The events that are waiting: the `pending` ones and the `claimed` ones whose
    /// lease expired, **up to the budget**.
    ///
    /// The budget is the pagination of the census: a read brings at most
    /// `budget` entries with their full `AuditEvent`, in the order of their
    /// identifiers. The waiting set can be bigger than the budget: the caller
    /// that needs to drain it comes back, one page at a time, instead of
    /// naming the whole census in one answer (on a server that does not
    /// drain, that answer grows until it overflows the transport's message
    /// limit). A budget of zero admits nothing: it names a read that carries
    /// no entry at all.
    async fn pending(
        &self,
        now: DateTime<Utc>,
        budget: usize,
    ) -> Result<Vec<AuditEntry>, AuditError>;

    /// The queue, said in numbers instead of entries.
    ///
    /// The queue is observable without listing it: how many events are
    /// waiting (the `pending` ones and the `claimed` ones whose lease
    /// expired), how old the oldest waiting one is (the **lag**: a queue
    /// that nobody drains grows at its head), and the largest attempt count
    /// among the waiting ones (the **retries**: an event that keeps failing
    /// is visible as a number, not as a line of the census). A consumer that
    /// asks for the queue costs the store a count, never a listing.
    async fn queue(&self, now: DateTime<Utc>) -> Result<OutboxQueue, AuditError>;

    /// The outbox said as an observable status: queue numbers, the
    /// declared bound when the adapter has one, whether it is full,
    /// and the alarm level an operator pages on. The default derives
    /// everything from [`Self::queue`] with no bound; bounded adapters
    /// override it. Reading status never lists entries.
    async fn status(&self, now: DateTime<Utc>) -> Result<OutboxStatus, AuditError> {
        Ok(OutboxStatus::from_queue(self.queue(now).await?, None))
    }

    /// Permitted history read: the gate token is checked before the
    /// store is touched, so an unpermitted query learns nothing — not
    /// even whether the tenant has history (HSP-577, AC#6).
    async fn history_gated(
        &self,
        permit: &AuditQueryPermit,
        tenant: &str,
        after: Option<HistoryCursor>,
        limit: usize,
    ) -> Result<HistoryPage, AuditError> {
        let _ = permit;
        self.history(tenant, after, limit).await
    }

    /// The entry of an event, for whoever asks what became of it.
    async fn entry(&self, event_id: &str) -> Result<Option<AuditEntry>, AuditError>;

    /// One page of the stated history of one account, newest first.
    ///
    /// The history is not the waiting set: [`Self::pending`] only ever
    /// names what is waiting to be carried, while this read names what
    /// was **stated** for the tenant — delivered, claimed and pending
    /// alike — in the order of their occurrence. The tenant is a
    /// condition of the read, never a parameter the caller chooses from
    /// another account's history: an entry of another tenant is not in
    /// the page, and the page does not say that it exists.
    ///
    /// The continuation [`HistoryCursor`] is the last entry of the
    /// previous page: the next page carries only what comes strictly
    /// after it in the newest-first order, so walking the history
    /// neither repeats nor skips an entry while the set stands still.
    /// `limit` bounds the page; `has_more` on the answer says whether
    /// anything follows, so the caller never has to guess whether an
    /// empty or a short page is the end.
    ///
    /// One boundary is declared rather than hidden. The order is the
    /// pair (instant, identifier), but a store that windows its read
    /// by the instant alone can cut **inside** the group that shares
    /// the boundary instant and hand back an arbitrary subset of it:
    /// the rows it left behind sort before the cursor the page names
    /// and no later page would ever see them. Such a store therefore
    /// reads that boundary group **whole** before cutting the page.
    /// A group larger than the bound the store declares is refused
    /// with an error, never walked by skipping: the caller sees the
    /// refusal instead of a shortened history.
    ///
    /// The default answers that this outbox does not serve its history:
    /// a port that cannot say what was stated says so, instead of
    /// dressing the waiting set as the history.
    async fn history(
        &self,
        _tenant: &str,
        _after: Option<HistoryCursor>,
        _limit: usize,
    ) -> Result<HistoryPage, AuditError> {
        Err(AuditError::StoreUnavailable {
            detail: "this outbox does not serve its stated history".to_owned(),
        })
    }
}

/// Where a page of the stated history continues from: the last entry the
/// caller already holds, by its occurrence and its identifier.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HistoryCursor {
    /// When the last seen event occurred.
    pub occurred_at: DateTime<Utc>,
    /// The identifier of the last seen event, the tie-breaker of the
    /// order when two events share an instant.
    pub event_id: String,
}

/// One page of the stated history, with whether anything follows it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HistoryPage {
    /// The entries of the page, newest first.
    pub entries: Vec<AuditEntry>,
    /// Whether the history of the tenant continues past this page.
    pub has_more: bool,
}

/// The queue of the outbox, said in numbers.
///
/// Three numbers, each one a fact about the waiting set: the **queue** (how
/// many are waiting), the **lag** (how long the oldest has been waiting) and
/// the **retries** (how many attempts the worst waiting event has spent).
/// None of them carries an entry: the census is not listed to be counted.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OutboxQueue {
    /// How many events are waiting: `pending`, plus the `claimed` ones whose
    /// lease expired.
    pub waiting: u64,
    /// The age, in seconds, of the oldest waiting event. `None` when the
    /// queue is empty: an empty queue has no lag.
    pub oldest_waiting_secs: Option<i64>,
    /// The largest attempt count among the waiting events. Zero when none of
    /// them has ever been returned to the market.
    pub max_attempts: u32,
}

/// Alarm level of the outbox, derived from observable numbers only.
/// Declared thresholds (adapter defaults, stated here so an operator
/// can reason about them): `Critical` when a bounded queue is full —
/// new mandatory-audit events are being refused *now*; `Warning` when
/// the worst waiting event has burned at least
/// [`OUTBOX_WARNING_ATTEMPTS`] attempts or the oldest has waited at
/// least [`OUTBOX_WARNING_AGE_SECS`] seconds; otherwise `Ok`. The
/// receiver being down is what creates warnings; the alarm is how
/// that becomes visible without anybody listing the queue.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OutboxAlarmLevel {
    Ok,
    Warning,
    Critical,
}

/// Attempts of the worst waiting event that raise a warning.
pub const OUTBOX_WARNING_ATTEMPTS: u32 = 3;
/// Age in seconds of the oldest waiting event that raises a warning.
pub const OUTBOX_WARNING_AGE_SECS: i64 = 600;

/// The outbox as an observable status (CTR-18): numbers, bound,
/// fullness and alarm — never the entries themselves, and never a
/// promise of delivery. `adapter_capability` states what this adapter
/// is; a process-local adapter says so instead of dressing itself as
/// durable.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OutboxStatus {
    /// Queue numbers: waiting count, oldest age, worst attempts.
    pub queue: OutboxQueue,
    /// Declared waiting bound, when the adapter enforces one.
    /// `None` means unbounded — declared, not hidden.
    pub capacity: Option<usize>,
    /// Whether a bounded queue is at its limit right now.
    pub full: bool,
    /// Alarm level derived from the numbers above.
    pub alarm: OutboxAlarmLevel,
    /// What this adapter actually is (e.g. process-local, simulated).
    pub adapter_capability: &'static str,
}

impl OutboxStatus {
    /// Derive status from queue numbers and an optional bound.
    #[must_use]
    pub fn from_queue(queue: OutboxQueue, capacity: Option<usize>) -> Self {
        Self::with_capability(queue, capacity, "declared outbox adapter")
    }

    #[must_use]
    pub fn with_capability(
        queue: OutboxQueue,
        capacity: Option<usize>,
        adapter_capability: &'static str,
    ) -> Self {
        let full = capacity.is_some_and(|limit| queue.waiting >= limit as u64);
        let alarm = if full {
            OutboxAlarmLevel::Critical
        } else if queue.max_attempts >= OUTBOX_WARNING_ATTEMPTS
            || queue
                .oldest_waiting_secs
                .is_some_and(|age| age >= OUTBOX_WARNING_AGE_SECS)
        {
            OutboxAlarmLevel::Warning
        } else {
            OutboxAlarmLevel::Ok
        };
        Self {
            queue,
            capacity,
            full,
            alarm,
            adapter_capability,
        }
    }
}

/// Capability declared by the in-memory outbox below.
pub const IN_MEMORY_OUTBOX_CAPABILITY: &str =
    "process-local in-memory outbox; bound counts pending+claimed; not durable";

/// The in-memory outbox: the reference material of the port.
///
/// What the durable store keeps in SurrealDB, this keeps in the
/// process, with the **same** rules: the same compare-and-set, the same
/// lease, the same "stating it twice is stating it once".
#[derive(Debug, Clone, Default)]
pub struct InMemoryAuditOutbox {
    inner: Arc<Mutex<HashMap<String, AuditEntry>>>,
    /// Declared bound on non-delivered entries (pending + claimed),
    /// when the adapter enforces one. `None` is the unbounded default
    /// for compatibility; bounded deployments use
    /// [`Self::with_capacity`] so a collector outage backs up against
    /// a stated limit with a visible alarm instead of growing until
    /// the process dies (CTR-18).
    capacity: Option<usize>,
}

impl InMemoryAuditOutbox {
    /// An outbox with nothing in it (unbounded; see the type docs).
    pub fn empty() -> Self {
        Self::default()
    }

    /// An outbox that refuses new events past `max_waiting`
    /// non-delivered entries, surfacing [`AuditError::QueueFull`].
    /// A bound of zero admits nothing. Re-stating an already-known
    /// event (same fact) is always allowed: it changes no count.
    #[must_use]
    pub fn with_capacity(max_waiting: usize) -> Self {
        Self {
            inner: Arc::new(Mutex::new(HashMap::new())),
            capacity: Some(max_waiting),
        }
    }

    /// The declared waiting bound, when one is enforced.
    #[must_use]
    pub fn capacity(&self) -> Option<usize> {
        self.capacity
    }

    fn waiting_count(inner: &HashMap<String, AuditEntry>) -> u64 {
        inner
            .values()
            .filter(|entry| entry.state != EntryState::Delivered)
            .count() as u64
    }

    /// The states of all entries, ordered by identifier.
    pub fn states(&self) -> Vec<(String, String)> {
        let mut states: Vec<(String, String)> = self
            .inner
            .lock()
            .expect("the audit outbox is not poisoned")
            .iter()
            .map(|(event_id, entry)| (event_id.clone(), entry.state.as_str().to_string()))
            .collect();
        states.sort();
        states
    }
}

#[async_trait]
impl AuditOutbox for InMemoryAuditOutbox {
    async fn put_pending(&self, event: &AuditEvent) -> Result<(), AuditError> {
        let mut inner = self.inner.lock().expect("the audit outbox is not poisoned");
        // Stating it twice is stating it once: if it is already there and says the same, it is
        // left untouched. If it is already there and says something else, it is not the same fact:
        // it is a contradiction, and silencing it would lose a fact.
        match inner.get(&event.event_id) {
            Some(entry) if entry.event.same_fact(event) => Ok(()),
            Some(_) => Err(AuditError::StoreUnavailable {
                detail: format!(
                    "the event {} is already said with another content",
                    event.event_id
                ),
            }),
            None => {
                // Bounded admission: a full queue refuses *observably*
                // instead of dropping silently or growing unboundedly.
                // The count is pending+claimed (an expired lease frees
                // capacity only once the entry is delivered or
                // reclaimed-and-delivered — declared adapter behaviour).
                if let Some(limit) = self.capacity
                    && Self::waiting_count(&inner) >= limit as u64
                {
                    return Err(AuditError::QueueFull { limit });
                }
                inner.insert(event.event_id.clone(), AuditEntry::pending(event.clone()));
                Ok(())
            }
        }
    }

    async fn claim(
        &self,
        event_id: &str,
        worker: &str,
        lease_until: DateTime<Utc>,
        now: DateTime<Utc>,
    ) -> Result<Option<AuditEntry>, AuditError> {
        let mut inner = self.inner.lock().expect("the audit outbox is not poisoned");
        let Some(entry) = inner.get_mut(event_id) else {
            return Ok(None);
        };
        // The compare-and-set: pending, or a lease that died.
        let claimable = entry.state == EntryState::Pending
            || (entry.state == EntryState::Claimed
                && entry.lease_until.is_some_and(|until| until <= now));
        if !claimable {
            return Ok(None);
        }
        entry.state = EntryState::Claimed;
        entry.lease_owner = Some(worker.to_string());
        entry.lease_until = Some(lease_until);
        Ok(Some(entry.clone()))
    }

    async fn mark_delivered(
        &self,
        event_id: &str,
        worker: &str,
        at: DateTime<Utc>,
    ) -> Result<(), AuditError> {
        let mut inner = self.inner.lock().expect("the audit outbox is not poisoned");
        let Some(entry) = inner.get_mut(event_id) else {
            return Err(AuditError::StoreUnavailable {
                detail: format!("the event {event_id} is not in the outbox"),
            });
        };
        // What is already true is not changed: a delivery that happened is not
        // undone by marking it again.
        if entry.state == EntryState::Delivered {
            return Ok(());
        }
        if entry.state != EntryState::Claimed {
            return Err(AuditError::StoreUnavailable {
                detail: format!("the event {event_id} is not claimed, so nobody delivered it"),
            });
        }
        // And only the owner of the claim: as soon as another worker claimed the
        // event, this one is no longer its own.
        if entry.lease_owner.as_deref() != Some(worker) {
            return Err(AuditError::StoreUnavailable {
                detail: format!(
                    "the event {event_id} is claimed by another worker, so {worker} did not deliver it"
                ),
            });
        }
        entry.state = EntryState::Delivered;
        entry.lease_owner = None;
        entry.lease_until = None;
        entry.delivered_at = Some(at);
        Ok(())
    }

    async fn mark_undelivered(
        &self,
        event_id: &str,
        worker: &str,
        detail: &str,
    ) -> Result<(), AuditError> {
        let mut inner = self.inner.lock().expect("the audit outbox is not poisoned");
        let Some(entry) = inner.get_mut(event_id) else {
            return Err(AuditError::StoreUnavailable {
                detail: format!("the event {event_id} is not in the outbox"),
            });
        };
        // A delivery that already happened cannot be contradicted: marking it as
        // not delivered would be lying about a fact.
        if entry.state == EntryState::Delivered {
            return Ok(());
        }
        if entry.state != EntryState::Claimed {
            return Err(AuditError::StoreUnavailable {
                detail: format!(
                    "the event {event_id} was not claimed, so nobody can say it failed"
                ),
            });
        }
        // And only the owner of the claim: if its lease expired and another worker
        // claimed the event, returning it to the market would be pulling it out from under
        // the worker that holds it.
        if entry.lease_owner.as_deref() != Some(worker) {
            return Err(AuditError::StoreUnavailable {
                detail: format!(
                    "the event {event_id} is claimed by another worker, so {worker} cannot return it"
                ),
            });
        }
        entry.state = EntryState::Pending;
        entry.lease_owner = None;
        entry.lease_until = None;
        entry.attempts = entry.attempts.saturating_add(1);
        entry.last_error = Some(detail.to_string());
        Ok(())
    }

    async fn pending(
        &self,
        now: DateTime<Utc>,
        budget: usize,
    ) -> Result<Vec<AuditEntry>, AuditError> {
        let inner = self.inner.lock().expect("the audit outbox is not poisoned");
        let mut entries: Vec<AuditEntry> = inner
            .values()
            .filter(|entry| {
                entry.state == EntryState::Pending
                    || (entry.state == EntryState::Claimed
                        && entry.lease_until.is_some_and(|until| until <= now))
            })
            .cloned()
            .collect();
        entries.sort_by(|left, right| left.event.event_id.cmp(&right.event.event_id));
        entries.truncate(budget);
        Ok(entries)
    }

    async fn queue(&self, now: DateTime<Utc>) -> Result<OutboxQueue, AuditError> {
        let inner = self.inner.lock().expect("the audit outbox is not poisoned");
        let waiting: Vec<&AuditEntry> = inner
            .values()
            .filter(|entry| {
                entry.state == EntryState::Pending
                    || (entry.state == EntryState::Claimed
                        && entry.lease_until.is_some_and(|until| until <= now))
            })
            .collect();
        let oldest_waiting_secs = waiting
            .iter()
            .map(|entry| (now - entry.event.timestamp).num_seconds())
            .max();
        Ok(OutboxQueue {
            waiting: waiting.len() as u64,
            oldest_waiting_secs,
            max_attempts: waiting
                .iter()
                .map(|entry| entry.attempts)
                .max()
                .unwrap_or(0),
        })
    }

    async fn status(&self, now: DateTime<Utc>) -> Result<OutboxStatus, AuditError> {
        Ok(OutboxStatus::with_capability(
            self.queue(now).await?,
            self.capacity,
            IN_MEMORY_OUTBOX_CAPABILITY,
        ))
    }

    async fn entry(&self, event_id: &str) -> Result<Option<AuditEntry>, AuditError> {
        let inner = self.inner.lock().expect("the audit outbox is not poisoned");
        Ok(inner.get(event_id).cloned())
    }

    async fn history(
        &self,
        tenant: &str,
        after: Option<HistoryCursor>,
        limit: usize,
    ) -> Result<HistoryPage, AuditError> {
        if limit == 0 {
            return Ok(HistoryPage {
                entries: Vec::new(),
                has_more: false,
            });
        }
        let inner = self.inner.lock().expect("the audit outbox is not poisoned");
        let mut entries: Vec<AuditEntry> = inner
            .values()
            .filter(|entry| entry.event.context.tenant == tenant)
            .cloned()
            .collect();
        // Newest first; the identifier breaks the tie of a shared
        // instant, so the order is total and a cursor can name the
        // exact place the walk continues from.
        entries.sort_by(|left, right| {
            right
                .event
                .timestamp
                .cmp(&left.event.timestamp)
                .then_with(|| right.event.event_id.cmp(&left.event.event_id))
        });
        if let Some(cursor) = &after {
            entries.retain(|entry| {
                entry.event.timestamp < cursor.occurred_at
                    || (entry.event.timestamp == cursor.occurred_at
                        && entry.event.event_id < cursor.event_id)
            });
        }
        let has_more = entries.len() > limit;
        entries.truncate(limit);
        Ok(HistoryPage { entries, has_more })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::event::{AuditContext, AuditResult};

    fn the_event(event_id: &str) -> AuditEvent {
        AuditEvent::new(
            event_id.to_string(),
            AuditContext::new("hrn:hodei:iam:acme:User/alice", "acme", "corr-1"),
            DateTime::from_timestamp(1_700_000_000, 0).expect("the moment"),
            "publish",
            "raw/app/one.bin",
            Some("sha256:00".to_string()),
            AuditResult::Allowed,
        )
    }

    fn the_moment() -> DateTime<Utc> {
        DateTime::from_timestamp(1_700_000_000, 0).expect("the moment")
    }

    #[tokio::test]
    async fn saying_an_event_twice_is_saying_it_once() {
        let outbox = InMemoryAuditOutbox::empty();
        outbox.put_pending(&the_event("e-1")).await.expect("put");
        outbox.put_pending(&the_event("e-1")).await.expect("put");
        assert_eq!(
            outbox.states(),
            vec![("e-1".to_string(), "pending".to_string())]
        );
    }

    #[tokio::test]
    async fn the_claim_is_a_compare_and_set() {
        let outbox = InMemoryAuditOutbox::empty();
        outbox.put_pending(&the_event("e-1")).await.expect("put");
        let until = the_moment() + chrono::Duration::minutes(1);

        let first = outbox
            .claim("e-1", "worker-1", until, the_moment())
            .await
            .expect("claim");
        let second = outbox
            .claim("e-1", "worker-2", until, the_moment())
            .await
            .expect("claim");

        assert!(first.is_some(), "the first worker takes the event");
        assert!(second.is_none(), "the second worker does not");
    }

    #[tokio::test]
    async fn an_expired_lease_can_be_claimed_again() {
        let outbox = InMemoryAuditOutbox::empty();
        outbox.put_pending(&the_event("e-1")).await.expect("put");
        let until = the_moment() + chrono::Duration::minutes(1);
        outbox
            .claim("e-1", "worker-1", until, the_moment())
            .await
            .expect("claim");

        let later = the_moment() + chrono::Duration::minutes(2);
        let reclaimed = outbox
            .claim(
                "e-1",
                "worker-2",
                later + chrono::Duration::minutes(1),
                later,
            )
            .await
            .expect("claim");

        assert!(
            reclaimed.is_some(),
            "a dead worker's event goes back to the market"
        );
    }

    #[tokio::test]
    async fn an_event_that_nobody_claimed_cannot_be_marked_as_delivered() {
        let outbox = InMemoryAuditOutbox::empty();
        outbox.put_pending(&the_event("e-1")).await.expect("put");
        assert!(
            outbox
                .mark_delivered("e-1", "worker-1", the_moment())
                .await
                .is_err(),
            "a delivery that nobody claimed cannot be marked"
        );
    }

    #[tokio::test]
    async fn a_worker_whose_lease_expired_cannot_mark_the_event() {
        let outbox = InMemoryAuditOutbox::empty();
        outbox.put_pending(&the_event("e-1")).await.expect("put");
        let until = the_moment() + chrono::Duration::minutes(1);
        outbox
            .claim("e-1", "worker-1", until, the_moment())
            .await
            .expect("claim");

        // The lease dies and another worker takes it: the first one can no longer
        // say anything about it.
        let later = the_moment() + chrono::Duration::minutes(2);
        outbox
            .claim(
                "e-1",
                "worker-2",
                later + chrono::Duration::minutes(1),
                later,
            )
            .await
            .expect("claim");

        assert!(
            outbox
                .mark_delivered("e-1", "worker-1", later)
                .await
                .is_err(),
            "the worker that lost the lease cannot mark a delivery"
        );
        assert!(
            outbox
                .mark_undelivered("e-1", "worker-1", "the sink is down")
                .await
                .is_err(),
            "the worker that lost the lease cannot return the event"
        );
    }

    #[tokio::test]
    async fn an_event_that_was_not_delivered_goes_back_to_pending_with_its_error() {
        let outbox = InMemoryAuditOutbox::empty();
        outbox.put_pending(&the_event("e-1")).await.expect("put");
        let until = the_moment() + chrono::Duration::minutes(1);
        outbox
            .claim("e-1", "worker-1", until, the_moment())
            .await
            .expect("claim");
        outbox
            .mark_undelivered("e-1", "worker-1", "the sink is down")
            .await
            .expect("mark");

        let entry = outbox.entry("e-1").await.expect("entry").expect("entry");
        assert_eq!(entry.state, EntryState::Pending);
        assert_eq!(entry.attempts, 1);
        assert_eq!(entry.last_error.as_deref(), Some("the sink is down"));
        assert!(
            outbox
                .pending(the_moment(), 100)
                .await
                .expect("pending")
                .len()
                == 1
        );
    }

    #[tokio::test]
    async fn a_delivered_event_is_not_pending_anymore() {
        let outbox = InMemoryAuditOutbox::empty();
        outbox.put_pending(&the_event("e-1")).await.expect("put");
        let until = the_moment() + chrono::Duration::minutes(1);
        outbox
            .claim("e-1", "worker-1", until, the_moment())
            .await
            .expect("claim");
        outbox
            .mark_delivered("e-1", "worker-1", the_moment())
            .await
            .expect("mark");

        assert!(
            outbox
                .pending(the_moment(), 100)
                .await
                .expect("pending")
                .is_empty()
        );
        let entry = outbox.entry("e-1").await.expect("entry").expect("entry");
        assert_eq!(entry.state, EntryState::Delivered);
        assert!(entry.delivered_at.is_some());
    }

    /// The budget is the pagination: a page carries at most the budget, even
    /// when more events are waiting, and a budget of zero carries nothing.
    #[tokio::test]
    async fn a_page_of_the_census_carries_at_most_the_budget() {
        let outbox = InMemoryAuditOutbox::empty();
        for identifier in ["e-1", "e-2", "e-3"] {
            outbox
                .put_pending(&the_event(identifier))
                .await
                .expect("put");
        }

        let full = outbox.pending(the_moment(), 100).await.expect("pending");
        assert_eq!(full.len(), 3);
        let page = outbox.pending(the_moment(), 2).await.expect("pending");
        assert_eq!(page.len(), 2, "the page stops at the budget");
        assert_eq!(page[0].event.event_id, "e-1");
        assert_eq!(page[1].event.event_id, "e-2");
        assert!(
            outbox
                .pending(the_moment(), 0)
                .await
                .expect("pending")
                .is_empty(),
            "a budget of zero admits nothing"
        );
    }

    /// The queue is said in numbers: how many wait, how old the oldest wait
    /// is, and the worst attempt count. An entry with a live lease is not
    /// waiting; a delivered entry is not waiting either.
    #[tokio::test]
    async fn the_queue_is_numbers_not_a_census() {
        let outbox = InMemoryAuditOutbox::empty();
        let queue = outbox.queue(the_moment()).await.expect("queue");
        assert_eq!(queue.waiting, 0);
        assert_eq!(queue.oldest_waiting_secs, None);
        assert_eq!(queue.max_attempts, 0);

        // The first event is old and has been returned to the market once;
        // the second is fresh and never failed.
        let mut failed = the_event("e-1");
        failed.timestamp = the_moment() - chrono::Duration::seconds(90);
        outbox.put_pending(&failed).await.expect("put");
        let until = the_moment() + chrono::Duration::minutes(1);
        outbox
            .claim("e-1", "worker-1", until, the_moment())
            .await
            .expect("claim");
        outbox
            .mark_undelivered("e-1", "worker-1", "the sink is down")
            .await
            .expect("mark");
        outbox.put_pending(&the_event("e-2")).await.expect("put");

        let queue = outbox.queue(the_moment()).await.expect("queue");
        assert_eq!(queue.waiting, 2);
        assert_eq!(
            queue.oldest_waiting_secs,
            Some(90),
            "the lag is the age of the oldest waiting event"
        );
        assert_eq!(queue.max_attempts, 1, "the retries are the worst count");

        // An event held under a live lease is not part of the waiting queue:
        // it is claimed, and its claim has not died.
        outbox
            .claim(
                "e-2",
                "worker-1",
                the_moment() + chrono::Duration::minutes(1),
                the_moment(),
            )
            .await
            .expect("claim");
        let queue = outbox.queue(the_moment()).await.expect("queue");
        assert_eq!(queue.waiting, 1);
    }

    fn the_event_at(event_id: &str, tenant: &str, seconds: i64) -> AuditEvent {
        AuditEvent::new(
            event_id.to_string(),
            AuditContext::new("hrn:hodei:iam:acme:User/alice", tenant, "corr-1"),
            DateTime::from_timestamp(1_700_000_000 + seconds, 0).expect("the moment"),
            "publish",
            "raw/app/one.bin",
            Some("sha256:00".to_string()),
            AuditResult::Allowed,
        )
    }

    #[tokio::test]
    async fn the_history_names_only_the_tenant_that_was_asked_for() {
        let outbox = InMemoryAuditOutbox::empty();
        outbox
            .put_pending(&the_event_at("e-mine", "acme", 10))
            .await
            .expect("put");
        outbox
            .put_pending(&the_event_at("e-theirs", "globex", 20))
            .await
            .expect("put");

        let page = outbox.history("acme", None, 10).await.expect("history");
        let ids: Vec<&str> = page
            .entries
            .iter()
            .map(|entry| entry.event.event_id.as_str())
            .collect();
        assert_eq!(ids, vec!["e-mine"], "the foreign event is not in the page");
        assert!(!page.has_more);
    }

    #[tokio::test]
    async fn the_history_walks_newest_first_without_repeating_or_skipping() {
        let outbox = InMemoryAuditOutbox::empty();
        outbox
            .put_pending(&the_event_at("e-1", "acme", 10))
            .await
            .expect("put");
        outbox
            .put_pending(&the_event_at("e-2", "acme", 30))
            .await
            .expect("put");
        outbox
            .put_pending(&the_event_at("e-3", "acme", 20))
            .await
            .expect("put");

        let first = outbox.history("acme", None, 2).await.expect("history");
        assert!(first.has_more);
        let first_ids: Vec<&str> = first
            .entries
            .iter()
            .map(|entry| entry.event.event_id.as_str())
            .collect();
        assert_eq!(first_ids, vec!["e-2", "e-3"]);

        let last = first.entries.last().expect("the page has a last entry");
        let cursor = HistoryCursor {
            occurred_at: last.event.timestamp,
            event_id: last.event.event_id.clone(),
        };
        let second = outbox
            .history("acme", Some(cursor), 2)
            .await
            .expect("history");
        assert!(!second.has_more);
        let second_ids: Vec<&str> = second
            .entries
            .iter()
            .map(|entry| entry.event.event_id.as_str())
            .collect();
        assert_eq!(
            second_ids,
            vec!["e-1"],
            "the walk continues where the page ended"
        );
    }

    #[tokio::test]
    async fn the_history_keeps_a_claimed_entry_claimed() {
        let outbox = InMemoryAuditOutbox::empty();
        outbox.put_pending(&the_event("e-1")).await.expect("put");
        let until = the_moment() + chrono::Duration::minutes(1);
        outbox
            .claim("e-1", "worker-1", until, the_moment())
            .await
            .expect("claim");

        let page = outbox.history("acme", None, 10).await.expect("history");
        assert_eq!(page.entries.len(), 1);
        assert_eq!(
            page.entries[0].state,
            EntryState::Claimed,
            "claimed is read as claimed, never as delivered"
        );
    }
}
