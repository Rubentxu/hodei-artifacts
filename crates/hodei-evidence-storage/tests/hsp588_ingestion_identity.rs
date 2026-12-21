//! HSP-588 ingestion: the same delivery identity (producer, external id,
//! bytes) spoken about a different subject is a different evidence, not a
//! repetition of the first one.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use hodei_evidence::{
    ContentDigest, ContentStore, EventEnvelope, EventId, EventLedger, EventPage, EventType,
    EvidenceId, EvidenceIngestion, EvidencePayload, EvidenceRecord, EvidenceStore, EvidenceType,
    EvidenceVerification, ExpectedVersion, IdempotencyKey, IngestionEnvelope, IngestionOutcome,
    IngestionRequest, LedgerCursor, LedgerError, Normalization, Producer, SourceRef, StoreError,
};
use hodei_evidence_storage::{HmacEnvelopeAuthenticator, ProducerCredentials};
use kernel::Hrn;

const BYTES: &[u8] = b"one immutable evidence document";

#[derive(Default)]
struct RamContent(Mutex<BTreeMap<String, Vec<u8>>>);

#[async_trait]
impl ContentStore for RamContent {
    async fn put(&self, bytes: Vec<u8>) -> Result<ContentDigest, StoreError> {
        let digest = ContentDigest::of_bytes(&bytes);
        self.0.lock().unwrap().insert(digest.to_string(), bytes);
        Ok(digest)
    }
    async fn get(&self, digest: &ContentDigest) -> Result<Option<Vec<u8>>, StoreError> {
        Ok(self.0.lock().unwrap().get(&digest.to_string()).cloned())
    }
    async fn size(&self, digest: &ContentDigest) -> Result<Option<u64>, StoreError> {
        Ok(self
            .0
            .lock()
            .unwrap()
            .get(&digest.to_string())
            .map(|bytes| bytes.len() as u64))
    }
}

#[derive(Default)]
struct RamEvidence(Mutex<Vec<EvidenceRecord>>);

#[async_trait]
impl EvidenceStore for RamEvidence {
    async fn put(&self, record: EvidenceRecord) -> Result<EvidenceId, StoreError> {
        record
            .validate()
            .map_err(|e| StoreError::InvalidRecord(e.to_string()))?;
        let mut records = self.0.lock().unwrap();
        if let Some(stored) = records.iter().find(|s| s.id() == record.id()) {
            if stored != &record {
                return Err(StoreError::InvalidRecord(
                    "accepted records are immutable".into(),
                ));
            }
        } else {
            records.push(record.clone());
        }
        Ok(record.id().clone())
    }
    async fn get(&self, id: &EvidenceId) -> Result<Option<EvidenceRecord>, StoreError> {
        Ok(self
            .0
            .lock()
            .unwrap()
            .iter()
            .rev()
            .find(|r| r.id() == id)
            .cloned())
    }
    async fn find_by_external_id(
        &self,
        producer: &Producer,
        external_id: &str,
    ) -> Result<Option<EvidenceRecord>, StoreError> {
        Ok(self
            .0
            .lock()
            .unwrap()
            .iter()
            .rev()
            .find(|r| {
                r.producer() == producer && r.source().external_id.as_deref() == Some(external_id)
            })
            .cloned())
    }
    async fn evidence_of_subject(
        &self,
        account: &str,
        subject: &Hrn,
    ) -> Result<Vec<EvidenceRecord>, StoreError> {
        Ok(self
            .0
            .lock()
            .unwrap()
            .iter()
            .filter(|r| {
                r.tenant_hrn().account_id() == account && r.subject_refs().contains(subject)
            })
            .cloned()
            .collect())
    }
}

#[derive(Default)]
struct RamLedger(Mutex<Vec<EventEnvelope>>);

#[async_trait]
impl EventLedger for RamLedger {
    async fn append(
        &self,
        expected: ExpectedVersion,
        event: EventEnvelope,
    ) -> Result<EventId, LedgerError> {
        let mut events = self.0.lock().unwrap();
        let actual = events
            .iter()
            .rev()
            .find(|s| s.stream_id() == event.stream_id())
            .map(|s| s.stream_position());
        if !expected.accepts(actual) {
            return Err(LedgerError::VersionConflict {
                expected: format!("{expected:?}"),
                actual,
            });
        }
        if event.stream_position() != expected.next_position() {
            return Err(LedgerError::InvalidEvent("noncontiguous position".into()));
        }
        let id = event.id().clone();
        events.push(event);
        Ok(id)
    }
    async fn read(&self, cursor: LedgerCursor, limit: usize) -> Result<EventPage, LedgerError> {
        let events: Vec<_> = self
            .0
            .lock()
            .unwrap()
            .iter()
            .filter(|event| {
                event.stream_id() == cursor.stream_id
                    && event.stream_position() >= cursor.next_position
            })
            .cloned()
            .collect();
        let next_cursor = if events.len() > limit {
            Some(LedgerCursor::from_position(
                &cursor.stream_id,
                events[limit].stream_position(),
            ))
        } else {
            None
        };
        Ok(EventPage {
            events: events.into_iter().take(limit).collect(),
            next_cursor,
        })
    }
    async fn position(&self, stream_id: &str) -> Result<Option<u64>, LedgerError> {
        Ok(self
            .0
            .lock()
            .unwrap()
            .iter()
            .rev()
            .find(|e| e.stream_id() == stream_id)
            .map(|e| e.stream_position()))
    }
}

struct Fixture {
    service: EvidenceIngestion,
    evidence: Arc<RamEvidence>,
    ledger: Arc<RamLedger>,
    auth: Arc<HmacEnvelopeAuthenticator>,
}

impl Fixture {
    fn new() -> Self {
        let evidence = Arc::new(RamEvidence::default());
        let auth = Arc::new(HmacEnvelopeAuthenticator::new());
        auth.register(
            "contract-producer",
            ProducerCredentials {
                secret: b"public-ingestion-contract-fixture-key".to_vec(),
                accounts: vec!["acme".into()],
            },
        );
        let ledger = Arc::new(RamLedger::default());
        Self {
            service: EvidenceIngestion::new(
                Arc::new(RamContent::default()),
                evidence.clone(),
                ledger.clone(),
                auth.clone(),
            ),
            evidence,
            ledger,
            auth,
        }
    }

    /// The same producer and bytes; the subject (repository) and the
    /// external identity the admission builds for it change together,
    /// exactly as the HTTP admission builds them.
    fn request(&self, repository: &str) -> IngestionRequest {
        self.request_with(
            repository,
            &format!("acme/{repository}/path/file.bin"),
            BYTES,
        )
    }

    fn request_with(
        &self,
        repository: &str,
        external_id: &str,
        content: &[u8],
    ) -> IngestionRequest {
        self.request_typed(
            repository,
            external_id,
            content,
            EvidenceType::BuildMetadata,
        )
    }

    /// A delivery whose subject does not embed the content digest:
    /// revisions change the bytes, not the subject.
    fn request_stable(
        &self,
        repository: &str,
        external_id: &str,
        content: &[u8],
    ) -> IngestionRequest {
        let mut request = self.request_with(repository, external_id, content);
        let subject = Hrn::from_string(&format!(
            "hrn:hodei:artifacts:eu-west-1:acme:Artifact/{repository}/subject-1"
        ))
        .unwrap();
        request.envelope.tenant_hrn = subject.clone();
        request.envelope.subject_refs = vec![subject];
        request.envelope.signature = self.auth.sign(&request.envelope).unwrap();
        request
    }

    fn request_typed(
        &self,
        repository: &str,
        external_id: &str,
        content: &[u8],
        evidence_type: EvidenceType,
    ) -> IngestionRequest {
        let content_digest = ContentDigest::of_bytes(content);
        let subject = Hrn::from_string(&format!(
            "hrn:hodei:artifacts:eu-west-1:acme:Artifact/{repository}/{}-{}",
            content_digest.algorithm, content_digest.value
        ))
        .unwrap();
        let mut envelope = IngestionEnvelope {
            producer: Producer::new("connector", "contract-producer"),
            tenant_hrn: subject.clone(),
            subject_refs: vec![subject],
            evidence_type,
            schema_uri: None,
            schema_version: None,
            source: SourceRef::by_external_id(external_id.to_string()),
            content_digest: content_digest.clone(),
            relation_claim: None,
            observed_at: chrono::DateTime::from_timestamp(1_700_000_000, 0).unwrap(),
            valid_from: None,
            valid_to: None,
            verification: EvidenceVerification::verified("hmac-sha256"),
            normalization: Normalization::new("contract-normalizer", "1.0.0"),
            correlation_id: Some("hsp588".into()),
            signature: String::new(),
        };
        envelope.signature = self.auth.sign(&envelope).unwrap();
        IngestionRequest {
            envelope,
            content: content.to_vec(),
        }
    }
}

/// AC1: the same bytes under the same external identity spoken about
/// repository B must not be answered as already accepted for repository A.
#[tokio::test]
async fn same_external_identity_in_another_repository_is_a_new_evidence() {
    let fixture = Fixture::new();
    let first = fixture
        .service
        .ingest(fixture.request("repo-a"))
        .await
        .unwrap();
    let first_id = first.evidence_id().expect("accepted").clone();

    // Repetition in the same repository: the same evidence.
    assert_eq!(
        fixture
            .service
            .ingest(fixture.request("repo-a"))
            .await
            .unwrap(),
        IngestionOutcome::AlreadyAccepted {
            evidence_id: first_id.clone()
        }
    );

    let second = fixture
        .service
        .ingest(fixture.request("repo-b"))
        .await
        .unwrap();
    let second_id = second.evidence_id().expect("accepted in repo-b").clone();
    assert_ne!(
        first_id, second_id,
        "repository B's attestation must not reuse repository A's identity"
    );
    assert!(
        matches!(second, IngestionOutcome::Accepted { .. }),
        "repository B's attestation is a new acceptance, got {second:?}"
    );

    let record_b = fixture
        .evidence
        .get(&second_id)
        .await
        .unwrap()
        .expect("record B");
    assert!(
        record_b.subject_refs()[0].to_string().contains("repo-b"),
        "the record in B speaks about B: {}",
        record_b.subject_refs()[0]
    );
    assert_eq!(fixture.evidence.0.lock().unwrap().len(), 2);
}

/// A new attestation about repository B never revises repository A's
/// record, even under the same external identity: the revision link
/// only carries inside the same claim (same tenant and subjects).
#[tokio::test]
async fn a_cross_subject_delivery_never_revises_the_other_subject() {
    let fixture = Fixture::new();
    let first = fixture
        .service
        .ingest(fixture.request_with("repo-a", "immutable-run", BYTES))
        .await
        .unwrap();
    let first_id = first.evidence_id().expect("accepted").clone();

    let second = fixture
        .service
        .ingest(fixture.request_with("repo-b", "immutable-run", b"other bytes"))
        .await
        .unwrap();
    assert!(
        matches!(second, IngestionOutcome::Accepted { .. }),
        "a delivery about another subject is a new acceptance, not a revision: {second:?}"
    );
    assert_ne!(first_id, second.evidence_id().expect("accepted").clone());
}

/// The same external identity and the same bytes spoken about another
/// subject are another delivery: the claim key carries the subject, so
/// it lands as its own record about its own subject instead of being
/// reconciled into the first subject's event.
#[tokio::test]
async fn the_same_external_identity_and_bytes_for_another_subject_is_a_new_record() {
    let fixture = Fixture::new();
    let first = fixture
        .service
        .ingest(fixture.request_with("repo-a", "immutable-run", BYTES))
        .await
        .unwrap();
    let first_id = first.evidence_id().expect("accepted").clone();
    let second = fixture
        .service
        .ingest(fixture.request_with("repo-b", "immutable-run", BYTES))
        .await
        .expect("the other subject's delivery lands on its own");
    assert!(matches!(second, IngestionOutcome::Accepted { .. }));
    assert_ne!(first_id, second.evidence_id().expect("accepted").clone());
    assert_eq!(fixture.evidence.0.lock().unwrap().len(), 2);
}

/// A delivery whose acceptance event was recorded under the legacy
/// identity derivation, and whose record had not landed when the
/// derivation changed, reconciles on retry: the event is confirmed by
/// its stable key (every field but the record identity's format
/// matches) and the record lands under the current identity.
#[tokio::test]
async fn a_retry_straddling_the_identity_change_reconciles_with_its_legacy_event() {
    let fixture = Fixture::new();
    let request = fixture.request("repo-a");
    let envelope = &request.envelope;
    let key = IdempotencyKey::derive(
        &envelope.producer,
        &envelope.source,
        &envelope.content_digest,
        envelope.normalization.major_version(),
    );
    let legacy_id = format!(
        "evd-{}-{}-{}-{}",
        envelope.evidence_type,
        envelope.producer.id,
        envelope.source.external_id.as_deref().unwrap_or("none"),
        envelope.content_digest
    );
    let event = EventEnvelope::builder(
        EventId::new("evt-legacy"),
        envelope.tenant_hrn.clone(),
        EventType::EvidenceAccepted,
    )
    .stream("tenant-acme", 0)
    .occurred_at(envelope.observed_at)
    .recorded_at(envelope.observed_at)
    .producer(envelope.producer.clone())
    .idempotency_key(key)
    .typed_payload(EvidencePayload {
        subjects: vec![],
        evidence_id: EvidenceId::new(envelope.content_digest.to_string()),
        tenant_hrn: envelope.tenant_hrn.clone(),
        content_digest: envelope.content_digest.to_string(),
        record_id: Some(EvidenceId::new(legacy_id)),
        supersedes: None,
        relation_claim: None,
    })
    .expect("the payload serializes")
    .build();
    fixture
        .ledger
        .append(ExpectedVersion::Absent, event)
        .await
        .expect("the legacy event lands");

    let outcome = fixture
        .service
        .ingest(request)
        .await
        .expect("the retry reconciles");
    let accepted_id = outcome.evidence_id().expect("accepted").clone();
    assert!(
        accepted_id.as_str().starts_with("evd2-"),
        "the record lands under the current identity: {accepted_id}"
    );
    assert_eq!(fixture.evidence.0.lock().unwrap().len(), 1);
}

/// A: the same producer, external identity and bytes under a different
/// evidence type are a new delivery, not a repetition: reuse requires
/// the whole claim (type included) to match the intended record.
#[tokio::test]
async fn a_different_evidence_type_is_a_new_record_not_a_reuse() {
    let fixture = Fixture::new();
    let first = fixture
        .service
        .ingest(fixture.request_typed(
            "repo-a",
            "immutable-run",
            BYTES,
            EvidenceType::BuildMetadata,
        ))
        .await
        .unwrap();
    let first_id = first.evidence_id().expect("accepted").clone();

    let second = fixture
        .service
        .ingest(fixture.request_typed("repo-a", "immutable-run", BYTES, EvidenceType::Sbom))
        .await
        .unwrap();
    assert!(
        matches!(second, IngestionOutcome::Accepted { .. }),
        "a different type is a new acceptance, got {second:?}"
    );
    assert_ne!(first_id, second.evidence_id().expect("accepted").clone());
    assert_eq!(fixture.evidence.0.lock().unwrap().len(), 2);
}

/// B: A-B-A interleaving over stable subjects. After B (same external
/// identity, another subject) took the external index, retrying A
/// finds its record by derived identity and reuses it -- no false
/// conflict from a new observed_at -- and a later revision of A still
/// supersedes A's record, found by scanning A's subject.
#[tokio::test]
async fn interleaved_subjects_still_reuse_and_revise_their_own_records() {
    let fixture = Fixture::new();
    let first = fixture
        .service
        .ingest(fixture.request_stable("repo-a", "immutable-run", BYTES))
        .await
        .unwrap();
    let id_a = first.evidence_id().expect("accepted").clone();

    fixture
        .service
        .ingest(fixture.request_stable("repo-b", "immutable-run", b"other bytes"))
        .await
        .unwrap();

    // Retry of A with a later observed_at: same delivery identity.
    let mut retry = fixture.request_stable("repo-a", "immutable-run", BYTES);
    retry.envelope.observed_at = chrono::DateTime::from_timestamp(1_700_003_600, 0).unwrap();
    retry.envelope.signature = fixture.auth.sign(&retry.envelope).unwrap();
    assert_eq!(
        fixture.service.ingest(retry).await.unwrap(),
        IngestionOutcome::AlreadyAccepted {
            evidence_id: id_a.clone()
        }
    );

    // A later revision of A supersedes A's own record.
    let revision = fixture
        .service
        .ingest(fixture.request_stable("repo-a", "immutable-run", b"revised bytes"))
        .await
        .unwrap();
    assert!(
        matches!(
            revision,
            IngestionOutcome::Revised { ref supersedes, .. } if *supersedes == id_a
        ),
        "the revision of A supersedes A's record, got {revision:?}"
    );
}

/// E: a recorded event carrying different subjects is not this
/// delivery, even under the same stable key and tenant.
#[tokio::test]
async fn a_recorded_event_for_other_subjects_does_not_confirm_this_delivery() {
    let fixture = Fixture::new();
    let request = fixture.request("repo-a");
    let envelope = &request.envelope;
    let key = IdempotencyKey::derive(
        &envelope.producer,
        &envelope.source,
        &envelope.content_digest,
        envelope.normalization.major_version(),
    );
    let other_subject = Hrn::from_string(&format!(
        "hrn:hodei:artifacts:eu-west-1:acme:Artifact/repo-b/{}-{}",
        envelope.content_digest.algorithm, envelope.content_digest.value
    ))
    .unwrap();
    let event = EventEnvelope::builder(
        EventId::new("evt-other-subjects"),
        envelope.tenant_hrn.clone(),
        EventType::EvidenceAccepted,
    )
    .stream("tenant-acme", 0)
    .occurred_at(envelope.observed_at)
    .recorded_at(envelope.observed_at)
    .producer(envelope.producer.clone())
    .idempotency_key(key)
    .typed_payload(EvidencePayload {
        subjects: vec![other_subject],
        evidence_id: EvidenceId::new(envelope.content_digest.to_string()),
        tenant_hrn: envelope.tenant_hrn.clone(),
        content_digest: envelope.content_digest.to_string(),
        record_id: Some(EvidenceId::new("evd2-recorded-elsewhere")),
        supersedes: None,
        relation_claim: None,
    })
    .expect("the payload serializes")
    .build();
    fixture
        .ledger
        .append(ExpectedVersion::Absent, event)
        .await
        .expect("the seeded event lands");

    let result = fixture.service.ingest(request).await;
    assert!(
        matches!(&result, Err(hodei_evidence::IngestionError::Contract(message)) if message.contains("subjects")),
        "a different recorded subject set must refuse confirmation, got {result:?}"
    );
    assert_eq!(fixture.evidence.0.lock().unwrap().len(), 0);
}
