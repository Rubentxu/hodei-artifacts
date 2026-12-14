//! The flow of the intents through the outbox, with spies.
//!
//! The outbox is the seam between saying and doing, and this file walks
//! it end to end: the intent that is said crosses to claimed, the
//! receipt says what became of it, and the resume picks up whatever a
//! crash left behind -- without ever doing the same effect twice. The
//! unknown receipt does NOT come back by itself: what is uncertain gets
//! reconciled, and only then does it return to the market.

use std::sync::{
    Arc,
    atomic::{AtomicUsize, Ordering},
};

use chrono::{Duration, Utc};
use hodei_reactive::behavior::GuardOutcome;
use hodei_reactive::events::{Event, EventKind, Subscription};
use hodei_reactive::execution::Budget;
use hodei_reactive::intent::{
    InMemoryIntentOutbox, Intent, IntentExecutor, IntentOrigin, IntentOutbox, Plan,
    PlanningBehavior, ReadScope, Receipt,
};
use hodei_reactive::reactions::{
    DecisionRequester, DomainIntentExecutor, ImpactedSubject, Reevaluation, SecurityCaseSink,
};
use hodei_reactive::runtime::{InMemoryExecutionStore, ReactiveRuntime};

/// The subject of the test intents.
const SUBJECT: &str = "hrn:hodei:artifacts:eu-west-1:acme:Artifact/app";

/// The behaviour that plans ONE re-evaluation intent: read and
/// say, and nothing more.
struct OneIntentPlanning;

#[async_trait::async_trait]
impl PlanningBehavior for OneIntentPlanning {
    fn name(&self) -> &str {
        "one_intent"
    }

    fn subscription(&self) -> Subscription {
        Subscription::to(EventKind::VulnerabilityAccepted)
    }

    fn guard(&self, _event: &Event) -> GuardOutcome {
        GuardOutcome::Pass
    }

    async fn plan(
        &self,
        event: &Event,
        scope: &ReadScope,
    ) -> Result<Plan, hodei_reactive::behavior::BehaviorError> {
        let intent = Intent::new(
            IntentOrigin::of(self.name(), event, &scope.origin.causation),
            scope.tenant.clone(),
            "decision_reevaluation",
            format!("decision:{}", scope.origin.event_id),
            scope.origin.event_id.clone(),
            serde_json::json!({"subject": SUBJECT, "reason": "vulnerability_impacted", "at": scope.at.to_rfc3339()}),
        );
        Ok(Plan {
            intents: vec![intent],
            events: Vec::new(),
        })
    }
}

/// The event that starts everything.
fn the_event() -> Event {
    Event::new(
        "evt-flow-1",
        EventKind::VulnerabilityAccepted,
        serde_json::json!({"advisory": "hrn:hodei:artifacts:eu-west-1:acme:Vulnerability/GHSA-1", "account": "acme"}),
        Utc::now(),
    )
}

/// What the spy executor answers, in order.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Answer {
    /// The first apply lands; the rest land too.
    Applied,
    /// The first apply fails with a retryable receipt; the rest land.
    FailsOnce,
    /// The first apply answers unknown; after the reconciliation, the
    /// world answers and the retry lands.
    UnknownOnce,
}

/// The spy executor: it counts the touches and answers what its mode
/// says, in the words of the receipts.
struct SpyExecutor {
    calls: AtomicUsize,
    answer: Answer,
}

impl SpyExecutor {
    fn with(answer: Answer) -> Arc<Self> {
        Arc::new(Self {
            calls: AtomicUsize::new(0),
            answer,
        })
    }

    fn touches(&self) -> usize {
        self.calls.load(Ordering::SeqCst)
    }
}

#[async_trait::async_trait]
impl IntentExecutor for SpyExecutor {
    async fn apply(&self, _intent: &Intent) -> Receipt {
        let nth = self.calls.fetch_add(1, Ordering::SeqCst);
        match self.answer {
            Answer::Applied => Receipt::Applied,
            Answer::FailsOnce => {
                if nth == 0 {
                    Receipt::Failed {
                        reason: "the sink is down".to_string(),
                        retryable: true,
                    }
                } else {
                    Receipt::Applied
                }
            }
            Answer::UnknownOnce => {
                if nth == 0 {
                    Receipt::Unknown {
                        reason: "the answer never came".to_string(),
                    }
                } else {
                    Receipt::Applied
                }
            }
        }
    }
}

/// The runtime with one planner, one spy executor, the outbox in memory
/// and the execution store in memory too.
fn the_runtime(answer: Answer) -> (ReactiveRuntime, Arc<SpyExecutor>, Arc<InMemoryIntentOutbox>) {
    let outbox = Arc::new(InMemoryIntentOutbox::empty());
    let executor = SpyExecutor::with(answer);
    let mut runtime =
        ReactiveRuntime::new(Arc::new(InMemoryExecutionStore::empty()), Budget::default())
            .with_tenant("acme");
    runtime.with_outbox(outbox.clone());
    runtime.register_planned(Arc::new(OneIntentPlanning), executor.clone());
    (runtime, executor, outbox)
}

/// The identity of the intent the planner states.
fn the_identity() -> String {
    "intent:one_intent:evt-flow-1:decision:evt-flow-1".to_string()
}

/// The intent crosses the outbox end to end: pending, claimed,
/// applied; and the same delivery twice does not touch it twice.
#[tokio::test]
async fn the_intent_crosses_the_outbox_and_lands_once() {
    let (runtime, executor, outbox) = the_runtime(Answer::Applied);

    let first = runtime
        .dispatch_planned(the_event(), Utc::now())
        .await
        .expect("el despacho corre");
    assert_eq!(first.applied.len(), 1, "el efecto se aplico");
    assert_eq!(
        outbox.state_of(&the_identity()),
        Some("applied".to_string()),
        "el intent quedo aplicado en el outbox"
    );

    // The redelivery of the same event: duplicate, no new touches.
    let second = runtime
        .dispatch_planned(the_event(), Utc::now())
        .await
        .expect("la reentrega corre");
    assert!(!second.duplicates.is_empty(), "la reentrega es duplicado");
    assert!(
        second.applied.is_empty(),
        "el efecto ya aplicado no se repite"
    );
    assert_eq!(executor.touches(), 1, "un intent, un toque, ni uno mas");
}

#[tokio::test]
async fn duplicate_delivery_recovers_only_its_recorded_pending_intents() {
    let (runtime, executor, outbox) = the_runtime(Answer::FailsOnce);
    let now = Utc::now();
    runtime.dispatch_planned(the_event(), now).await.unwrap();
    let mut unrelated = outbox
        .status(&the_identity())
        .await
        .unwrap()
        .unwrap()
        .intent;
    unrelated.identity = "unrelated".into();
    unrelated.origin.event.event_id = "another-event".into();
    outbox.put_pending(&unrelated).await.unwrap();

    let report = runtime.dispatch_planned(the_event(), now).await.unwrap();
    assert_eq!(report.applied.len(), 1);
    assert!(report.incomplete.is_empty());
    assert_eq!(executor.touches(), 2);
    assert_eq!(outbox.receipt_of(&the_identity()), Some(Receipt::Applied));
    assert_eq!(outbox.state_of("unrelated").as_deref(), Some("pending"));
    let repeated = runtime.dispatch_planned(the_event(), now).await.unwrap();
    assert_eq!(repeated.suppressed.len(), 1);
    assert_eq!(executor.touches(), 2);
}

#[tokio::test]
async fn duplicate_delivery_does_not_report_another_workers_live_claim_as_applied() {
    let (runtime, executor, outbox) = the_runtime(Answer::FailsOnce);
    let now = Utc::now();
    runtime.dispatch_planned(the_event(), now).await.unwrap();
    assert!(
        outbox
            .claim(
                &the_identity(),
                "another-worker",
                now + Duration::seconds(10),
                now
            )
            .await
            .unwrap()
            .is_some()
    );
    let report = runtime.dispatch_planned(the_event(), now).await.unwrap();
    assert_eq!(report.incomplete, vec![the_identity()]);
    assert!(report.applied.is_empty());
    assert!(report.suppressed.is_empty());
    assert_eq!(executor.touches(), 1);
    assert_eq!(outbox.state_of(&the_identity()).as_deref(), Some("claimed"));
    let recovered = runtime
        .dispatch_planned(the_event(), now + Duration::seconds(11))
        .await
        .unwrap();
    assert_eq!(recovered.applied.len(), 1);
    assert!(recovered.incomplete.is_empty());
}

#[tokio::test]
async fn duplicate_unknown_receipt_is_incomplete_and_never_blindly_retried() {
    let (runtime, executor, _) = the_runtime(Answer::UnknownOnce);
    let now = Utc::now();
    runtime.dispatch_planned(the_event(), now).await.unwrap();
    let report = runtime.dispatch_planned(the_event(), now).await.unwrap();
    assert_eq!(report.incomplete, vec![the_identity()]);
    assert!(report.suppressed.is_empty());
    assert_eq!(executor.touches(), 1);
}

/// The fall between saying and doing: the retryable receipt returns the intent
/// to the market, and the resume claims and applies it, without repeating the
/// effect.
#[tokio::test]
async fn a_crash_between_saying_and_doing_is_recovered_by_the_resume() {
    let (runtime, executor, outbox) = the_runtime(Answer::FailsOnce);
    let now = Utc::now();

    let report = runtime
        .dispatch_planned(the_event(), now)
        .await
        .expect("el despacho corre");
    assert!(report.applied.is_empty(), "el primer toque fallo");
    assert_eq!(
        outbox.state_of(&the_identity()),
        Some("pending".to_string()),
        "el fallo que se puede reintentar vuelve al mercado"
    );

    // The resumption: the pending intent is claimed and applied.
    let resumed = runtime
        .resume(now + Duration::seconds(1))
        .await
        .expect("la reanudacion corre");
    assert_eq!(resumed.applied.len(), 1, "el intent recuperado se aplico");
    assert_eq!(
        outbox.state_of(&the_identity()),
        Some("applied".to_string()),
        "el recibo de la reanudacion dice aplicado"
    );
    assert_eq!(
        executor.touches(),
        2,
        "dos toques: el que fallo y el que no"
    );
    assert_eq!(
        runtime.store().applied_effects().await.len(),
        1,
        "y el efecto es UNO: la clave de idempotencia manda"
    );
}

/// An outbox whose first `put_pending` is lost, like a crash right before
/// the intent is said; everything else is delegated.
struct LosesTheFirstSay {
    inner: Arc<InMemoryIntentOutbox>,
    said: AtomicUsize,
}

#[async_trait::async_trait]
impl IntentOutbox for LosesTheFirstSay {
    async fn status(
        &self,
        identity: &str,
    ) -> Result<Option<hodei_reactive::intent::IntentStatus>, String> {
        self.inner.status(identity).await
    }

    async fn put_pending(&self, intent: &Intent) -> Result<(), String> {
        if self.said.fetch_add(1, Ordering::SeqCst) == 0 {
            return Err("the process died before saying".to_string());
        }
        self.inner.put_pending(intent).await
    }

    async fn claim(
        &self,
        identity: &str,
        lease_owner: &str,
        lease_until: chrono::DateTime<Utc>,
        now: chrono::DateTime<Utc>,
    ) -> Result<Option<Intent>, String> {
        self.inner
            .claim(identity, lease_owner, lease_until, now)
            .await
    }

    async fn record_receipt(&self, identity: &str, receipt: &Receipt) -> Result<(), String> {
        self.inner.record_receipt(identity, receipt).await
    }

    async fn recover_pending(&self, now: chrono::DateTime<Utc>) -> Result<Vec<Intent>, String> {
        self.inner.recover_pending(now).await
    }

    async fn reconcile(&self, identity: &str) -> Result<(), String> {
        self.inner.reconcile(identity).await
    }
}

/// The plan is closed as Completed only AFTER its intents are said: a
/// failure to say leaves no Completed plan, so the repeated event plans
/// again, says the intent and the effect lands exactly once.
#[tokio::test]
async fn a_plan_is_not_completed_until_its_intents_are_said() {
    let inner = Arc::new(InMemoryIntentOutbox::empty());
    let outbox = Arc::new(LosesTheFirstSay {
        inner: inner.clone(),
        said: AtomicUsize::new(0),
    });
    let executor = SpyExecutor::with(Answer::Applied);
    let mut runtime =
        ReactiveRuntime::new(Arc::new(InMemoryExecutionStore::empty()), Budget::default())
            .with_tenant("acme");
    runtime.with_outbox(outbox);
    runtime.register_planned(Arc::new(OneIntentPlanning), executor.clone());

    let first = runtime
        .dispatch_planned(the_event(), Utc::now())
        .await
        .expect("the dispatch runs");
    assert!(
        first.applied.is_empty(),
        "nothing was said, nothing is done"
    );
    assert_eq!(inner.state_of(&the_identity()), None, "nothing was said");

    // The repeated event is NOT a duplicate: the plan was never completed.
    let second = runtime
        .dispatch_planned(the_event(), Utc::now())
        .await
        .expect("the repeated dispatch runs");
    assert!(second.duplicates.is_empty(), "the lost plan is replanned");
    assert_eq!(second.applied.len(), 1, "the effect is recovered");
    assert_eq!(inner.state_of(&the_identity()), Some("applied".to_string()));

    // And a third delivery is the duplicate it should be: still one touch.
    let third = runtime
        .dispatch_planned(the_event(), Utc::now())
        .await
        .expect("the third dispatch runs");
    assert!(!third.duplicates.is_empty());
    assert_eq!(executor.touches(), 1, "the effect lands exactly once");
}

/// The unknown does NOT come back by itself: the resume does not re-execute it, the
/// explicit reconciliation returns it to the market, and only then.
#[tokio::test]
async fn the_unknown_waits_for_the_reconcile() {
    let (runtime, executor, outbox) = the_runtime(Answer::UnknownOnce);
    let now = Utc::now();

    runtime
        .dispatch_planned(the_event(), now)
        .await
        .expect("el despacho corre");
    assert_eq!(
        outbox.state_of(&the_identity()),
        Some("unknown".to_string()),
        "el recibo dice que nadie sabe"
    );

    // The resume does NOT touch the unknown: re-executing over an uncertain
    // result is repeating the effect, and the idempotency key
    // forbade it.
    let _ = runtime
        .resume(now + Duration::seconds(1))
        .await
        .expect("el resume corre");
    assert_eq!(executor.touches(), 1, "lo desconocido no se reejecuta solo");
    assert_eq!(
        outbox.state_of(&the_identity()),
        Some("unknown".to_string()),
        "sigue desconocido"
    );

    // The reconciliation: someone looked at the real world, and NOW it comes back.
    outbox
        .reconcile(&the_identity())
        .await
        .expect("la reconciliacion entra");
    let resumed = runtime
        .resume(now + Duration::seconds(2))
        .await
        .expect("el resume tras reconciliar corre");
    assert_eq!(resumed.applied.len(), 1, "reconciliado, se aplica");
    assert_eq!(
        outbox.state_of(&the_identity()),
        Some("applied".to_string()),
        "el recibo final dice aplicado"
    );
    assert_eq!(
        runtime.store().applied_effects().await.len(),
        1,
        "el efecto, una vez"
    );
}

/// The executor that is not the intent's tenant refuses to touch: a
/// claim is not an identity.
#[tokio::test]
async fn an_executor_of_another_tenant_refuses_to_touch() {
    let cases = Arc::new(SpyCases::default());
    let decisions = Arc::new(SpyDecisions::default());
    let executor = DomainIntentExecutor::new(
        "acme",
        cases.clone() as Arc<dyn SecurityCaseSink>,
        decisions.clone() as Arc<dyn DecisionRequester>,
    );

    let event = the_event();
    let intent = Intent::new(
        IntentOrigin::of("one_intent", &event, std::slice::from_ref(&event.id)),
        "mallory",
        "decision_reevaluation",
        "decision:mallory",
        "evt-1",
        serde_json::json!({"subject": SUBJECT, "reason": "vulnerability_impacted"}),
    );

    let receipt = executor.apply(&intent).await;
    assert!(
        matches!(
            receipt,
            Receipt::Failed {
                retryable: false,
                ..
            }
        ),
        "un intent de otro tenant se rechaza sin reintento: {receipt:?}"
    );
    assert_eq!(
        decisions.requests.load(Ordering::SeqCst),
        0,
        "no se pidio decision alguna"
    );
    assert_eq!(
        cases.opens.load(Ordering::SeqCst),
        0,
        "no se abrio caso alguno"
    );
}

/// The security case the executor touches, with the intent's data:
/// advisory, impacted subjects and the moment of observation.
#[tokio::test]
async fn the_case_intent_opens_the_case_of_its_tenant() {
    let cases = Arc::new(SpyCases::default());
    let decisions = Arc::new(SpyDecisions::default());
    let executor = DomainIntentExecutor::new(
        "acme",
        cases.clone() as Arc<dyn SecurityCaseSink>,
        decisions.clone() as Arc<dyn DecisionRequester>,
    );

    let event = the_event();
    let intent = Intent::new(
        IntentOrigin::of(
            "vulnerability_impact",
            &event,
            std::slice::from_ref(&event.id),
        ),
        "acme",
        "security_case",
        "case:GHSA-1",
        "evt-flow-1",
        serde_json::json!({
            "advisory": "hrn:hodei:artifacts:eu-west-1:acme:Vulnerability/GHSA-1",
            "at": Utc::now().to_rfc3339(),
            "impacted": [{"subject": SUBJECT, "deployment": null, "depth": 1}],
        }),
    );

    let receipt = executor.apply(&intent).await;
    assert_eq!(receipt, Receipt::Applied, "el caso se abrio: {receipt:?}");
    assert_eq!(cases.opens.load(Ordering::SeqCst), 1);
    assert_eq!(decisions.requests.load(Ordering::SeqCst), 0);
}

/// The case sink that counts what it touches.
#[derive(Default)]
struct SpyCases {
    opens: AtomicUsize,
}

#[async_trait::async_trait]
impl SecurityCaseSink for SpyCases {
    async fn open_or_update(
        &self,
        _advisory: &str,
        _impacted: &[ImpactedSubject],
        _now: chrono::DateTime<chrono::Utc>,
    ) -> Result<String, String> {
        self.opens.fetch_add(1, Ordering::SeqCst);
        Ok("case-1".to_string())
    }
}

/// A lost acknowledgement before or after its durable commit.
struct LostAck {
    inner: InMemoryIntentOutbox,
    receipts: AtomicUsize,
    commit_before_error: bool,
}

#[async_trait::async_trait]
impl IntentOutbox for LostAck {
    async fn status(
        &self,
        identity: &str,
    ) -> Result<Option<hodei_reactive::intent::IntentStatus>, String> {
        self.inner.status(identity).await
    }

    async fn put_pending(&self, intent: &Intent) -> Result<(), String> {
        self.inner.put_pending(intent).await
    }

    async fn claim(
        &self,
        identity: &str,
        owner: &str,
        until: chrono::DateTime<Utc>,
        now: chrono::DateTime<Utc>,
    ) -> Result<Option<Intent>, String> {
        self.inner.claim(identity, owner, until, now).await
    }

    async fn record_receipt(&self, identity: &str, receipt: &Receipt) -> Result<(), String> {
        if self.receipts.fetch_add(1, Ordering::SeqCst) == 0 {
            if self.commit_before_error {
                self.inner.record_receipt(identity, receipt).await?;
            }
            return Err("acknowledgement lost".to_string());
        }
        self.inner.record_receipt(identity, receipt).await
    }

    async fn recover_pending(&self, now: chrono::DateTime<Utc>) -> Result<Vec<Intent>, String> {
        self.inner.recover_pending(now).await
    }

    async fn reconcile(&self, identity: &str) -> Result<(), String> {
        self.inner.reconcile(identity).await
    }
}

#[tokio::test]
async fn an_unconfirmed_ack_is_not_an_applied_or_suppressed_effect() {
    for commit_before_error in [false, true] {
        let outbox = Arc::new(LostAck {
            inner: InMemoryIntentOutbox::empty(),
            receipts: AtomicUsize::new(0),
            commit_before_error,
        });
        let executor = SpyExecutor::with(Answer::Applied);
        let mut runtime =
            ReactiveRuntime::new(Arc::new(InMemoryExecutionStore::empty()), Budget::default())
                .with_tenant("acme");
        runtime.with_outbox(outbox);
        runtime.register_planned(Arc::new(OneIntentPlanning), executor);
        let report = runtime
            .dispatch_planned(the_event(), Utc::now())
            .await
            .unwrap();
        assert!(
            report.applied.is_empty(),
            "an error is not an acknowledged application"
        );
        assert!(report.suppressed.is_empty());
        assert!(report.executions.iter().any(|record| matches!(
            record.outcome,
            hodei_reactive::execution::ExecutionOutcome::Failed { .. }
        )));
    }
}

#[tokio::test]
async fn a_completed_plan_redelivery_recovers_only_its_persisted_intent() {
    let (runtime, executor, outbox) = the_runtime(Answer::FailsOnce);
    let now = Utc::now();
    runtime.dispatch_planned(the_event(), now).await.unwrap();
    assert_eq!(outbox.state_of(&the_identity()).as_deref(), Some("pending"));
    let report = runtime
        .dispatch_planned(the_event(), now + Duration::seconds(1))
        .await
        .unwrap();
    assert_eq!(
        report.applied.len(),
        1,
        "Completed certifies the plan, not its effect"
    );
    assert_eq!(executor.touches(), 2);
    assert_eq!(outbox.receipt_of(&the_identity()), Some(Receipt::Applied));
}

#[tokio::test]
async fn a_lost_ack_recovers_without_reexecuting_the_persisted_effect() {
    for commit_before_error in [false, true] {
        let outbox = Arc::new(LostAck {
            inner: InMemoryIntentOutbox::empty(),
            receipts: AtomicUsize::new(0),
            commit_before_error,
        });
        let store = Arc::new(InMemoryExecutionStore::empty());
        let executor = SpyExecutor::with(Answer::Applied);
        let now = Utc::now();
        let mut runtime =
            ReactiveRuntime::new(store.clone(), Budget::default()).with_tenant("acme");
        runtime.with_outbox(outbox.clone());
        runtime.register_planned(Arc::new(OneIntentPlanning), executor.clone());
        let first = runtime.dispatch_planned(the_event(), now).await.unwrap();
        assert!(first.applied.is_empty());
        drop(runtime);
        let mut restored = ReactiveRuntime::new(store, Budget::default()).with_tenant("acme");
        restored.with_outbox(outbox.clone());
        restored.register_planned(Arc::new(OneIntentPlanning), executor.clone());
        restored.resume(now + Duration::seconds(61)).await.unwrap();
        let duplicate = restored
            .dispatch_planned(the_event(), now + Duration::seconds(62))
            .await
            .unwrap();
        assert_eq!(duplicate.suppressed.len(), 1);
        assert_eq!(
            executor.touches(),
            1,
            "recovering an ACK must not replay its persisted effect"
        );
        assert_eq!(
            outbox.inner.receipt_of(&the_identity()),
            Some(Receipt::Applied)
        );
    }
}

struct CountingPlanner(Arc<AtomicUsize>);

#[async_trait::async_trait]
impl PlanningBehavior for CountingPlanner {
    fn name(&self) -> &str {
        "one_intent"
    }
    fn subscription(&self) -> Subscription {
        OneIntentPlanning.subscription()
    }
    fn guard(&self, event: &Event) -> GuardOutcome {
        OneIntentPlanning.guard(event)
    }
    async fn plan(
        &self,
        event: &Event,
        scope: &ReadScope,
    ) -> Result<Plan, hodei_reactive::behavior::BehaviorError> {
        self.0.fetch_add(1, Ordering::SeqCst);
        OneIntentPlanning.plan(event, scope).await
    }
}

#[tokio::test]
async fn duplicate_recovery_does_not_replan_drain_another_queue_or_take_a_live_claim() {
    let outbox = Arc::new(InMemoryIntentOutbox::empty());
    let store = Arc::new(InMemoryExecutionStore::empty());
    let planned = Arc::new(AtomicUsize::new(0));
    let executor = SpyExecutor::with(Answer::FailsOnce);
    let mut runtime = ReactiveRuntime::new(store, Budget::default()).with_tenant("acme");
    runtime.with_outbox(outbox.clone());
    runtime.register_planned(Arc::new(CountingPlanner(planned.clone())), executor.clone());
    let now = Utc::now();
    runtime.dispatch_planned(the_event(), now).await.unwrap();
    let other_event = Event::new(
        "unrelated",
        EventKind::VulnerabilityAccepted,
        serde_json::json!({}),
        now,
    );
    let other = OneIntentPlanning
        .plan(
            &other_event,
            &ReadScope {
                tenant: "acme".into(),
                origin: hodei_reactive::intent::EventOrigin::new(
                    other_event.id.clone(),
                    vec![other_event.id.clone()],
                ),
                at: now,
            },
        )
        .await
        .unwrap()
        .intents
        .remove(0);
    outbox.put_pending(&other).await.unwrap();
    outbox
        .claim(
            &the_identity(),
            "another-worker",
            now + Duration::seconds(120),
            now,
        )
        .await
        .unwrap()
        .unwrap();
    let live = runtime
        .dispatch_planned(the_event(), now + Duration::seconds(1))
        .await
        .unwrap();
    assert!(live.applied.is_empty() && live.suppressed.is_empty());
    assert_eq!(executor.touches(), 1);
    outbox
        .record_receipt(
            &the_identity(),
            &Receipt::Unknown {
                reason: "uncertain effect".into(),
            },
        )
        .await
        .unwrap();
    let unknown = runtime
        .dispatch_planned(the_event(), now + Duration::seconds(2))
        .await
        .unwrap();
    assert!(unknown.applied.is_empty() && unknown.suppressed.is_empty());
    assert_eq!(executor.touches(), 1);
    outbox.reconcile(&the_identity()).await.unwrap();
    assert_eq!(
        runtime
            .dispatch_planned(the_event(), now + Duration::seconds(3))
            .await
            .unwrap()
            .applied
            .len(),
        1
    );
    assert_eq!(outbox.state_of(&other.identity).as_deref(), Some("pending"));
    assert_eq!(planned.load(Ordering::SeqCst), 1);
    assert_eq!(executor.touches(), 2);
}

struct ReclaimedDuringApply {
    outbox: Arc<InMemoryIntentOutbox>,
    now: chrono::DateTime<Utc>,
    calls: AtomicUsize,
}
#[async_trait::async_trait]
impl IntentExecutor for ReclaimedDuringApply {
    async fn apply(&self, intent: &Intent) -> Receipt {
        self.calls.fetch_add(1, Ordering::SeqCst);
        self.outbox
            .claim(
                &intent.identity,
                "replacement",
                self.now + Duration::seconds(121),
                self.now + Duration::seconds(61),
            )
            .await
            .unwrap()
            .unwrap();
        Receipt::Applied
    }
}

#[tokio::test]
async fn an_observed_replacement_claim_cannot_be_certified_as_completed_by_the_old_worker() {
    let now = Utc::now();
    let outbox = Arc::new(InMemoryIntentOutbox::empty());
    let executor = Arc::new(ReclaimedDuringApply {
        outbox: outbox.clone(),
        now,
        calls: AtomicUsize::new(0),
    });
    let mut runtime =
        ReactiveRuntime::new(Arc::new(InMemoryExecutionStore::empty()), Budget::default())
            .with_tenant("acme");
    runtime.with_outbox(outbox.clone());
    runtime.register_planned(Arc::new(OneIntentPlanning), executor.clone());
    let report = runtime.dispatch_planned(the_event(), now).await.unwrap();
    assert!(report.applied.is_empty() && report.suppressed.is_empty());
    assert!(report.executions.iter().any(|record| record.is_failure()));
    assert_eq!(outbox.state_of(&the_identity()).as_deref(), Some("claimed"));
    let recovered = runtime.resume(now + Duration::seconds(122)).await.unwrap();
    assert_eq!(recovered.suppressed.len(), 1);
    assert_eq!(executor.calls.load(Ordering::SeqCst), 1);
    assert_eq!(outbox.receipt_of(&the_identity()), Some(Receipt::Applied));
}

/// The decision requester that counts what it touches.
#[derive(Default)]
struct SpyDecisions {
    requests: AtomicUsize,
}

#[async_trait::async_trait]
impl DecisionRequester for SpyDecisions {
    async fn request_reevaluation(&self, _request: Reevaluation) -> Result<String, String> {
        self.requests.fetch_add(1, Ordering::SeqCst);
        Ok("dec-1".to_string())
    }
}
