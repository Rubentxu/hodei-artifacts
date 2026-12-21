//! The projection of the ledger into the graph, with su checkpoint.
//!
//! The projector is run over the ledger, and it has to be able to fail: a
//! projection that cannot fail is a projection that cannot be recovered.
//! When it fails, the events stay where they are (they are durable), the
//! checkpoint does not move (so the lag is visible), and a later run picks
//! up where it left off.
//!
//! The checkpoint says **the next position to project**. It moves only when
//! the change set has been applied, so an event is never applied twice by
//! the same consumer and never skipped.

use crate::GraphChangeSet;
use crate::domain::event::{EventEnvelope, EventType, EvidencePayload};
use crate::domain::evidence::EvidenceId;
use crate::domain::graph::RelationClaim;
use crate::ports::graph::{GraphError, GraphProjector, GraphWriter};
use crate::ports::{EventLedger, EvidenceStore, LedgerCursor, LedgerError};
use std::sync::Arc;

/// How many events are read at a time.
const PAGE: usize = 256;

/// The error of a projection that could not be carried out.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ProjectionError {
    /// The ledger could not be read.
    #[error("the ledger could not be read: {0}")]
    Ledger(String),
    /// The graph could not be written.
    #[error("the graph could not be written: {0}")]
    Graph(String),
    /// The projector could not project an event.
    #[error("the projector failed: {0}")]
    Projector(String),
}

/// What a projection did.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ProjectionReport {
    /// The events that were read.
    pub events_read: usize,
    /// The events that changed the graph.
    pub events_applied: usize,
    /// The events that did not change anything.
    pub events_ignored: usize,
    /// The position the projection is at now.
    pub checkpoint: u64,
}

/// The checkpoints of the projections.
///
/// One per consumer and stream: two consumers of the same stream are two
/// projections, and each one has to say where it is.
#[async_trait::async_trait]
pub trait ProjectionCheckpoints: Send + Sync {
    /// Where a consumer is, or nothing when it has not started.
    async fn checkpoint(&self, consumer: &str, stream_id: &str) -> Result<Option<u64>, GraphError>;

    /// Says where a consumer is.
    async fn set_checkpoint(
        &self,
        consumer: &str,
        stream_id: &str,
        position: u64,
    ) -> Result<(), GraphError>;
}

/// The delivery of one event at the projection frontier: who consumes
/// it, which stream it came from, at which position, and which event it
/// is. The four together are the identity of the delivery — the same
/// four delivered again are THE SAME delivery, and the frontier answers
/// for it once.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProjectionDelivery {
    /// The consumer that projects.
    pub consumer: String,
    /// The stream the event came from.
    pub stream_id: String,
    /// The position the event holds in the stream.
    pub position: u64,
    /// The identity of the event.
    pub event_id: String,
}

/// What a frontier commit answered: whether it replayed an already
/// committed delivery, where the checkpoint stands now, and the receipt
/// that certifies the delta of this delivery was applied.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProjectionReceipt {
    /// True when the delivery had already committed: nothing was
    /// written again and the answer is the committed one.
    pub replayed: bool,
    /// The checkpoint the store reports after the commit.
    pub checkpoint: u64,
    /// The receipt: the ledger position the delta came from and the
    /// fingerprint of the changeset that carried it.
    pub receipt: String,
}

/// The frontier of a projection: the writer and the checkpoint are the
/// same store, so one transaction carries the changes, the deltas and
/// the checkpoint — a crash between the mutation and the ACK cannot
/// lose one and keep the other, and the replay of the same delivery
/// answers with the committed receipt instead of writing again.
#[async_trait::async_trait]
pub trait ProjectionFrontier: Send + Sync {
    /// Applies the changeset, emits its deltas and moves the checkpoint
    /// in ONE transaction. A changeset that is empty moves the
    /// checkpoint alone: an event the projector ignored is still an
    /// event the checkpoint has to say was seen.
    async fn apply_and_checkpoint(
        &self,
        changes: GraphChangeSet,
        delivery: &ProjectionDelivery,
    ) -> Result<ProjectionReceipt, GraphError>;

    /// Where a consumer is, or nothing when it has not started.
    async fn checkpoint(&self, consumer: &str, stream_id: &str) -> Result<Option<u64>, GraphError>;
}

/// Whether an event's evidence record has not landed yet.
///
/// The acceptance event precedes its record by design, so the ledger
/// can hold the event while the record is still in flight -- an
/// interruption between the two writes leaves exactly that. Projecting
/// such an event would credit graph support to a record that does not
/// exist, and advancing the checkpoint past it would make the phantom
/// permanent. The runners therefore stop before the event and leave
/// the checkpoint where it is; a later run, once the record has
/// landed, resumes and projects it once, in order. An event that names
/// no record (the shape stored before the payload carried one, without
/// a claim to reconstruct it from) is not gated: under the order that
/// wrote those events the record always preceded the event.
async fn record_missing(
    evidence: &dyn EvidenceStore,
    event: &EventEnvelope,
) -> Result<bool, ProjectionError> {
    if !matches!(
        event.event_type(),
        EventType::EvidenceAccepted | EventType::EvidenceSuperseded
    ) {
        return Ok(false);
    }
    let Ok(payload) = event.payload_as::<EvidencePayload>() else {
        return Ok(false);
    };
    let Some(record_id) = payload
        .record_id
        .clone()
        .or_else(|| payload.relation_claim.as_ref().and_then(record_id_of_claim))
    else {
        return Ok(false);
    };
    match evidence.get(&record_id).await {
        Ok(Some(_)) => Ok(false),
        Ok(None) => Ok(true),
        Err(error) => Err(ProjectionError::Graph(error.to_string())),
    }
}

/// The record a relation claim names, when the claim's evidence end
/// carries a derived record identity.
///
/// The claim ends at the evidence node named by the record identity,
/// with the digest's colon flattened by the HRN. The identity itself
/// may contain `/` (subjects, external identities), so the resource is
/// everything after the evidence type marker, and only the exact
/// `-sha256-<64 hex>` tail at the very end reconstructs
/// unambiguously: the digest is the last field of every derivation.
/// Anything else names no record this way.
fn record_id_of_claim(claim: &RelationClaim) -> Option<EvidenceId> {
    let text = claim.to.to_string();
    // Both spellings name the same node: the legacy upper-case
    // `Evidence/` of graphs projected before HSP-589 and the canonical
    // lower-case `evidence/` the projector writes now. A historical
    // claim recorded under either still names its record this way.
    let resource = text
        .split_once(":evidence/")
        .or_else(|| text.split_once(":Evidence/"))?
        .1;
    let tail = "-sha256-";
    let hex_start = resource.len().checked_sub(tail.len() + 64)?;
    let (prefix, tail_and_hex) = resource.split_at(hex_start);
    let hex = tail_and_hex.strip_prefix(tail)?;
    let is_digest = hex
        .bytes()
        .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte));
    is_digest.then(|| EvidenceId::new(format!("{prefix}-sha256:{hex}")))
}

/// Projects a stream into the graph, from where the checkpoint left it.
///
/// An accepted or superseded event whose evidence record has not
/// landed yet stops the projection before it, with the checkpoint
/// unmoved past it, so a later run resumes once the record exists.
pub async fn project_stream<L, W, C>(
    ledger: &L,
    projector: &dyn GraphProjector,
    writer: &W,
    checkpoints: &C,
    evidence: &dyn EvidenceStore,
    consumer: &str,
    stream_id: &str,
) -> Result<ProjectionReport, ProjectionError>
where
    L: EventLedger + ?Sized,
    W: GraphWriter + ?Sized,
    C: ProjectionCheckpoints + ?Sized,
{
    let mut report = ProjectionReport::default();

    let start = checkpoints
        .checkpoint(consumer, stream_id)
        .await
        .map_err(graph_error)?
        .unwrap_or(0);
    report.checkpoint = start;

    let mut cursor = LedgerCursor::from_position(stream_id.to_string(), start);

    loop {
        let page = ledger
            .read(cursor.clone(), PAGE)
            .await
            .map_err(ledger_error)?;
        if page.events.is_empty() {
            break;
        }

        for event in &page.events {
            report.events_read += 1;

            // The record has not landed yet: stop before this event,
            // checkpoint unmoved, so no support is credited to a record
            // that does not exist and a later run resumes here.
            if record_missing(evidence, event).await? {
                return Ok(report);
            }

            // A projector that fails leaves the event where it is: the
            // event is durable, and the checkpoint does not move, so the
            // lag is visible and a later run will try again.
            let changes = projector.project(event).map_err(projector_error)?;

            if changes.is_empty() {
                report.events_ignored += 1;
            } else {
                writer.apply(changes).await.map_err(graph_error)?;
                report.events_applied += 1;
            }

            // The checkpoint moves once the event has been dealt with.
            let next = event.stream_position() + 1;
            checkpoints
                .set_checkpoint(consumer, stream_id, next)
                .await
                .map_err(graph_error)?;
            report.checkpoint = next;
        }

        let Some(next) = page.next_cursor else {
            break;
        };
        cursor = next;
    }

    Ok(report)
}

/// The error of a ledger that could not be read.
fn ledger_error(error: LedgerError) -> ProjectionError {
    ProjectionError::Ledger(error.to_string())
}

/// The error of a graph that could not be written.
fn graph_error(error: GraphError) -> ProjectionError {
    ProjectionError::Graph(error.to_string())
}

/// The error of a projector that could not project.
fn projector_error(error: crate::ports::graph::ProjectionError) -> ProjectionError {
    ProjectionError::Projector(error.to_string())
}

/// A graph writer and a checkpoint store that are the same thing.
///
/// It is a convenience for the wiring, not a rule: the ports stay separate,
/// so a deployment can keep the checkpoints somewhere else.
pub struct GraphProjection {
    ledger: Arc<dyn crate::ports::EventLedger>,
    projector: Arc<dyn GraphProjector>,
    writer: Arc<dyn GraphWriter>,
    checkpoints: Arc<dyn ProjectionCheckpoints>,
    evidence: Arc<dyn EvidenceStore>,
}

impl GraphProjection {
    /// The projection, over the five things it needs.
    pub fn new(
        ledger: Arc<dyn crate::ports::EventLedger>,
        projector: Arc<dyn GraphProjector>,
        writer: Arc<dyn GraphWriter>,
        checkpoints: Arc<dyn ProjectionCheckpoints>,
        evidence: Arc<dyn EvidenceStore>,
    ) -> Self {
        Self {
            ledger,
            projector,
            writer,
            checkpoints,
            evidence,
        }
    }

    /// Projects a stream.
    pub async fn project(
        &self,
        consumer: &str,
        stream_id: &str,
    ) -> Result<ProjectionReport, ProjectionError> {
        project_stream(
            self.ledger.as_ref(),
            self.projector.as_ref(),
            self.writer.as_ref(),
            self.checkpoints.as_ref(),
            self.evidence.as_ref(),
            consumer,
            stream_id,
        )
        .await
    }
}

/// A change set that is empty.
pub fn empty_changes() -> GraphChangeSet {
    GraphChangeSet::empty()
}

/// Projects a stream through a frontier: the changes, the deltas and
/// the checkpoint of every event are ONE transaction, so a crash
/// between the mutation and the ACK leaves nothing half-done — the
/// checkpoint is where the graph is, and the replay of a delivered
/// event answers with its committed receipt.
pub async fn project_stream_via_frontier<L, P, F>(
    ledger: &L,
    projector: &dyn GraphProjector,
    frontier: &F,
    evidence: &dyn EvidenceStore,
    consumer: &str,
    stream_id: &str,
) -> Result<ProjectionReport, ProjectionError>
where
    L: EventLedger + ?Sized,
    P: GraphProjector + ?Sized,
    F: ProjectionFrontier + ?Sized,
{
    let mut report = ProjectionReport::default();

    let start = frontier
        .checkpoint(consumer, stream_id)
        .await
        .map_err(graph_error)?
        .unwrap_or(0);
    report.checkpoint = start;

    let mut cursor = LedgerCursor::from_position(stream_id.to_string(), start);

    loop {
        let page = ledger
            .read(cursor.clone(), PAGE)
            .await
            .map_err(ledger_error)?;
        if page.events.is_empty() {
            break;
        }

        for event in &page.events {
            report.events_read += 1;
            // The record has not landed yet: stop before this event,
            // checkpoint unmoved, as in `project_stream`.
            if record_missing(evidence, event).await? {
                return Ok(report);
            }
            let changes = projector.project(event).map_err(projector_error)?;
            let delivery = ProjectionDelivery {
                consumer: consumer.to_string(),
                stream_id: stream_id.to_string(),
                position: event.stream_position(),
                event_id: event.id().as_str().to_string(),
            };
            if changes.is_empty() {
                report.events_ignored += 1;
            } else {
                report.events_applied += 1;
            }
            let receipt = frontier
                .apply_and_checkpoint(changes, &delivery)
                .await
                .map_err(graph_error)?;
            report.checkpoint = receipt.checkpoint;
        }

        let Some(next) = page.next_cursor else {
            break;
        };
        cursor = next;
    }

    Ok(report)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::application::projector::evidence_hrn;
    use crate::domain::graph::{NodeKind, RelationType};

    fn claim_to(identity: &str) -> RelationClaim {
        let tenant = kernel::Hrn::from_string("hrn:hodei:artifacts:eu:acme:Artifact/repo-a/x")
            .expect("an hrn");
        RelationClaim {
            relation: RelationType::Produced,
            from: tenant.clone(),
            to: evidence_hrn(&tenant, &EvidenceId::new(identity)),
            from_kind: NodeKind::Artifact,
            to_kind: NodeKind::Evidence,
        }
    }

    /// A claim as historical events recorded it: the evidence node
    /// named by the identity with its colons flattened. Both
    /// spellings occur in ledgers: the legacy upper-case `Evidence/`
    /// and the canonical lower-case `evidence/` (HSP-589).
    fn legacy_claim_to(identity: &str) -> RelationClaim {
        legacy_claim_to_spelled(identity, "Evidence")
    }

    fn legacy_claim_to_spelled(identity: &str, spelling: &str) -> RelationClaim {
        let tenant = kernel::Hrn::from_string("hrn:hodei:artifacts:eu:acme:Artifact/repo-a/x")
            .expect("an hrn");
        let flattened = identity.replace(':', "-");
        let to = kernel::Hrn::from_string(&format!(
            "hrn:hodei:artifacts:eu:acme:{spelling}/{flattened}"
        ))
        .expect("a legacy evidence hrn");
        RelationClaim {
            relation: RelationType::Produced,
            from: tenant,
            to,
            from_kind: NodeKind::Artifact,
            to_kind: NodeKind::Evidence,
        }
    }

    /// The claim reconstruction reads the record back from a legacy
    /// evidence node even when the identity itself carries `/`
    /// separators: the digest tail is anchored at the end. Current
    /// nodes are named by hash of the identity and name no record
    /// this way -- their events carry `record_id` in the payload.
    #[test]
    fn a_legacy_claim_names_its_record_back_through_the_evidence_node() {
        let hex = "a".repeat(64);
        for identity in [
            format!("evd2-71-x/y/z-sbom71-sha256:{hex}"),
            format!("evd-sbom-p1-acme/path/file.bin-sha256:{hex}"),
        ] {
            // The legacy upper-case spelling and the canonical
            // lower-case one both resolve back to the same record.
            for spelling in ["Evidence", "evidence"] {
                let recovered = record_id_of_claim(&legacy_claim_to_spelled(&identity, spelling))
                    .expect("the claim names a record");
                assert_eq!(recovered.as_str(), identity);
            }
            let recovered =
                record_id_of_claim(&legacy_claim_to(&identity)).expect("the claim names a record");
            assert_eq!(recovered.as_str(), identity);
            assert!(record_id_of_claim(&claim_to(&identity)).is_none());
        }
    }

    /// A claim whose evidence end does not end in a digest names no
    /// record this way.
    #[test]
    fn a_claim_without_a_digest_tail_names_no_record() {
        assert!(record_id_of_claim(&claim_to("evd2-not-a-digest")).is_none());
    }
}
