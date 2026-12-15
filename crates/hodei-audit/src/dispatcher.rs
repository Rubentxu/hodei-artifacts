//! The dispatcher: whoever carries the event from the outbox to the sink.
//!
//! The dispatcher is the only one that touches the sink, and it does three
//! things in an order that cannot be changed:
//!
//! 1. **Claims** the event (compare-and-set: if another worker took it,
//!    it is not delivered).
//! 2. **Delivers** to the sink.
//! 3. **Marks** what was delivered, **only if the sink said so**.
//!
//! # What the dispatcher never says
//!
//! It never says "delivered" for a delivery that did not happen. The sink can
//! fail, and when it fails the event goes back to the market with its error and
//! its attempt counted. And there is a third case, the least comfortable: the sink said
//! yes, but the mark could not be written. There the delivery **happened** and
//! the outbox **does not know it**: that is not "delivered", it is "uncertain", and it is
//! said as such. Reconciliation resolves it: the `event_id` makes
//! the redelivery the same event.

use std::sync::Arc;
use std::time::Duration;

use chrono::{DateTime, Utc};

use crate::outbox::AuditOutbox;
use crate::sink::{AuditError, AuditSink};

/// What happened to an event in a delivery round.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DispatchOutcome {
    /// The sink said so and the mark was written.
    Delivered,
    /// The sink did not say so: the event is pending again.
    NotDelivered {
        /// Why.
        detail: String,
    },
    /// The sink said so, but the mark could not be written: nobody knows whether
    /// the outbox knows it.
    Uncertain {
        /// What failed when marking.
        detail: String,
    },
}

/// What happened in a delivery round.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DispatchReport {
    /// The events that ended up marked as delivered.
    pub delivered: Vec<String>,
    /// The events that could not be delivered, with the reason.
    pub not_delivered: Vec<(String, String)>,
    /// The events whose delivery happened and whose mark could not be written.
    pub uncertain: Vec<(String, String)>,
}

impl DispatchReport {
    /// How many events were delivered.
    pub fn delivered(&self) -> usize {
        self.delivered.len()
    }

    /// Whether nothing happened in the round.
    pub fn is_empty(&self) -> bool {
        self.delivered.is_empty() && self.not_delivered.is_empty() && self.uncertain.is_empty()
    }
}

/// Whoever carries the events from the outbox to the sink.
pub struct AuditDispatcher {
    outbox: Arc<dyn AuditOutbox>,
    sink: Arc<dyn AuditSink>,
    lease: Duration,
    budget: usize,
}

/// The budget of one delivery pass when none is declared: how many waiting
/// events a pass may carry. A pass that carries everything names the whole
/// census on every tick; a pass that carries a page costs the store a page.
const DEFAULT_BUDGET: usize = 100;

impl AuditDispatcher {
    /// A dispatcher over an outbox and a sink.
    pub fn new(outbox: Arc<dyn AuditOutbox>, sink: Arc<dyn AuditSink>) -> Self {
        Self {
            outbox,
            sink,
            lease: Duration::from_secs(30),
            budget: DEFAULT_BUDGET,
        }
    }

    /// The dispatcher with another lease.
    ///
    /// The lease is how long a worker may hold an event without
    /// delivering it: when it expires, the event goes back to the market and another
    /// worker can take it. A short lease keeps a dead worker from
    /// holding the event for long; a long one keeps an event from being
    /// delivered twice along the way.
    pub fn with_lease(mut self, lease: Duration) -> Self {
        self.lease = lease;
        self
    }

    /// The lease the dispatcher uses.
    pub fn lease(&self) -> Duration {
        self.lease
    }

    /// The dispatcher with a budget of its own.
    ///
    /// The budget is how many waiting events **one pass** may carry: each
    /// pass reads a page of that size and delivers it, and a queue bigger
    /// than the budget keeps waiting for the next pass. Naming the whole
    /// census on every tick is what the budget refuses: the pass costs the
    /// store its page, not its census.
    pub fn with_budget(mut self, budget: usize) -> Self {
        self.budget = budget;
        self
    }

    /// The budget one pass may carry.
    pub fn budget(&self) -> usize {
        self.budget
    }

    /// Delivers what is waiting, up to the budget.
    ///
    /// Makes one pass: reads the page of pending events the budget names,
    /// claims each one, delivers it and marks it. An event that another
    /// worker holds at this moment is not delivered, and that is not a
    /// failure: it is the compare-and-set doing its job. Events beyond the
    /// budget are still waiting, and the next pass carries them.
    pub async fn dispatch_pending(
        &self,
        worker: &str,
        now: DateTime<Utc>,
    ) -> Result<DispatchReport, AuditError> {
        let mut report = DispatchReport::default();
        let waiting = self.outbox.pending(now, self.budget).await?;
        let lease_until = now
            + chrono::Duration::from_std(self.lease)
                .unwrap_or_else(|_| chrono::Duration::seconds(30));

        for entry in waiting {
            let Some(claimed) = self
                .outbox
                .claim(&entry.event.event_id, worker, lease_until, now)
                .await?
            else {
                // Another worker took it: it is not delivered twice.
                continue;
            };

            match self.sink.record(&claimed.event) {
                Ok(()) => match self
                    .outbox
                    .mark_delivered(&claimed.event.event_id, worker, now)
                    .await
                {
                    Ok(()) => report.delivered.push(claimed.event.event_id.clone()),
                    Err(error) => report
                        .uncertain
                        .push((claimed.event.event_id.clone(), error.to_string())),
                },
                Err(error) => {
                    let mut detail = error.to_string();
                    // The delivery did NOT happen: the event goes back to the market with
                    // its error and its attempt counted. Marking it as delivered
                    // would be lying about a fact.
                    if let Err(mark_error) = self
                        .outbox
                        .mark_undelivered(&claimed.event.event_id, worker, &detail)
                        .await
                    {
                        // It could not even be returned to the market: the event
                        // stays claimed until its lease expires. This is
                        // said, because a stuck event is a fact that
                        // has to be possible to look at.
                        detail = format!(
                            "{detail} (and it could not be returned to the market: {mark_error})"
                        );
                    }
                    report
                        .not_delivered
                        .push((claimed.event.event_id.clone(), detail));
                }
            }
        }

        Ok(report)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::event::{AuditContext, AuditResult};
    use crate::outbox::{AuditEntry, InMemoryAuditOutbox};
    use crate::sink::{FailingAuditSink, InMemoryAuditSink};

    fn the_event(event_id: &str) -> crate::event::AuditEvent {
        crate::event::AuditEvent::new(
            event_id.to_string(),
            AuditContext::new("hrn:hodei:iam:acme:User/alice", "acme", "corr-1"),
            chrono::DateTime::from_timestamp(1_700_000_000, 0).expect("the moment"),
            "publish",
            "raw/app/one.bin",
            Some("sha256:00".to_string()),
            AuditResult::Allowed,
        )
    }

    fn the_moment() -> chrono::DateTime<Utc> {
        chrono::DateTime::from_timestamp(1_700_000_000, 0).expect("the moment")
    }

    #[tokio::test]
    async fn the_dispatcher_delivers_the_pending_and_marks_it_delivered() {
        let outbox = Arc::new(InMemoryAuditOutbox::empty());
        outbox.put_pending(&the_event("e-1")).await.expect("put");
        let sink = Arc::new(InMemoryAuditSink::new());
        let dispatcher = AuditDispatcher::new(outbox.clone(), sink.clone());

        let report = dispatcher
            .dispatch_pending("worker-1", the_moment())
            .await
            .expect("dispatch");

        assert_eq!(report.delivered(), 1);
        assert!(report.not_delivered.is_empty());
        assert_eq!(sink.len(), 1);
        let entry = outbox.entry("e-1").await.expect("entry").expect("entry");
        assert_eq!(entry.state, crate::outbox::EntryState::Delivered);
    }

    #[tokio::test]
    async fn a_sink_that_fails_leaves_the_event_pending_and_visible() {
        let outbox = Arc::new(InMemoryAuditOutbox::empty());
        outbox.put_pending(&the_event("e-1")).await.expect("put");
        let sink = Arc::new(FailingAuditSink::new());
        let dispatcher = AuditDispatcher::new(outbox.clone(), sink.clone());

        let report = dispatcher
            .dispatch_pending("worker-1", the_moment())
            .await
            .expect("dispatch");

        assert_eq!(report.delivered(), 0);
        assert_eq!(report.not_delivered.len(), 1);
        let entry = outbox.entry("e-1").await.expect("entry").expect("entry");
        assert_eq!(entry.state, crate::outbox::EntryState::Pending);
        assert_eq!(entry.attempts, 1);
        assert!(entry.last_error.is_some());
    }

    #[tokio::test]
    async fn a_redelivery_is_one_logical_effect() {
        let outbox = Arc::new(InMemoryAuditOutbox::empty());
        outbox.put_pending(&the_event("e-1")).await.expect("put");
        let sink = Arc::new(InMemoryAuditSink::new());
        let dispatcher = AuditDispatcher::new(outbox.clone(), sink.clone());

        // The failure: the sink received the event, but the mark was not written.
        let claimed = outbox
            .claim(
                "e-1",
                "worker-1",
                the_moment() + chrono::Duration::minutes(1),
                the_moment(),
            )
            .await
            .expect("claim")
            .expect("the claim");
        sink.record(&claimed.event).expect("the sink received it");

        // The lease expires and the event goes back to the market.
        let later = the_moment() + chrono::Duration::minutes(10);
        let report = dispatcher
            .dispatch_pending("worker-2", later)
            .await
            .expect("dispatch");

        assert_eq!(report.delivered(), 1);
        assert_eq!(
            sink.len(),
            1,
            "the same event delivered twice is one logical effect"
        );
    }

    /// An outbox whose next marks are lost: the claim and the delivery are
    /// taken, the write of the mark is not. This is the ack-lost window
    /// between the sink saying yes and the mark being written, said a
    /// bounded number of times: after the loss, the store writes again.
    struct LostMarkOutbox {
        inner: InMemoryAuditOutbox,
        marks_to_lose: std::sync::atomic::AtomicUsize,
    }

    impl LostMarkOutbox {
        fn losing_next(count: usize) -> Self {
            Self {
                inner: InMemoryAuditOutbox::empty(),
                marks_to_lose: std::sync::atomic::AtomicUsize::new(count),
            }
        }
    }

    #[async_trait::async_trait]
    impl AuditOutbox for LostMarkOutbox {
        async fn put_pending(&self, event: &crate::event::AuditEvent) -> Result<(), AuditError> {
            self.inner.put_pending(event).await
        }

        async fn claim(
            &self,
            event_id: &str,
            worker: &str,
            lease_until: DateTime<Utc>,
            now: DateTime<Utc>,
        ) -> Result<Option<AuditEntry>, AuditError> {
            self.inner.claim(event_id, worker, lease_until, now).await
        }

        async fn mark_delivered(
            &self,
            event_id: &str,
            worker: &str,
            at: DateTime<Utc>,
        ) -> Result<(), AuditError> {
            let lost = self
                .marks_to_lose
                .fetch_update(
                    std::sync::atomic::Ordering::SeqCst,
                    std::sync::atomic::Ordering::SeqCst,
                    |value| if value > 0 { Some(value - 1) } else { None },
                )
                .is_ok();
            if lost {
                return Err(AuditError::StoreUnavailable {
                    detail: "the mark could not be written".to_string(),
                });
            }
            self.inner.mark_delivered(event_id, worker, at).await
        }

        async fn mark_undelivered(
            &self,
            event_id: &str,
            worker: &str,
            detail: &str,
        ) -> Result<(), AuditError> {
            self.inner.mark_undelivered(event_id, worker, detail).await
        }

        async fn pending(
            &self,
            now: DateTime<Utc>,
            budget: usize,
        ) -> Result<Vec<AuditEntry>, AuditError> {
            self.inner.pending(now, budget).await
        }

        async fn queue(&self, now: DateTime<Utc>) -> Result<crate::outbox::OutboxQueue, AuditError> {
            self.inner.queue(now).await
        }

        async fn entry(&self, event_id: &str) -> Result<Option<AuditEntry>, AuditError> {
            self.inner.entry(event_id).await
        }
    }

    /// A delivery whose mark was lost is said as uncertain, never as
    /// delivered: the sink said yes, the outbox does not know it, and the
    /// report names exactly that. The event stays claimed and observable,
    /// and the next pass redelivers it: the sink deduplicates by the
    /// identifier, so the redelivery is still one logical effect.
    #[tokio::test]
    async fn an_ack_lost_is_reported_as_uncertain_and_recovers_without_duplicating() {
        let outbox = Arc::new(LostMarkOutbox::losing_next(1));
        outbox.put_pending(&the_event("e-1")).await.expect("put");
        let sink = Arc::new(InMemoryAuditSink::new());
        let dispatcher = AuditDispatcher::new(outbox.clone(), sink.clone()).with_lease(
            std::time::Duration::from_secs(1),
        );

        let report = dispatcher
            .dispatch_pending("worker-1", the_moment())
            .await
            .expect("dispatch");

        assert_eq!(report.delivered(), 0);
        assert!(report.not_delivered.is_empty());
        assert_eq!(
            report.uncertain.len(),
            1,
            "the delivery happened and the mark was lost: it is uncertain, not delivered"
        );
        let entry = outbox
            .entry("e-1")
            .await
            .expect("entry")
            .expect("the entry");
        assert_eq!(
            entry.state,
            crate::outbox::EntryState::Claimed,
            "the event stays claimed: the fact is observable, not guessed"
        );
        assert_eq!(entry.lease_owner.as_deref(), Some("worker-1"));

        // The lease expires and the redelivery happens: the same event, the
        // same identifier, and the sink records it once.
        let later = the_moment() + chrono::Duration::minutes(10);
        let report = dispatcher
            .dispatch_pending("worker-2", later)
            .await
            .expect("dispatch");
        assert_eq!(report.delivered(), 1);
        assert_eq!(
            sink.len(),
            1,
            "the redelivery of the same event is one logical effect"
        );
    }

    /// One pass carries at most its budget: a queue bigger than the budget
    /// keeps its remainder waiting, and the next pass carries it.
    #[tokio::test]
    async fn a_pass_carries_its_budget_and_the_rest_waits() {
        let outbox = Arc::new(InMemoryAuditOutbox::empty());
        for identifier in ["e-1", "e-2", "e-3"] {
            outbox
                .put_pending(&the_event(identifier))
                .await
                .expect("put");
        }
        let sink = Arc::new(InMemoryAuditSink::new());
        let dispatcher = AuditDispatcher::new(outbox.clone(), sink.clone()).with_budget(1);
        assert_eq!(dispatcher.budget(), 1);

        let first = dispatcher
            .dispatch_pending("worker-1", the_moment())
            .await
            .expect("dispatch");
        assert_eq!(first.delivered(), 1, "the pass carried one event");
        assert_eq!(sink.len(), 1);
        assert_eq!(
            outbox.queue(the_moment()).await.expect("queue").waiting,
            2,
            "the rest of the queue is still waiting"
        );

        let second = dispatcher
            .dispatch_pending("worker-1", the_moment())
            .await
            .expect("dispatch");
        assert_eq!(second.delivered(), 1);
        let third = dispatcher
            .dispatch_pending("worker-1", the_moment())
            .await
            .expect("dispatch");
        assert_eq!(third.delivered(), 1);
        assert_eq!(sink.len(), 3, "each event was delivered exactly once");
    }
}
