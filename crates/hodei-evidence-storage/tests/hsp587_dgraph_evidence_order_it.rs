//! HSP-587: acceptance order over a real Dgraph.
//!
//! The event precedes the evidence record, and success is only
//! reported once the event is confirmed in the ledger. A delivery
//! whose event write fails once, or whose response is lost after the
//! commit, reconciles by its stable idempotency key on retry -- after
//! a restart included -- leaving one record and one event. When the
//! ledger cannot confirm presence at all, the outcome is the explicit
//! `IngestionError::Pending`, never a success.
//!
//! Environment-gated like the other Dgraph suites: without
//! `HODEI_GRAPH_IT_ENDPOINT` the suite skips itself; with
//! `HODEI_REQUIRE_IT=1` a missing endpoint is a failure, never a skip.

use std::sync::Arc;
use std::sync::Mutex as StdMutex;
use std::time::{SystemTime, UNIX_EPOCH};

use async_trait::async_trait;
use hodei_evidence::application::ingestion::evidence_identity;
use hodei_evidence::{
    ContentDigest, ContentStore, EventId, EventLedger, EventType, EvidenceId, EvidenceIngestion,
    EvidenceStore, EvidenceType, EvidenceVerification, ExpectedVersion, IdempotencyKey,
    IngestionEnvelope, IngestionError, IngestionOutcome, IngestionRequest, LedgerCursor,
    LedgerError, Normalization, Producer, SourceRef, StoreError,
};
use hodei_evidence_storage::{
    DgraphEventLedger, DgraphEvidenceStore, HmacEnvelopeAuthenticator, ProducerCredentials,
};
use hodei_graph_client::{GraphClient, GraphClientConfig};
use hodei_hub::blob::{BlobError, BlobStore, FileBlobStore};
use kernel::Hrn;

fn config_from_env() -> Option<GraphClientConfig> {
    let endpoint = std::env::var("HODEI_GRAPH_IT_ENDPOINT").ok()?;
    let ca = std::env::var("HODEI_GRAPH_IT_CA").unwrap_or_default();
    let server_name = std::env::var("HODEI_GRAPH_IT_SERVER_NAME").unwrap_or_default();
    let user = std::env::var("HODEI_GRAPH_IT_USER").unwrap_or_default();
    let password = std::env::var("HODEI_GRAPH_IT_PASSWORD").unwrap_or_default();
    let mut text = format!(
        "endpoint = \"{endpoint}\"\n\n[tls]\nenabled = {enabled}\nca_cert_path = \"{ca}\"\n",
        enabled = !ca.is_empty()
    );
    if !server_name.is_empty() {
        text.push_str(&format!("server_name = \"{server_name}\"\n"));
    }
    if !user.is_empty() {
        text.push_str(&format!(
            "\n[credentials]\nuserid = \"{user}\"\npassword = \"{password}\"\n"
        ));
    }
    Some(GraphClientConfig::from_toml_str(&text).expect("the IT configuration validates"))
}

async fn connect() -> Option<Arc<GraphClient>> {
    let Some(config) = config_from_env() else {
        if std::env::var("HODEI_REQUIRE_IT").as_deref() == Ok("1") {
            panic!(
                "HODEI_REQUIRE_IT=1 but HODEI_GRAPH_IT_ENDPOINT is not set: a skipped IT is a false green"
            );
        }
        eprintln!("SKIP: HODEI_GRAPH_IT_ENDPOINT is not set");
        return None;
    };
    let mut client = GraphClient::connect(config).await.expect("Dgraph connects");
    client.login().await.expect("Dgraph ACL login succeeds");
    Some(Arc::new(client))
}

struct LocalCasContentStore(Arc<FileBlobStore>);

#[async_trait]
impl ContentStore for LocalCasContentStore {
    async fn put(&self, content: Vec<u8>) -> Result<ContentDigest, StoreError> {
        self.0
            .put(&content)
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

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Fault {
    /// The append fails before anything reaches Dgraph.
    FailBeforeWrite,
    /// The append commits in Dgraph and only the response is lost.
    CommitThenLoseAck,
    /// The append commits, the response is lost, and the confirming
    /// lookup is hidden once: presence cannot be confirmed.
    CommitLoseAckAndHideFind,
}

/// A ledger over the real Dgraph ledger that injects one fault, once.
struct FlakyLedger {
    inner: Arc<DgraphEventLedger>,
    fault: StdMutex<Option<Fault>>,
    /// Set by the append that loses its response while hiding the
    /// confirming lookup: the next lookup fails once, then clears.
    hide_confirming_find: StdMutex<bool>,
}

impl FlakyLedger {
    fn new(inner: Arc<DgraphEventLedger>) -> Self {
        Self {
            inner,
            fault: StdMutex::new(None),
            hide_confirming_find: StdMutex::new(false),
        }
    }

    fn arm(&self, fault: Fault) {
        *self.fault.lock().unwrap() = Some(fault);
    }
}

#[async_trait]
impl EventLedger for FlakyLedger {
    async fn append(
        &self,
        expected: ExpectedVersion,
        event: hodei_evidence::EventEnvelope,
    ) -> Result<EventId, LedgerError> {
        let fault = { self.fault.lock().unwrap().take() };
        match fault {
            Some(Fault::FailBeforeWrite) => Err(LedgerError::Unavailable(
                "injected failure before write".into(),
            )),
            Some(Fault::CommitThenLoseAck) => {
                self.inner.append(expected, event).await?;
                Err(LedgerError::Unavailable("injected lost response".into()))
            }
            Some(Fault::CommitLoseAckAndHideFind) => {
                self.inner.append(expected, event).await?;
                *self.hide_confirming_find.lock().unwrap() = true;
                Err(LedgerError::Unavailable("injected lost response".into()))
            }
            None => self.inner.append(expected, event).await,
        }
    }

    async fn read(
        &self,
        cursor: LedgerCursor,
        limit: usize,
    ) -> Result<hodei_evidence::EventPage, LedgerError> {
        self.inner.read(cursor, limit).await
    }

    async fn position(&self, stream_id: &str) -> Result<Option<u64>, LedgerError> {
        self.inner.position(stream_id).await
    }

    async fn find_by_idempotency_key(
        &self,
        stream_id: &str,
        key: &IdempotencyKey,
        event_type: &EventType,
    ) -> Result<Option<hodei_evidence::EventEnvelope>, LedgerError> {
        // The lookup before the write delegates (the flag is not set
        // yet); the confirming lookup after the lost response is the
        // one hidden, leaving presence unconfirmable exactly once.
        let hide = {
            let mut armed = self.hide_confirming_find.lock().unwrap();
            let hide = *armed;
            *armed = false;
            hide
        };
        if hide {
            return Err(LedgerError::Unavailable("injected hidden lookup".into()));
        }
        self.inner
            .find_by_idempotency_key(stream_id, key, event_type)
            .await
    }
}

fn nonce() -> String {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("system clock")
        .as_nanos()
        .to_string()
}

struct Rig {
    account: String,
    subject: Hrn,
    evidence: Arc<DgraphEvidenceStore>,
    ledger: Arc<DgraphEventLedger>,
    flaky: Arc<FlakyLedger>,
    service: EvidenceIngestion,
    auth: Arc<HmacEnvelopeAuthenticator>,
    cas: Arc<LocalCasContentStore>,
}

impl Rig {
    async fn new(client: Arc<GraphClient>) -> Self {
        // One tenant namespace per test, so the walks never contend
        // over one stream on a shared alpha.
        let stamp = nonce();
        let account = format!("h587{}", &stamp[stamp.len() - 8..]);
        let subject = Hrn::from_string(&format!(
            "hrn:hodei:artifacts:eu-west-1:{account}:Artifact/hsp587"
        ))
        .expect("valid HRN");
        let evidence = Arc::new(
            DgraphEvidenceStore::open(client.clone())
                .await
                .expect("the evidence schema is ready"),
        );
        let ledger = Arc::new(
            DgraphEventLedger::open(client, &account)
                .await
                .expect("the ledger is ready"),
        );
        let flaky = Arc::new(FlakyLedger::new(ledger.clone()));
        let dir = tempfile::tempdir().expect("local CAS directory");
        let cas = Arc::new(LocalCasContentStore(Arc::new(
            FileBlobStore::new(dir.path()).expect("local CAS opens"),
        )));
        let auth = Arc::new(HmacEnvelopeAuthenticator::new());
        auth.register(
            "pipelinek",
            ProducerCredentials {
                secret: b"hsp587-it-secret".to_vec(),
                accounts: vec![account.clone()],
            },
        );
        let service =
            EvidenceIngestion::new(cas.clone(), evidence.clone(), flaky.clone(), auth.clone());
        // The tempdir is leaked on purpose: FileBlobStore holds only
        // the path, and the directory must outlive the walk.
        std::mem::forget(dir);
        Self {
            account,
            subject,
            evidence,
            ledger,
            flaky,
            service,
            auth,
            cas,
        }
    }

    fn stream(&self) -> String {
        format!("tenant-{}", self.account)
    }

    fn request(&self, external_id: &str, bytes: &[u8]) -> IngestionRequest {
        let mut envelope = IngestionEnvelope {
            producer: Producer::new("connector", "pipelinek").with_version("1.2.3"),
            tenant_hrn: self.subject.clone(),
            subject_refs: vec![self.subject.clone()],
            evidence_type: EvidenceType::Sbom,
            schema_uri: None,
            schema_version: None,
            source: SourceRef::by_external_id(external_id.to_string()),
            content_digest: ContentDigest::of_bytes(bytes),
            relation_claim: None,
            observed_at: chrono::Utc::now(),
            valid_from: None,
            valid_to: None,
            verification: EvidenceVerification::verified("sha256"),
            normalization: Normalization::new("pipelinek", "1.0.0"),
            correlation_id: Some("hsp587-it".to_owned()),
            signature: String::new(),
        };
        envelope.signature = self.auth.sign(&envelope).expect("producer is registered");
        IngestionRequest {
            envelope,
            content: bytes.to_vec(),
        }
    }

    async fn accepted_events(&self) -> Vec<hodei_evidence::EventEnvelope> {
        let page = self
            .ledger
            .read(LedgerCursor::start_of(self.stream()), 100)
            .await
            .expect("the stream reads");
        page.events
            .into_iter()
            .filter(|event| event.event_type() == &EventType::EvidenceAccepted)
            .collect()
    }

    fn key_of(&self, request: &IngestionRequest) -> IdempotencyKey {
        IdempotencyKey::derive(
            &request.envelope.producer,
            &request.envelope.source,
            &request.envelope.content_digest,
            request.envelope.normalization.major_version(),
        )
    }
}

static SERIAL: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// Happy path over real Dgraph: the order acceptance -> event is
/// observable, the stable-key lookup finds the event on the server,
/// and a repetition writes nothing.
#[tokio::test]
async fn the_acceptance_event_precedes_the_record_on_dgraph() {
    let _serial = SERIAL.lock().await;
    let Some(client) = connect().await else {
        return;
    };
    let rig = Rig::new(client).await;
    let external_id = format!("hsp587-happy-{}", nonce());
    let request = rig.request(&external_id, b"happy path bytes");

    let outcome = rig.service.ingest(request.clone()).await.unwrap();
    assert!(
        matches!(outcome, IngestionOutcome::Accepted { .. }),
        "{outcome:?}"
    );

    let events = rig.accepted_events().await;
    assert_eq!(events.len(), 1, "one accepted event: {events:?}");
    assert_eq!(events[0].stream_position(), 0);

    // The Dgraph override answers the stable-key lookup itself.
    let found = rig
        .ledger
        .find_by_idempotency_key(
            &rig.stream(),
            &rig.key_of(&request),
            &EventType::EvidenceAccepted,
        )
        .await
        .expect("the lookup answers");
    assert_eq!(
        found.map(|event| event.id().clone()),
        Some(events[0].id().clone())
    );

    let evidence_id = EvidenceId::new(evidence_identity(&request.envelope));
    assert!(
        rig.evidence.get(&evidence_id).await.unwrap().is_some(),
        "the record is stored after its event"
    );

    let repeated = rig.service.ingest(request).await.unwrap();
    assert!(
        matches!(repeated, IngestionOutcome::AlreadyAccepted { .. }),
        "{repeated:?}"
    );
    assert_eq!(
        rig.accepted_events().await.len(),
        1,
        "a repetition writes nothing"
    );
}

/// AC1 over real Dgraph: the append fails once before writing. The
/// client gets an explicit error and no orphan record; after a
/// restart (new adapters over the same alpha) the retry leaves
/// exactly one record and one event.
#[tokio::test]
async fn a_failed_append_on_dgraph_heals_on_retry_after_a_restart() {
    let _serial = SERIAL.lock().await;
    let Some(client) = connect().await else {
        return;
    };
    let rig = Rig::new(client.clone()).await;
    let external_id = format!("hsp587-fail-{}", nonce());
    let request = rig.request(&external_id, b"failed append bytes");
    let evidence_id = EvidenceId::new(evidence_identity(&request.envelope));

    rig.flaky.arm(Fault::FailBeforeWrite);
    let first = rig.service.ingest(request.clone()).await;
    assert!(
        matches!(first, Err(IngestionError::Ledger(_))),
        "a confirmed absence of the write is an explicit error, got {first:?}"
    );
    assert!(
        rig.evidence.get(&evidence_id).await.unwrap().is_none(),
        "no record without its event"
    );
    assert!(
        rig.accepted_events().await.is_empty(),
        "nothing was recorded"
    );

    // Restart: fresh adapters over the same client, fault consumed.
    let evidence = Arc::new(DgraphEvidenceStore::open(client.clone()).await.unwrap());
    let ledger = Arc::new(DgraphEventLedger::open(client, &rig.account).await.unwrap());
    let restarted = EvidenceIngestion::new(
        rig.cas.clone(),
        evidence.clone(),
        Arc::new(FlakyLedger::new(ledger.clone())),
        rig.auth.clone(),
    );
    let outcome = restarted.ingest(request.clone()).await.unwrap();
    assert!(outcome.is_accepted(), "{outcome:?}");

    let page = ledger
        .read(LedgerCursor::start_of(rig.stream()), 100)
        .await
        .unwrap();
    assert_eq!(page.events.len(), 1, "exactly one event after the restart");
    assert!(
        evidence.get(&evidence_id).await.unwrap().is_some(),
        "exactly the one record"
    );

    let repeated = restarted.ingest(request).await.unwrap();
    assert!(matches!(repeated, IngestionOutcome::AlreadyAccepted { .. }));
    let page = ledger
        .read(LedgerCursor::start_of(rig.stream()), 100)
        .await
        .unwrap();
    assert_eq!(page.events.len(), 1, "the retry never duplicates");
}

/// AC2 over real Dgraph: the event commits and only the response is
/// lost. The delivery is confirmed by its key, a new revision keeps
/// its antecedent, and neither is ever duplicated.
#[tokio::test]
async fn a_lost_response_on_dgraph_is_confirmed_and_a_revision_keeps_its_antecedent() {
    let _serial = SERIAL.lock().await;
    let Some(client) = connect().await else {
        return;
    };
    let rig = Rig::new(client).await;
    let external_id = format!("hsp587-lost-{}", nonce());

    rig.flaky.arm(Fault::CommitThenLoseAck);
    let v1_request = rig.request(&external_id, b"first bytes");
    let v1 = rig
        .service
        .ingest(v1_request)
        .await
        .expect("a committed event with a lost response is confirmed");
    let v1_id = v1.evidence_id().unwrap().clone();
    assert_eq!(rig.accepted_events().await.len(), 1);

    rig.flaky.arm(Fault::CommitThenLoseAck);
    let v2_request = rig.request(&external_id, b"corrected bytes");
    let v2 = rig
        .service
        .ingest(v2_request.clone())
        .await
        .expect("the revision is confirmed despite the lost response");
    match &v2 {
        IngestionOutcome::Revised { supersedes, .. } => {
            assert_eq!(supersedes, &v1_id, "the revision names its antecedent");
        }
        other => panic!("expected a revision, got {other:?}"),
    }

    let retried = rig.service.ingest(v2_request).await.unwrap();
    assert!(matches!(retried, IngestionOutcome::AlreadyAccepted { .. }));

    assert!(
        rig.evidence.get(&v1_id).await.unwrap().is_some(),
        "the antecedent record is preserved"
    );
    let events = rig.accepted_events().await;
    assert_eq!(events.len(), 2, "one event per revision: {events:?}");
    assert_eq!(
        events[1].payload()["supersedes"],
        serde_json::to_value(v1_id.as_str()).unwrap()
    );
}

/// AC3 failure path over real Dgraph: when presence cannot be
/// confirmed, the outcome is the explicit Pending -- the client never
/// sees success. The event is in fact recorded; the retry reconciles
/// it and stores the record, still with exactly one event.
#[tokio::test]
async fn an_unconfirmable_acceptance_on_dgraph_is_pending_never_success() {
    let _serial = SERIAL.lock().await;
    let Some(client) = connect().await else {
        return;
    };
    let rig = Rig::new(client).await;
    let external_id = format!("hsp587-pending-{}", nonce());
    let request = rig.request(&external_id, b"pending bytes");
    let evidence_id = EvidenceId::new(evidence_identity(&request.envelope));

    rig.flaky.arm(Fault::CommitLoseAckAndHideFind);
    let first = rig.service.ingest(request.clone()).await;
    assert!(
        matches!(first, Err(IngestionError::Pending(_))),
        "unconfirmed presence is pending, got {first:?}"
    );
    assert_eq!(
        rig.accepted_events().await.len(),
        1,
        "the event was in fact recorded on Dgraph"
    );
    assert!(
        rig.evidence.get(&evidence_id).await.unwrap().is_none(),
        "the record is not confirmed yet either"
    );

    let retried = rig.service.ingest(request.clone()).await.unwrap();
    assert!(retried.is_accepted(), "{retried:?}");
    assert!(
        rig.evidence.get(&evidence_id).await.unwrap().is_some(),
        "the retry stores the record behind the recorded event"
    );
    assert_eq!(
        rig.accepted_events().await.len(),
        1,
        "reconciliation never duplicates the event"
    );
}

/// Q4 over real Dgraph: the stable-key lookup pages the whole stream
/// instead of trusting one unbounded answer. A delivery recorded
/// beyond the first page (1000 positions) is found by the paged scan,
/// and its retry appends nothing.
#[tokio::test]
async fn a_key_beyond_the_first_page_is_found_without_duplicate() {
    let _serial = SERIAL.lock().await;
    let Some(client) = connect().await else {
        return;
    };
    let rig = Rig::new(client).await;

    // One full page of filler events plus a few more, so the stream
    // spans more than one lookup page.
    let fillers = 1_005u64;
    for position in 0..fillers {
        let digest = ContentDigest::of_bytes(format!("filler-{position}").as_bytes()).to_string();
        let event = hodei_evidence::EventEnvelope::builder(
            EventId::new(format!("evt-filler-{position}")),
            rig.subject.clone(),
            EventType::EvidenceAccepted,
        )
        .stream(rig.stream(), position)
        .occurred_at(chrono::Utc::now())
        .recorded_at(chrono::Utc::now())
        .producer(Producer::new("connector", "pipelinek"))
        .typed_payload(hodei_evidence::EvidencePayload {
            evidence_id: EvidenceId::new(digest.clone()),
            tenant_hrn: rig.subject.clone(),
            content_digest: digest,
            record_id: None,
            supersedes: None,
            relation_claim: None,
        })
        .expect("the filler payload serializes")
        .build();
        let expected = if position == 0 {
            ExpectedVersion::Absent
        } else {
            ExpectedVersion::At(position - 1)
        };
        rig.ledger.append(expected, event).await.unwrap();
    }
    assert_eq!(
        rig.ledger.position(&rig.stream()).await.unwrap(),
        Some(fillers - 1)
    );

    let external_id = format!("hsp587-tail-{}", nonce());
    let request = rig.request(&external_id, b"tail bytes beyond one page");
    let first = rig.service.ingest(request.clone()).await.unwrap();
    let first_event_id = match &first {
        IngestionOutcome::Accepted { event_id, .. } => event_id.clone(),
        other => panic!("expected the first acceptance, got {other:?}"),
    };
    assert_eq!(
        rig.ledger.position(&rig.stream()).await.unwrap(),
        Some(fillers),
        "the acceptance lands after the fillers"
    );

    // The paged lookup finds the delivery on the second page.
    let found = rig
        .ledger
        .find_by_idempotency_key(
            &rig.stream(),
            &rig.key_of(&request),
            &EventType::EvidenceAccepted,
        )
        .await
        .expect("the paged lookup answers")
        .expect("the key beyond the first page is found");
    assert_eq!(found.id(), &first_event_id);

    let retried = rig.service.ingest(request).await.unwrap();
    assert!(
        matches!(retried, IngestionOutcome::AlreadyAccepted { .. }),
        "{retried:?}"
    );
    assert_eq!(
        rig.ledger.position(&rig.stream()).await.unwrap(),
        Some(fillers),
        "the retry appends nothing beyond the tail"
    );
}
