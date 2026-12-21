//! The projector of the graph.
//!
//! The projector reads the events that were accepted and says what the graph
//! has to look like. It is a **pure function of the events**: the same events
//! produce the same change set, whatever order they are read in and however
//! many times they are read. That is what makes the graph rebuildable: the
//! rebuild replays the ledger through the same projector and gets the same
//! graph.
//!
//! It only projects the events that change the graph. A rejection is history
//! and not a change, and the projector says so by projecting nothing.
//!
//! A revision is a replacement, not an accumulation: an accepted evidence
//! that names the one it revises withdraws the previous support of the
//! relation it claims, in the same change set that adds its own. One
//! relation, one previous support, and nothing else: the supports of the
//! relations other evidence holds up stay exactly where they were.

use crate::domain::event::{EventEnvelope, EventType, EvidencePayload};
use crate::domain::evidence::EvidenceId;
use crate::domain::graph::{GraphChangeSet, GraphNode, GraphRelation, GraphRelationWithdrawal};
use crate::ports::graph::GraphProjector;

/// The identity of a piece of evidence, as a node of the graph.
///
/// The evidence lives in the account of the tenant that produced it, with
/// its own kind of resource, so that a node of the graph is named the same
/// way wherever it appears.
pub fn evidence_hrn(tenant: &kernel::Hrn, id: &crate::domain::evidence::EvidenceId) -> kernel::Hrn {
    // The identity of an evidence carries the algorithm of its digest, and
    // an identity does not hold a colon.
    let safe = id.as_str().replace(':', "-");
    kernel::Hrn::from_string(&format!(
        "hrn:{}:{}:{}:{}:Evidence/{}",
        tenant.partition(),
        tenant.service(),
        tenant.region(),
        tenant.account_id(),
        safe
    ))
    .expect("the identity of an evidence is a valid HRN")
}

/// The projector of the events of the evidence into the graph.
#[derive(Debug, Clone, Default)]
pub struct EvidenceGraphProjector;

impl EvidenceGraphProjector {
    /// A projector.
    pub fn new() -> Self {
        Self
    }
}

impl GraphProjector for EvidenceGraphProjector {
    /// The changes that an event implies.
    fn project(
        &self,
        event: &EventEnvelope,
    ) -> Result<GraphChangeSet, crate::ports::graph::ProjectionError> {
        let mut changes = GraphChangeSet::empty().with_cause(event.id().as_str());

        // Only the events that change the graph are projected. A rejection,
        // a failed projection or a checkpoint are history, not changes.
        if !event.event_type().mutates_graph() {
            return Ok(changes);
        }
        // A superseded evidence WITHDRAWS its support: a revision says
        // that the previous support goes away, one, and the others stay. The
        // withdrawal needs to know WHICH support it withdraws: without
        // the claim and without the superseded evidence, the event says
        // nothing about the graph.
        if matches!(event.event_type(), EventType::EvidenceSuperseded) {
            let Ok(payload) = event.payload_as::<EvidencePayload>() else {
                return Ok(changes);
            };
            let (Some(superseded), Some(claim)) =
                (payload.supersedes.clone(), payload.relation_claim.clone())
            else {
                return Ok(changes);
            };
            let mut changes = changes;
            for support in withdrawal_supports(&superseded) {
                changes = changes.with_withdrawal(GraphRelationWithdrawal::new(
                    claim.relation.clone(),
                    claim.from.clone(),
                    claim.to.clone(),
                    payload.tenant_hrn.clone(),
                    support,
                    event.occurred_at(),
                ));
            }
            return Ok(changes);
        }

        if !matches!(event.event_type(), EventType::EvidenceAccepted) {
            return Ok(changes);
        }

        let Ok(payload) = event.payload_as::<EvidencePayload>() else {
            // A payload that is not of the shape the event type declares says
            // nothing about the graph. It is not an error of the projection:
            // it is an event that does not project.
            return Ok(changes);
        };

        // The support a relation carries is the concrete evidence
        // record when the event names one, and the content digest for
        // historical events that carry none. The digest alone cannot
        // tell two producers, or two repositories, apart: the same
        // bytes are the same object, not the same evidence.
        let support = support_of(&payload);

        // The piece of evidence itself is a node.
        changes = changes.with_node(GraphNode::new(
            evidence_hrn(&payload.tenant_hrn, &support),
            payload.tenant_hrn.clone(),
            crate::domain::graph::NodeKind::Evidence,
            event.occurred_at(),
        ));

        // And the relation it claims, with the evidence that supports it.
        let Some(claim) = payload.relation_claim.clone() else {
            return Ok(changes);
        };

        changes = changes
            .with_node(GraphNode::new(
                claim.from.clone(),
                payload.tenant_hrn.clone(),
                claim.from_kind.clone(),
                event.occurred_at(),
            ))
            .with_node(GraphNode::new(
                claim.to.clone(),
                payload.tenant_hrn.clone(),
                claim.to_kind.clone(),
                event.occurred_at(),
            ))
            .with_relation(GraphRelation::new(
                claim.relation.clone(),
                claim.from.clone(),
                claim.to.clone(),
                payload.tenant_hrn.clone(),
                support.clone(),
                event.occurred_at(),
            ));

        // A revision REPLACES the support of the relation it revises: the
        // previous support goes away with this same change set, and every
        // other support of every other relation stays. The withdrawal names
        // the relation the new support claims and the evidence it replaces;
        // nothing that other evidence holds up is touched.
        if let Some(previous) = payload.supersedes.clone() {
            for withdrawn in withdrawal_supports(&previous) {
                changes = changes.with_withdrawal(GraphRelationWithdrawal::new(
                    claim.relation.clone(),
                    claim.from.clone(),
                    claim.to.clone(),
                    payload.tenant_hrn.clone(),
                    withdrawn,
                    event.occurred_at(),
                ));
            }
        }

        Ok(changes)
    }
}

/// The support an acceptance records: the identity of the concrete
/// evidence record when the event names one, and the content digest --
/// the identity of the object -- for historical events stored before
/// the payload carried `record_id`.
fn support_of(payload: &EvidencePayload) -> EvidenceId {
    payload
        .record_id
        .clone()
        .unwrap_or_else(|| payload.evidence_id.clone())
}

/// The supports a revision withdraws for the evidence it replaces.
///
/// The replaced record is named by its derived identity, whose last
/// segment is its content digest. Acceptances recorded the support
/// under that identity, and historical acceptances recorded it under
/// the digest alone, so the withdrawal names both forms when they
/// differ. Deleting a support that is not there is a no-op at the
/// store, which keeps a replay idempotent and leaves every other
/// support -- another producer's, another repository's -- untouched.
fn withdrawal_supports(supersedes: &EvidenceId) -> Vec<EvidenceId> {
    let mut supports = vec![supersedes.clone()];
    if let Some((_, suffix)) = supersedes.as_str().rsplit_once('-')
        && is_sha256_digest(suffix)
        && suffix != supersedes.as_str()
    {
        supports.push(EvidenceId::new(suffix));
    }
    supports
}

/// Whether the text is the way a sha256 content digest is written.
fn is_sha256_digest(text: &str) -> bool {
    let Some(value) = text.strip_prefix("sha256:") else {
        return false;
    };
    value.len() == 64
        && value
            .chars()
            .all(|character| character.is_ascii_digit() || ('a'..='f').contains(&character))
}
