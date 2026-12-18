//! Delivery contract for the decision-to-result link (HSP-577,
//! AC#2/#3/#4/#6), exercised against the simulated Audit Trail
//! receiver. The real Audit Trail service is NOT_RUN: this receiver
//! proves the reception semantics (idempotent by `event_id`, distinct
//! `decision_id`, bounded observable outbox, permitted queries) at the
//! port boundary the real adapter must implement.

use chrono::{DateTime, Utc};
use hodei_audit::{
    AuditContext, AuditDispatcher, AuditError, AuditEvent, AuditOutbox, AuditQueryPermit,
    AuditResult, AuditSink, EntryState, InMemoryAuditOutbox, InMemoryAuditSink, OutboxAlarmLevel,
    ResourceIdentity, ResourceIdentityOrigin, SimulatedAuditTrail,
};

const CANARY: &str = "CANARY-SECRET-51ab";
const NOW: i64 = 1_700_000_000;

fn moment() -> DateTime<Utc> {
    DateTime::from_timestamp(NOW, 0).expect("the moment")
}

fn event(event_id: &str) -> AuditEvent {
    AuditEvent::new(
        event_id,
        AuditContext::new("hrn:hodei:iam::acme:User/alice", "acme", "corr-1"),
        moment(),
        "publish",
        "hrn:hodei:artifacts:eu:acme:repository/releases",
        Some("sha256:00".to_string()),
        AuditResult::Allowed,
    )
}

#[test]
fn decision_and_event_are_distinct_and_consultable_at_the_receiver() {
    let trail = SimulatedAuditTrail::new();
    let confirmed = event("evt-100").with_decision_id("dec-100");
    trail.record(&confirmed).expect("first delivery receives");

    // The receiver consults by either id, and the ids stay distinct:
    // the event confirms the decision; it is not the decision.
    assert_ne!(confirmed.event_id, "dec-100");
    assert_eq!(trail.get("evt-100"), Some(confirmed.clone()));
    assert_eq!(trail.by_decision_id("dec-100"), vec![confirmed.clone()]);
    assert!(trail.by_decision_id("evt-100").is_empty());

    // An event with no bound decision confirms nothing in particular
    // and says so: it appears under no decision lookup.
    let unbound = event("evt-101");
    trail.record(&unbound).expect("unbound event receives");
    assert_eq!(unbound.decision_id, None);
    assert_eq!(trail.by_decision_id("dec-100").len(), 1);
}

#[test]
fn duplicate_remote_delivery_has_no_double_effect() {
    let trail = SimulatedAuditTrail::new();
    let event = event("evt-dup").with_decision_id("dec-dup");
    trail.record(&event).expect("first delivery");
    trail
        .record(&event)
        .expect("duplicate delivery is tolerated");
    trail
        .record(&event)
        .expect("third delivery still tolerated");
    assert_eq!(trail.len(), 1, "one fact, one logical effect");

    // Same event_id, different fact: contradiction, refused
    // observably, and the error echoes no event content.
    let conflicting = AuditEvent::new(
        "evt-dup",
        AuditContext::new("hrn:hodei:iam::acme:User/mallory", "acme", "corr-2"),
        moment(),
        "publish",
        CANARY,
        None,
        AuditResult::Allowed,
    )
    .with_decision_id("dec-dup");
    let error = trail
        .record(&conflicting)
        .expect_err("contradiction refused");
    assert!(
        !error.to_string().contains(CANARY) && !format!("{error:?}").contains(CANARY),
        "error detail must not echo event content: {error}"
    );
    assert_eq!(trail.len(), 1, "the original fact stands");
    assert_eq!(trail.get("evt-dup"), Some(event));

    // The in-memory sink follows the same reception semantics: a
    // same-fact redelivery is tolerated, a same-id different fact is
    // refused observably instead of being silently swallowed.
    let memory = InMemoryAuditSink::new();
    // Built directly: the `event` binding above shadows the helper fn.
    let local = AuditEvent::new(
        "evt-local-dup",
        AuditContext::new("hrn:hodei:iam::acme:User/alice", "acme", "corr-1"),
        moment(),
        "publish",
        "hrn:hodei:artifacts:eu:acme:repository/releases",
        Some("sha256:00".to_string()),
        AuditResult::Allowed,
    )
    .with_decision_id("dec-local-dup");
    memory.record(&local).expect("first delivery records");
    memory
        .record(&local)
        .expect("same-fact redelivery is tolerated");
    assert_eq!(memory.events(), vec![local.clone()]);
    let conflicting_local = AuditEvent::new(
        "evt-local-dup",
        AuditContext::new("hrn:hodei:iam::acme:User/mallory", "acme", "corr-9"),
        moment(),
        "publish",
        CANARY,
        None,
        AuditResult::Allowed,
    )
    .with_decision_id("dec-local-dup");
    let refused = memory
        .record(&conflicting_local)
        .expect_err("the in-memory sink refuses a contradiction too");
    assert!(
        !refused.to_string().contains(CANARY) && !format!("{refused:?}").contains(CANARY),
        "error detail must not echo event content: {refused}"
    );
    assert_eq!(
        memory.events(),
        vec![local],
        "the original fact stands in the in-memory sink"
    );
}

#[test]
fn historical_identity_is_preserved_without_silent_conversion() {
    // Audit Trail historical layout (tenant:region). The canonical
    // adaptation is the caller's explicit decision via hodei-hrn; this
    // type guarantees the original survives whatever they decide.
    let historical = "hrn:hodei:artifacts:acme:eu:repository/releases";
    let ambiguous = ResourceIdentity::from_historical(historical, None);
    assert_eq!(ambiguous.historical_original.as_deref(), Some(historical));
    assert_eq!(ambiguous.canonical, None);
    assert_eq!(
        ambiguous.origin,
        ResourceIdentityOrigin::AuditTrailHistorical
    );

    let adapted = ResourceIdentity::from_historical(
        historical,
        Some("hrn:hodei:artifacts:eu:acme:repository/releases".to_string()),
    );
    assert_eq!(adapted.historical_original.as_deref(), Some(historical));
    assert_eq!(
        adapted.canonical.as_deref(),
        Some("hrn:hodei:artifacts:eu:acme:repository/releases")
    );

    // The `global` trap: normalizing an absent region in silence would
    // change the represented resource. It stays unadapted here.
    let with_global = "hrn:hodei:artifacts:acme:global:repository/releases";
    let identity = ResourceIdentity::from_historical(with_global, None);
    assert_eq!(identity.historical_original.as_deref(), Some(with_global));
    assert_eq!(identity.canonical, None);

    // Canonical identities carry one representation and say so.
    let canonical = ResourceIdentity::canonical("hrn:hodei:artifacts:eu:acme:repository/x");
    assert_eq!(canonical.origin, ResourceIdentityOrigin::Canonical);
    assert_eq!(canonical.historical_original, None);

    // Attached to an event, the identity participates in same-fact
    // comparison: same event_id with another identity is another fact.
    let trail = SimulatedAuditTrail::new();
    let first = event("evt-id").with_resource_identity(ambiguous.clone());
    trail.record(&first).expect("first identity receives");
    let second = event("evt-id").with_resource_identity(adapted);
    assert!(
        trail.record(&second).is_err(),
        "changed identity is a contradiction"
    );
}

#[tokio::test]
async fn bounded_outbox_refuses_observably_and_frees_on_delivery() {
    let outbox = InMemoryAuditOutbox::with_capacity(2);
    outbox
        .put_pending(&event("evt-a"))
        .await
        .expect("first fits");
    outbox
        .put_pending(&event("evt-b"))
        .await
        .expect("second fits");

    // Re-stating a known fact changes no count and is always allowed.
    outbox
        .put_pending(&event("evt-a"))
        .await
        .expect("duplicate statement is not new admission");

    // The third distinct event is refused with a typed, observable
    // error — never a silent drop.
    let refused = outbox.put_pending(&event("evt-c")).await;
    assert_eq!(refused, Err(AuditError::QueueFull { limit: 2 }));

    let status = outbox.status(moment()).await.expect("status reads");
    assert_eq!(status.queue.waiting, 2);
    assert_eq!(status.capacity, Some(2));
    assert!(status.full);
    assert_eq!(status.alarm, OutboxAlarmLevel::Critical);
    assert!(
        status.adapter_capability.contains("not durable"),
        "capability is declared, not dressed up: {}",
        status.adapter_capability
    );

    // Delivering one frees a slot; the alarm clears.
    let trail = SimulatedAuditTrail::new();
    let dispatcher = AuditDispatcher::new(
        std::sync::Arc::new(outbox.clone()),
        std::sync::Arc::new(trail),
    )
    .with_budget(1);
    let report = dispatcher
        .dispatch_pending("worker-1", moment())
        .await
        .expect("dispatch runs");
    assert_eq!(report.delivered.len(), 1);
    let status = outbox.status(moment()).await.expect("status reads");
    assert!(!status.full);
    assert_eq!(status.alarm, OutboxAlarmLevel::Ok);
    outbox
        .put_pending(&event("evt-c"))
        .await
        .expect("freed slot admits again");
}

#[tokio::test]
async fn dispatch_to_the_simulated_receiver_is_idempotent_end_to_end() {
    let outbox = InMemoryAuditOutbox::empty();
    let confirmed = event("evt-e2e").with_decision_id("dec-e2e");
    outbox.put_pending(&confirmed).await.expect("stated");

    let trail = SimulatedAuditTrail::new();
    let dispatcher = AuditDispatcher::new(
        std::sync::Arc::new(outbox.clone()),
        std::sync::Arc::new(trail.clone()),
    );

    // A crash between delivery and mark leaves the entry claimed; its
    // lease expires and redelivery carries the same event_id. The
    // receiver must still hold exactly one fact.
    let first = dispatcher
        .dispatch_pending("worker-1", moment())
        .await
        .expect("first pass");
    assert_eq!(first.delivered, vec!["evt-e2e".to_string()]);
    let second = dispatcher
        .dispatch_pending("worker-1", moment())
        .await
        .expect("second pass");
    assert!(second.is_empty(), "nothing waits after delivery");
    assert_eq!(trail.len(), 1);
    assert_eq!(trail.by_decision_id("dec-e2e"), vec![confirmed]);

    let entry = outbox
        .entry("evt-e2e")
        .await
        .expect("entry reads")
        .expect("stated");
    assert_eq!(entry.state, EntryState::Delivered);
}

#[tokio::test]
async fn audit_queries_require_a_permit_and_errors_carry_no_canary() {
    let trail = SimulatedAuditTrail::new();
    trail
        .record(&event("evt-q").with_decision_id("dec-q"))
        .expect("received");

    // No permit, no answer: minting from a non-allowing outcome fails
    // before any lookup runs.
    let denied = AuditQueryPermit::from_gate_outcome(false);
    assert_eq!(denied, Err(AuditError::PermissionDenied));
    assert!(
        !denied.unwrap_err().to_string().contains(CANARY),
        "the denial carries no event content"
    );

    let permit = AuditQueryPermit::from_gate_outcome(true).expect("allow mints");
    let by_decision = trail
        .query_by_decision_id(&permit, "dec-q")
        .expect("permitted query runs");
    assert_eq!(by_decision.len(), 1);
    assert_eq!(by_decision[0].event_id, "evt-q");
    let by_event = trail
        .query_by_event_id(&permit, "evt-q")
        .expect("permitted query runs")
        .expect("the event is there");
    assert_eq!(by_event.decision_id.as_deref(), Some("dec-q"));

    // Outbox history follows the same rule at its port.
    let outbox = InMemoryAuditOutbox::empty();
    outbox.put_pending(&event("evt-h")).await.expect("stated");
    let page = outbox
        .history_gated(&permit, "acme", None, 10)
        .await
        .expect("permitted history runs");
    assert_eq!(page.entries.len(), 1);
    assert_eq!(page.entries[0].event.event_id, "evt-h");
}
