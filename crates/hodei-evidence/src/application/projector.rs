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
///
/// The node is named by the SHA-256 of the complete identity, not by
/// the identity flattened into the HRN: flattening `:` to `-` would
/// name the same node for two identities that differ only there. The
/// hash is one-way on purpose -- the node is an anchor in the graph,
/// and the identity itself travels in the record, in the event payload
/// and in the relation support that names it.
///
/// The resource type is the canonical lower-case `evidence` -- the
/// same spelling [`crate::domain::graph::NodeKind::Evidence`] reads
/// back, and the only spelling the authorization mapper models: an
/// upper-case variant is rejected fail-closed there, which held back
/// every edge pointing at an evidence node (HSP-589). Graphs projected
/// before the rename carry the legacy `Evidence/` spelling; the
/// rebuild projects the new spelling from the ledger, and the rebuild
/// comparison treats both as the same node (see `rebuild`).
pub fn evidence_hrn(tenant: &kernel::Hrn, id: &crate::domain::evidence::EvidenceId) -> kernel::Hrn {
    use sha2::Digest;
    let hashed = format!("{:x}", sha2::Sha256::digest(id.as_str().as_bytes()));
    kernel::Hrn::from_string(&format!(
        "hrn:{}:{}:{}:{}:evidence/{}",
        tenant.partition(),
        tenant.service(),
        tenant.region(),
        tenant.account_id(),
        hashed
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
            return Ok(changes.with_withdrawal(GraphRelationWithdrawal::new(
                claim.relation.clone(),
                claim.from.clone(),
                claim.to.clone(),
                payload.tenant_hrn.clone(),
                withdrawal_support(&superseded),
                event.occurred_at(),
            )));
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
        // record when the event names one under the current derivation,
        // and the content digest for historical events: the projector
        // that wrote those named the support by digest alone. The
        // digest alone cannot tell two producers, or two repositories,
        // apart -- the same bytes are the same object, not the same
        // evidence -- which is why current events name their record.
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
            changes = changes.with_withdrawal(GraphRelationWithdrawal::new(
                claim.relation.clone(),
                claim.from.clone(),
                claim.to.clone(),
                payload.tenant_hrn.clone(),
                withdrawal_support(&previous),
                event.occurred_at(),
            ));
        }

        Ok(changes)
    }
}

/// The support an acceptance records.
///
/// An event that names its record under the current derivation records
/// the support under that record identity: two producers, or two
/// repositories, over the same bytes keep two supports. Every earlier
/// event -- no `record_id`, or one derived by the legacy encoding --
/// records the support under the content digest, the identity of the
/// object, exactly as the projector that first read it did: a rebuild
/// replays the same graph the ledger always produced.
fn support_of(payload: &EvidencePayload) -> EvidenceId {
    match &payload.record_id {
        Some(record_id) if crate::application::ingestion::is_current_identity(record_id) => {
            record_id.clone()
        }
        _ => payload.evidence_id.clone(),
    }
}

/// The one support a revision withdraws for the evidence it replaces,
/// named the way its acceptance recorded it.
///
/// The superseded identity says which era recorded it. A current
/// identity was recorded verbatim. A legacy identity ends in its
/// content digest, and the historical projector recorded the support
/// under that digest. Exactly one name is withdrawn: the digest is
/// shared by every record over the same bytes, so withdrawing it for a
/// current record could delete another producer's or another
/// repository's support of the same relation.
fn withdrawal_support(supersedes: &EvidenceId) -> EvidenceId {
    if crate::application::ingestion::is_current_identity(supersedes) {
        return supersedes.clone();
    }
    match supersedes.as_str().rsplit_once('-') {
        Some((_, suffix)) if is_sha256_digest(suffix) => EvidenceId::new(suffix),
        _ => supersedes.clone(),
    }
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
