//! HSP-588 ingestion: the same delivery identity (producer, external id,
//! bytes) spoken about a different subject is a different evidence, not a
//! repetition of the first one.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use hodei_evidence::{
    ContentDigest, ContentRef, ContentStore, EventEnvelope, EventId, EventLedger, EventPage,
    EventType, EvidenceId, EvidenceIngestion, EvidencePayload, EvidenceRecord, EvidenceStore,
    EvidenceType, EvidenceVerification, ExpectedVersion, IdempotencyKey, IngestionEnvelope,
    IngestionOutcome, IngestionRequest, LedgerCursor, LedgerError, Normalization, Producer,
    SourceRef, StoreError,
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

    /// A delivery under a shared account tenant, speaking about one
    /// subject, with explicit schema and validity: the shape under
    /// which a legacy-key collision between two subjects can happen.
    #[allow(clippy::too_many_arguments)]
    fn request_claim(
        &self,
        tenant: &Hrn,
        subject: &Hrn,
        external_id: &str,
        content: &[u8],
        evidence_type: EvidenceType,
        schema_uri: Option<&str>,
        schema_version: Option<&str>,
        valid_from: Option<chrono::DateTime<chrono::Utc>>,
    ) -> IngestionRequest {
        let content_digest = ContentDigest::of_bytes(content);
        let mut envelope = IngestionEnvelope {
            producer: Producer::new("connector", "contract-producer"),
            tenant_hrn: tenant.clone(),
            subject_refs: vec![subject.clone()],
            evidence_type,
            schema_uri: schema_uri.map(str::to_string),
            schema_version: schema_version.map(str::to_string),
            source: SourceRef::by_external_id(external_id.to_string()),
            content_digest,
            relation_claim: None,
            observed_at: chrono::DateTime::from_timestamp(1_700_000_000, 0).unwrap(),
            valid_from,
            valid_to: None,
            verification: EvidenceVerification::verified("hmac-sha256"),
            normalization: Normalization::new("contract-normalizer", "1.0.0"),
            correlation_id: Some("hsp598".into()),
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

fn account_tenant() -> Hrn {
    Hrn::from_string("hrn:hodei:artifacts:eu-west-1:acme:Account/acme").unwrap()
}

fn claim_subject(repository: &str) -> Hrn {
    Hrn::from_string(&format!(
        "hrn:hodei:artifacts:eu-west-1:acme:Artifact/{repository}/subject-1"
    ))
    .unwrap()
}

/// The identity derivation in force before HSP-588: tenant, subjects,
/// kind, producer id, external identity and digest joined with "-".
fn legacy_identity(
    tenant: &Hrn,
    subjects: &[Hrn],
    evidence_type: &EvidenceType,
    producer_id: &str,
    external_id: &str,
    digest: &ContentDigest,
) -> String {
    let subjects = if subjects.is_empty() {
        "none".to_string()
    } else {
        subjects
            .iter()
            .map(|subject| subject.to_string())
            .collect::<Vec<_>>()
            .join(",")
    };
    format!("evd-{tenant}-{subjects}-{evidence_type}-{producer_id}-{external_id}-{digest}")
}

/// Seeds a genuine legacy acceptance under the shared account tenant:
/// the record landed under the legacy identity (unless `with_record`
/// is false, an interrupted first delivery) and its event carries the
/// legacy key, empty subjects -- the payload shape of that era -- and
/// the legacy record identity.
async fn seed_legacy_acceptance(
    fixture: &Fixture,
    tenant: &Hrn,
    subject: &Hrn,
    evidence_type: EvidenceType,
    with_record: bool,
) -> String {
    let digest = ContentDigest::of_bytes(BYTES);
    let producer = Producer::new("connector", "contract-producer");
    let moment = chrono::DateTime::from_timestamp(1_700_000_000, 0).unwrap();
    let legacy_id = legacy_identity(
        tenant,
        std::slice::from_ref(subject),
        &evidence_type,
        &producer.id,
        "immutable-run",
        &digest,
    );
    if with_record {
        let record = EvidenceRecord::builder(EvidenceId::new(&legacy_id), tenant.clone())
            .subjects(vec![subject.clone()])
            .evidence_type(evidence_type.clone())
            .producer(producer.clone())
            .source(SourceRef::by_external_id("immutable-run"))
            .content(ContentRef::by_digest(digest.clone()))
            .observed_at(moment)
            .verification(EvidenceVerification::verified("hmac-sha256"))
            .normalization(Normalization::new("contract-normalizer", "1.0.0"))
            .build();
        fixture
            .evidence
            .put(record)
            .await
            .expect("the legacy record lands");
    }
    let key = IdempotencyKey::derive(
        &producer,
        &SourceRef::by_external_id("immutable-run"),
        &digest,
        "1",
    );
    let event = EventEnvelope::builder(
        EventId::new("evt-legacy-foreign"),
        tenant.clone(),
        EventType::EvidenceAccepted,
    )
    .stream("tenant-acme", 0)
    .occurred_at(moment)
    .recorded_at(moment)
    .producer(producer)
    .idempotency_key(key)
    .typed_payload(EvidencePayload {
        subjects: vec![],
        evidence_id: EvidenceId::new(digest.to_string()),
        tenant_hrn: tenant.clone(),
        content_digest: digest.to_string(),
        record_id: Some(EvidenceId::new(&legacy_id)),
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
    legacy_id
}

/// Seeds a record in the historical shape: stored before schema and
/// validity were copied from the envelope, so both read absent.
async fn seed_historical_record(fixture: &Fixture, request: &IngestionRequest) -> EvidenceId {
    let envelope = &request.envelope;
    let id = EvidenceId::new(hodei_evidence::application::ingestion::evidence_identity(
        envelope,
    ));
    let record = EvidenceRecord::builder(id.clone(), envelope.tenant_hrn.clone())
        .subjects(envelope.subject_refs.clone())
        .evidence_type(envelope.evidence_type.clone())
        .producer(envelope.producer.clone())
        .source(envelope.source.clone())
        .content(ContentRef::by_digest(envelope.content_digest.clone()))
        .observed_at(envelope.observed_at)
        .verification(envelope.verification.clone())
        .normalization(envelope.normalization.clone())
        .build();
    fixture
        .evidence
        .put(record)
        .await
        .expect("the historical record lands");
    id
}

/// HSP-598 (1): a genuine legacy event of another subject, under the
/// same tenant, producer, external identity, digest and normalizer,
/// must not confirm this delivery: the delivery writes its own record
/// and its own event instead of reusing the foreign acceptance.
#[tokio::test]
async fn legacy_event_of_another_subject_does_not_confirm_this_delivery() {
    let fixture = Fixture::new();
    let tenant = account_tenant();
    seed_legacy_acceptance(
        &fixture,
        &tenant,
        &claim_subject("repo-b"),
        EvidenceType::BuildMetadata,
        true,
    )
    .await;

    let request = fixture.request_claim(
        &tenant,
        &claim_subject("repo-a"),
        "immutable-run",
        BYTES,
        EvidenceType::BuildMetadata,
        None,
        None,
        None,
    );
    let outcome = fixture
        .service
        .ingest(request)
        .await
        .expect("this delivery lands on its own");
    let IngestionOutcome::Accepted { event_id, .. } = &outcome else {
        panic!("a delivery about another subject is a new acceptance, got {outcome:?}");
    };
    assert_ne!(
        event_id.as_str(),
        "evt-legacy-foreign",
        "the foreign legacy event must not confirm this delivery"
    );
    assert_eq!(fixture.ledger.0.lock().unwrap().len(), 2);
    assert_eq!(fixture.evidence.0.lock().unwrap().len(), 2);
}

/// HSP-598 (1): the same with another evidence kind. The legacy event
/// payload carries no kind, so only its persisted record -- which does
/// -- can tell the deliveries apart.
#[tokio::test]
async fn legacy_event_of_another_type_does_not_confirm_this_delivery() {
    let fixture = Fixture::new();
    let tenant = account_tenant();
    seed_legacy_acceptance(
        &fixture,
        &tenant,
        &claim_subject("repo-a"),
        EvidenceType::BuildMetadata,
        true,
    )
    .await;

    let request = fixture.request_claim(
        &tenant,
        &claim_subject("repo-a"),
        "immutable-run",
        BYTES,
        EvidenceType::Provenance,
        None,
        None,
        None,
    );
    let outcome = fixture
        .service
        .ingest(request)
        .await
        .expect("this delivery lands on its own");
    assert!(
        matches!(outcome, IngestionOutcome::Accepted { .. }),
        "a delivery of another kind is a new acceptance, got {outcome:?}"
    );
    assert_eq!(fixture.ledger.0.lock().unwrap().len(), 2);
    assert_eq!(fixture.evidence.0.lock().unwrap().len(), 2);
}

/// HSP-598 (1): another kind whose first delivery was interrupted
/// before its record landed: no record resolves the event, so the
/// recomputed legacy identity -- which names the kind -- must tell
/// the deliveries apart.
#[tokio::test]
async fn legacy_event_of_another_type_without_record_does_not_confirm_this_delivery() {
    let fixture = Fixture::new();
    let tenant = account_tenant();
    seed_legacy_acceptance(
        &fixture,
        &tenant,
        &claim_subject("repo-a"),
        EvidenceType::BuildMetadata,
        false,
    )
    .await;

    let request = fixture.request_claim(
        &tenant,
        &claim_subject("repo-a"),
        "immutable-run",
        BYTES,
        EvidenceType::Provenance,
        None,
        None,
        None,
    );
    let outcome = fixture
        .service
        .ingest(request)
        .await
        .expect("this delivery lands on its own");
    assert!(
        matches!(outcome, IngestionOutcome::Accepted { .. }),
        "a delivery of another kind is a new acceptance, got {outcome:?}"
    );
    assert_eq!(fixture.ledger.0.lock().unwrap().len(), 2);
    assert_eq!(fixture.evidence.0.lock().unwrap().len(), 1);
}

/// HSP-598 (1) control: a genuine legacy event of this very claim --
/// record landed under the legacy identity -- still reconciles on
/// retry, without a second event.
#[tokio::test]
async fn legacy_event_of_the_same_claim_still_confirms_on_retry() {
    let fixture = Fixture::new();
    let tenant = account_tenant();
    let legacy_id = seed_legacy_acceptance(
        &fixture,
        &tenant,
        &claim_subject("repo-a"),
        EvidenceType::BuildMetadata,
        true,
    )
    .await;

    let request = fixture.request_claim(
        &tenant,
        &claim_subject("repo-a"),
        "immutable-run",
        BYTES,
        EvidenceType::BuildMetadata,
        None,
        None,
        None,
    );
    let outcome = fixture
        .service
        .ingest(request)
        .await
        .expect("the retry reconciles");
    assert_eq!(
        outcome,
        IngestionOutcome::AlreadyAccepted {
            evidence_id: EvidenceId::new(&legacy_id)
        }
    );
    assert_eq!(fixture.ledger.0.lock().unwrap().len(), 1);
    assert_eq!(fixture.evidence.0.lock().unwrap().len(), 1);
}

/// HSP-598 (1) control: the same claim whose first delivery was
/// interrupted before its record landed still confirms its legacy
/// event on retry -- the recomputed legacy identity proves the claim
/// and no second acceptance is appended.
#[tokio::test]
async fn legacy_event_of_the_same_claim_without_record_confirms_on_retry() {
    let fixture = Fixture::new();
    let tenant = account_tenant();
    seed_legacy_acceptance(
        &fixture,
        &tenant,
        &claim_subject("repo-a"),
        EvidenceType::BuildMetadata,
        false,
    )
    .await;

    let request = fixture.request_claim(
        &tenant,
        &claim_subject("repo-a"),
        "immutable-run",
        BYTES,
        EvidenceType::BuildMetadata,
        None,
        None,
        None,
    );
    let outcome = fixture
        .service
        .ingest(request)
        .await
        .expect("the retry reconciles");
    let IngestionOutcome::Accepted { event_id, .. } = &outcome else {
        panic!("the record lands under the current identity, got {outcome:?}");
    };
    assert_eq!(
        event_id.as_str(),
        "evt-legacy-foreign",
        "the delivery's own legacy event confirms: {event_id}"
    );
    assert_eq!(fixture.ledger.0.lock().unwrap().len(), 1);
    assert_eq!(fixture.evidence.0.lock().unwrap().len(), 1);
}

/// HSP-598 (2): the schema and the start of validity the envelope
/// declares are the record's, not dropped on the way in.
#[tokio::test]
async fn the_envelope_schema_and_validity_reach_the_record() {
    let fixture = Fixture::new();
    let tenant = account_tenant();
    let valid_from = chrono::DateTime::from_timestamp(1_700_000_000, 0).unwrap();
    let request = fixture.request_claim(
        &tenant,
        &claim_subject("repo-a"),
        "immutable-run",
        BYTES,
        EvidenceType::BuildMetadata,
        Some("https://example.test/bom.json"),
        Some("1.0"),
        Some(valid_from),
    );
    let outcome = fixture.service.ingest(request).await.expect("accepted");
    let evidence_id = outcome.evidence_id().expect("accepted").clone();
    let record = fixture
        .evidence
        .get(&evidence_id)
        .await
        .unwrap()
        .expect("the record");
    assert_eq!(record.schema_uri(), Some("https://example.test/bom.json"));
    assert_eq!(record.schema_version(), Some("1.0"));
    assert_eq!(record.valid_from(), Some(valid_from));
}

/// HSP-598 (2): the same delivery under another schema is not a
/// repetition of the first one: the immutable identity already holds
/// another schema, so the delivery is refused explicitly instead of
/// being silently answered with the first record.
#[tokio::test]
async fn a_different_schema_does_not_reuse_the_record_silently() {
    let fixture = Fixture::new();
    let tenant = account_tenant();
    let subject = claim_subject("repo-a");
    fixture
        .service
        .ingest(fixture.request_claim(
            &tenant,
            &subject,
            "immutable-run",
            BYTES,
            EvidenceType::BuildMetadata,
            Some("https://example.test/a.json"),
            Some("1"),
            None,
        ))
        .await
        .expect("the first delivery lands");

    let result = fixture
        .service
        .ingest(fixture.request_claim(
            &tenant,
            &subject,
            "immutable-run",
            BYTES,
            EvidenceType::BuildMetadata,
            Some("https://example.test/b.json"),
            Some("1"),
            None,
        ))
        .await;
    assert!(
        matches!(&result, Err(hodei_evidence::IngestionError::Contract(message)) if message.contains("immutable")),
        "another schema under the same identity must refuse explicitly, got {result:?}"
    );
    assert_eq!(fixture.evidence.0.lock().unwrap().len(), 1);
    assert_eq!(fixture.ledger.0.lock().unwrap().len(), 1);
}

/// HSP-598 (2): the start of validity is claim too. The same delivery
/// declaring another start is not a repetition of the stored record.
#[tokio::test]
async fn a_different_valid_from_does_not_reuse_the_record_silently() {
    let fixture = Fixture::new();
    let tenant = account_tenant();
    let subject = claim_subject("repo-a");
    let first_start = chrono::DateTime::from_timestamp(1_700_000_000, 0).unwrap();
    let later_start = chrono::DateTime::from_timestamp(1_700_003_600, 0).unwrap();
    fixture
        .service
        .ingest(fixture.request_claim(
            &tenant,
            &subject,
            "immutable-run",
            BYTES,
            EvidenceType::BuildMetadata,
            None,
            None,
            Some(first_start),
        ))
        .await
        .expect("the first delivery lands");

    let result = fixture
        .service
        .ingest(fixture.request_claim(
            &tenant,
            &subject,
            "immutable-run",
            BYTES,
            EvidenceType::BuildMetadata,
            None,
            None,
            Some(later_start),
        ))
        .await;
    assert!(
        matches!(&result, Err(hodei_evidence::IngestionError::Contract(message)) if message.contains("immutable")),
        "another validity start under the same identity must refuse explicitly, got {result:?}"
    );
    assert_eq!(fixture.evidence.0.lock().unwrap().len(), 1);
    assert_eq!(fixture.ledger.0.lock().unwrap().len(), 1);
}

/// HSP-598 (2) compatibility: a historical record, stored when schema
/// and validity were not copied and therefore absent, still reuses
/// for a delivery that also declares neither.
#[tokio::test]
async fn a_historical_record_without_schema_reuses_for_a_schemaless_delivery() {
    let fixture = Fixture::new();
    let tenant = account_tenant();
    let request = fixture.request_claim(
        &tenant,
        &claim_subject("repo-a"),
        "immutable-run",
        BYTES,
        EvidenceType::BuildMetadata,
        None,
        None,
        None,
    );
    let historical_id = seed_historical_record(&fixture, &request).await;
    let outcome = fixture
        .service
        .ingest(request)
        .await
        .expect("the retry reconciles");
    assert_eq!(
        outcome,
        IngestionOutcome::AlreadyAccepted {
            evidence_id: historical_id
        }
    );
}

/// HSP-598 (2) compatibility, documented: absent in the historical
/// record is comparable only against absent. A delivery declaring a
/// schema against a historical record that carries none is a real
/// mismatch: explicit refusal, never silent reuse of a record that
/// does not state the schema this delivery claims.
#[tokio::test]
async fn a_historical_record_without_schema_does_not_reuse_a_schema_delivery() {
    let fixture = Fixture::new();
    let tenant = account_tenant();
    let subject = claim_subject("repo-a");
    let historical = fixture.request_claim(
        &tenant,
        &subject,
        "immutable-run",
        BYTES,
        EvidenceType::BuildMetadata,
        None,
        None,
        None,
    );
    seed_historical_record(&fixture, &historical).await;

    let result = fixture
        .service
        .ingest(fixture.request_claim(
            &tenant,
            &subject,
            "immutable-run",
            BYTES,
            EvidenceType::BuildMetadata,
            Some("https://example.test/bom.json"),
            Some("1.0"),
            None,
        ))
        .await;
    assert!(
        matches!(&result, Err(hodei_evidence::IngestionError::Contract(message)) if message.contains("immutable")),
        "a schema against a historical absent schema must refuse explicitly, got {result:?}"
    );
    assert_eq!(fixture.evidence.0.lock().unwrap().len(), 1);
}
