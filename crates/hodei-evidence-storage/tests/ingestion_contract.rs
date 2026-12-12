//! Ingestion contracts with real HMAC and RAM metadata; native material uses a file CAS.
//! Reopening the CAS does not establish graph or metadata durability.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use hodei_evidence::{
    ContentDigest, ContentStore, EventEnvelope, EventId, EventLedger, EventPage, EventType,
    EvidenceId, EvidenceIngestion, EvidenceRecord, EvidenceStore, EvidenceType,
    EvidenceVerification, ExpectedVersion, IngestionEnvelope, IngestionError, IngestionOutcome,
    IngestionRequest, LedgerCursor, LedgerError, Normalization, Producer, RejectionReason,
    SourceRef, StoreError,
};
use hodei_evidence_storage::{HmacEnvelopeAuthenticator, ProducerCredentials};
use kernel::Hrn;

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
            .map_err(|error| StoreError::InvalidRecord(error.to_string()))?;
        let mut records = self.0.lock().unwrap();
        if let Some(stored) = records.iter().find(|stored| stored.id() == record.id()) {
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
            .find(|record| record.id() == id)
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
            .find(|record| {
                record.producer() == producer
                    && record.source().external_id.as_deref() == Some(external_id)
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
            .filter(|record| {
                record.tenant_hrn().account_id() == account
                    && record.subject_refs().contains(subject)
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
            .find(|stored| stored.stream_id() == event.stream_id())
            .map(|stored| stored.stream_position());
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
            .find(|event| event.stream_id() == stream_id)
            .map(|event| event.stream_position()))
    }
}

struct Fixture {
    service: EvidenceIngestion,
    content: Arc<RamContent>,
    evidence: Arc<RamEvidence>,
    ledger: Arc<RamLedger>,
    auth: Arc<HmacEnvelopeAuthenticator>,
}

impl Fixture {
    fn new() -> Self {
        let content = Arc::new(RamContent::default());
        let evidence = Arc::new(RamEvidence::default());
        let ledger = Arc::new(RamLedger::default());
        let auth = Arc::new(HmacEnvelopeAuthenticator::new());
        auth.register(
            "contract-producer",
            ProducerCredentials {
                secret: b"public-ingestion-contract-fixture-key".to_vec(),
                accounts: vec!["acme".into()],
            },
        );
        let service = EvidenceIngestion::new(
            content.clone(),
            evidence.clone(),
            ledger.clone(),
            auth.clone(),
        );
        Self {
            service,
            content,
            evidence,
            ledger,
            auth,
        }
    }

    fn request(&self, version: &str) -> IngestionRequest {
        let content = b"one immutable evidence document".to_vec();
        let subject =
            Hrn::from_string("hrn:hodei:artifacts:eu-west-1:acme:Artifact/ingestion-contract")
                .unwrap();
        let mut envelope = IngestionEnvelope {
            producer: Producer::new("connector", "contract-producer"),
            tenant_hrn: subject.clone(),
            subject_refs: vec![subject],
            evidence_type: EvidenceType::BuildMetadata,
            schema_uri: None,
            schema_version: None,
            source: SourceRef::by_external_id("immutable-run"),
            content_digest: ContentDigest::of_bytes(&content),
            relation_claim: None,
            observed_at: chrono::DateTime::from_timestamp(1_700_000_000, 0).unwrap(),
            valid_from: None,
            verification: EvidenceVerification::verified("hmac-sha256"),
            normalization: Normalization::new("contract-normalizer", version),
            correlation_id: Some("ingestion-contract".into()),
            signature: String::new(),
        };
        envelope.signature = self.auth.sign(&envelope).unwrap();
        IngestionRequest { envelope, content }
    }

    async fn accept_v1(&self) -> EvidenceRecord {
        let outcome = self.service.ingest(self.request("1.0.0")).await.unwrap();
        assert!(matches!(outcome, IngestionOutcome::Accepted { .. }));
        let record = self
            .evidence
            .get(outcome.evidence_id().unwrap())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(record.normalization().normalizer, "contract-normalizer");
        assert_eq!(record.normalization().version, "1.0.0");
        assert_eq!(
            self.content.get(&record.content().digest).await.unwrap(),
            Some(self.request("1.0.0").content)
        );
        record
    }

    async fn assert_preserved(&self, original: &EvidenceRecord, accepted_events: usize) {
        assert_eq!(
            self.evidence.get(original.id()).await.unwrap(),
            Some(original.clone())
        );
        assert_eq!(self.evidence.0.lock().unwrap().len(), 1);
        assert_eq!(
            self.content.get(&original.content().digest).await.unwrap(),
            Some(self.request("1.0.0").content)
        );
        assert_eq!(
            self.ledger
                .0
                .lock()
                .unwrap()
                .iter()
                .filter(|event| event.event_type() == &EventType::EvidenceAccepted)
                .count(),
            accepted_events
        );
    }
}

#[tokio::test]
async fn identical_delivery_returns_the_accepted_record_and_preserves_bytes() {
    let fixture = Fixture::new();
    let original = fixture.accept_v1().await;
    assert_eq!(
        fixture
            .service
            .ingest(fixture.request("1.0.0"))
            .await
            .unwrap(),
        IngestionOutcome::AlreadyAccepted {
            evidence_id: original.id().clone()
        }
    );
    fixture.assert_preserved(&original, 1).await;
}

#[tokio::test]
async fn a_different_normalizer_major_cannot_reuse_the_accepted_reading() {
    let fixture = Fixture::new();
    let original = fixture.accept_v1().await;
    for _ in 0..2 {
        let result = fixture.service.ingest(fixture.request("2.0.0")).await;
        assert!(
            matches!(result, Err(IngestionError::Contract(_))),
            "an incompatible reading must be a contract error, got {result:?}"
        );
        fixture.assert_preserved(&original, 1).await;
        assert_eq!(
            fixture.ledger.0.lock().unwrap().len(),
            1,
            "an incompatible reading is not another acceptance"
        );
    }
}

#[tokio::test]
async fn same_major_keeps_the_existing_compatibility_contract() {
    let fixture = Fixture::new();
    let original = fixture.accept_v1().await;
    assert_eq!(
        fixture
            .service
            .ingest(fixture.request("1.3.2"))
            .await
            .unwrap(),
        IngestionOutcome::AlreadyAccepted {
            evidence_id: original.id().clone()
        }
    );
    fixture.assert_preserved(&original, 1).await;
}

#[tokio::test]
async fn invalid_signature_is_rejected_before_an_existing_record_is_returned() {
    let fixture = Fixture::new();
    let original = fixture.accept_v1().await;
    let mut request = fixture.request("2.0.0");
    request.envelope.signature = "00".repeat(32);
    assert_eq!(
        fixture.service.ingest(request).await.unwrap(),
        IngestionOutcome::Rejected {
            reason: RejectionReason::Unauthenticated
        }
    );
    fixture.assert_preserved(&original, 1).await;
}

#[tokio::test]
async fn corrupt_bytes_are_rejected_before_an_existing_record_is_returned() {
    let fixture = Fixture::new();
    let original = fixture.accept_v1().await;
    let mut request = fixture.request("2.0.0");
    request.content = b"not the signed content".to_vec();
    assert_eq!(
        fixture.service.ingest(request).await.unwrap(),
        IngestionOutcome::Rejected {
            reason: RejectionReason::ContentDigestMismatch
        }
    );
    fixture.assert_preserved(&original, 1).await;
}

use hodei_evidence::domain::standards::sbom::{Sbom, SbomFormat};
use hodei_evidence::standards::read_cyclonedx_17;
use hodei_hub::blob::{BlobError, BlobStore, FileBlobStore};

struct FileContent(Arc<FileBlobStore>);

#[async_trait]
impl ContentStore for FileContent {
    async fn put(&self, bytes: Vec<u8>) -> Result<ContentDigest, StoreError> {
        self.0
            .put(&bytes)
            .await
            .map_err(|error| StoreError::Unavailable(error.to_string()))
    }

    async fn get(&self, digest: &ContentDigest) -> Result<Option<Vec<u8>>, StoreError> {
        match self.0.get(digest).await {
            Ok(bytes) => Ok(Some(bytes)),
            Err(BlobError::NotFound) => Ok(None),
            Err(error) => Err(StoreError::Unavailable(error.to_string())),
        }
    }

    async fn size(&self, digest: &ContentDigest) -> Result<Option<u64>, StoreError> {
        match self.0.length(digest).await {
            Ok(length) => Ok(Some(length)),
            Err(BlobError::NotFound) => Ok(None),
            Err(error) => Err(StoreError::Unavailable(error.to_string())),
        }
    }
}

fn native_request(fixture: &Fixture, dependencies: serde_json::Value) -> IngestionRequest {
    let content = serde_json::to_vec(&serde_json::json!({
        "bomFormat": "CycloneDX", "specVersion": "1.7",
        "metadata": {"component": {"bom-ref": "app", "type": "application", "name": "app", "version": "1"}},
        "components": [
            {"bom-ref": "lib", "type": "library", "name": "lib", "version": "2"},
            {"bom-ref": "leaf", "type": "library", "name": "leaf", "version": "3"}
        ],
        "dependencies": dependencies
    })).unwrap();
    let normalized = read_cyclonedx_17(std::str::from_utf8(&content).unwrap()).unwrap();
    let mut request = fixture.request("1.0.0");
    request.content = content;
    request.envelope.evidence_type = EvidenceType::Sbom;
    request.envelope.content_digest = ContentDigest::of_bytes(&request.content);
    request.envelope.normalization = Normalization::new(
        SbomFormat::CycloneDx17.normalizer(),
        normalized.normalizer_version,
    );
    request.envelope.signature = fixture.auth.sign(&request.envelope).unwrap();
    request
}

fn native_cas_directory() -> tempfile::TempDir {
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../target/uat/hsp468-native-material/cas");
    std::fs::create_dir_all(&root).unwrap();
    tempfile::tempdir_in(root).unwrap()
}

fn file_service(fixture: &Fixture, path: &std::path::Path) -> EvidenceIngestion {
    EvidenceIngestion::new(
        Arc::new(FileContent(Arc::new(FileBlobStore::new(path).unwrap()))),
        fixture.evidence.clone(),
        fixture.ledger.clone(),
        fixture.auth.clone(),
    )
}

#[tokio::test]
async fn native_material_is_server_derived_despite_an_unsigned_client_locator() {
    let fixture = Fixture::new();
    let dir = native_cas_directory();
    let service = file_service(&fixture, dir.path());
    let mut request = native_request(
        &fixture,
        serde_json::json!([
            {"ref": "app", "dependsOn": ["lib"]},
            {"ref": "lib", "dependsOn": ["leaf"]},
            {"ref": "leaf", "dependsOn": []}
        ]),
    );
    let canonical = request.envelope.canonical_bytes();
    let expected = read_cyclonedx_17(std::str::from_utf8(&request.content).unwrap()).unwrap();
    let material = serde_json::to_vec(&expected).unwrap();
    let expected_digest = ContentDigest::of_bytes(&material);
    request.envelope.normalization.result_digest =
        Some(ContentDigest::of_bytes(b"client-controlled locator"));
    assert_eq!(canonical, request.envelope.canonical_bytes());
    let outcome = service.ingest(request.clone()).await.unwrap();
    assert!(matches!(outcome, IngestionOutcome::Accepted { .. }));
    let record = fixture
        .evidence
        .get(outcome.evidence_id().unwrap())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        record.normalization().result_digest.as_ref(),
        Some(&expected_digest),
        "the server must replace the unsigned client locator with its own material digest"
    );
    let reopened = FileContent(Arc::new(FileBlobStore::new(dir.path()).unwrap()));
    assert_eq!(
        reopened.get(&record.content().digest).await.unwrap(),
        Some(request.content)
    );
    assert_eq!(
        reopened.get(&expected_digest).await.unwrap(),
        Some(material)
    );
    let recovered: Sbom =
        serde_json::from_slice(&reopened.get(&expected_digest).await.unwrap().unwrap()).unwrap();
    assert_eq!(recovered, expected);
    let subject = &record.subject_refs()[0];
    let projected = hodei_risk::projection::project(
        record.tenant_hrn(),
        subject,
        &recovered,
        None,
        record.id().clone(),
        record.observed_at(),
    );
    use hodei_evidence::RelationType;
    use hodei_risk::projection::component_hrn;
    let lib = component_hrn(
        record.tenant_hrn(),
        &recovered.component("lib").unwrap().name,
    );
    let leaf = component_hrn(
        record.tenant_hrn(),
        &recovered.component("leaf").unwrap().name,
    );
    let actual: std::collections::BTreeSet<_> = projected
        .relations
        .iter()
        .map(|relation| {
            assert_eq!(&relation.evidence_id, record.id());
            (
                relation.relation.clone(),
                relation.from.to_string(),
                relation.to.to_string(),
            )
        })
        .collect();
    let expected = std::collections::BTreeSet::from([
        (RelationType::Contains, subject.to_string(), lib.to_string()),
        (RelationType::DependsOn, lib.to_string(), leaf.to_string()),
    ]);
    assert_eq!(actual, expected);
    assert_eq!(
        recovered.dependency_declaration("leaf"),
        Some([].as_slice())
    );
}
