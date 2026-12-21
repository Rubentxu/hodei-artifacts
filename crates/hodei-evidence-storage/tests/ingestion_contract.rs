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
            valid_to: None,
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

fn native_cas_directory() -> std::path::PathBuf {
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../target/uat/hsp468-native-material/cas");
    std::fs::create_dir_all(&root).unwrap();
    tempfile::tempdir_in(root).unwrap().keep()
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
    let service = file_service(&fixture, dir.as_path());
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
    let reopened = FileContent(Arc::new(FileBlobStore::new(dir.as_path()).unwrap()));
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

fn native_dependencies(explicit_leaf: bool) -> serde_json::Value {
    serde_json::json!([
        {"ref": "app", "dependsOn": ["lib"]},
        {"ref": "lib", "dependsOn": ["leaf"]},
        if explicit_leaf { serde_json::json!({"ref": "leaf", "dependsOn": []}) }
        else { serde_json::json!({"ref": "leaf"}) }
    ])
}

async fn accept_native(
    fixture: &Fixture,
    path: &std::path::Path,
    explicit_leaf: bool,
) -> (EvidenceRecord, IngestionRequest) {
    let request = native_request(fixture, native_dependencies(explicit_leaf));
    let service = file_service(fixture, path);
    let outcome = service.ingest(request.clone()).await.unwrap();
    assert!(matches!(outcome, IngestionOutcome::Accepted { .. }));
    let record = fixture
        .evidence
        .get(outcome.evidence_id().unwrap())
        .await
        .unwrap()
        .unwrap();
    std::fs::write(
        path.join("accepted-record.json"),
        serde_json::to_vec(&record).unwrap(),
    )
    .unwrap();
    (record, request)
}

fn replace_locator(fixture: &Fixture, record: &EvidenceRecord, digest: ContentDigest) {
    // Deliberately corrupt trusted metadata to exercise the reader's binding check.
    let mut value = serde_json::to_value(record).unwrap();
    value["normalization"]["result_digest"] = serde_json::to_value(digest).unwrap();
    fixture.evidence.0.lock().unwrap()[0] = serde_json::from_value(value).unwrap();
}

#[tokio::test]
async fn reopened_native_reader_feeds_risk_and_preserves_empty_versus_unknown() {
    for explicit_leaf in [true, false] {
        let fixture = Fixture::new();
        let dir = native_cas_directory();
        let (record, request) = accept_native(&fixture, &dir, explicit_leaf).await;
        let reopened = file_service(&fixture, &dir);
        let recovered = reopened.read_sbom(record.id()).await.unwrap();
        assert_eq!(
            recovered.source_digest,
            ContentDigest::of_bytes(&request.content)
        );
        assert_eq!(
            recovered,
            read_cyclonedx_17(std::str::from_utf8(&request.content).unwrap()).unwrap()
        );
        if explicit_leaf {
            assert_eq!(
                recovered.dependency_declaration("leaf"),
                Some([].as_slice())
            );
        } else {
            assert_eq!(recovered.dependency_declaration("leaf"), None);
        }
        let artifact = &record.subject_refs()[0];
        let changes = hodei_risk::projection::project(
            record.tenant_hrn(),
            artifact,
            &recovered,
            None,
            record.id().clone(),
            record.observed_at(),
        );
        let edges: std::collections::BTreeSet<_> = changes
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
        let lib = hodei_risk::component_hrn(
            record.tenant_hrn(),
            &recovered.component("lib").unwrap().name,
        );
        let leaf = hodei_risk::component_hrn(
            record.tenant_hrn(),
            &recovered.component("leaf").unwrap().name,
        );
        let expected = std::collections::BTreeSet::from([
            (
                hodei_evidence::RelationType::Contains,
                artifact.to_string(),
                lib.to_string(),
            ),
            (
                hodei_evidence::RelationType::DependsOn,
                lib.to_string(),
                leaf.to_string(),
            ),
        ]);
        assert_eq!(edges, expected);
        assert_eq!(changes.relations.len(), expected.len());
    }
}

#[tokio::test]
async fn a_valid_client_locator_to_another_sbom_is_not_the_accepted_material() {
    let fixture = Fixture::new();
    let dir = native_cas_directory();
    let blobs = FileBlobStore::new(&dir).unwrap();
    let mut request = native_request(&fixture, native_dependencies(true));
    let mut other = read_cyclonedx_17(std::str::from_utf8(&request.content).unwrap()).unwrap();
    other.components[0].version = Some("not-the-signed-version".into());
    let other_digest = blobs
        .put(&serde_json::to_vec(&other).unwrap())
        .await
        .unwrap();
    let canonical = request.envelope.canonical_bytes();
    request.envelope.normalization.result_digest = Some(other_digest.clone());
    assert_eq!(canonical, request.envelope.canonical_bytes());
    let service = file_service(&fixture, &dir);
    let outcome = service.ingest(request.clone()).await.unwrap();
    let id = outcome.evidence_id().unwrap();
    let record = fixture.evidence.get(id).await.unwrap().unwrap();
    assert_ne!(
        record.normalization().result_digest.as_ref(),
        Some(&other_digest)
    );
    assert_eq!(
        file_service(&fixture, &dir).read_sbom(id).await.unwrap(),
        read_cyclonedx_17(std::str::from_utf8(&request.content).unwrap()).unwrap()
    );
}

#[tokio::test]
async fn native_reader_binds_the_entire_material_not_just_valid_locators_or_ids() {
    let fixture = Fixture::new();
    let dir = native_cas_directory();
    let (record, _) = accept_native(&fixture, &dir, true).await;
    let service = file_service(&fixture, &dir);
    let expected = service.read_sbom(record.id()).await.unwrap();
    let mut wrong_dependencies = expected.clone();
    wrong_dependencies
        .dependencies
        .iter_mut()
        .find(|row| row.reference == "lib")
        .unwrap()
        .depends_on
        .clear();
    let mut wrong_version = expected.clone();
    wrong_version.components[0].version = Some("changed-with-same-reference".into());
    let mut wrong_source = expected.clone();
    wrong_source.source_digest = ContentDigest::of_bytes(b"not the raw document");
    let mut wrong_profile = expected.clone();
    wrong_profile.normalizer_version = "1.0.0".into();
    let mut wrong_format = expected.clone();
    wrong_format.format = SbomFormat::Spdx30;
    let blobs = FileBlobStore::new(&dir).unwrap();
    for material in [
        wrong_dependencies,
        wrong_version,
        wrong_source,
        wrong_profile,
        wrong_format,
    ] {
        let bytes = serde_json::to_vec(&material).unwrap();
        let digest = blobs.put(&bytes).await.unwrap();
        assert_eq!(blobs.get(&digest).await.unwrap(), bytes);
        replace_locator(&fixture, &record, digest);
        assert!(
            matches!(
                service.read_sbom(record.id()).await,
                Err(IngestionError::Contract(_))
            ),
            "a valid locator does not bind different native facts to the raw source"
        );
    }
    fixture.evidence.0.lock().unwrap()[0] = record.clone();
    assert_eq!(service.read_sbom(record.id()).await.unwrap(), expected);
}

#[tokio::test]
async fn native_reader_refuses_missing_or_corrupt_raw_and_material() {
    for raw in [false, true] {
        for missing in [false, true] {
            let fixture = Fixture::new();
            let dir = native_cas_directory();
            let (record, _) = accept_native(&fixture, &dir, true).await;
            let blobs = FileBlobStore::new(&dir).unwrap();
            let digest = if raw {
                &record.content().digest
            } else {
                record.normalization().result_digest.as_ref().unwrap()
            };
            let path = blobs.the_path_of(digest);
            std::fs::copy(&path, dir.join("original-blob-before-fault")).unwrap();
            if missing {
                std::fs::remove_file(&path).unwrap();
            } else {
                std::fs::write(&path, b"corrupt stored bytes").unwrap();
            }
            assert!(
                file_service(&fixture, &dir)
                    .read_sbom(record.id())
                    .await
                    .is_err()
            );
            assert_eq!(
                fixture.evidence.get(record.id()).await.unwrap(),
                Some(record)
            );
            assert_eq!(fixture.ledger.0.lock().unwrap().len(), 1);
        }
    }
}

#[tokio::test]
async fn native_profile_is_not_inferred_from_unsupported_or_metadata_only_content() {
    for invalid in [
        "normalizer",
        "normalizer-version",
        "format-version",
        "metadata-only",
    ] {
        let fixture = Fixture::new();
        let dir = native_cas_directory();
        let mut request = native_request(&fixture, native_dependencies(true));
        match invalid {
            "normalizer" => request.envelope.normalization.normalizer = "spdx".into(),
            "normalizer-version" => request.envelope.normalization.version = "2.1.0".into(),
            "format-version" => {
                let mut document: serde_json::Value =
                    serde_json::from_slice(&request.content).unwrap();
                document["specVersion"] = "1.6".into();
                request.content = serde_json::to_vec(&document).unwrap();
            }
            _ => request.content = b"metadata only, not a CycloneDX document".to_vec(),
        }
        request.envelope.content_digest = ContentDigest::of_bytes(&request.content);
        request.envelope.signature = fixture.auth.sign(&request.envelope).unwrap();
        assert!(
            matches!(
                file_service(&fixture, &dir).ingest(request).await,
                Err(IngestionError::Contract(_))
            ),
            "unsupported native profile: {invalid}"
        );
        assert!(fixture.evidence.0.lock().unwrap().is_empty());
        assert!(fixture.ledger.0.lock().unwrap().is_empty());
    }
}

#[tokio::test]
async fn legacy_sbom_remains_unchanged_and_cannot_be_read_as_current_material() {
    let fixture = Fixture::new();
    let dir = native_cas_directory();
    let mut request = native_request(&fixture, native_dependencies(true));
    request.envelope.normalization.version = "1.0.0".into();
    request.envelope.signature = fixture.auth.sign(&request.envelope).unwrap();
    let service = file_service(&fixture, &dir);
    let outcome = service.ingest(request.clone()).await.unwrap();
    let record = fixture
        .evidence
        .get(outcome.evidence_id().unwrap())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(record.normalization().version, "1.0.0");
    assert_eq!(record.normalization().result_digest, None);
    assert!(service.read_sbom(record.id()).await.is_err());
    request.envelope.normalization.version = "1.3.2".into();
    request.envelope.signature = fixture.auth.sign(&request.envelope).unwrap();
    assert!(matches!(
        service.ingest(request.clone()).await.unwrap(),
        IngestionOutcome::AlreadyAccepted { .. }
    ));
    request.envelope.normalization.version =
        read_cyclonedx_17(std::str::from_utf8(&request.content).unwrap())
            .unwrap()
            .normalizer_version;
    request.envelope.signature = fixture.auth.sign(&request.envelope).unwrap();
    assert!(matches!(
        service.ingest(request.clone()).await,
        Err(IngestionError::Contract(_))
    ));
    assert_eq!(
        fixture.evidence.get(record.id()).await.unwrap(),
        Some(record.clone())
    );
    assert_eq!(
        FileBlobStore::new(&dir)
            .unwrap()
            .get(&record.content().digest)
            .await
            .unwrap(),
        request.content
    );
    assert_eq!(fixture.ledger.0.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn execution_receipt_build_metadata_keeps_its_legacy_profile_and_bytes() {
    let fixture = Fixture::new();
    let mut request = fixture.request("1.0.0");
    request.envelope.normalization = Normalization::new("hodei-execution-receipt", "1.0.0");
    request.envelope.signature = fixture.auth.sign(&request.envelope).unwrap();
    let outcome = fixture.service.ingest(request.clone()).await.unwrap();
    assert!(matches!(outcome, IngestionOutcome::Accepted { .. }));
    let record = fixture
        .evidence
        .get(outcome.evidence_id().unwrap())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(record.evidence_type(), &EvidenceType::BuildMetadata);
    assert_eq!(record.normalization(), &request.envelope.normalization);
    assert_eq!(
        fixture.content.get(&record.content().digest).await.unwrap(),
        Some(request.content)
    );
    assert!(fixture.service.read_sbom(record.id()).await.is_err());
    assert_eq!(
        fixture.evidence.get(record.id()).await.unwrap(),
        Some(record)
    );
    assert_eq!(fixture.ledger.0.lock().unwrap().len(), 1);
}

struct FaultyMaterialStore {
    inner: FileContent,
    raw_digest: ContentDigest,
    failure: &'static str,
}

#[async_trait]
impl ContentStore for FaultyMaterialStore {
    async fn put(&self, bytes: Vec<u8>) -> Result<ContentDigest, StoreError> {
        if ContentDigest::of_bytes(&bytes) == self.raw_digest && self.failure == "raw-wrong-digest"
        {
            self.inner.put(bytes).await?;
            return Ok(ContentDigest::of_bytes(b"not the returned raw digest"));
        }
        if ContentDigest::of_bytes(&bytes) != self.raw_digest {
            match self.failure {
                "put" => return Err(StoreError::Unavailable("material write failed".into())),
                "wrong-digest" => return Ok(self.raw_digest.clone()),
                _ => {}
            }
        }
        self.inner.put(bytes).await
    }
    async fn get(&self, digest: &ContentDigest) -> Result<Option<Vec<u8>>, StoreError> {
        if digest != &self.raw_digest {
            match self.failure {
                "missing" => return Ok(None),
                "corrupt" => return Ok(Some(b"not the material bytes".to_vec())),
                "unavailable" => {
                    return Err(StoreError::Unavailable("material read failed".into()));
                }
                _ => {}
            }
        }
        self.inner.get(digest).await
    }
    async fn size(&self, digest: &ContentDigest) -> Result<Option<u64>, StoreError> {
        self.inner.size(digest).await
    }
}

#[tokio::test]
async fn material_persistence_and_readback_failures_never_publish_acceptance() {
    for failure in [
        "raw-wrong-digest",
        "put",
        "wrong-digest",
        "missing",
        "corrupt",
        "unavailable",
    ] {
        let fixture = Fixture::new();
        let dir = native_cas_directory();
        let request = native_request(&fixture, native_dependencies(true));
        let content = Arc::new(FaultyMaterialStore {
            inner: FileContent(Arc::new(FileBlobStore::new(&dir).unwrap())),
            raw_digest: request.envelope.content_digest.clone(),
            failure,
        });
        let service = EvidenceIngestion::new(
            content,
            fixture.evidence.clone(),
            fixture.ledger.clone(),
            fixture.auth.clone(),
        );
        assert!(
            service.ingest(request.clone()).await.is_err(),
            "material failure {failure} must fail closed"
        );
        assert!(fixture.evidence.0.lock().unwrap().is_empty());
        assert!(fixture.ledger.0.lock().unwrap().is_empty());
        assert_eq!(
            FileBlobStore::new(&dir)
                .unwrap()
                .get(&request.envelope.content_digest)
                .await
                .unwrap(),
            request.content
        );
    }
}

/// HSP-475: the `valid_to` the envelope declares is part of the
/// signed canonical form and lands in the accepted record, so
/// freshness can declare the support expired later.
#[tokio::test]
async fn valid_to_of_the_envelope_lands_in_the_accepted_record() {
    let fixture = Fixture::new();
    let mut request = fixture.request("1.0.0");
    let valid_from = chrono::DateTime::from_timestamp(1_700_000_000, 0).unwrap();
    let valid_to = chrono::DateTime::from_timestamp(1_700_003_600, 0).unwrap();
    request.envelope.valid_from = Some(valid_from);
    request.envelope.valid_to = Some(valid_to);
    request.envelope.signature = fixture.auth.sign(&request.envelope).unwrap();
    let outcome = fixture.service.ingest(request).await.unwrap();
    assert!(outcome.is_accepted(), "{outcome:?}");
    let record = fixture
        .evidence
        .get(outcome.evidence_id().unwrap())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(record.valid_to(), Some(valid_to));
}

/// HSP-475: an envelope that stops being true before it starts
/// is incoherent and refused before anything is accepted.
#[tokio::test]
async fn an_envelope_that_expires_before_it_starts_is_refused() {
    let fixture = Fixture::new();
    let mut request = fixture.request("1.0.0");
    request.envelope.valid_from = Some(chrono::DateTime::from_timestamp(1_700_003_600, 0).unwrap());
    request.envelope.valid_to = Some(chrono::DateTime::from_timestamp(1_700_000_000, 0).unwrap());
    request.envelope.signature = fixture.auth.sign(&request.envelope).unwrap();
    let outcome = fixture.service.ingest(request).await.unwrap();
    assert!(
        matches!(
            outcome,
            IngestionOutcome::Rejected {
                reason: RejectionReason::InvalidEnvelope(_)
            }
        ),
        "{outcome:?}"
    );
    assert!(fixture.evidence.0.lock().unwrap().is_empty());
}

// --- HSP-587: a failed or unconfirmed acceptance event must not let the
// client observe success without the event in the ledger. ---

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LedgerFault {
    /// The append fails before anything is written.
    FailBeforeWrite,
    /// The append commits and the response is lost: the caller sees a
    /// conflict ...
    CommitThenConflict,
    /// ... or unavailability.
    CommitThenUnavailable,
}

/// A ledger double over the RAM ledger that injects one fault, once.
struct FlakyLedger {
    inner: Arc<RamLedger>,
    fault: Mutex<Option<LedgerFault>>,
}

impl FlakyLedger {
    fn new(inner: Arc<RamLedger>) -> Self {
        Self {
            inner,
            fault: Mutex::new(None),
        }
    }

    fn arm(&self, fault: LedgerFault) {
        *self.fault.lock().unwrap() = Some(fault);
    }
}

#[async_trait]
impl EventLedger for FlakyLedger {
    async fn append(
        &self,
        expected: ExpectedVersion,
        event: EventEnvelope,
    ) -> Result<EventId, LedgerError> {
        let fault = self.fault.lock().unwrap().take();
        match fault {
            Some(LedgerFault::FailBeforeWrite) => Err(LedgerError::Unavailable(
                "injected failure before write".into(),
            )),
            Some(LedgerFault::CommitThenConflict) => {
                self.inner.append(expected, event).await?;
                Err(LedgerError::VersionConflict {
                    expected: "injected".into(),
                    actual: None,
                })
            }
            Some(LedgerFault::CommitThenUnavailable) => {
                self.inner.append(expected, event).await?;
                Err(LedgerError::Unavailable("injected lost response".into()))
            }
            None => self.inner.append(expected, event).await,
        }
    }

    async fn read(&self, cursor: LedgerCursor, limit: usize) -> Result<EventPage, LedgerError> {
        self.inner.read(cursor, limit).await
    }

    async fn position(&self, stream_id: &str) -> Result<Option<u64>, LedgerError> {
        self.inner.position(stream_id).await
    }
}

fn flaky_service(fixture: &Fixture, ledger: Arc<FlakyLedger>) -> EvidenceIngestion {
    EvidenceIngestion::new(
        fixture.content.clone(),
        fixture.evidence.clone(),
        ledger,
        fixture.auth.clone(),
    )
}

fn request_with(fixture: &Fixture, content: &[u8], external_id: &str) -> IngestionRequest {
    let mut request = fixture.request("1.0.0");
    request.content = content.to_vec();
    request.envelope.content_digest = ContentDigest::of_bytes(content);
    request.envelope.source = SourceRef::by_external_id(external_id.to_string());
    request.envelope.signature = fixture.auth.sign(&request.envelope).unwrap();
    request
}

fn accepted_events(ledger: &RamLedger) -> Vec<EventEnvelope> {
    ledger
        .0
        .lock()
        .unwrap()
        .iter()
        .filter(|event| event.event_type() == &EventType::EvidenceAccepted)
        .cloned()
        .collect()
}

/// AC1: the ledger fails once without writing. The first call must not
/// report success, and a retry after a restart (a new ingestion service
/// over the same stores) must leave exactly one record and one event.
#[tokio::test]
async fn a_failed_event_append_is_healed_by_the_retry_after_a_restart() {
    let fixture = Fixture::new();
    let flaky = Arc::new(FlakyLedger::new(fixture.ledger.clone()));
    flaky.arm(LedgerFault::FailBeforeWrite);
    let service = flaky_service(&fixture, flaky.clone());

    let first = service.ingest(fixture.request("1.0.0")).await;
    assert!(
        first.is_err(),
        "a delivery whose event was not written must not report success, got {first:?}"
    );

    // Restart: a new service over the same durable stores.
    let restarted = flaky_service(&fixture, flaky.clone());
    let outcome = restarted
        .ingest(fixture.request("1.0.0"))
        .await
        .expect("the retry after a restart completes the acceptance");
    assert!(outcome.is_accepted(), "{outcome:?}");

    assert_eq!(
        fixture.evidence.0.lock().unwrap().len(),
        1,
        "exactly one evidence record"
    );
    let events = accepted_events(&fixture.ledger);
    assert_eq!(events.len(), 1, "exactly one accepted event: {events:?}");
    assert_eq!(events[0].id(), outcome_event_id(&outcome));
}

/// AC2: the event was written and only the response was lost. The
/// delivery is confirmed by its stable key and is never duplicated.
#[tokio::test]
async fn a_lost_response_after_the_write_is_confirmed_without_duplicate() {
    let fixture = Fixture::new();
    let flaky = Arc::new(FlakyLedger::new(fixture.ledger.clone()));
    flaky.arm(LedgerFault::CommitThenUnavailable);
    let service = flaky_service(&fixture, flaky.clone());

    let first = service
        .ingest(fixture.request("1.0.0"))
        .await
        .expect("a committed event whose response was lost is confirmed, not failed");
    assert!(
        matches!(first, IngestionOutcome::Accepted { .. }),
        "{first:?}"
    );

    let retried = service.ingest(fixture.request("1.0.0")).await.unwrap();
    assert!(
        matches!(retried, IngestionOutcome::AlreadyAccepted { .. }),
        "{retried:?}"
    );
    assert_eq!(accepted_events(&fixture.ledger).len(), 1);
    assert_eq!(fixture.evidence.0.lock().unwrap().len(), 1);
}

/// AC2 (conflict form): a misleading conflict after the commit must not
/// make the write loop append the same event at the next position.
#[tokio::test]
async fn a_misleading_conflict_after_commit_does_not_duplicate_the_event() {
    let fixture = Fixture::new();
    let flaky = Arc::new(FlakyLedger::new(fixture.ledger.clone()));
    flaky.arm(LedgerFault::CommitThenConflict);
    let service = flaky_service(&fixture, flaky.clone());

    let outcome = service.ingest(fixture.request("1.0.0")).await.unwrap();
    assert!(outcome.is_accepted(), "{outcome:?}");
    assert_eq!(
        accepted_events(&fixture.ledger).len(),
        1,
        "the same delivery is one event, wherever the stream has moved"
    );
}

/// AC2 (revision form): a new revision whose response was lost keeps
/// the antecedent: both records and both events, exactly once each.
#[tokio::test]
async fn a_revision_with_a_lost_response_keeps_its_antecedent() {
    let fixture = Fixture::new();
    let v1 = fixture.accept_v1().await;

    let flaky = Arc::new(FlakyLedger::new(fixture.ledger.clone()));
    flaky.arm(LedgerFault::CommitThenUnavailable);
    let service = flaky_service(&fixture, flaky.clone());
    let revision = request_with(&fixture, b"a corrected immutable document", "immutable-run");

    let outcome = service
        .ingest(revision.clone())
        .await
        .expect("the revision's committed event is confirmed despite the lost response");
    let v2_id = outcome.evidence_id().unwrap().clone();
    let outcome_event_id = outcome_event_id(&outcome).clone();
    match &outcome {
        IngestionOutcome::Revised { supersedes, .. } => {
            assert_eq!(supersedes, v1.id(), "the revision names its antecedent");
        }
        other => panic!("expected a revision, got {other:?}"),
    }

    let retried = service.ingest(revision).await.unwrap();
    assert!(
        matches!(retried, IngestionOutcome::AlreadyAccepted { .. }),
        "{retried:?}"
    );

    assert_eq!(
        fixture.evidence.0.lock().unwrap().len(),
        2,
        "both revisions kept"
    );
    assert_eq!(
        fixture.evidence.get(v1.id()).await.unwrap(),
        Some(v1.clone()),
        "the antecedent record is preserved"
    );
    let events = accepted_events(&fixture.ledger);
    assert_eq!(events.len(), 2, "one event per revision: {events:?}");
    let revision_event = events
        .iter()
        .find(|event| event.id() == &outcome_event_id)
        .expect("the revision event is in the ledger");
    assert_eq!(
        revision_event.payload()["supersedes"],
        serde_json::to_value(v1.id().as_str()).unwrap(),
        "the revision event names its antecedent"
    );
    assert_ne!(v2_id, *v1.id());
}

fn outcome_event_id(outcome: &IngestionOutcome) -> &EventId {
    match outcome {
        IngestionOutcome::Accepted { event_id, .. } => event_id,
        IngestionOutcome::Revised { event_id, .. } => event_id,
        other => panic!("outcome has no event id: {other:?}"),
    }
}

// --- HSP-587 amendment: phantom support, payload-blind reconciliation,
// concurrent twins, and the swallowed rejection event. ---

use hodei_evidence::application::projection::{ProjectionCheckpoints, project_stream};
use hodei_evidence::ports::graph::{GraphError, GraphWriter};
use hodei_evidence::{
    EvidenceGraphProjector, GraphChangeSet, IdempotencyKey, NodeKind, RelationClaim, RelationType,
};

fn subject_hrn() -> Hrn {
    Hrn::from_string("hrn:hodei:artifacts:eu-west-1:acme:Artifact/ingestion-contract").unwrap()
}

fn claim_to(to_suffix: &str) -> RelationClaim {
    RelationClaim {
        relation: RelationType::Produced,
        from: subject_hrn(),
        to: Hrn::from_string(&format!(
            "hrn:hodei:artifacts:eu-west-1:acme:Artifact/{to_suffix}"
        ))
        .unwrap(),
        from_kind: NodeKind::Artifact,
        to_kind: NodeKind::Artifact,
    }
}

fn request_with_claim(
    fixture: &Fixture,
    content: &[u8],
    external_id: &str,
    claim: RelationClaim,
) -> IngestionRequest {
    let mut request = request_with(fixture, content, external_id);
    request.envelope.relation_claim = Some(claim);
    request.envelope.signature = fixture.auth.sign(&request.envelope).unwrap();
    request
}

/// Q2: the same idempotency key with a corrected claim must not be
/// reconciled against the stored event blindly: the legitimate write
/// is suppressed today and the old claim is projected.
#[tokio::test]
async fn same_key_with_a_different_claim_is_an_explicit_contract_error() {
    let fixture = Fixture::new();
    let first = request_with_claim(&fixture, b"claimed bytes", "claim-run", claim_to("one"));
    fixture.service.ingest(first).await.unwrap();

    let corrected = request_with_claim(&fixture, b"claimed bytes", "claim-run", claim_to("two"));
    let result = fixture.service.ingest(corrected).await;
    assert!(
        matches!(result, Err(IngestionError::Contract(_))),
        "a different claim under the same key is a contract error, got {result:?}"
    );
    assert_eq!(
        accepted_events(&fixture.ledger).len(),
        1,
        "nothing duplicated"
    );
    assert_eq!(
        fixture.evidence.0.lock().unwrap().len(),
        1,
        "nothing suppressed or rewritten"
    );
}

/// Q2 (foreign event): an event already in the ledger under the same
/// event id and the same key but a different payload is not this
/// delivery's event and must not be taken as good.
#[tokio::test]
async fn a_foreign_event_with_the_same_id_is_not_taken_as_good() {
    let fixture = Fixture::new();
    let content = b"foreign bytes".to_vec();
    let digest = ContentDigest::of_bytes(&content);
    let key = IdempotencyKey::derive(
        &Producer::new("connector", "contract-producer"),
        &SourceRef::by_external_id("foreign-run".to_string()),
        &digest,
        "1",
    );
    let moment = chrono::DateTime::from_timestamp(1_700_000_000, 0).unwrap();
    let foreign = EventEnvelope::builder(
        EventId::new(format!("evt-{digest}")),
        subject_hrn(),
        EventType::EvidenceAccepted,
    )
    .stream("tenant-acme", 0)
    .occurred_at(moment)
    .recorded_at(moment)
    .producer(Producer::new("connector", "contract-producer"))
    .idempotency_key(key)
    .typed_payload(hodei_evidence::EvidencePayload {
        subjects: vec![],
        evidence_id: EvidenceId::new(digest.to_string()),
        tenant_hrn: subject_hrn(),
        content_digest: digest.to_string(),
        record_id: None,
        supersedes: Some(EvidenceId::new("evd-foreign")),
        relation_claim: None,
    })
    .unwrap()
    .build();
    fixture
        .ledger
        .append(ExpectedVersion::Absent, foreign)
        .await
        .unwrap();

    let request = request_with(&fixture, &content, "foreign-run");
    let result = fixture.service.ingest(request).await;
    assert!(
        matches!(result, Err(IngestionError::Contract(_))),
        "a foreign payload under the same key is a contract error, got {result:?}"
    );
    assert_eq!(fixture.ledger.0.lock().unwrap().len(), 1, "no second event");
    assert!(
        fixture.evidence.0.lock().unwrap().is_empty(),
        "no record accepted behind the foreign event"
    );
}

/// A ledger that releases both writers at the position read, so the
/// concurrent twins really race over the same head.
struct BarrierLedger {
    inner: Arc<RamLedger>,
    barrier: Arc<tokio::sync::Barrier>,
    positions: Mutex<usize>,
}

#[async_trait]
impl EventLedger for BarrierLedger {
    async fn append(
        &self,
        expected: ExpectedVersion,
        event: EventEnvelope,
    ) -> Result<EventId, LedgerError> {
        self.inner.append(expected, event).await
    }

    async fn read(&self, cursor: LedgerCursor, limit: usize) -> Result<EventPage, LedgerError> {
        self.inner.read(cursor, limit).await
    }

    async fn position(&self, stream_id: &str) -> Result<Option<u64>, LedgerError> {
        let call = {
            let mut positions = self.positions.lock().unwrap();
            *positions += 1;
            *positions
        };
        if call <= 2 {
            self.barrier.wait().await;
        }
        self.inner.position(stream_id).await
    }
}

/// Concurrent twins: two deliveries of the same key racing over one
/// head leave exactly one event (and therefore one projection).
#[tokio::test]
async fn concurrent_twins_leave_exactly_one_event() {
    let fixture = Fixture::new();
    let barrier_ledger = Arc::new(BarrierLedger {
        inner: fixture.ledger.clone(),
        barrier: Arc::new(tokio::sync::Barrier::new(2)),
        positions: Mutex::new(0),
    });
    let make = || {
        EvidenceIngestion::new(
            fixture.content.clone(),
            fixture.evidence.clone(),
            barrier_ledger.clone(),
            fixture.auth.clone(),
        )
    };
    let (left, right) = (make(), make());
    let request = fixture.request("1.0.0");
    let (left_outcome, right_outcome) =
        tokio::join!(left.ingest(request.clone()), right.ingest(request),);
    assert_eq!(
        accepted_events(&fixture.ledger).len(),
        1,
        "concurrent twins write one event"
    );
    assert_eq!(fixture.evidence.0.lock().unwrap().len(), 1);
    // One twin reports the acceptance. The other either reconciles to
    // the same event or fails explicitly against the immutable record
    // (each build stamps its own recorded_at) -- never a second event.
    let outcomes = [left_outcome, right_outcome];
    assert!(
        outcomes
            .iter()
            .any(|outcome| matches!(outcome, Ok(outcome) if outcome.is_accepted())),
        "one twin completes the acceptance: {outcomes:?}"
    );
}

/// Q3: a rejection whose event cannot be written is an explicit
/// error, not an `Ok(Rejected)` that pretends the refusal is recorded.
#[tokio::test]
async fn a_rejection_whose_event_fails_is_an_explicit_error() {
    let fixture = Fixture::new();
    let flaky = Arc::new(FlakyLedger::new(fixture.ledger.clone()));
    flaky.arm(LedgerFault::FailBeforeWrite);
    let service = flaky_service(&fixture, flaky);

    let mut request = fixture.request("1.0.0");
    request.envelope.signature = "00".repeat(32);
    let result = service.ingest(request).await;
    assert!(
        matches!(result, Err(IngestionError::Ledger(_))),
        "the swallowed rejection event must surface, got {result:?}"
    );
    assert!(fixture.evidence.0.lock().unwrap().is_empty());
}

#[derive(Default)]
struct RecordingWriter {
    applied: Mutex<Vec<GraphChangeSet>>,
}

#[async_trait]
impl GraphWriter for RecordingWriter {
    async fn apply(&self, changes: GraphChangeSet) -> Result<(), GraphError> {
        self.applied.lock().unwrap().push(changes);
        Ok(())
    }

    async fn clear(&self) -> Result<(), GraphError> {
        self.applied.lock().unwrap().clear();
        Ok(())
    }
}

#[derive(Default)]
struct MemoryCheckpoints {
    points: Mutex<BTreeMap<(String, String), u64>>,
}

#[async_trait]
impl ProjectionCheckpoints for MemoryCheckpoints {
    async fn checkpoint(&self, consumer: &str, stream_id: &str) -> Result<Option<u64>, GraphError> {
        Ok(self
            .points
            .lock()
            .unwrap()
            .get(&(consumer.to_string(), stream_id.to_string()))
            .copied())
    }

    async fn set_checkpoint(
        &self,
        consumer: &str,
        stream_id: &str,
        position: u64,
    ) -> Result<(), GraphError> {
        self.points
            .lock()
            .unwrap()
            .insert((consumer.to_string(), stream_id.to_string()), position);
        Ok(())
    }
}

async fn seed_accepted(
    ledger: &RamLedger,
    position: u64,
    record_id: &str,
    digest: &str,
    claim: RelationClaim,
) {
    let moment = chrono::DateTime::from_timestamp(1_700_000_000, 0).unwrap();
    let event = EventEnvelope::builder(
        EventId::new(format!("evt-seed-{position}")),
        subject_hrn(),
        EventType::EvidenceAccepted,
    )
    .stream("tenant-acme", position)
    .occurred_at(moment)
    .recorded_at(moment)
    .producer(Producer::new("connector", "contract-producer"))
    .typed_payload(hodei_evidence::EvidencePayload {
        subjects: vec![],
        evidence_id: EvidenceId::new(digest.to_string()),
        tenant_hrn: subject_hrn(),
        content_digest: digest.to_string(),
        record_id: Some(EvidenceId::new(record_id.to_string())),
        supersedes: None,
        relation_claim: Some(claim),
    })
    .unwrap()
    .build();
    let expected = if position == 0 {
        ExpectedVersion::Absent
    } else {
        ExpectedVersion::At(position - 1)
    };
    ledger.append(expected, event).await.unwrap();
}

fn seed_record(id: &str) -> EvidenceRecord {
    EvidenceRecord::builder(EvidenceId::new(id.to_string()), subject_hrn()).build()
}

/// Q1: an accepted event whose record has not landed yet must not
/// project phantom support, and the checkpoint stays before it. When
/// the record lands, the projection applies each event once, in order.
#[tokio::test]
async fn projection_halts_before_an_event_whose_record_has_not_landed() {
    let fixture = Fixture::new();
    seed_accepted(
        &fixture.ledger,
        0,
        "evd-missing-record",
        "sha256:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
        claim_to("one"),
    )
    .await;
    seed_accepted(
        &fixture.ledger,
        1,
        "evd-present-record",
        "sha256:bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb",
        claim_to("two"),
    )
    .await;
    // Only the second event's record exists.
    fixture
        .evidence
        .0
        .lock()
        .unwrap()
        .push(seed_record("evd-present-record"));

    let writer = Arc::new(RecordingWriter::default());
    let checkpoints = Arc::new(MemoryCheckpoints::default());
    let projector = EvidenceGraphProjector::new();

    let report = project_stream(
        fixture.ledger.as_ref(),
        &projector,
        writer.as_ref(),
        checkpoints.as_ref(),
        fixture.evidence.as_ref(),
        "consumer",
        "tenant-acme",
    )
    .await
    .unwrap();
    assert_eq!(
        report.events_applied, 0,
        "no phantom support while the record is missing"
    );
    assert_eq!(
        report.checkpoint, 0,
        "the checkpoint stops before the event"
    );
    assert!(
        writer.applied.lock().unwrap().is_empty(),
        "the writer saw nothing"
    );

    // The record lands; the projection resumes and applies in order.
    fixture
        .evidence
        .0
        .lock()
        .unwrap()
        .push(seed_record("evd-missing-record"));
    let report = project_stream(
        fixture.ledger.as_ref(),
        &projector,
        writer.as_ref(),
        checkpoints.as_ref(),
        fixture.evidence.as_ref(),
        "consumer",
        "tenant-acme",
    )
    .await
    .unwrap();
    assert_eq!(report.events_applied, 2);
    assert_eq!(report.checkpoint, 2);
    assert_eq!(
        writer.applied.lock().unwrap().len(),
        2,
        "each event projects exactly once"
    );

    let report = project_stream(
        fixture.ledger.as_ref(),
        &projector,
        writer.as_ref(),
        checkpoints.as_ref(),
        fixture.evidence.as_ref(),
        "consumer",
        "tenant-acme",
    )
    .await
    .unwrap();
    assert_eq!(report.events_applied, 0, "a rerun applies nothing again");
    assert_eq!(writer.applied.lock().unwrap().len(), 2);
}
