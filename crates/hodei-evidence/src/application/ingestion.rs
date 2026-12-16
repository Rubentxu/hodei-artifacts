//! The acceptance of an incoming piece of evidence.
//!
//! This is the pipeline of the plan, from the envelope that arrives to the
//! event that records what was accepted:
//!
//! ```text
//! receive -> authenticate producer -> validate envelope/schema ->
//! calculate content digest -> deduplicate/idempotency check ->
//! preserve raw evidence -> normalize deterministically ->
//! validate canonical identities -> accept/reject -> append accepted event
//! ```
//!
//! Two rules run through all of it:
//!
//! - **Content precedes acceptance.** Raw and normalized blobs are preserved
//!   before the record and event. The ports do not provide a cross-store
//!   transaction: a later failure can leave orphan blobs.
//! - **The history is not overwritten.** The same delivery twice returns
//!   the result that already exists; the same external identity with
//!   different content is a new revision that keeps the previous one.

use crate::domain::content::ContentDigest;
use crate::domain::event::{EventEnvelope, EventId, EventType, EvidencePayload};
use crate::domain::evidence::{EvidenceId, EvidenceRecord, EvidenceType, Normalization};
use crate::domain::idempotency::IdempotencyKey;
use crate::domain::ingestion::{IngestionEnvelope, IngestionOutcome, RejectionReason};
use crate::domain::standards::sbom::Sbom;
#[allow(unused_imports)]
use crate::ports::EventLedger as _;
use crate::ports::{
    ContentStore, EnvelopeAuthenticator, EventLedger, EvidenceStore, ExpectedVersion,
};
use crate::standards::read_cyclonedx_17;
use chrono::Utc;
use std::sync::Arc;

/// The request of an ingestion: the envelope and the bytes it refers to.
#[derive(Debug, Clone)]
pub struct IngestionRequest {
    /// The envelope the producer delivered.
    pub envelope: IngestionEnvelope,
    /// The content the envelope refers to.
    pub content: Vec<u8>,
}

/// The acceptance of an incoming piece of evidence.
pub struct EvidenceIngestion {
    content_store: Arc<dyn ContentStore>,
    evidence_store: Arc<dyn EvidenceStore>,
    ledger: Arc<dyn EventLedger>,
    authenticator: Arc<dyn EnvelopeAuthenticator>,
}

impl EvidenceIngestion {
    /// The acceptance, over the four ports it needs.
    pub fn new(
        content_store: Arc<dyn ContentStore>,
        evidence_store: Arc<dyn EvidenceStore>,
        ledger: Arc<dyn EventLedger>,
        authenticator: Arc<dyn EnvelopeAuthenticator>,
    ) -> Self {
        Self {
            content_store,
            evidence_store,
            ledger,
            authenticator,
        }
    }

    /// Accepts an incoming piece of evidence.
    ///
    /// The outcome says what happened: it was accepted, it had been accepted
    /// already, it is a revision of something that was accepted, or it was
    /// refused with a reason.
    ///
    /// Returns a contract error instead of reusing an existing record when
    /// the same content was accepted under another normalizer major version.
    pub async fn ingest(
        &self,
        request: IngestionRequest,
    ) -> Result<IngestionOutcome, IngestionError> {
        let IngestionRequest {
            mut envelope,
            content,
        } = request;

        // 1. The producer is vouched for BEFORE anything else happens.
        if let Err(error) = self.authenticator.authenticate(&envelope).await {
            return self.reject(&envelope, rejection_for(error)).await;
        }

        // 2. The envelope has to be coherent.
        if let Err(reason) = validate_envelope(&envelope) {
            return self.reject(&envelope, reason).await;
        }

        // 3. The content has to be the content that was declared.
        let actual = ContentDigest::of_bytes(&content);
        if actual != envelope.content_digest {
            return self
                .reject(&envelope, RejectionReason::ContentDigestMismatch)
                .await;
        }

        // 4. The key of the delivery: the producer, the external identity,
        //    the content and the reading of the content.
        let key = IdempotencyKey::derive(
            &envelope.producer,
            &envelope.source,
            &envelope.content_digest,
            envelope.normalization.major_version(),
        );

        // 5. The content is preserved before the record exists: a claim
        //    without the bytes it claims cannot be checked later.
        let stored_raw = self
            .content_store
            .put(content.clone())
            .await
            .map_err(|error| IngestionError::Store(error.to_string()))?;

        // 6. The external identity of the producer says whether this is the
        //    first delivery of this thing, a repetition of it, or a new
        //    revision of it.
        let previous = match envelope.source.external_id.as_deref() {
            Some(external_id) => self
                .evidence_store
                .find_by_external_id(&envelope.producer, external_id)
                .await
                .map_err(|error| IngestionError::Store(error.to_string()))?,
            None => None,
        };

        // The same bytes only reuse a compatible reading. The immutable record
        // identity cannot represent a different normalizer major version.
        if let Some(previous) = &previous
            && previous.content().digest == envelope.content_digest
        {
            if previous.normalization().major_version() != envelope.normalization.major_version() {
                return Err(IngestionError::Contract(format!(
                    "the accepted normalizer major version {} is incompatible with requested major version {}",
                    previous.normalization().major_version(),
                    envelope.normalization.major_version(),
                )));
            }

            return Ok(IngestionOutcome::AlreadyAccepted {
                evidence_id: previous.id().clone(),
            });
        }

        // Legacy major-one records retain their original metadata-only contract.
        // A native reading is produced here, never selected by a client locator.
        if envelope.evidence_type == EvidenceType::Sbom
            && envelope.normalization.major_version() != "1"
        {
            if stored_raw != actual {
                return Err(IngestionError::Contract(
                    "the raw content store returned a different digest".into(),
                ));
            }
            let sbom = normalize_native_sbom(&content, &envelope.normalization)?;
            self.verified_content(&envelope.content_digest).await?;
            let material = serde_json::to_vec(&sbom)
                .map_err(|error| IngestionError::Contract(error.to_string()))?;
            let expected = ContentDigest::of_bytes(&material);
            let stored = self
                .content_store
                .put(material)
                .await
                .map_err(|error| IngestionError::Store(error.to_string()))?;
            if stored != expected {
                return Err(IngestionError::Contract(
                    "the material store returned a different digest".into(),
                ));
            }
            self.verified_content(&expected).await?;
            envelope.normalization.result_digest = Some(expected);
        }

        // 7. The record of the evidence.
        let record = record_from(&envelope);
        let evidence_id = record.id().clone();
        self.evidence_store
            .put(record)
            .await
            .map_err(|error| IngestionError::Store(error.to_string()))?;

        // 8. The event that records the acceptance, and the revision when
        //    this delivery revises something that was accepted before. The
        //    previous record is kept: the history is not overwritten.
        let supersedes = previous.as_ref().map(|previous| previous.id().clone());
        let event_id = self
            .append_event(
                &envelope,
                &key,
                EventType::EvidenceAccepted,
                supersedes.clone(),
            )
            .await?;

        Ok(match supersedes {
            Some(supersedes) => IngestionOutcome::Revised {
                evidence_id,
                supersedes,
                event_id,
            },
            None => IngestionOutcome::Accepted {
                evidence_id,
                event_id,
            },
        })
    }

    /// Withdraws the graph support of an accepted evidence record.
    ///
    /// Appends an `EvidenceSuperseded` event naming the relation claim
    /// of `envelope` and the record it supersedes: the projector
    /// withdraws exactly that record's support of that relation, and
    /// every other support stays. No evidence record is created,
    /// rewritten or deleted: the record whose support goes away
    /// remains in the history, unsaid by the graph.
    ///
    /// The two-step withdrawal of a claim (HSP-475) is: ingest a
    /// `withdrawn` observation carrying the old claim — which revises
    /// the previous record through its external identity and
    /// temporarily supports the same relation — and then call this
    /// with that withdrawal's envelope and record identity. The net
    /// is a relation with no support from this producer, and a
    /// complete history of both steps.
    ///
    /// Expiring an evidence (`valid_to`) never calls this: an expired
    /// support stays on the edge and the freshness dimension declares
    /// it expired. That is the v1 limitation, stated here so nobody
    /// reads expiry as withdrawal.
    pub async fn withdraw_support(
        &self,
        envelope: &IngestionEnvelope,
        supersedes_record_id: &EvidenceId,
    ) -> Result<EventId, IngestionError> {
        let key = IdempotencyKey::derive(
            &envelope.producer,
            &envelope.source,
            &envelope.content_digest,
            envelope.normalization.major_version(),
        );
        self.append_event(
            envelope,
            &key,
            EventType::EvidenceSuperseded,
            Some(supersedes_record_id.clone()),
        )
        .await
    }

    /// Reads the stored native CycloneDX material of an accepted evidence ID.
    ///
    /// Fetches the record, raw bytes and material through the existing stores.
    /// Returns the recovered SBOM only when both digests, the current signed
    /// normalizer profile and the entire re-normalized source agree. Missing,
    /// corrupt, legacy or incompatible material fails closed with a store or
    /// contract error. This reads no graph and writes nothing; the caller must
    /// authorize access to the evidence before requesting its material.
    pub async fn read_sbom(&self, id: &EvidenceId) -> Result<Sbom, IngestionError> {
        let record = self
            .evidence_store
            .get(id)
            .await
            .map_err(|error| IngestionError::Store(error.to_string()))?
            .ok_or_else(|| IngestionError::Contract("the evidence record is absent".into()))?;
        record
            .validate()
            .map_err(|error| IngestionError::Contract(error.to_string()))?;
        if record.id() != id || record.evidence_type() != &EvidenceType::Sbom {
            return Err(IngestionError::Contract(
                "the record does not identify an SBOM".into(),
            ));
        }
        let raw = self.verified_content(&record.content().digest).await?;
        let expected = normalize_native_sbom(&raw, record.normalization())?;
        let digest = record
            .normalization()
            .result_digest
            .as_ref()
            .ok_or_else(|| IngestionError::Contract("the record has no native material".into()))?;
        let material = self.verified_content(digest).await?;
        let recovered: Sbom = serde_json::from_slice(&material)
            .map_err(|error| IngestionError::Contract(error.to_string()))?;
        if recovered != expected {
            return Err(IngestionError::Contract(
                "the material does not match the normalized source".into(),
            ));
        }
        Ok(recovered)
    }

    async fn verified_content(&self, digest: &ContentDigest) -> Result<Vec<u8>, IngestionError> {
        if !digest.is_well_formed() {
            return Err(IngestionError::Contract(
                "the content digest is malformed".into(),
            ));
        }
        let bytes = self
            .content_store
            .get(digest)
            .await
            .map_err(|error| IngestionError::Store(error.to_string()))?
            .ok_or_else(|| IngestionError::Store("the referenced content is absent".into()))?;
        if ContentDigest::of_bytes(&bytes) != *digest {
            return Err(IngestionError::Contract(
                "the stored content digest does not match".into(),
            ));
        }
        Ok(bytes)
    }

    /// Records a refusal.
    ///
    /// A refusal is history: it is written down, so that the next producer
    /// that sends the same thing knows it was refused before. It does not
    /// touch the store of evidence, and it does not move the graph.
    async fn reject(
        &self,
        envelope: &IngestionEnvelope,
        reason: RejectionReason,
    ) -> Result<IngestionOutcome, IngestionError> {
        let key = IdempotencyKey::derive(
            &envelope.producer,
            &envelope.source,
            &envelope.content_digest,
            envelope.normalization.major_version(),
        );
        let _ = self
            .append_event(envelope, &key, EventType::EvidenceRejected, None)
            .await;
        tracing::info!(
            producer = %envelope.producer.id,
            reason = %reason,
            "evidence rejected"
        );
        Ok(IngestionOutcome::Rejected { reason })
    }

    /// Appends the event that records what happened.
    async fn append_event(
        &self,
        envelope: &IngestionEnvelope,
        key: &IdempotencyKey,
        event_type: EventType,
        supersedes: Option<EvidenceId>,
    ) -> Result<EventId, IngestionError> {
        // The writer asks where the stream is and writes at the position
        // that follows. That is the optimistic check: if another writer got
        // there first, the ledger says so.
        let stream = stream_of(&envelope.tenant_hrn);
        let current = self
            .ledger
            .position(&stream)
            .await
            .map_err(|error| IngestionError::Ledger(error.to_string()))?;
        let mut expected = match current {
            Some(position) => ExpectedVersion::At(position),
            None => ExpectedVersion::Absent,
        };
        let position = expected.next_position();

        let payload = EvidencePayload {
            evidence_id: EvidenceId::new(envelope.content_digest.to_string()),
            tenant_hrn: envelope.tenant_hrn.clone(),
            content_digest: envelope.content_digest.to_string(),
            supersedes,
            relation_claim: envelope.relation_claim.clone(),
        };

        let mut event = EventEnvelope::builder(
            EventId::new(format!("evt-{}", envelope.content_digest)),
            envelope.tenant_hrn.clone(),
            event_type,
        )
        .stream(stream.clone(), position)
        .occurred_at(envelope.observed_at)
        .recorded_at(Utc::now())
        .producer(envelope.producer.clone())
        .idempotency_key(key.clone())
        .typed_payload(payload)
        .map_err(|error| IngestionError::Contract(error.to_string()))?
        .build();

        // Another writer may have taken the position between the read and
        // the write. That is not a failure of the delivery: the event is
        // still valid, and it goes at the position that is free now. So
        // the write is tried again, a few times, and each time the position
        // is read again.
        let mut attempts = 0;
        loop {
            match self.ledger.append(expected, event.clone()).await {
                Ok(id) => return Ok(id),
                Err(crate::ports::LedgerError::VersionConflict { .. }) if attempts < RETRIES => {
                    attempts += 1;
                    let current = self
                        .ledger
                        .position(&stream)
                        .await
                        .map_err(|error| IngestionError::Ledger(error.to_string()))?;
                    expected = match current {
                        Some(position) => ExpectedVersion::At(position),
                        None => ExpectedVersion::Absent,
                    };
                    event = event.with_position(expected.next_position());
                }
                Err(error) => return Err(IngestionError::Ledger(error.to_string())),
            }
        }
    }
}

fn normalize_native_sbom(
    raw: &[u8],
    normalization: &Normalization,
) -> Result<Sbom, IngestionError> {
    let document =
        std::str::from_utf8(raw).map_err(|error| IngestionError::Contract(error.to_string()))?;
    let sbom =
        read_cyclonedx_17(document).map_err(|error| IngestionError::Contract(error.to_string()))?;
    if normalization.normalizer != sbom.format.normalizer()
        || normalization.version != sbom.normalizer_version
    {
        return Err(IngestionError::Contract(
            "the declared normalizer does not match the current source reader".into(),
        ));
    }
    Ok(sbom)
}

/// The error of an ingestion that could not be carried out.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum IngestionError {
    /// A port was not available.
    #[error("the store is not available: {0}")]
    Store(String),
    /// The ledger refused the event.
    #[error("the ledger refused the event: {0}")]
    Ledger(String),
    /// A contract could not be built.
    #[error("a contract could not be built: {0}")]
    Contract(String),
}

/// How many times a write is tried when another writer took the position.
const RETRIES: usize = 8;

/// The reason of a refusal, given the error of the authenticator.
fn rejection_for(error: crate::ports::AuthenticationError) -> RejectionReason {
    use crate::ports::AuthenticationError;
    match error {
        AuthenticationError::InvalidSignature
        | AuthenticationError::UnknownProducer
        | AuthenticationError::NotAllowedForAccount => RejectionReason::Unauthenticated,
        AuthenticationError::Unavailable => RejectionReason::Unavailable,
    }
}

/// Checks that the envelope is coherent.
fn validate_envelope(envelope: &IngestionEnvelope) -> Result<(), RejectionReason> {
    if envelope.tenant_hrn.account_id().is_empty() {
        return Err(RejectionReason::InvalidEnvelope(
            "the envelope has no account".to_string(),
        ));
    }
    if envelope.producer.id.trim().is_empty() {
        return Err(RejectionReason::InvalidEnvelope(
            "the envelope has no producer".to_string(),
        ));
    }
    if !envelope.content_digest.is_well_formed() {
        return Err(RejectionReason::InvalidEnvelope(
            "the declared digest is not well formed".to_string(),
        ));
    }
    if let (Some(valid_from), Some(valid_to)) = (envelope.valid_from, envelope.valid_to)
        && valid_to < valid_from
    {
        return Err(RejectionReason::InvalidEnvelope(
            "the evidence stops being true before it starts".to_string(),
        ));
    }
    Ok(())
}

/// The identity of a piece of evidence, derived from what makes it
/// different from another one.
///
/// It is the identity the record carries and the identity the graph
/// names the evidence node with, so an admission that knows the
/// envelope it is about to deliver also knows the node its accredited
/// relation will end at.
pub fn evidence_identity(envelope: &IngestionEnvelope) -> String {
    format!(
        "evd-{}-{}-{}-{}",
        envelope.evidence_type,
        envelope.producer.id,
        envelope.source.external_id.as_deref().unwrap_or("none"),
        envelope.content_digest
    )
}

/// The record of the evidence of an envelope.
///
/// The identity of the record is **derived**, so that the same evidence
/// accepted twice has the same identity and the acceptance is idempotent
/// without a table of lookups. And it is derived from everything that makes
/// two pieces of evidence different pieces of evidence: the kind, the
/// producer, the external identity the producer gave it, and the content.
///
/// The content alone is not enough. The same bytes said by two producers are
/// two claims, and the same bytes under two kinds are two claims: the
/// attestation that says "this is the provenance" and the same attestation
/// that says "this is the signature verification" are two readings of one
/// document, and a graph that kept only one of them would be saying
/// something that nobody said.
fn record_from(envelope: &IngestionEnvelope) -> EvidenceRecord {
    let mut builder = EvidenceRecord::builder(
        EvidenceId::new(evidence_identity(envelope)),
        envelope.tenant_hrn.clone(),
    )
    .subjects(envelope.subject_refs.clone())
    .evidence_type(envelope.evidence_type.clone())
    .producer(envelope.producer.clone())
    .source(envelope.source.clone())
    .content(crate::domain::content::ContentRef::by_digest(
        envelope.content_digest.clone(),
    ))
    .observed_at(envelope.observed_at)
    .verification(envelope.verification.clone())
    .normalization(envelope.normalization.clone())
    .correlation_id(envelope.correlation_id.clone().unwrap_or_default());
    if let Some(valid_to) = envelope.valid_to {
        builder = builder.valid_to(valid_to);
    }
    builder.build()
}

/// The stream of the events of an account.
fn stream_of(tenant: &kernel::Hrn) -> String {
    format!("tenant-{}", tenant.account_id())
}
