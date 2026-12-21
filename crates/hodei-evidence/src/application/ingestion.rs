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
//! - **The event precedes the record, and success needs the event.** The
//!   acceptance event is appended -- or found by its stable idempotency
//!   key -- before the record is stored, so a success is never reported
//!   for an acceptance the ledger does not hold. A delivery whose event
//!   cannot be confirmed is `IngestionError::Pending`, never a success,
//!   and the same delivery retried reconciles by the same key.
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
    ContentStore, EnvelopeAuthenticator, EventLedger, EvidenceStore, ExpectedVersion, StoreError,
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
        let key = IdempotencyKey::derive_claim(&envelope);

        // 5. The content is preserved before the record exists: a claim
        //    without the bytes it claims cannot be checked later.
        let stored_raw = self
            .content_store
            .put(content.clone())
            .await
            .map_err(|error| IngestionError::Store(error.to_string()))?;

        // 6. The external identity of the producer says whether this is the
        //    first delivery of this thing, a repetition of it, or a new
        //    revision of it. But an external identity is only unique inside
        //    the claim it names: the same producer, external identity and
        //    bytes spoken about another subject (another repository, say)
        //    are another evidence, never a repetition or a revision of the
        //    first one. Only a previous record over the same claim -- tenant,
        //    subjects, kind, verification, schema and validity -- carries
        //    the delivery forward.
        //
        // The external index names one record: the latest put under that
        // identity. When another subject's delivery took it (A-B-A), the
        // candidate this delivery needs is elsewhere: first by the derived
        // record identity (a repetition finds its own record, whatever a
        // different observed_at says), then by scanning this delivery's
        // subjects for the latest record this producer filed under the
        // same external identity and claim (a revision supersedes it).
        let intended = record_from(&envelope);
        let by_external = match envelope.source.external_id.as_deref() {
            Some(external_id) => self
                .evidence_store
                .find_by_external_id(&envelope.producer, external_id)
                .await
                .map_err(|error| IngestionError::Store(error.to_string()))?,
            None => None,
        };
        let external_discarded = by_external.is_some()
            && !by_external
                .as_ref()
                .is_some_and(|p| same_claim(p, &intended));
        let mut previous = by_external.filter(|previous| same_claim(previous, &intended));
        if previous.is_none()
            && let Some(existing) = self
                .evidence_store
                .get(intended.id())
                .await
                .map_err(|error| IngestionError::Store(error.to_string()))?
            && same_claim(&existing, &intended)
        {
            previous = Some(existing);
        }
        if previous.is_none() && external_discarded {
            previous = self.revision_candidate(&envelope, &intended).await?;
        }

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

            // A record without its event is a pending acceptance: an
            // interruption between the two writes under the old order
            // left exactly that. Success is only reported once the event
            // is confirmed -- appended now, or found by its stable key.
            // The supersedes link of such a pre-existing orphan is not
            // recoverable from the record, so the healed event names
            // none and the confirmation does not compare supersedes;
            // records accepted by this order always have their event
            // before the record exists.
            self.append_event(
                &envelope,
                &key,
                EventType::EvidenceAccepted,
                None,
                false,
                Some(previous.id()),
            )
            .await?;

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

        // 7. The record of the evidence, and the event that records its
        //    acceptance. The event comes first: it is the durable intent
        //    a retry reconciles by the stable key, so an interruption
        //    after it is healed by the next delivery instead of leaving
        //    a record the ledger never heard of. The previous record is
        //    kept: the history is not overwritten.
        let record = record_from(&envelope);
        let evidence_id = record.id().clone();

        // A record identity that already holds different metadata can
        // never be stored (records are immutable), so refuse before
        // recording an acceptance the store would only reject.
        if let Some(existing) = self
            .evidence_store
            .get(&evidence_id)
            .await
            .map_err(|error| IngestionError::Store(error.to_string()))?
            && existing != record
        {
            return Err(IngestionError::Contract(format!(
                "evidence identity '{}' already has different immutable metadata",
                evidence_id
            )));
        }

        let supersedes = previous.as_ref().map(|previous| previous.id().clone());
        let event_id = self
            .append_event(
                &envelope,
                &key,
                EventType::EvidenceAccepted,
                supersedes.clone(),
                true,
                None,
            )
            .await?;

        // The event is confirmed; storing the record may still fail. That
        // is a pending acceptance, not a lost one: the retry finds the
        // event by its key and stores the record, without a second event.
        self.evidence_store.put(record).await.map_err(|error| match error {
            StoreError::Unavailable(message) => IngestionError::Pending(format!(
                "the event {event_id} is recorded but the evidence record is not confirmed: {message}"
            )),
            other => IngestionError::Store(other.to_string()),
        })?;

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

    /// The latest record this producer filed under the same external
    /// identity and the same claim, over this delivery's subjects.
    ///
    /// The external index names only the latest put, so after another
    /// subject's delivery took it, this subject's own previous record
    /// is found by scanning its subjects -- the store already answers
    /// per subject and account. The latest by recording moment (then
    /// identity, for determinism) is the one a revision supersedes.
    async fn revision_candidate(
        &self,
        envelope: &IngestionEnvelope,
        intended: &EvidenceRecord,
    ) -> Result<Option<EvidenceRecord>, IngestionError> {
        let Some(external_id) = envelope.source.external_id.as_deref() else {
            return Ok(None);
        };
        let mut subjects: Vec<&kernel::Hrn> = envelope.subject_refs.iter().collect();
        if subjects.is_empty() {
            subjects.push(&envelope.tenant_hrn);
        }
        let mut candidates: std::collections::BTreeMap<String, EvidenceRecord> =
            std::collections::BTreeMap::new();
        for subject in subjects {
            let records = self
                .evidence_store
                .evidence_of_subject(envelope.tenant_hrn.account_id(), subject)
                .await
                .map_err(|error| IngestionError::Store(error.to_string()))?;
            for record in records {
                if record.producer() == &envelope.producer
                    && record.source().external_id.as_deref() == Some(external_id)
                    && same_claim(&record, intended)
                {
                    candidates.insert(record.id().to_string(), record);
                }
            }
        }
        Ok(candidates.into_values().max_by(|left, right| {
            (left.recorded_at(), left.id().as_str())
                .cmp(&(right.recorded_at(), right.id().as_str()))
        }))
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
        let key = IdempotencyKey::derive_claim(envelope);
        self.append_event(
            envelope,
            &key,
            EventType::EvidenceSuperseded,
            Some(supersedes_record_id.clone()),
            true,
            None,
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
    /// touch the store of evidence, and it does not move the graph. A
    /// refusal whose event cannot be confirmed is an explicit error,
    /// never a reported rejection: the caller must not be told the
    /// refusal is history when the ledger does not hold it.
    async fn reject(
        &self,
        envelope: &IngestionEnvelope,
        reason: RejectionReason,
    ) -> Result<IngestionOutcome, IngestionError> {
        let key = IdempotencyKey::derive_claim(envelope);
        let event_id = self
            .append_event(
                envelope,
                &key,
                EventType::EvidenceRejected,
                None,
                true,
                None,
            )
            .await?;
        tracing::info!(
            producer = %envelope.producer.id,
            reason = %reason,
            event_id = %event_id,
            "evidence rejected"
        );
        Ok(IngestionOutcome::Rejected { reason })
    }

    /// Appends the event that records what happened.
    ///
    /// The delivery is reconciled by its stable idempotency key before
    /// anything is written, and again inside every retry iteration,
    /// after the position is read and before the append: a delivery
    /// that already recorded its event -- first attempt, a write whose
    /// response was lost, or a concurrent twin that won the same head
    /// -- returns that event's identity and writes nothing, wherever
    /// the stream has moved since. The key alone is never trusted: the
    /// recorded event is verified against the payload this delivery
    /// intends to record (type, tenant, evidence, supersedes, claim),
    /// and a mismatch is an explicit contract error -- the recorded
    /// event is not this delivery, so neither success nor silent
    /// suppression is honest. Three outcomes are kept apart: confirmed
    /// (the verified event is there), not written (the ledger refused
    /// and a fresh lookup confirms the absence: an explicit ledger
    /// error), and unconfirmed (the ledger cannot be asked:
    /// `IngestionError::Pending`, retried with the same envelope).
    /// Success is never reported for an event whose presence was not
    /// confirmed.
    async fn append_event(
        &self,
        envelope: &IngestionEnvelope,
        key: &IdempotencyKey,
        event_type: EventType,
        supersedes: Option<EvidenceId>,
        supersedes_known: bool,
        known_record_id: Option<&EvidenceId>,
    ) -> Result<EventId, IngestionError> {
        let stream = stream_of(&envelope.tenant_hrn);
        // The record this event is about, for the types that accept or
        // supersede one: the projection holds the event until that
        // record exists. A rejection records no record. Healing a
        // pre-existing record names the record that is already there --
        // its identity may predate the current derivation -- so the
        // event reconciles with the one its first delivery recorded.
        let record_id = match event_type {
            EventType::EvidenceAccepted | EventType::EvidenceSuperseded => Some(
                known_record_id
                    .cloned()
                    .unwrap_or_else(|| EvidenceId::new(evidence_identity(envelope))),
            ),
            _ => None,
        };
        let intended = EvidencePayload {
            evidence_id: EvidenceId::new(envelope.content_digest.to_string()),
            tenant_hrn: envelope.tenant_hrn.clone(),
            subjects: envelope.subject_refs.clone(),
            content_digest: envelope.content_digest.to_string(),
            record_id,
            supersedes,
            relation_claim: envelope.relation_claim.clone(),
        };

        // Already recorded? The stable key is the identity of this
        // delivery, so a retry -- after an interruption, a restart, or
        // a lost response -- finds the event instead of duplicating it.
        if let Some(event_id) = self
            .confirmed_event(
                &stream,
                key,
                &event_type,
                envelope,
                &intended,
                supersedes_known,
            )
            .await?
        {
            return Ok(event_id);
        }

        // Another writer may have taken the position between the read and
        // the write. That is not a failure of the delivery: the event is
        // still valid, and it goes at the position that is free now. So
        // the write is tried again, a few times, and each iteration
        // reconciles by key after reading the position and before
        // appending -- a twin that committed meanwhile, or a write that
        // landed but reported a conflict, must not be appended twice.
        let mut attempts = 0;
        loop {
            let current = self
                .ledger
                .position(&stream)
                .await
                .map_err(|error| Self::unconfirmed(&stream, error))?;
            let expected = match current {
                Some(position) => ExpectedVersion::At(position),
                None => ExpectedVersion::Absent,
            };

            if let Some(event_id) = self
                .confirmed_event(
                    &stream,
                    key,
                    &event_type,
                    envelope,
                    &intended,
                    supersedes_known,
                )
                .await?
            {
                return Ok(event_id);
            }

            let position = expected.next_position();
            let event = EventEnvelope::builder(
                EventId::new(format!("evt-{}", envelope.content_digest)),
                envelope.tenant_hrn.clone(),
                event_type.clone(),
            )
            .stream(stream.clone(), position)
            .occurred_at(envelope.observed_at)
            .recorded_at(Utc::now())
            .producer(envelope.producer.clone())
            .idempotency_key(key.clone())
            .typed_payload(intended.clone())
            .map_err(|error| IngestionError::Contract(error.to_string()))?
            .build();

            match self.ledger.append(expected, event).await {
                Ok(id) => return Ok(id),
                Err(crate::ports::LedgerError::VersionConflict { .. }) if attempts < RETRIES => {
                    attempts += 1;
                }
                Err(crate::ports::LedgerError::Unavailable(message)) => {
                    // The response was lost, or the write never landed:
                    // only the ledger can say which. Found and verified:
                    // confirmed. Absent on a fresh lookup: the write did
                    // not happen, an explicit error. Not answerable:
                    // pending.
                    return match self
                        .ledger
                        .find_by_idempotency_key(&stream, key, &event_type)
                        .await
                    {
                        Ok(Some(stored)) => Self::verify_recorded(
                            &stored,
                            &event_type,
                            envelope,
                            &intended,
                            supersedes_known,
                        ),
                        Ok(None) => Err(IngestionError::Ledger(message)),
                        Err(error) => Err(Self::unconfirmed(&stream, error)),
                    };
                }
                Err(crate::ports::LedgerError::Duplicate) => {
                    if let Some(event_id) = self
                        .confirmed_event(
                            &stream,
                            key,
                            &event_type,
                            envelope,
                            &intended,
                            supersedes_known,
                        )
                        .await?
                    {
                        return Ok(event_id);
                    }
                    return Err(IngestionError::Ledger(
                        "the event was already recorded but cannot be found".into(),
                    ));
                }
                Err(error) => return Err(IngestionError::Ledger(error.to_string())),
            }
        }
    }

    /// The event this delivery already recorded and verified, when the
    /// lookup can answer.
    ///
    /// An unavailable ledger is `Pending`: presence is unconfirmed, and
    /// neither a blind write nor a success is honest.
    async fn confirmed_event(
        &self,
        stream: &str,
        key: &IdempotencyKey,
        event_type: &EventType,
        envelope: &IngestionEnvelope,
        intended: &EvidencePayload,
        supersedes_known: bool,
    ) -> Result<Option<EventId>, IngestionError> {
        match self
            .ledger
            .find_by_idempotency_key(stream, key, event_type)
            .await
        {
            Ok(Some(stored)) => {
                Self::verify_recorded(&stored, event_type, envelope, intended, supersedes_known)
                    .map(Some)
            }
            Ok(None) => {
                // An event recorded before the claim fields existed
                // carries a legacy key. Probe it so a retry straddling
                // the change confirms that event instead of appending
                // a second acceptance for the same delivery; the
                // recorded payload is still verified field by field,
                // and the claim is then proven against the record the
                // event names (or its recomputed legacy identity): the
                // legacy payload alone -- no subjects, no kind -- cannot
                // tell this delivery from another one under the same
                // tenant, producer, external identity and digest.
                let legacy = IdempotencyKey::derive(
                    &envelope.producer,
                    &envelope.source,
                    &envelope.content_digest,
                    envelope.normalization.major_version(),
                );
                if &legacy == key {
                    return Ok(None);
                }
                match self
                    .ledger
                    .find_by_idempotency_key(stream, &legacy, event_type)
                    .await
                {
                    Ok(Some(stored)) => {
                        let event_id = Self::verify_recorded(
                            &stored,
                            event_type,
                            envelope,
                            intended,
                            supersedes_known,
                        )?;
                        if self
                            .is_legacy_claim_of_this_delivery(&stored, envelope)
                            .await?
                        {
                            Ok(Some(event_id))
                        } else {
                            Ok(None)
                        }
                    }
                    Ok(None) => Ok(None),
                    Err(error) => Err(Self::unconfirmed(stream, error)),
                }
            }
            Err(error) => Err(Self::unconfirmed(stream, error)),
        }
    }

    /// Whether the event found by the legacy probe is this delivery's.
    ///
    /// The legacy payload cannot prove the claim: it carries no
    /// subjects (empty by default in that era) and no evidence kind,
    /// and its record identity is tolerated against the current
    /// derivation. A foreign legacy event -- same tenant, producer,
    /// external identity, digest and normalizer major -- would pass
    /// `verify_recorded` and confirm a delivery that is not its own,
    /// leaving the new record with no event of its own. So the probe
    /// resolves the record the event names: when it has landed, the
    /// claim this delivery intends must be the claim that record
    /// carries; when it has not -- the first delivery was interrupted
    /// between event and record -- the identity the event names must
    /// recompute from this envelope under a legacy derivation that
    /// names the claim. Anything else is not this delivery: the
    /// caller appends this delivery's own event instead of confirming
    /// a foreign one. An event that names no record at all predates
    /// the field and keeps the confirmation `verify_recorded` granted.
    ///
    /// Residual: a foreign event whose record never landed and whose
    /// identity derivation cannot encode what differs -- the
    /// kind-only derivation cannot separate two subjects, no
    /// derivation here names the producer kind, and none names schema,
    /// verification or validity -- still confirms. Landing the record
    /// (the normal completion of its delivery) closes that corner
    /// through the resolution above.
    async fn is_legacy_claim_of_this_delivery(
        &self,
        stored: &EventEnvelope,
        envelope: &IngestionEnvelope,
    ) -> Result<bool, IngestionError> {
        let payload = stored.payload_as::<EvidencePayload>().map_err(|_| {
            IngestionError::Contract(
                "the event recorded for this delivery has a payload of an unexpected shape".into(),
            )
        })?;
        let Some(recorded_id) = &payload.record_id else {
            return Ok(true);
        };
        match self.evidence_store.get(recorded_id).await {
            Ok(Some(recorded)) => Ok(same_claim(&recorded, &record_from(envelope))),
            Ok(None) => Ok(legacy_identity_matches(envelope, recorded_id)),
            Err(error) => Err(IngestionError::Store(error.to_string())),
        }
    }

    /// Verifies that a recorded event is this delivery's event.
    ///
    /// The idempotency key does not carry the payload, so the same key
    /// can hide a corrected claim, a different supersedes, another
    /// tenant or another type behind an identical delivery identity --
    /// and a foreign event can share the deterministic event id. Any
    /// difference is a contract error naming the field: the recorded
    /// event is not taken as good, and this delivery is not silently
    /// suppressed behind it. The record identity is compared only
    /// when both sides carry one: events stored before the field
    /// existed read `None` and still confirm their delivery. The
    /// supersedes link is compared only when the caller knows it: the
    /// healing of a pre-existing orphan cannot recover it, while every
    /// other field still verifies.
    fn verify_recorded(
        stored: &EventEnvelope,
        event_type: &EventType,
        envelope: &IngestionEnvelope,
        intended: &EvidencePayload,
        supersedes_known: bool,
    ) -> Result<EventId, IngestionError> {
        let differs = |field: &str| {
            IngestionError::Contract(format!(
                "the event recorded for this delivery differs in {field}"
            ))
        };
        if stored.event_type() != event_type {
            return Err(differs("event type"));
        }
        if stored.tenant_hrn() != &envelope.tenant_hrn {
            return Err(differs("tenant"));
        }
        let payload = stored.payload_as::<EvidencePayload>().map_err(|_| {
            IngestionError::Contract(
                "the event recorded for this delivery has a payload of an unexpected shape".into(),
            )
        })?;
        // Subjects are compared when the recorded event carries them;
        // events stored before the field existed read empty and do
        // not fail a delivery whose other fields all verify.
        if !payload.subjects.is_empty() && payload.subjects != intended.subjects {
            return Err(differs("subjects"));
        }
        if payload.evidence_id != intended.evidence_id {
            return Err(differs("evidence identity"));
        }
        if payload.content_digest != intended.content_digest {
            return Err(differs("content digest"));
        }
        if supersedes_known && payload.supersedes != intended.supersedes {
            return Err(differs("supersedes"));
        }
        if payload.relation_claim != intended.relation_claim {
            return Err(differs("relation claim"));
        }
        if let (Some(recorded), Some(wanted)) = (&payload.record_id, &intended.record_id)
            && recorded != wanted
            // One direction only: the recorded event was written under a
            // legacy identity derivation and this delivery derives the
            // current one -- a retry straddling the derivation change,
            // with every other field already verified identical above.
            // The reverse, or two current identities that differ, is a
            // foreign event behind this key.
            && !(is_current_identity(wanted) && !is_current_identity(recorded))
        {
            return Err(differs("record identity"));
        }
        Ok(stored.id().clone())
    }

    /// Maps a ledger failure that leaves presence unknown to `Pending`,
    /// and any other ledger failure to the explicit ledger error.
    fn unconfirmed(stream: &str, error: crate::ports::LedgerError) -> IngestionError {
        match error {
            crate::ports::LedgerError::Unavailable(message) => IngestionError::Pending(format!(
                "whether the event was recorded in stream {stream} cannot be confirmed: {message}"
            )),
            other => IngestionError::Ledger(other.to_string()),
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
    /// The acceptance cannot be confirmed yet.
    ///
    /// Distinct from a refusal: the event may already be recorded (or
    /// the record may be missing behind a recorded event), but the
    /// store that could confirm it did not answer. The delivery is
    /// retried with the same envelope, which reconciles by its stable
    /// key. No success is reported in this state.
    #[error("the acceptance is pending confirmation: {0}")]
    Pending(String),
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

/// The prefix of the current evidence identity derivation.
///
/// Identities derived before this prefix existed concatenated free-text
/// fields with `-` separators, so two different tuples could derive the
/// same identity by shifting a boundary. The current derivation
/// length-prefixes every field. The prefix keeps the eras apart: a
/// recorded support, a withdrawal or a reconciled event can tell which
/// derivation named a record from the identity alone.
pub const CURRENT_IDENTITY_PREFIX: &str = "evd2-";

/// Whether an evidence identity was derived by the current encoding.
pub fn is_current_identity(identity: &EvidenceId) -> bool {
    identity.as_str().starts_with(CURRENT_IDENTITY_PREFIX)
}

/// Writes one field as `<byte-length>-<bytes>`.
///
/// A reader parses the length, then takes exactly that many bytes: no
/// value can forge a boundary inside another field, whatever it
/// contains -- hyphens, separators, text that looks like a length.
fn enc_field(out: &mut String, value: &str) {
    out.push_str(&value.len().to_string());
    out.push('-');
    out.push_str(value);
}

/// Writes an optional field with a tag a reader cannot confuse: `n`
/// for absent, `s` followed by the length-prefixed value for present.
/// Absent is not any present value, including the empty string.
fn enc_optional(out: &mut String, value: Option<&str>) {
    match value {
        Some(value) => {
            out.push('s');
            enc_field(out, value);
        }
        None => out.push('n'),
    }
}

/// Whether an identity recorded under a legacy derivation is the one
/// this envelope derives under that same derivation.
///
/// Two derivations precede the current one: kind, producer id,
/// external identity and digest joined with `-`, and the same tuple
/// preceded by tenant and subjects. Both are boundary-ambiguous --
/// the defect the current derivation exists to close -- so they never
/// name new records; but recomputing them still separates deliveries
/// whose claims differ in what the derivation encodes. The earliest
/// derivation named only the digest: it cannot prove any claim and
/// does not confirm here. The current derivation also matches: the
/// identity changed before the key did, so an event of that window
/// already names the current identity under the legacy key.
fn legacy_identity_matches(envelope: &IngestionEnvelope, recorded: &EvidenceId) -> bool {
    let external = envelope.source.external_id.as_deref().unwrap_or("none");
    let kind_only = format!(
        "evd-{}-{}-{}-{}",
        envelope.evidence_type, envelope.producer.id, external, envelope.content_digest
    );
    let subjects = if envelope.subject_refs.is_empty() {
        "none".to_string()
    } else {
        envelope
            .subject_refs
            .iter()
            .map(|subject| subject.to_string())
            .collect::<Vec<_>>()
            .join(",")
    };
    let with_subjects = format!(
        "evd-{}-{}-{}-{}-{}-{}",
        envelope.tenant_hrn,
        subjects,
        envelope.evidence_type,
        envelope.producer.id,
        external,
        envelope.content_digest
    );
    recorded.as_str() == kind_only
        || recorded.as_str() == with_subjects
        || recorded.as_str() == evidence_identity(envelope).as_str()
}

/// The identity of a piece of evidence, derived from what makes it
/// different from another one.
///
/// It is the identity the record carries and the identity the graph
/// names the evidence node with, so an admission that knows the
/// envelope it is about to deliver also knows the node its accredited
/// relation will end at.
///
/// Three identities stay apart here. The **object** is the content
/// digest, the last field: two repositories can hold the same bytes.
/// The **evidence** is this derivation: the scope (tenant), the subject
/// list it speaks about, the kind, the producer (kind and id), the
/// producer's external identity and the object. The same bytes from the
/// same producer under the same external identity spoken about another
/// subject are another evidence, because the subject is part of what
/// makes it different. Repeating the same delivery derives the same
/// identity, so the repetition stays idempotent.
///
/// Every field is length-prefixed, so the tuple cannot be
/// repartitioned: `("p1-x", "e")` and `("p1", "x-e")` derive different
/// identities, and an absent external identity derives a different one
/// from every present value. The digest stays the last field so the
/// reconstructions that read it back from an evidence node -- the
/// record a claim names, the digest a legacy withdrawal withdraws --
/// keep their `-sha256-<hex>` tail.
pub fn evidence_identity(envelope: &IngestionEnvelope) -> String {
    let mut identity = String::from(CURRENT_IDENTITY_PREFIX);
    enc_field(&mut identity, &envelope.tenant_hrn.to_string());
    enc_field(&mut identity, &envelope.subject_refs.len().to_string());
    for subject in &envelope.subject_refs {
        enc_field(&mut identity, &subject.to_string());
    }
    enc_field(&mut identity, &envelope.evidence_type.to_string());
    enc_field(&mut identity, &envelope.producer.kind);
    enc_field(&mut identity, &envelope.producer.id);
    enc_optional(&mut identity, envelope.source.external_id.as_deref());
    enc_field(&mut identity, &envelope.content_digest.to_string());
    identity
}

/// Whether two records carry the same claim: the same scope, subjects,
/// kind, verification, schema and validity.
///
/// This is the comparison reuse and revision stand on. Moments are not
/// part of a claim -- `observed_at` and `recorded_at` say when a
/// delivery happened, not what it claims -- and neither is the
/// normalization reading beyond its major version, which the shortcut
/// checks separately. A delivery whose claim differs in any of these
/// is a new delivery, never a repetition of the stored record.
///
/// Absent is comparable only against absent. Records stored before
/// schema and validity were copied from the envelope carry `None`
/// there whatever the delivery declared, so a delivery that declares
/// a schema (or a start of validity) against such a record is a real
/// mismatch: it does not reuse the record silently. Under the same
/// identity that surfaces as the explicit contract refusal in
/// `ingest`; under another identity (another digest) the delivery is
/// its own acceptance.
fn same_claim(record: &EvidenceRecord, intended: &EvidenceRecord) -> bool {
    record.tenant_hrn() == intended.tenant_hrn()
        && record.subject_refs() == intended.subject_refs()
        && record.evidence_type() == intended.evidence_type()
        && record.producer() == intended.producer()
        && record.verification() == intended.verification()
        && record.schema_uri() == intended.schema_uri()
        && record.schema_version() == intended.schema_version()
        && record.valid_from() == intended.valid_from()
        && record.valid_to() == intended.valid_to()
}

/// The record of the evidence of an envelope.
///
/// The identity of the record is **derived**, so that the same evidence
/// accepted twice has the same identity and the acceptance is idempotent
/// without a table of lookups. And it is derived from everything that makes
/// two pieces of evidence different pieces of evidence: the scope, the
/// subject it speaks about, the kind, the producer, the external identity
/// the producer gave it, and the content.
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
    if let Some(schema_uri) = &envelope.schema_uri {
        builder = builder.schema_uri(schema_uri.clone());
    }
    if let Some(schema_version) = &envelope.schema_version {
        builder = builder.schema_version(schema_version.clone());
    }
    if let Some(valid_from) = envelope.valid_from {
        builder = builder.valid_from(valid_from);
    }
    if let Some(valid_to) = envelope.valid_to {
        builder = builder.valid_to(valid_to);
    }
    builder.build()
}

/// The stream of the events of an account.
fn stream_of(tenant: &kernel::Hrn) -> String {
    format!("tenant-{}", tenant.account_id())
}
