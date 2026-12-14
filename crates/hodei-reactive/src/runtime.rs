//! The runtime of the reactions.
//!
//! The runtime does four things and nothing more: **subscribe**, **guard**,
//! **record** and **bound**. It does not decide what a reaction means, and
//! it does not have a language in which to say it.
//!
//! That is the conclusion of SPIKE-006, and it can be written in full:
//!
//! - **Subscribe**: a registry of behaviours, each with what it is
//!   interested in. It is a registry and not a plan.
//! - **Guard**: the condition is checked, and if it is not met the
//!   reaction does not run and the reason is left in the trace.
//! - **Record**: the execution is durable, with its causation chain,
//!   its attempt count and its trace.
//! - **Bound**: a budget cuts the chain when it is exceeded, and the
//!   cut is left in the trace.
//!
//! What an ordinary event handler does NOT have, and why the
//! minimal runtime is indeed needed: idempotency by key, the loop budget,
//! the durable trace and reconstruction without repeating the
//! external effects. An ordinary handler is a function call:
//! it has no key, no budget, and no trace that survives a
//! restart. And the milestone's exit gate asks for it literally: "observable,
//! bounded, idempotent and reconstructible".

use std::sync::Arc;

use chrono::{DateTime, Utc};

use crate::behavior::{Behavior, BehaviorOutcome, Effect, Reaction, TraceEntry};
use crate::events::{Event, EventKind};
use crate::execution::ExecutionOutcome;
use crate::execution::{Budget, BudgetState, ExecutionRecord};
use crate::intent::{
    EventOrigin, Intent, IntentExecutor, IntentOutbox, PlanningBehavior, ReadScope, Receipt,
};

/// Why the runtime could not do what it was asked.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RuntimeError {
    /// The execution store is not available.
    Unavailable(String),
}

impl std::fmt::Display for RuntimeError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Unavailable(message) => {
                write!(formatter, "the execution store is not available: {message}")
            }
        }
    }
}

/// What happened in one dispatch.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct DispatchReport {
    /// The executions that happened.
    pub executions: Vec<ExecutionRecord>,
    /// The effects that were applied.
    pub applied: Vec<Effect>,
    /// The effects that were NOT applied because they had already been.
    pub suppressed: Vec<Effect>,
    /// The events the reactions caused.
    pub caused: Vec<Event>,
    /// The chain was cut, and this is why.
    pub cut: Option<String>,
    /// The events that were delivered and were already known.
    pub duplicates: Vec<String>,
    /// Planned intents without a confirmed durable `Applied` receipt.
    /// Pending, claimed, failed and unknown intents are never successful effects.
    pub incomplete: Vec<String>,
}

impl DispatchReport {
    /// Whether every attempted effect has a confirmed terminal result.
    /// A duplicate plan alone is not evidence that its intents finished.
    pub fn is_complete(&self) -> bool {
        self.cut.is_none()
            && self.incomplete.is_empty()
            && self.executions.iter().all(|execution| {
                !matches!(
                    execution.outcome,
                    ExecutionOutcome::Failed { .. }
                        | ExecutionOutcome::Unknown { .. }
                        | ExecutionOutcome::Cut { .. }
                )
            })
    }

    /// The execution of a behaviour.
    pub fn execution_of(&self, behavior: &str) -> Option<&ExecutionRecord> {
        self.executions
            .iter()
            .find(|execution| execution.behavior == behavior)
    }
}

/// The store of the executions.
///
/// The store is what makes the reaction **once-only** and what makes the
/// trace **durable**. A reaction whose record is not there has not
/// happened, whatever anybody remembers.
#[async_trait::async_trait]
pub trait ExecutionStore: Send + Sync {
    /// The execution of a key, if it happened.
    async fn execution_of(&self, key: &str) -> Option<ExecutionRecord>;

    /// Writes an execution down.
    async fn put(&self, record: ExecutionRecord);

    /// The effects that have already been applied.
    async fn applied_effects(&self) -> Vec<Effect>;

    /// Records that an effect was applied.
    async fn record_effect(&self, effect: Effect);

    /// The executions of a chain, the oldest first.
    async fn executions(&self) -> Vec<ExecutionRecord>;
}

/// The store of the executions, in memory.
#[derive(Debug, Clone, Default)]
pub struct InMemoryExecutionStore {
    inner: Arc<std::sync::Mutex<Inner>>,
}

#[derive(Debug, Default)]
struct Inner {
    executions: Vec<ExecutionRecord>,
    effects: Vec<Effect>,
}

impl InMemoryExecutionStore {
    /// A store with nothing in it.
    pub fn empty() -> Self {
        Self::default()
    }
}

#[async_trait::async_trait]
impl ExecutionStore for InMemoryExecutionStore {
    async fn execution_of(&self, key: &str) -> Option<ExecutionRecord> {
        let inner = self.inner.lock().expect("the store is not poisoned");
        inner
            .executions
            .iter()
            .find(|execution| execution.key == key)
            .cloned()
    }

    async fn put(&self, record: ExecutionRecord) {
        let mut inner = self.inner.lock().expect("the store is not poisoned");
        inner
            .executions
            .retain(|existing| existing.key != record.key);
        inner.executions.push(record);
    }

    async fn applied_effects(&self) -> Vec<Effect> {
        let inner = self.inner.lock().expect("the store is not poisoned");
        inner.effects.clone()
    }

    async fn record_effect(&self, effect: Effect) {
        let mut inner = self.inner.lock().expect("the store is not poisoned");
        if !inner
            .effects
            .iter()
            .any(|existing| existing.idempotency_key == effect.idempotency_key)
        {
            inner.effects.push(effect);
        }
    }

    async fn executions(&self) -> Vec<ExecutionRecord> {
        let inner = self.inner.lock().expect("the store is not poisoned");
        inner.executions.clone()
    }
}

/// The runtime of the reactions.
pub struct ReactiveRuntime {
    behaviors: Vec<Arc<dyn Behavior>>,
    store: Arc<dyn ExecutionStore>,
    budget: Budget,
    /// The behaviours that PLAN instead of touching. The legacy
    /// `behaviors` and this registry are both traced: neither is a
    /// silent path.
    planners: Vec<Arc<dyn PlanningBehavior>>,
    /// The one that touches, after the plan is recorded.
    executor: Option<Arc<dyn IntentExecutor>>,
    /// The outbox where the intents wait between being said and being
    /// done. The planned path does not start without one: an intent that
    /// is not said durably cannot be reconciled.
    outbox: Option<Arc<dyn IntentOutbox>>,
    /// The tenant of the runtime: the authority of the planned path. It
    /// comes from the composition, and NOT from an event payload, because
    /// an event is a claim and not an identity.
    planned_tenant: Option<String>,
}

impl ReactiveRuntime {
    /// A runtime over a store and a budget.
    pub fn new(store: Arc<dyn ExecutionStore>, budget: Budget) -> Self {
        Self {
            behaviors: Vec::new(),
            store,
            budget,
            planners: Vec::new(),
            executor: None,
            outbox: None,
            planned_tenant: None,
        }
    }

    /// The tenant of the planned path, from the composition.
    pub fn with_tenant(mut self, tenant: impl Into<String>) -> Self {
        self.planned_tenant = Some(tenant.into());
        self
    }

    /// The outbox where the intents of the planned path wait between
    /// being said and being done. Without an outbox there is no planned path.
    pub fn with_outbox(&mut self, outbox: Arc<dyn IntentOutbox>) {
        self.outbox = Some(outbox);
    }

    /// Registers a behaviour.
    pub fn register(&mut self, behavior: Arc<dyn Behavior>) {
        self.behaviors.push(behavior);
    }

    /// Registers a behaviour that PLANS, and the executor that touches
    /// for it. Without both, the planned path does not start: a plan without
    /// someone to carry it out is a plan that nobody fulfils.
    pub fn register_planned(
        &mut self,
        planner: Arc<dyn PlanningBehavior>,
        executor: Arc<dyn IntentExecutor>,
    ) {
        self.planners.push(planner);
        self.executor = Some(executor);
    }

    /// The behaviours that are registered.
    pub fn behaviors(&self) -> &[Arc<dyn Behavior>] {
        &self.behaviors
    }

    /// The store of the executions.
    pub fn store(&self) -> &Arc<dyn ExecutionStore> {
        &self.store
    }

    /// Reads one intent already named by an execution trace, without draining
    /// or planning anything. Missing outboxes and storage failures are errors.
    pub async fn intent_status(
        &self,
        identity: &str,
    ) -> Result<Option<crate::intent::IntentStatus>, RuntimeError> {
        let outbox = self
            .outbox
            .as_ref()
            .ok_or_else(|| RuntimeError::Unavailable("the runtime has no intent outbox".into()))?;
        outbox
            .status(identity)
            .await
            .map_err(RuntimeError::Unavailable)
    }

    /// Delivers an event and runs what reacts to it.
    ///
    /// The chain is walked in breadth, with the budget counting, and every
    /// execution is written down before the effects are applied: a crash
    /// between the two leaves a record of an intent, and a reaction that
    /// repeats finds the record and does not repeat the effect.
    pub async fn dispatch(
        &self,
        event: Event,
        now: DateTime<Utc>,
    ) -> Result<DispatchReport, RuntimeError> {
        self.dispatch_inner(event, now, false).await
    }

    /// Replays a chain from the durable records, without executing
    /// anything.
    ///
    /// The replay is what reconstructs the state after a restart: it
    /// reads what happened and it does **not** do it again. An external
    /// effect that was already applied is not applied again, and the result
    /// that was recorded is the one that is used.
    pub async fn replay(
        &self,
        event: Event,
        now: DateTime<Utc>,
    ) -> Result<DispatchReport, RuntimeError> {
        self.dispatch_inner(event, now, true).await
    }

    /// Delivers an event to the behaviours that PLAN.
    ///
    /// The order is the seam: **plan, say, record, then touch**. The planner
    /// reads through its authorized scope and returns intents; the intents
    /// are said to the outbox BEFORE the plan is recorded as Completed, and
    /// carried through the outbox after: said first, done after. The outbox is where an
    /// intent waits between being said and being done, and the executor is
    /// the only one that touches -- its receipt says what became of the
    /// effect, and the outbox keeps the receipt.
    pub async fn dispatch_planned(
        &self,
        event: Event,
        now: DateTime<Utc>,
    ) -> Result<DispatchReport, RuntimeError> {
        let Some(executor) = self.executor.clone() else {
            return Err(RuntimeError::Unavailable(
                "no executor of intents is registered".to_string(),
            ));
        };
        let Some(tenant) = self.planned_tenant.clone() else {
            return Err(RuntimeError::Unavailable(
                "the planned path needs the tenant of the composition, and there is none"
                    .to_string(),
            ));
        };
        let Some(outbox) = self.outbox.clone() else {
            return Err(RuntimeError::Unavailable(
                "the planned path needs an outbox of intents, and there is none".to_string(),
            ));
        };
        let _ = &tenant;

        let mut report = DispatchReport::default();
        let mut state = BudgetState::new(self.budget.clone());
        let mut pending: Vec<(Event, Vec<String>)> = vec![(event.clone(), vec![event.id.clone()])];

        while let Some((current, causation)) = pending.pop() {
            // The budget is checked BEFORE anything happens: a cut that
            // arrives late has already spent what it was cutting.
            if let Some(reason) = state.is_exhausted(0) {
                report.cut = Some(reason.clone());
                let record = ExecutionRecord::new(
                    format!("cut:{}", current.id),
                    "runtime",
                    current.id.clone(),
                    causation.clone(),
                    now,
                )
                .finished(
                    ExecutionOutcome::Cut {
                        reason: reason.clone(),
                    },
                    now,
                );
                self.store.put(record.clone()).await;
                report.executions.push(record);
                break;
            }
            state.consume();

            for planner in &self.planners {
                if !planner.subscription().matches(&current) {
                    continue;
                }

                let key = format!("planned:{}:{}", planner.name(), current.id);

                // A completed root records the plan; only its persisted intent notes
                // authorize replay, without consulting the planner or another queue.
                if let Some(previous) = self.store.execution_of(&key).await {
                    match previous.outcome {
                        ExecutionOutcome::Completed => {
                            // Recover only the intents already recorded for this event.
                            // Replanning or draining the outbox would change the scope.
                            for entry in &previous.trace {
                                let Some(identity) = entry.what.strip_prefix("intent:") else {
                                    continue;
                                };
                                let status = outbox
                                    .status(identity)
                                    .await
                                    .map_err(RuntimeError::Unavailable)?
                                    .ok_or_else(|| {
                                        RuntimeError::Unavailable(format!(
                                            "the recorded intent {identity} is missing"
                                        ))
                                    })?;
                                if status.intent.origin.event.event_id != current.id
                                    || status.intent.origin.behavior != planner.name()
                                    || status.intent.tenant != tenant
                                {
                                    return Err(RuntimeError::Unavailable(
                                        "the recorded intent does not belong to this execution"
                                            .into(),
                                    ));
                                }
                                self.work_intent(
                                    &outbox,
                                    &executor,
                                    &status.intent,
                                    &status.intent.origin.event,
                                    now,
                                    &mut report,
                                )
                                .await;
                            }
                            report.duplicates.push(current.id.clone());
                            self.recover_plan_intents(
                                &previous,
                                &outbox,
                                &executor,
                                now,
                                &mut report,
                            )
                            .await?;
                            let record =
                                previous.clone().finished(ExecutionOutcome::Duplicate, now);
                            report.executions.push(record);
                        }
                        _ => {
                            report.duplicates.push(current.id.clone());
                            report.executions.push(previous);
                        }
                    }
                    continue;
                }

                // The guard.
                let mut record = ExecutionRecord::new(
                    key.clone(),
                    planner.name(),
                    current.id.clone(),
                    causation.clone(),
                    now,
                );
                match planner.guard(&current) {
                    crate::behavior::GuardOutcome::Skip(reason) => {
                        record = record.finished(ExecutionOutcome::Skipped { reason }, now);
                        self.store.put(record.clone()).await;
                        report.executions.push(record);
                        continue;
                    }
                    crate::behavior::GuardOutcome::Pass => {
                        record = record.note("the guard passed", now);
                    }
                }

                // The plan. This is the phase that MUST NOT touch: what
                // the planner can do here is read and say, and the spy
                // tests are the proof of the cut.
                let scope = ReadScope {
                    tenant: tenant.clone(),
                    origin: EventOrigin::new(current.id.clone(), causation.clone()),
                    at: now,
                };
                match planner.plan(&current, &scope).await {
                    Ok(plan) => {
                        record = record.note(
                            format!(
                                "the plan says {} intents and {} events",
                                plan.intents.len(),
                                plan.events.len()
                            ),
                            now,
                        );
                        for intent in &plan.intents {
                            record = record.note(format!("intent:{}", intent.identity), now);
                        }
                        for caused in &plan.events {
                            record = record.note(format!("caused:{}", caused.id), now);
                        }
                        // EVERY intent of the plan is said FIRST, and the
                        // plan is closed as Completed only AFTER they are
                        // durable. The other order loses the effect for
                        // good: a crash between the plan record and the
                        // outbox leaves a Completed plan with no intents,
                        // and the repeated event answers `duplicate`.
                        // Saying is idempotent by intent key, so replanning
                        // after a crash never duplicates what was said.
                        let mut unsaid = false;
                        for intent in &plan.intents {
                            if let Err(reason) = outbox.put_pending(intent).await {
                                unsaid = true;
                                let failed = ExecutionRecord::new(
                                    format!("deliver:{}", intent.identity),
                                    "runtime",
                                    current.id.clone(),
                                    causation.clone(),
                                    now,
                                )
                                .note(format!("intent:{}", intent.identity), now)
                                .finished(
                                    ExecutionOutcome::Failed {
                                        reason: format!(
                                            "the intent {} could not be said: {reason}",
                                            intent.identity
                                        ),
                                        retryable: true,
                                    },
                                    now,
                                );
                                self.store.put(failed.clone()).await;
                                report.executions.push(failed);
                            }
                        }
                        if unsaid {
                            // The plan is NOT recorded: a repeated event
                            // plans again and says what is missing.
                            continue;
                        }

                        record = record.finished(ExecutionOutcome::Completed, now);
                        self.store.put(record.clone()).await;
                        report.executions.push(record);

                        // And then the intents are WORKED, one by one,
                        // each through its claim and its receipt.
                        for intent in plan.intents {
                            self.work_intent(
                                &outbox,
                                &executor,
                                &intent,
                                &scope.origin,
                                now,
                                &mut report,
                            )
                            .await;
                        }

                        // And the events the plan causes.
                        for caused in &plan.events {
                            pending.push((caused.clone(), causation_of(&causation, &caused.id)));
                            report.caused.push(caused.clone());
                        }
                    }
                    Err(error) => {
                        record = record
                            .note(format!("the planning failed: {}", error.reason), now)
                            .finished(
                                ExecutionOutcome::Failed {
                                    reason: error.reason,
                                    retryable: error.retryable,
                                },
                                now,
                            );
                        self.store.put(record.clone()).await;
                        report.executions.push(record);
                    }
                }
            }

            state.deepen();
            if pending.is_empty() {
                break;
            }
            state.shallow();
        }

        Ok(report)
    }

    /// Picks up the intents that a crash left behind: the pending ones,
    /// and the claimed ones whose lease died. It does NOT plan again --
    /// the plan is already recorded -- and it does NOT touch what is
    /// already applied: the receipt that says what is true closes the
    /// intent without a second effect. What is unknown is NOT here: it is
    /// not re-executed, it is reconciled.
    pub async fn resume(&self, now: DateTime<Utc>) -> Result<DispatchReport, RuntimeError> {
        let Some(executor) = self.executor.clone() else {
            return Err(RuntimeError::Unavailable(
                "no executor of intents is registered".to_string(),
            ));
        };
        let Some(outbox) = self.outbox.clone() else {
            return Err(RuntimeError::Unavailable(
                "the planned path needs an outbox of intents, and there is none".to_string(),
            ));
        };
        if self.planned_tenant.is_none() {
            return Err(RuntimeError::Unavailable(
                "the planned path needs the tenant of the composition, and there is none"
                    .to_string(),
            ));
        }

        let mut report = DispatchReport::default();
        let pending = outbox
            .recover_pending(now)
            .await
            .map_err(RuntimeError::Unavailable)?;
        for intent in pending {
            self.work_intent(
                &outbox,
                &executor,
                &intent,
                &intent.origin.event,
                now,
                &mut report,
            )
            .await;
        }
        Ok(report)
    }

    async fn recover_plan_intents(
        &self,
        record: &ExecutionRecord,
        outbox: &Arc<dyn IntentOutbox>,
        executor: &Arc<dyn IntentExecutor>,
        now: DateTime<Utc>,
        report: &mut DispatchReport,
    ) -> Result<(), RuntimeError> {
        for identity in record
            .trace
            .iter()
            .filter_map(|entry| entry.what.strip_prefix("intent:"))
        {
            let status = outbox
                .status(identity)
                .await
                .map_err(RuntimeError::Unavailable)?
                .ok_or_else(|| {
                    RuntimeError::Unavailable(format!("the recorded intent {identity} is missing"))
                })?;
            let intent = &status.intent;
            if intent.identity != identity
                || intent.tenant != self.planned_tenant.as_deref().unwrap_or_default()
                || intent.origin.behavior != record.behavior
                || intent.origin.event.event_id != record.event_id
                || intent.origin.event.causation != record.causation
                || !Self::valid_identity(intent)
            {
                return Err(RuntimeError::Unavailable(format!(
                    "the stored intent {identity} does not belong to this plan"
                )));
            }
            self.work_intent(outbox, executor, intent, &intent.origin.event, now, report)
                .await;
        }
        Ok(())
    }

    fn valid_identity(intent: &Intent) -> bool {
        intent.identity
            == Intent::new(
                intent.origin.clone(),
                intent.tenant.clone(),
                intent.kind.clone(),
                intent.idempotency_key.clone(),
                intent.input_version.clone(),
                intent.payload.clone(),
            )
            .identity
    }

    async fn record_intent_failure(
        &self,
        intent: &Intent,
        reason: String,
        now: DateTime<Utc>,
        report: &mut DispatchReport,
    ) {
        let record = ExecutionRecord::new(
            format!("ack:{}", intent.identity),
            "runtime",
            intent.origin.event.event_id.clone(),
            intent.origin.event.causation.clone(),
            now,
        )
        .note(format!("intent:{}", intent.identity), now)
        .finished(
            ExecutionOutcome::Failed {
                reason,
                retryable: true,
            },
            now,
        );
        self.store.put(record.clone()).await;
        report.executions.push(record);
    }

    async fn terminal_applied(
        outbox: &Arc<dyn IntentOutbox>,
        intent: &Intent,
        generation: u64,
    ) -> Result<bool, String> {
        let status = outbox
            .status(&intent.identity)
            .await?
            .ok_or_else(|| format!("the intent {} is missing", intent.identity))?;
        if status.intent != *intent || !Self::valid_identity(&status.intent) {
            return Err("the persisted intent does not match the acknowledged intent".into());
        }
        Ok(status.state == "applied"
            && status.receipt == Some(Receipt::Applied)
            && status.attempts == generation)
    }

    /// Works ONE intent that is already said: it is claimed with a
    /// compare-and-set, applied by the executor, and the receipt of what
    /// became of the effect is written down. The effect lands once -- the
    /// same key the legacy effects use -- and what nobody knows waits for
    /// the reconciliation, never for a blind retry. Saying the intent is
    /// NOT this method's job: what was not said is not worked.
    async fn work_intent(
        &self,
        outbox: &Arc<dyn IntentOutbox>,
        executor: &Arc<dyn IntentExecutor>,
        intent: &Intent,
        origin: &EventOrigin,
        now: DateTime<Utc>,
        report: &mut DispatchReport,
    ) {
        // The claim is a compare-and-set: the worker that wins touches,
        // and the one that loses knows the intent is somebody else's.
        let owner = self.the_owner();
        let claimed = outbox
            .claim(
                &intent.identity,
                &owner,
                now + chrono::Duration::seconds(60),
                now,
            )
            .await;
        let intent = match claimed {
            Err(reason) => {
                let record = ExecutionRecord::new(
                    format!("claim:{}", intent.identity),
                    "runtime",
                    origin.event_id.clone(),
                    origin.causation.clone(),
                    now,
                )
                .note(format!("intent:{}", intent.identity), now)
                .finished(
                    ExecutionOutcome::Failed {
                        reason: format!(
                            "the intent {} could not be claimed: {reason}",
                            intent.identity
                        ),
                        retryable: true,
                    },
                    now,
                );
                self.store.put(record.clone()).await;
                report.executions.push(record);
                return;
            }
            Ok(None) => {
                // Losing a claim is not completion. Only a terminal receipt
                // for the authoritative stored DTO can certify suppression;
                // anything else that is not a hard failure stays fenced as
                // incomplete, never fabricated as applied or suppressed.
                match outbox.status(&intent.identity).await {
                    Ok(Some(status))
                        if status.intent.identity == intent.identity
                            && status.intent.tenant
                                == self.planned_tenant.as_deref().unwrap_or_default()
                            && Self::valid_identity(&status.intent)
                            && status.state == "applied"
                            && status.receipt == Some(Receipt::Applied) =>
                    {
                        report.suppressed.push(status.intent.as_effect());
                    }
                    Err(reason) => {
                        self.record_intent_failure(intent, reason, now, report)
                            .await
                    }
                    _ => report.incomplete.push(intent.identity.clone()),
                }
                return;
            }
            Ok(Some(claimed)) => {
                if claimed.identity != intent.identity
                    || !Self::valid_identity(&claimed)
                    || claimed.tenant != self.planned_tenant.as_deref().unwrap_or_default()
                {
                    self.record_intent_failure(
                        intent,
                        "the claimed intent has an invalid binding".into(),
                        now,
                        report,
                    )
                    .await;
                    return;
                }
                claimed
            }
        };
        // The outbox owns the first persisted intent, not the current plan.
        let origin = &intent.origin.event;
        let intent = &intent;

        let generation = match outbox.status(&intent.identity).await {
            Ok(Some(status)) if status.intent == *intent && status.state == "claimed" => {
                status.attempts
            }
            result => {
                self.record_intent_failure(
                    intent,
                    format!("the won claim cannot be confirmed: {result:?}"),
                    now,
                    report,
                )
                .await;
                return;
            }
        };

        // The effect that already landed: the receipt says so, and the
        // intent closes WITHOUT touching again. This is what a claimed
        // intent whose effect landed but whose receipt did not looks
        // like, after a crash in between.
        let already = self
            .store
            .applied_effects()
            .await
            .iter()
            .any(|applied| applied.idempotency_key == intent.idempotency_key);
        if already {
            let confirmed = match outbox
                .record_receipt(&intent.identity, &Receipt::Applied)
                .await
            {
                Ok(()) => Self::terminal_applied(outbox, intent, generation).await,
                Err(reason) => Err(reason),
            };
            match confirmed {
                Ok(true) => report.suppressed.push(intent.as_effect()),
                result => {
                    self.record_intent_failure(
                        intent,
                        format!("the applied receipt was not confirmed: {result:?}"),
                        now,
                        report,
                    )
                    .await
                }
            }
            return;
        }

        let receipt = executor.apply(intent).await;
        // The effect may have landed even if its ACK is lost. Preserve the
        // idempotency fact so a reclaimed operation can retry only its ACK.
        if receipt == Receipt::Applied {
            self.store.record_effect(intent.as_effect()).await;
        }
        // This detects an observed replacement, not an atomic publication fence.
        match outbox.status(&intent.identity).await {
            Ok(Some(status))
                if status.intent == *intent
                    && status.state == "claimed"
                    && status.attempts == generation => {}
            result => {
                self.record_intent_failure(
                    intent,
                    format!("the claim was lost before acknowledgement: {result:?}"),
                    now,
                    report,
                )
                .await;
                return;
            }
        }
        if let Err(reason) = outbox.record_receipt(&intent.identity, &receipt).await {
            self.record_intent_failure(
                intent,
                format!("the receipt was not acknowledged: {reason}"),
                now,
                report,
            )
            .await;
            return;
        }
        match receipt {
            Receipt::Applied => match Self::terminal_applied(outbox, intent, generation).await {
                Ok(true) => report.applied.push(intent.as_effect()),
                result => {
                    self.record_intent_failure(
                        intent,
                        format!("the applied receipt is not terminal: {result:?}"),
                        now,
                        report,
                    )
                    .await
                }
            },
            Receipt::Failed { reason, retryable } => {
                let mut record = ExecutionRecord::new(
                    format!("apply:{}", intent.identity),
                    "runtime",
                    origin.event_id.clone(),
                    origin.causation.clone(),
                    now,
                )
                .note(format!("intent:{}", intent.identity), now);
                record.attempts = 1;
                record = record.finished(
                    ExecutionOutcome::Failed {
                        reason: format!(
                            "the intent {} could not be applied: {reason}",
                            intent.identity
                        ),
                        retryable,
                    },
                    now,
                );
                self.store.put(record.clone()).await;
                report.executions.push(record);
            }
            Receipt::Unknown { reason } => {
                let mut record = ExecutionRecord::new(
                    format!("apply:{}", intent.identity),
                    "runtime",
                    origin.event_id.clone(),
                    origin.causation.clone(),
                    now,
                )
                .note(format!("intent:{}", intent.identity), now);
                record.attempts = 1;
                record = record.finished(
                    ExecutionOutcome::Unknown {
                        reason: format!(
                            "the intent {} was sent and nobody knows whether it landed: {reason}",
                            intent.identity
                        ),
                    },
                    now,
                );
                self.store.put(record.clone()).await;
                report.executions.push(record);
            }
        }
    }

    /// The worker that claims: the runtime, with the tenant of the
    /// composition.
    fn the_owner(&self) -> String {
        format!(
            "runtime:{}",
            self.planned_tenant.clone().unwrap_or_default()
        )
    }

    /// Delivers an event and runs what reacts to it.
    async fn dispatch_inner(
        &self,
        event: Event,
        now: DateTime<Utc>,
        replaying: bool,
    ) -> Result<DispatchReport, RuntimeError> {
        let mut report = DispatchReport::default();
        let mut state = BudgetState::new(self.budget.clone());
        // The reactions of THIS step. They are not the reactions of the
        // chain: keeping them across the steps would put the same events
        // in the queue once and again, and the chain would grow without
        // the behaviours doing anything.
        let mut reactions: Vec<Reaction> = Vec::new();
        // The effects of the whole chain: these are NOT cleared, because
        // an effect that was produced in the first step is an effect of
        // the chain.
        let mut effects: Vec<Effect> = Vec::new();

        // The chain: the events that are waiting to be delivered.
        let mut pending: Vec<(Event, Vec<String>)> = vec![(event.clone(), vec![event.id.clone()])];

        while let Some((current, causation)) = pending.pop() {
            // The budget is checked BEFORE anything happens, and the cut
            // is written down.
            if let Some(reason) = state.is_exhausted(0) {
                report.cut = Some(reason.clone());
                let record = ExecutionRecord::new(
                    format!("cut:{}", current.id),
                    "runtime",
                    current.id.clone(),
                    causation.clone(),
                    now,
                )
                .finished(
                    ExecutionOutcome::Cut {
                        reason: reason.clone(),
                    },
                    now,
                );
                self.store.put(record.clone()).await;
                report.executions.push(record);
                break;
            }
            state.consume();

            for behavior in &self.behaviors {
                if !behavior.subscription().matches(&current) {
                    continue;
                }

                let key = format!("{}:{}", behavior.name(), current.id);

                // Once-only: the execution is looked for before anything
                // is done.
                if let Some(previous) = self.store.execution_of(&key).await {
                    match previous.outcome {
                        ExecutionOutcome::Completed => {
                            report.duplicates.push(current.id.clone());
                            let record =
                                previous.clone().finished(ExecutionOutcome::Duplicate, now);
                            report.executions.push(record);
                            continue;
                        }
                        ExecutionOutcome::Failed {
                            retryable: true, ..
                        } => {
                            // The failure can be retried, and the retry
                            // starts from where the failure left it.
                            let attempts = previous.attempts;
                            if let Some(reason) = state.is_exhausted(attempts) {
                                report.cut = Some(reason.clone());
                                break;
                            }
                            let (record, reaction) = self
                                .run_behavior(behavior, &current, &causation, attempts, now)
                                .await;
                            self.store.put(record.clone()).await;
                            report.executions.push(record);
                            effects.extend(reaction.effects.clone());
                            reactions.push(reaction);
                            continue;
                        }
                        _ => {
                            report.duplicates.push(current.id.clone());
                            report.executions.push(previous);
                            continue;
                        }
                    }
                }

                if replaying {
                    // The replay does not run anything: it says what
                    // happened, and it uses the result that was recorded.
                    let record = ExecutionRecord::new(
                        key.clone(),
                        behavior.name(),
                        current.id.clone(),
                        causation.clone(),
                        now,
                    )
                    .finished(ExecutionOutcome::Duplicate, now);
                    report.duplicates.push(current.id.clone());
                    report.executions.push(record);
                    continue;
                }

                let (record, reaction) = self
                    .run_behavior(behavior, &current, &causation, 0, now)
                    .await;
                self.store.put(record.clone()).await;
                report.executions.push(record);
                effects.extend(reaction.effects.clone());
                reactions.push(reaction);
            }

            // And the events the reactions caused.
            let caused_by_this_step: Vec<Event> = reactions
                .iter()
                .flat_map(|reaction| reaction.events.clone())
                .collect();
            reactions.clear();
            for caused in &caused_by_this_step {
                pending.push((caused.clone(), causation_of(&causation, &caused.id)));
            }

            state.deepen();
            if pending.is_empty() {
                break;
            }
            state.shallow();
        }

        // The effects are applied at the end, once-only each. A replay
        // applies NONE: what happened already happened.
        for effect in effects {
            if replaying {
                report.suppressed.push(effect);
                continue;
            }
            let already = self
                .store
                .applied_effects()
                .await
                .iter()
                .any(|applied| applied.idempotency_key == effect.idempotency_key);
            if already {
                report.suppressed.push(effect);
            } else {
                self.store.record_effect(effect.clone()).await;
                report.applied.push(effect);
            }
        }

        Ok(report)
    }

    /// Runs one behaviour and writes down what happened.
    async fn run_behavior(
        &self,
        behavior: &Arc<dyn Behavior>,
        event: &Event,
        causation: &[String],
        attempts: u32,
        now: DateTime<Utc>,
    ) -> (ExecutionRecord, Reaction) {
        let mut record = ExecutionRecord::new(
            format!("{}:{}", behavior.name(), event.id),
            behavior.name(),
            event.id.clone(),
            causation.to_vec(),
            now,
        );
        // The attempt that is being made is one more than the ones that
        // came before: a retry that does not count is a retry that can
        // happen for ever.
        record.attempts = attempts + 1;

        // The guard.
        match behavior.guard(event) {
            crate::behavior::GuardOutcome::Skip(reason) => {
                return (
                    record.finished(ExecutionOutcome::Skipped { reason }, now),
                    Reaction {
                        events: Vec::new(),
                        effects: Vec::new(),
                    },
                );
            }
            crate::behavior::GuardOutcome::Pass => {
                record = record.note("the guard passed", now);
            }
        }

        // The work.
        match behavior.act(event).await {
            Ok(reaction) => {
                record = record.note(
                    format!(
                        "the behaviour ran and produced {} effects and {} events",
                        reaction.effects.len(),
                        reaction.events.len()
                    ),
                    now,
                );
                for caused in &reaction.events {
                    record = record.note(format!("caused:{}", caused.id), now);
                }
                for effect in &reaction.effects {
                    record = record.note(format!("effect:{}", effect.kind), now);
                }
                (record.finished(ExecutionOutcome::Completed, now), reaction)
            }
            Err(error) => {
                record = record.note(format!("the behaviour failed: {}", error.reason), now);
                (
                    record.finished(
                        ExecutionOutcome::Failed {
                            reason: error.reason,
                            retryable: error.retryable,
                        },
                        now,
                    ),
                    Reaction {
                        events: Vec::new(),
                        effects: Vec::new(),
                    },
                )
            }
        }
    }
}

/// The causation chain of an event caused by another one.
fn causation_of(causation: &[String], caused_by: &str) -> Vec<String> {
    let mut chain = causation.to_vec();
    chain.push(caused_by.to_string());
    chain
}

/// The kinds of event the runtime knows.
pub fn known_kinds() -> Vec<EventKind> {
    vec![
        EventKind::VulnerabilityAccepted,
        EventKind::ExceptionExpired,
        EventKind::EvidenceAccepted,
        EventKind::DecisionTaken,
    ]
}

/// The trace of an execution, for a reader.
pub fn trace_of(record: &ExecutionRecord) -> &[TraceEntry] {
    &record.trace
}

/// The outcome of an execution, for a reader.
pub fn outcome_of(record: &ExecutionRecord) -> &ExecutionOutcome {
    &record.outcome
}

/// The behaviour outcome of an execution, when it is known.
pub fn behavior_outcome(record: &ExecutionRecord) -> Option<BehaviorOutcome> {
    match &record.outcome {
        ExecutionOutcome::Completed => {
            Some(BehaviorOutcome::Completed(crate::behavior::Reaction {
                events: Vec::new(),
                effects: Vec::new(),
            }))
        }
        ExecutionOutcome::Skipped { reason } => Some(BehaviorOutcome::Skipped(reason.clone())),
        ExecutionOutcome::Failed { reason, retryable } => {
            Some(BehaviorOutcome::Failed(crate::behavior::BehaviorError {
                reason: reason.clone(),
                retryable: *retryable,
            }))
        }
        _ => None,
    }
}

#[cfg(test)]
mod claimed_intent_tests {
    use super::*;
    use crate::behavior::{BehaviorError, GuardOutcome};
    use crate::events::Subscription;
    use crate::intent::{InMemoryIntentOutbox, IntentOrigin, Plan};
    use std::sync::Mutex;

    struct FixedPlanner(Intent);

    #[async_trait::async_trait]
    impl PlanningBehavior for FixedPlanner {
        fn name(&self) -> &str {
            "binding"
        }

        fn subscription(&self) -> Subscription {
            Subscription::to(EventKind::EvidenceAccepted)
        }

        fn guard(&self, _event: &Event) -> GuardOutcome {
            GuardOutcome::Pass
        }

        async fn plan(&self, _event: &Event, _scope: &ReadScope) -> Result<Plan, BehaviorError> {
            Ok(Plan {
                intents: vec![self.0.clone()],
                events: Vec::new(),
            })
        }
    }

    struct RecordingExecutor {
        intents: Mutex<Vec<Intent>>,
        receipt: Receipt,
    }

    #[async_trait::async_trait]
    impl IntentExecutor for RecordingExecutor {
        async fn apply(&self, intent: &Intent) -> Receipt {
            self.intents.lock().unwrap().push(intent.clone());
            self.receipt.clone()
        }
    }

    struct Fixture {
        event: Event,
        stored: Intent,
        proposed: Intent,
        outbox: Arc<InMemoryIntentOutbox>,
        store: Arc<InMemoryExecutionStore>,
        executor: Arc<RecordingExecutor>,
        now: DateTime<Utc>,
    }

    impl Fixture {
        async fn pending(same: bool, receipt: Receipt) -> Self {
            let now = DateTime::parse_from_rfc3339("2026-12-12T00:00:00Z")
                .unwrap()
                .with_timezone(&Utc);
            let event = Event::new(
                "binding-event",
                EventKind::EvidenceAccepted,
                serde_json::json!({}),
                now,
            );
            let stored = Intent::new(
                IntentOrigin::of(
                    "binding",
                    &event,
                    &["stored-root".to_string(), event.id.clone()],
                ),
                "acme",
                "stored-effect",
                "binding-key",
                "stored-version",
                serde_json::json!({"subject": "stored-subject", "value": 1}),
            );
            let proposed = if same {
                stored.clone()
            } else {
                Intent::new(
                    IntentOrigin::of("binding", &event, std::slice::from_ref(&event.id)),
                    "acme",
                    "proposed-effect",
                    "binding-key",
                    "proposed-version",
                    serde_json::json!({"subject": "proposed-subject", "value": 2}),
                )
            };
            assert_eq!(stored.identity, proposed.identity);
            assert_eq!(stored.idempotency_key, proposed.idempotency_key);
            if !same {
                assert_ne!(stored.payload, proposed.payload);
                assert_ne!(stored.input_version, proposed.input_version);
                assert_ne!(stored.origin, proposed.origin);
            }
            let outbox = Arc::new(InMemoryIntentOutbox::empty());
            outbox.put_pending(&stored).await.unwrap();
            outbox.put_pending(&proposed).await.unwrap();
            assert_eq!(
                outbox.recover_pending(now).await.unwrap(),
                vec![stored.clone()]
            );
            assert_eq!(outbox.states().len(), 1);
            let store = Arc::new(InMemoryExecutionStore::empty());
            // A crash after saying the intent and before completing the plan
            // permits replanning. An already completed plan would bypass it.
            assert!(store.executions().await.is_empty());
            Self {
                event,
                stored,
                proposed,
                outbox,
                store,
                executor: Arc::new(RecordingExecutor {
                    intents: Mutex::new(Vec::new()),
                    receipt,
                }),
                now,
            }
        }

        async fn dispatch(&self, outbox: Arc<dyn IntentOutbox>) -> DispatchReport {
            let mut runtime =
                ReactiveRuntime::new(self.store.clone(), Budget::default()).with_tenant("acme");
            runtime.with_outbox(outbox);
            runtime.register_planned(
                Arc::new(FixedPlanner(self.proposed.clone())),
                self.executor.clone(),
            );
            runtime
                .dispatch_planned(self.event.clone(), self.now)
                .await
                .unwrap()
        }

        fn assert_received_stored(&self) {
            assert_eq!(
                *self.executor.intents.lock().unwrap(),
                vec![self.stored.clone()]
            );
        }

        fn assert_applied_receipt(&self) {
            assert_eq!(self.outbox.states().len(), 1);
            assert_eq!(
                self.outbox.state_of(&self.stored.identity).as_deref(),
                Some("applied")
            );
            assert_eq!(
                self.outbox.receipt_of(&self.stored.identity),
                Some(Receipt::Applied)
            );
        }
    }

    #[tokio::test]
    async fn stored_intent_binds_executor_report_and_store_after_replanning() {
        let fixture = Fixture::pending(false, Receipt::Applied).await;
        let report = fixture.dispatch(fixture.outbox.clone()).await;
        fixture.assert_received_stored();
        assert_eq!(report.applied, vec![fixture.stored.as_effect()]);
        assert!(!report.applied.contains(&fixture.proposed.as_effect()));
        assert!(report.suppressed.is_empty());
        assert_eq!(
            fixture.store.applied_effects().await,
            vec![fixture.stored.as_effect()]
        );
        fixture.assert_applied_receipt();
    }

    #[tokio::test]
    async fn identical_stored_and_proposed_intent_applies_once() {
        let fixture = Fixture::pending(true, Receipt::Applied).await;
        let report = fixture.dispatch(fixture.outbox.clone()).await;
        fixture.assert_received_stored();
        assert_eq!(report.applied, vec![fixture.stored.as_effect()]);
        assert_eq!(
            fixture.store.applied_effects().await,
            vec![fixture.stored.as_effect()]
        );
        fixture.assert_applied_receipt();
    }

    #[tokio::test]
    async fn stored_effect_is_suppressed_without_substituting_proposed_payload() {
        let fixture = Fixture::pending(false, Receipt::Applied).await;
        fixture
            .store
            .record_effect(fixture.stored.as_effect())
            .await;
        let report = fixture.dispatch(fixture.outbox.clone()).await;
        assert!(fixture.executor.intents.lock().unwrap().is_empty());
        assert!(report.applied.is_empty());
        assert_eq!(report.suppressed, vec![fixture.stored.as_effect()]);
        assert!(!report.suppressed.contains(&fixture.proposed.as_effect()));
        assert_eq!(
            fixture.store.applied_effects().await,
            vec![fixture.stored.as_effect()]
        );
        fixture.assert_applied_receipt();
    }

    #[tokio::test]
    async fn failed_application_uses_stored_origin_and_receipt() {
        let receipt = Receipt::Failed {
            reason: "sink unavailable".to_string(),
            retryable: true,
        };
        let fixture = Fixture::pending(false, receipt.clone()).await;
        let report = fixture.dispatch(fixture.outbox.clone()).await;
        fixture.assert_received_stored();
        assert!(report.applied.is_empty());
        assert!(fixture.store.applied_effects().await.is_empty());
        let failure = report
            .executions
            .iter()
            .find(|record| record.key == format!("apply:{}", fixture.stored.identity))
            .unwrap();
        assert_eq!(failure.event_id, fixture.stored.origin.event.event_id);
        assert_eq!(failure.causation, fixture.stored.origin.event.causation);
        assert!(matches!(
            failure.outcome,
            ExecutionOutcome::Failed {
                retryable: true,
                ..
            }
        ));
        assert_eq!(
            fixture.store.execution_of(&failure.key).await.as_ref(),
            Some(failure)
        );
        assert_eq!(
            fixture.outbox.receipt_of(&fixture.stored.identity),
            Some(receipt)
        );
        assert_eq!(
            fixture.outbox.recover_pending(fixture.now).await.unwrap(),
            vec![fixture.stored]
        );
    }

    #[tokio::test]
    async fn unknown_application_uses_stored_origin_without_recording_an_effect() {
        let receipt = Receipt::Unknown {
            reason: "reply lost".to_string(),
        };
        let fixture = Fixture::pending(false, receipt.clone()).await;
        let report = fixture.dispatch(fixture.outbox.clone()).await;
        fixture.assert_received_stored();
        assert!(report.applied.is_empty());
        assert!(fixture.store.applied_effects().await.is_empty());
        let unknown = report
            .executions
            .iter()
            .find(|record| record.key == format!("apply:{}", fixture.stored.identity))
            .unwrap();
        assert_eq!(unknown.event_id, fixture.stored.origin.event.event_id);
        assert_eq!(unknown.causation, fixture.stored.origin.event.causation);
        assert!(matches!(unknown.outcome, ExecutionOutcome::Unknown { .. }));
        assert_eq!(
            fixture.outbox.receipt_of(&fixture.stored.identity),
            Some(receipt)
        );
        assert!(
            fixture
                .outbox
                .recover_pending(fixture.now)
                .await
                .unwrap()
                .is_empty()
        );
    }

    struct ClaimErrorOutbox(Arc<InMemoryIntentOutbox>);

    #[async_trait::async_trait]
    impl IntentOutbox for ClaimErrorOutbox {
        async fn status(
            &self,
            identity: &str,
        ) -> Result<Option<crate::intent::IntentStatus>, String> {
            self.0.status(identity).await
        }

        async fn put_pending(&self, intent: &Intent) -> Result<(), String> {
            self.0.put_pending(intent).await
        }

        async fn claim(
            &self,
            _identity: &str,
            _owner: &str,
            _until: DateTime<Utc>,
            _now: DateTime<Utc>,
        ) -> Result<Option<Intent>, String> {
            Err("stored intent cannot be decoded".to_string())
        }

        async fn record_receipt(&self, identity: &str, receipt: &Receipt) -> Result<(), String> {
            self.0.record_receipt(identity, receipt).await
        }

        async fn recover_pending(&self, now: DateTime<Utc>) -> Result<Vec<Intent>, String> {
            self.0.recover_pending(now).await
        }

        async fn reconcile(&self, identity: &str) -> Result<(), String> {
            self.0.reconcile(identity).await
        }
    }

    #[tokio::test]
    async fn claim_error_reports_retryable_failure_without_executing() {
        let fixture = Fixture::pending(false, Receipt::Applied).await;
        let report = fixture
            .dispatch(Arc::new(ClaimErrorOutbox(fixture.outbox.clone())))
            .await;
        assert!(fixture.executor.intents.lock().unwrap().is_empty());
        assert!(report.applied.is_empty());
        assert!(report.suppressed.is_empty());
        assert!(fixture.store.applied_effects().await.is_empty());
        let failure = report
            .executions
            .iter()
            .find(|record| record.key == format!("claim:{}", fixture.proposed.identity))
            .unwrap();
        assert!(
            matches!(&failure.outcome, ExecutionOutcome::Failed { reason, retryable: true }
            if reason.contains("stored intent cannot be decoded"))
        );
        assert_eq!(
            fixture.store.execution_of(&failure.key).await.as_ref(),
            Some(failure)
        );
        assert_eq!(fixture.outbox.receipt_of(&fixture.stored.identity), None);
        assert_eq!(
            fixture.outbox.recover_pending(fixture.now).await.unwrap(),
            vec![fixture.stored]
        );
    }
}
