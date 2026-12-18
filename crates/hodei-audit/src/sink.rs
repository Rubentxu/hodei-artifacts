//! The sink: where the event goes when it is delivered.
//!
//! The sink is the **delivery boundary**. What lies on the other side may
//! be a `tracing` (lost with the process) or a durable store
//! (not lost). The contract promises neither: it promises that
//! the sink says whether the delivery happened, and that is why a failed sink can be
//! told apart from a delivery that did happen.
//!
//! # Idempotency belongs to the contract
//!
//! An event may arrive twice: a crash between delivery and the
//! mark leaves the event pending and it is delivered again. That is why
//! `event_id` is the idempotency key, and the sink **must** treat it
//! as such: delivering the same event twice is one logical effect, not
//! two. A sink that does not deduplicate breaks the contract, and the dispatcher
//! cannot know whether it complies.
//!
//! And it is worth saying exactly where the logical effect lies: **in the
//! audit store**, which is where the event is recorded. A
//! `tracing` is a diagnostic projection, and a log is append-only:
//! a redelivery writing it twice is not a duplicated fact, it is
//! one extra line in a log. The audit store, on the other hand, has
//! to keep the event **by its `event_id`**, and then two deliveries
//! of the same event are one record.
//!
//! What the outbox guarantees is the half that is its own: the redelivery
//! carries **the same** `event_id`, so a conforming sink
//! recognizes it.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use thiserror::Error;

use crate::event::AuditEvent;

/// What can fail at the audit boundary.
///
/// The two failures are distinct and are told apart: the failed sink is a
/// delivery that did **not** happen, and the store that does not respond is a fact
/// that **could not be checked**. Neither of them is a delivery.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
#[non_exhaustive]
pub enum AuditError {
    /// The sink could not record the event.
    #[error("audit sink unavailable")]
    Unavailable,
    /// The outbox store could not respond.
    #[error("the audit outbox is unavailable: {detail}")]
    StoreUnavailable {
        /// What the store said. Details built by this crate never echo
        /// event content (actor, resource, action): an error string is
        /// a log line waiting to happen, and a credential-shaped
        /// content field must not ride it (CTR-19).
        detail: String,
    },
    /// The bounded outbox refused a new event because its waiting
    /// queue is full. The event was *not* accepted; the caller sees
    /// this error instead of a silent drop, and the queue status
    /// (`OutboxStatus`) shows the alarm. Mandatory-audit operations
    /// block on this rather than proceeding unaudited.
    #[error("audit outbox queue full: waiting limit {limit} reached; event not accepted")]
    QueueFull {
        /// The declared waiting limit that was reached.
        limit: usize,
    },
    /// An audit query was attempted without a permitting gate
    /// decision. Queries are answers about who did what; they are
    /// not public reads (HSP-577, AC#6).
    #[error("audit query not permitted")]
    PermissionDenied,
}

/// Where an audit event goes.
///
/// Implementations **do not receive credentials**: the event no longer
/// carries them, and an implementation that asked for them would ask for them by another
/// path.
///
/// The contract demands two things:
///
/// - **Say whether the delivery happened.** An `Err` means it did not happen, and
///   never "maybe": whoever receives the error must be able to leave the
///   event pending.
/// - **Treat `event_id` as the idempotency key.** Delivering the same
///   event twice is one logical effect.
pub trait AuditSink: Send + Sync {
    /// Records the event.
    fn record(&self, event: &AuditEvent) -> Result<(), AuditError>;
}

/// The default sink: structured fields in `tracing`.
///
/// It is **best effort**: it is lost with the process. Whoever needs durability
/// injects another sink; the boundary is the same.
///
/// It is **not the audit store**: it is a diagnostic projection. It does not
/// deduplicate, because a log is append-only and an extra line is not a
/// duplicated fact. The logical effect — the record of the event — belongs to the
/// audit store, which has to key by `event_id`.
pub struct TracingAuditSink;

impl AuditSink for TracingAuditSink {
    fn record(&self, event: &AuditEvent) -> Result<(), AuditError> {
        tracing::info!(
            audit.event_id = %event.event_id,
            audit.correlation_id = %event.correlation_id(),
            audit.timestamp = %event.timestamp,
            audit.actor = %event.actor(),
            audit.tenant = %event.tenant(),
            audit.action = %event.action,
            audit.resource = %event.resource,
            audit.digest = ?event.digest,
            audit.result = %event.result,
            audit.decision_id = ?event.decision_id,
            "security audit event"
        );
        Ok(())
    }
}

/// The in-memory sink, for tests and local verification.
///
/// Deduplicates by `event_id`: delivering the same event twice is one
/// event, and the same `event_id` carrying a different fact is refused
/// as a contradiction, exactly like [`SimulatedAuditTrail`]. This is
/// what makes "a redelivery produces exactly one logical effect" a
/// **measurement** and not a promise.
#[derive(Debug, Clone, Default)]
pub struct InMemoryAuditSink {
    events: Arc<Mutex<Vec<AuditEvent>>>,
}

impl InMemoryAuditSink {
    /// A sink with nothing in it.
    pub fn new() -> Self {
        Self::default()
    }

    /// The recorded events, in the order they were recorded.
    pub fn events(&self) -> Vec<AuditEvent> {
        self.events.lock().expect("audit lock").clone()
    }

    /// How many events there are.
    pub fn len(&self) -> usize {
        self.events.lock().expect("audit lock").len()
    }

    /// Whether there are no events.
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

impl AuditSink for InMemoryAuditSink {
    fn record(&self, event: &AuditEvent) -> Result<(), AuditError> {
        let mut events = self.events.lock().expect("audit lock");
        match events.iter().find(|seen| seen.event_id == event.event_id) {
            // The same fact twice is one logical effect.
            Some(seen) if seen.same_fact(event) => Ok(()),
            // Same id, different fact: a contradiction, refused
            // observably like the simulated receiver below; the
            // detail carries no event content.
            Some(_) => Err(AuditError::StoreUnavailable {
                detail: "event id already received with a different fact".to_string(),
            }),
            None => {
                events.push(event.clone());
                Ok(())
            }
        }
    }
}

/// The sink that fails; it serves to test that an audit failure does not
/// corrupt the decision and that the event is **not** considered delivered.
#[derive(Debug, Clone, Default)]
pub struct FailingAuditSink {
    attempts: Arc<std::sync::atomic::AtomicUsize>,
}

impl FailingAuditSink {
    /// A sink that always fails.
    pub fn new() -> Self {
        Self::default()
    }

    /// How many attempts it has received.
    pub fn attempts(&self) -> usize {
        self.attempts.load(std::sync::atomic::Ordering::SeqCst)
    }
}

impl AuditSink for FailingAuditSink {
    fn record(&self, _event: &AuditEvent) -> Result<(), AuditError> {
        self.attempts
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        Err(AuditError::Unavailable)
    }
}

/// Token that an audit query was permitted by the gate. Minted only
/// from a gate outcome (`from_gate_outcome`): query surfaces take this
/// token instead of a bare bool so the permission check cannot be
/// skipped by forgetting a parameter, and a refused mint is itself the
/// observable denial. In-process scope: the token proves the check ran
/// in this process; a real Audit Trail enforces the same rule at its
/// own boundary (NOT_RUN here).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AuditQueryPermit {
    _sealed: (),
}

impl AuditQueryPermit {
    /// Mint from a gate decision's `allows_access`. Anything but an
    /// allow — deny, indeterminate, absent — mints nothing.
    pub fn from_gate_outcome(allows_access: bool) -> Result<Self, AuditError> {
        if allows_access {
            Ok(Self { _sealed: () })
        } else {
            Err(AuditError::PermissionDenied)
        }
    }
}

/// Declared capability of [`SimulatedAuditTrail`]. Stated on the type so
/// no consumer can mistake the simulated receiver for the real Audit
/// Trail service or for a durable store (CTR-18).
pub const SIMULATED_AUDIT_TRAIL_CAPABILITY: &str = "process-local simulated Audit Trail receiver; deduplicates by event_id; not durable and not the real Audit Trail service";

/// The simulated remote receiver: the receiving end of the delivery
/// contract, standing in for the Audit Trail service (propietary repo,
/// not in this workspace; real delivery is NOT_RUN). It stores each
/// fact once, keyed by `event_id`:
///
/// - redelivering the same fact under the same `event_id` succeeds
///   without a second logical effect (duplicate-tolerant reception);
/// - the same `event_id` carrying a *different* fact is a
///   contradiction, refused observably — never silently merged and
///   never echoed into the error detail;
/// - queries require an [`AuditQueryPermit`] and consult by event id
///   or by the decision the event confirms.
#[derive(Debug, Clone, Default)]
pub struct SimulatedAuditTrail {
    events: Arc<Mutex<HashMap<String, AuditEvent>>>,
}

impl SimulatedAuditTrail {
    /// An empty receiver.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// How many distinct facts have been received.
    #[must_use]
    pub fn len(&self) -> usize {
        self.events.lock().expect("audit lock").len()
    }

    /// Whether nothing has been received.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// The fact received under `event_id`, if any. Trusted in-process
    /// inspection (tests, composition); request-reachable queries go
    /// through the permitted variants below.
    #[must_use]
    pub fn get(&self, event_id: &str) -> Option<AuditEvent> {
        self.events
            .lock()
            .expect("audit lock")
            .get(event_id)
            .cloned()
    }

    /// Every fact confirming `decision_id`, ordered by event id.
    /// Distinct events may confirm the same decision (retries of the
    /// business operation); the decision itself is one fact, the
    /// confirmations are others.
    #[must_use]
    pub fn by_decision_id(&self, decision_id: &str) -> Vec<AuditEvent> {
        let events = self.events.lock().expect("audit lock");
        let mut found: Vec<AuditEvent> = events
            .values()
            .filter(|event| event.decision_id.as_deref() == Some(decision_id))
            .cloned()
            .collect();
        found.sort_by(|left, right| left.event_id.cmp(&right.event_id));
        found
    }

    /// Permitted lookup by event id.
    pub fn query_by_event_id(
        &self,
        _permit: &AuditQueryPermit,
        event_id: &str,
    ) -> Result<Option<AuditEvent>, AuditError> {
        Ok(self.get(event_id))
    }

    /// Permitted lookup of every fact confirming one decision.
    pub fn query_by_decision_id(
        &self,
        _permit: &AuditQueryPermit,
        decision_id: &str,
    ) -> Result<Vec<AuditEvent>, AuditError> {
        Ok(self.by_decision_id(decision_id))
    }
}

impl AuditSink for SimulatedAuditTrail {
    fn record(&self, event: &AuditEvent) -> Result<(), AuditError> {
        let mut events = self.events.lock().expect("audit lock");
        match events.get(&event.event_id) {
            // Duplicate delivery of the same fact: one logical effect.
            Some(seen) if seen.same_fact(event) => Ok(()),
            // Same id, different fact: a contradiction. Refused
            // observably; the detail carries no event content.
            Some(_) => Err(AuditError::StoreUnavailable {
                detail: "event id already received with a different fact".to_string(),
            }),
            None => {
                events.insert(event.event_id.clone(), event.clone());
                Ok(())
            }
        }
    }
}
