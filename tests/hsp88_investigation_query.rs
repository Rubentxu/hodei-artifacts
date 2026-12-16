//! HSP-88: the read-only investigation query.
//!
//! The investigation is a READ: the body names the subject and, if
//! wanted, the question, and the response is the investigator's report.
//! Here what the contract promises is checked:
//!
//! - the authorized query returns a report with its citations and its
//!   coverage;
//! - it works without a model: the findings are those of the tools and the
//!   question is declared unanswered;
//! - what is not authorized does not get to read anything, and what does not fit in
//!   the budget is DECLARED omitted;
//! - the surface writes nothing: it does not promote, does not change a policy,
//!   does not approve an exception and does not write a decision.

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use async_trait::async_trait;
use axum::body::Body;
use axum::http::{Request, StatusCode};
use cedar_policy::Entities;
use hodei_artifacts_api::authorization::{AuthorizerPort, SharedAuthorizer};
use hodei_artifacts_api::investigation::CasContentStore;
use hodei_artifacts_api::investigation_dgraph::DgraphInvestigation;
use hodei_artifacts_api::{AppConfig, BootstrapConfig, bootstrap, router::build_router};
use hodei_authz::cedar::CedarAuthorizer;
use hodei_authz::hrn_mapper::HrnCedarMapper;
use hodei_authz::{
    AccountId, AuthenticationError, Credentials, PrincipalAuthenticator, PrincipalClaims,
    PrincipalId,
};
use hodei_evidence::ContentRef;
use hodei_evidence::domain::evidence::{
    EvidenceId, EvidenceRecord, EvidenceType, EvidenceVerification, Normalization, Producer,
    SourceRef,
};
use hodei_evidence::domain::graph::{GraphNode, GraphRelation, NodeKind, RelationType};
use hodei_evidence::ports::EvidenceStore;
use hodei_hub::blob::{BlobStore, FileBlobStore};
use hodei_investigator::claim::{AIClaim, ClaimKind, InvestigationTrace};
use hodei_investigator::report::InvestigationReport;
use hodei_investigator::scope::Coverage;
use hodei_investigator::{Investigation, ReadSet};
use kernel::Hrn;
use tower::ServiceExt;

#[path = "support/graph_profile.rs"]
mod graph_profile;
use graph_profile::Workdir;

/// The test's account.
const ACCOUNT: &str = "acme";

mod retained_graph_http {
    use super::*;
    use hodei_artifacts_api::AppState;
    use hodei_artifacts_api::composition_root::CompositionRoot;
    use hodei_evidence::domain::graph::GraphChangeSet;
    use hodei_evidence::ports::graph::GraphWriter;
    use hodei_graph_client::{GraphClient, GraphClientConfig};
    use hodei_iam::infrastructure::DgraphSchemaStore;
    use hodei_iam::infrastructure::dgraph::DgraphIamAdapter;
    use std::path::PathBuf;

    struct RetainedWorld {
        client: Arc<GraphClient>,
        evidence: Arc<hodei_evidence_storage::DgraphEvidenceStore>,
        graph: Arc<hodei_evidence_storage::DgraphGraphStore>,
        blobs: Arc<FileBlobStore>,
        tenant: Hrn,
        subject: Hrn,
        visible: Hrn,
        identity: String,
        directory: PathBuf,
    }

    impl RetainedWorld {
        async fn connect() -> Self {
            let endpoint = std::env::var("HODEI_GRAPH_IT_ENDPOINT")
                .expect("an explicitly authorized existing graph endpoint is required");
            let password = std::env::var("HODEI_GRAPH_IT_PASSWORD")
                .expect("the existing graph login must be supplied privately");
            let user = std::env::var("HODEI_GRAPH_IT_USER")
                .expect("the existing graph login user must be supplied");
            let config = GraphClientConfig::from_toml_str(&format!(
                "endpoint = {}\nnamespace = 0\n[tls]\nenabled = false\n[credentials]\nuserid = {}\npassword = {}\n",
                serde_json::to_string(&endpoint).unwrap(),
                serde_json::to_string(&user).unwrap(),
                serde_json::to_string(&password).unwrap(),
            ))
            .expect("the private graph configuration validates");
            let mut client = GraphClient::connect(config)
                .await
                .expect("the graph connects");
            client
                .login()
                .await
                .expect("the existing ACL login succeeds");
            use hodei_graph_client::schema::{hodei_schema, read_stored_schema, verify_predicates};
            let schema = hodei_schema();
            assert_eq!(
                read_stored_schema(&client)
                    .await
                    .expect("schema metadata is readable"),
                Some((schema.version(), schema.hash())),
                "the retained lab must already have the current schema; never migrate it"
            );
            verify_predicates(&client, &schema)
                .await
                .expect("the live schema validates");
            let client = Arc::new(client);
            let identity = uuid::Uuid::new_v4().simple().to_string();
            let hrn = |path: &str| {
                Hrn::from_string(&format!(
                    "hrn:hodei:artifacts:eu-west-1:acme:artifact/{identity}/{path}"
                ))
                .expect("a canonical fixture identity")
            };
            let directory =
                PathBuf::from("target/uat").join(format!("investigation-http-{identity}"));
            use std::os::unix::fs::DirBuilderExt;
            std::fs::DirBuilder::new()
                .recursive(true)
                .mode(0o700)
                .create(&directory)
                .expect("the private retained directory is created");
            let blobs =
                Arc::new(FileBlobStore::new(directory.join("cas")).expect("the private CAS opens"));
            let evidence = Arc::new(
                hodei_evidence_storage::DgraphEvidenceStore::open(client.clone())
                    .await
                    .expect("the evidence store validates the current schema"),
            );
            Self {
                client: client.clone(),
                evidence,
                graph: Arc::new(hodei_evidence_storage::DgraphGraphStore::new(client)),
                blobs,
                tenant: hrn("tenant"),
                subject: hrn("subject"),
                visible: hrn("visible"),
                identity,
                directory,
            }
        }

        async fn app(&self) -> axum::Router {
            let policy = format!(
                r#"permit(principal == Iam::User::"hrn:hodei:iam::acme:User/alice",
                    action == Artifacts::Action::"Investigate", resource)
                    when {{ resource == Artifacts::Artifact::"{}" || resource == Artifacts::Artifact::"{}" }};"#,
                self.subject, self.visible,
            );
            let authorizer = Arc::new(SharedAuthorizer::new(Arc::new(
                CedarAuthorizer::from_policies_unchecked(
                    &policy,
                    Entities::empty(),
                    Arc::new(HrnCedarMapper),
                )
                .expect("the scoped Cedar policy parses"),
            )));
            let iam = Arc::new(
                DgraphIamAdapter::open(self.client.clone())
                    .await
                    .expect("the IAM store validates the current schema"),
            );
            let schemas = Arc::new(DgraphSchemaStore::new(self.client.clone(), &self.identity));
            let root = CompositionRoot::production(schemas, iam);
            let state = AppState::from_composition_root("retained-test".into(), root)
                .with_authorization(authorizer)
                .with_repository_auth(
                    Arc::new(TestAuthenticator),
                    Arc::new(hodei_artifacts_api::repository::InMemoryRepositoryReader::empty()),
                );
            let mut config = AppConfig::default();
            config.security.admin_api_enabled = false;
            config.security.investigation_api_enabled = true;
            config.investigation.graph_tenant_template = self.tenant.to_string();
            let frontier = Arc::new(
                hodei_evidence_storage::DgraphProjectionFrontier::open(
                    self.client.clone(),
                    &self.identity,
                )
                .await
                .expect("the frontier validates the current schema"),
            );
            let investigation = DgraphInvestigation::new(
                self.evidence.clone(),
                Arc::new(CasContentStore::new(self.blobs.clone())),
                self.graph.clone(),
                Arc::new(hodei_evidence_storage::DgraphDeltaLedger::new(frontier)),
                state.authorize_resource.clone(),
                config.investigation.clone(),
            );
            build_router(state.with_investigation(Arc::new(investigation)), &config)
        }

        async fn seed(
            &self,
            label: &str,
            destination: &Hrn,
            content: Option<&[u8]>,
            attach_to_subject: bool,
        ) -> (String, String) {
            let id = EvidenceId::new(format!("{}-{label}", self.identity));
            let bytes = content.unwrap_or(b"content intentionally absent from private CAS");
            let digest = hodei_evidence::ContentDigest::of_bytes(bytes);
            if content.is_some() {
                assert_eq!(
                    self.blobs
                        .put(bytes)
                        .await
                        .expect("fixture content is stored"),
                    digest
                );
            }
            let now = chrono::Utc::now();
            let record = EvidenceRecord::builder(id.clone(), self.tenant.clone())
                .evidence_type(EvidenceType::Sbom)
                .subjects(vec![if attach_to_subject {
                    self.subject.clone()
                } else {
                    destination.clone()
                }])
                .source(SourceRef::by_external_id(format!(
                    "{}-{label}",
                    self.identity
                )))
                .content(ContentRef::by_digest(digest.clone()))
                .observed_at(now)
                .recorded_at(now)
                .verification(EvidenceVerification::verified("dsse"))
                .normalization(Normalization::new("cyclonedx", "1.0.0"))
                .producer(Producer::new("connector", &self.identity).with_version("1.0.0"))
                .build();
            self.evidence
                .put(record)
                .await
                .expect("the unique fixture evidence is stored");
            let evidence_hrn =
                hodei_evidence::application::projector::evidence_hrn(&self.tenant, &id);
            let changes = GraphChangeSet::empty()
                .with_node(GraphNode::new(
                    self.subject.clone(),
                    self.tenant.clone(),
                    NodeKind::Artifact,
                    now,
                ))
                .with_node(GraphNode::new(
                    destination.clone(),
                    self.tenant.clone(),
                    NodeKind::Artifact,
                    now,
                ))
                .with_node(GraphNode::new(
                    evidence_hrn,
                    self.tenant.clone(),
                    NodeKind::Evidence,
                    now,
                ))
                .with_relation(GraphRelation::new(
                    RelationType::Contains,
                    self.subject.clone(),
                    destination.clone(),
                    self.tenant.clone(),
                    id.clone(),
                    now,
                ));
            self.graph
                .apply(changes)
                .await
                .expect("the unique fixture graph is stored");
            (id.to_string(), digest.to_string())
        }

        async fn report(&self, app: &axum::Router, limits: &str) -> serde_json::Value {
            let response = app
                .clone()
                .oneshot(request(
                    Some("alice"),
                    &body(&self.subject.to_string(), limits),
                ))
                .await
                .expect("the inprocess HTTP query completes");
            assert_eq!(response.status(), StatusCode::OK);
            the_json(response).await
        }

        async fn freshness(
            &self,
            app: &axum::Router,
            report: &serde_json::Value,
        ) -> serde_json::Value {
            let request = Request::builder().method("POST").uri("/api/v1/investigations/freshness")
                .header("content-type", "application/json").header("authorization", "Bearer alice")
                .body(Body::from(serde_json::json!({"subject": self.subject.to_string(), "read_set": report["read_set"]}).to_string()))
                .expect("the freshness request is valid");
            let response = app
                .clone()
                .oneshot(request)
                .await
                .expect("the freshness HTTP query completes");
            assert_eq!(response.status(), StatusCode::OK);
            the_json(response).await
        }
    }

    #[tokio::test]
    async fn retained_graph_http_preserves_denied_neighbors_and_truncation_uncertainty() {
        let world = RetainedWorld::connect().await;
        let visible_text = "the visible SBOM declares a public component";
        let (visible_id, visible_digest) = world
            .seed(
                "visible",
                &world.visible,
                Some(visible_text.as_bytes()),
                true,
            )
            .await;
        let app = world.app().await;
        let baseline = world.report(&app, "").await;
        assert_eq!(baseline["coverage"], "complete");
        assert!(baseline.to_string().contains(&visible_id));
        assert_eq!(world.freshness(&app, &baseline).await["status"], "current");

        let mut hidden_values = Vec::new();
        let mut first_coverage = None;
        for index in 0..2 {
            let hidden = Hrn::from_string(&format!(
                "hrn:hodei:artifacts:eu-west-1:acme:artifact/{}/denied-{index}",
                world.identity
            ))
            .unwrap();
            let hidden_text = format!("private neighbor content {} {index}", world.identity);
            let (id, digest) = world
                .seed(
                    &format!("hidden-{index}"),
                    &hidden,
                    Some(hidden_text.as_bytes()),
                    false,
                )
                .await;
            hidden_values.extend([hidden.to_string(), hidden_text, id, digest]);
            let report = world.report(&app, "").await;
            assert_eq!(report["coverage"]["partial"]["omitted"], 0);
            if let Some(coverage) = &first_coverage {
                assert_eq!(
                    &report["coverage"], coverage,
                    "foreign cardinality must not affect coverage counts"
                );
            } else {
                first_coverage = Some(report["coverage"].clone());
            }
            assert_eq!(
                report["findings"], baseline["findings"],
                "denied relations add no findings"
            );
            assert_eq!(
                report["read_set"]["stamps"], baseline["read_set"]["stamps"],
                "denied identifiers never enter the read set"
            );
            for limits in ["", r#", "max_relations":0, "max_evidence":0"#] {
                let report = world.report(&app, limits).await;
                for forbidden in &hidden_values {
                    assert!(
                        !report.to_string().contains(forbidden),
                        "the HTTP report must not disclose a denied fixture value"
                    );
                }
                if !limits.is_empty() {
                    assert_eq!(
                        report["coverage"]["partial"]["omitted"], 2,
                        "only the authorized evidence and relation count as truncated"
                    );
                    assert!(report["read_set"]["stamps"].as_array().unwrap().is_empty());
                    assert!(
                        !report.to_string().contains(&visible_id),
                        "truncated evidence identifiers must not leak"
                    );
                    assert!(
                        !report.to_string().contains(visible_text),
                        "truncated evidence content must not leak even without identifiers or citations"
                    );
                    assert!(
                        !report.to_string().contains(&visible_digest),
                        "truncated evidence digests must not leak"
                    );
                }
            }
        }
        world.seed("missing", &world.visible, None, true).await;
        let incomplete = world.report(&app, "").await;
        assert!(incomplete["coverage"]["partial"].is_object());
        let freshness = world.freshness(&app, &incomplete).await;
        assert_eq!(
            freshness["status"], "unknown",
            "inaccessible content must not yield Current"
        );
        for forbidden in &hidden_values {
            assert!(!freshness.to_string().contains(forbidden));
        }
        std::fs::write(world.directory.join("http-reports.json"), serde_json::to_vec_pretty(&serde_json::json!({"baseline": baseline, "incomplete": incomplete, "freshness": freshness})).unwrap())
            .expect("the non-secret HTTP evidence is retained");
    }
}

/// The subject of the investigation: an artifact's canonical HRN.
fn subject() -> Hrn {
    Hrn::with_region(
        "hodei".to_string(),
        "artifacts".to_string(),
        "eu-west-1".to_string(),
        ACCOUNT.to_string(),
        "artifact".to_string(),
        "libs/sha256-0123456789abcdef".to_string(),
    )
}

/// The graph's tenant: the one the deployment template states.
///
/// The default template is `hrn:hodei:artifacts:{region}:{account}:artifact/{account}`,
/// and the subject lives in `eu-west-1` and in the `acme` account.
fn tenant() -> Hrn {
    Hrn::with_region(
        "hodei".to_string(),
        "artifacts".to_string(),
        "eu-west-1".to_string(),
        ACCOUNT.to_string(),
        "artifact".to_string(),
        ACCOUNT.to_string(),
    )
}

/// The evidence content: third-party text, and therefore data.
const EVIDENCE_TEXT: &str = "the sbom of the artefact declares the component lib-vuln";

struct TestAuthenticator;

#[async_trait]
impl PrincipalAuthenticator for TestAuthenticator {
    async fn authenticate(
        &self,
        credentials: &Credentials,
    ) -> Result<PrincipalClaims, AuthenticationError> {
        let token = match credentials {
            Credentials::Bearer(token) => token.as_str(),
            _ => return Err(AuthenticationError::InvalidCredentials),
        };
        let (account, name) = match token {
            "alice" => ("acme", "alice"),
            "carol" => ("other", "carol"),
            _ => return Err(AuthenticationError::InvalidCredentials),
        };
        Ok(PrincipalClaims::new(
            PrincipalId::new(format!("hrn:hodei:iam::{account}:User/{name}")).unwrap(),
            AccountId::new(account).unwrap(),
        ))
    }
}

/// The authorizer that grants the investigation.
fn cedar() -> Arc<dyn AuthorizerPort> {
    let policy = r#"permit(
        principal == Iam::User::"hrn:hodei:iam::acme:User/alice",
        action == Artifacts::Action::"Investigate",
        resource
    );"#;
    Arc::new(SharedAuthorizer::new(Arc::new(
        CedarAuthorizer::from_policies_unchecked(
            policy,
            Entities::empty(),
            Arc::new(HrnCedarMapper),
        )
        .expect("authorizer"),
    )))
}

/// The authorizer that grants something else: the permission to investigate is not there.
fn cedar_without_investigation() -> Arc<dyn AuthorizerPort> {
    let policy = r#"permit(
        principal == Iam::User::"hrn:hodei:iam::acme:User/alice",
        action == Artifacts::Action::"ReadCapsule",
        resource
    );"#;
    Arc::new(SharedAuthorizer::new(Arc::new(
        CedarAuthorizer::from_policies_unchecked(
            policy,
            Entities::empty(),
            Arc::new(HrnCedarMapper),
        )
        .expect("authorizer"),
    )))
}

/// The investigation that counts how many times it is called.
///
/// It serves to test what the gate does BEFORE reading: a rejected
/// request does not get here, and that is seen in the counter.
struct CountingInvestigation {
    calls: Arc<AtomicUsize>,
    scopes: Arc<std::sync::Mutex<Vec<hodei_investigator::scope::RetrievalScope>>>,
}

impl CountingInvestigation {
    fn new() -> Self {
        Self {
            calls: Arc::new(AtomicUsize::new(0)),
            scopes: Arc::new(std::sync::Mutex::new(Vec::new())),
        }
    }

    fn calls(&self) -> usize {
        self.calls.load(Ordering::SeqCst)
    }

    fn the_scope(&self) -> hodei_investigator::scope::RetrievalScope {
        self.scopes
            .lock()
            .expect("el cerrojo del alcance")
            .first()
            .cloned()
            .expect("hubo una llamada")
    }
}

#[async_trait]
impl hodei_artifacts_api::investigation::InvestigationPort for CountingInvestigation {
    async fn investigate(
        &self,
        _investigation: &str,
        _context: &hodei_authz::VerifiedContext,
        scope: &hodei_investigator::scope::RetrievalScope,
        _question: &str,
        now: chrono::DateTime<chrono::Utc>,
    ) -> Result<Investigation, hodei_investigator::investigator::InvestigationError> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        self.scopes
            .lock()
            .expect("el cerrojo del alcance")
            .push(scope.clone());
        let trace = InvestigationTrace::new(
            "inv-1",
            "deterministic",
            "none",
            None,
            "none",
            Vec::new(),
            Coverage::Complete,
            ReadSet::empty(),
            Vec::new(),
            Vec::new(),
            now,
        );
        Ok(Investigation {
            claims: vec![AIClaim::new(
                "nothing was read",
                ClaimKind::Unknown,
                Vec::new(),
            )],
            trace,
            report: InvestigationReport {
                schema_version: "1".to_string(),
                subject: scope.subject.to_string(),
                findings: Vec::new(),
                coverage: Coverage::Complete,
                read_set: ReadSet::empty(),
            },
        })
    }

    async fn freshness_of(
        &self,
        _scope: &hodei_investigator::scope::RetrievalScope,
        _report: &ReadSet,
    ) -> Result<
        hodei_investigator::freshness::Freshness,
        hodei_investigator::investigator::InvestigationError,
    > {
        Ok(hodei_investigator::freshness::Freshness::Current)
    }
}

/// The application with the investigation surface mounted.
async fn app_with(
    authorizer: Arc<dyn AuthorizerPort>,
    investigation: Option<Arc<dyn hodei_artifacts_api::investigation::InvestigationPort>>,
    investigation_enabled: bool,
) -> (axum::Router, Workdir) {
    let tmp = Workdir::new();
    let mut config = AppConfig::default();
    config.security.admin_api_enabled = false;
    config.security.investigation_api_enabled = investigation_enabled;
    tmp.apply(&mut config);

    let state = bootstrap(
        &config,
        BootstrapConfig {
            register_iam_schema: false,
            schema_version: None,
            validate_schemas: false,
        },
    )
    .await
    .expect("bootstrap");
    let state = state.with_authorization(authorizer).with_repository_auth(
        Arc::new(TestAuthenticator),
        Arc::new(hodei_artifacts_api::repository::InMemoryRepositoryReader::empty()),
    );
    let state = match investigation {
        Some(investigation) => state.with_investigation(investigation),
        None => state,
    };
    (build_router(state, &config), tmp)
}

/// The stores of the investigation over the Dgraph namespace of the
/// deployment: the same adapters the graph profile wires, handed to the test
/// so it can seed the world before asking.
struct Stores {
    evidence: Arc<hodei_evidence_storage::DgraphEvidenceStore>,
    graph: Arc<hodei_evidence_storage::DgraphGraphStore>,
    ledger: Arc<dyn hodei_evidence::domain::delta::RelationDeltaLedger>,
    blobs: Arc<FileBlobStore>,
}

async fn stores_of(tmp: &Workdir) -> Stores {
    let client = tmp.tenant().client().await;
    let frontier = Arc::new(
        hodei_evidence_storage::DgraphProjectionFrontier::open(
            client.clone(),
            &tmp.tenant().namespace.to_string(),
        )
        .await
        .expect("the frontier opens"),
    );
    Stores {
        evidence: Arc::new(
            hodei_evidence_storage::DgraphEvidenceStore::open(client.clone())
                .await
                .expect("the evidence store opens"),
        ),
        graph: Arc::new(hodei_evidence_storage::DgraphGraphStore::new(client)),
        ledger: Arc::new(hodei_evidence_storage::DgraphDeltaLedger::new(frontier)),
        blobs: Arc::new(FileBlobStore::new(tmp.path().join("cas")).expect("the store of content")),
    }
}

/// The request body.
fn body(subject: &str, extra: &str) -> String {
    format!("{{\"subject\":\"{subject}\"{extra}}}")
}

/// The investigation request.
fn request(token: Option<&str>, payload: &str) -> Request<Body> {
    let mut builder = Request::builder()
        .method("POST")
        .uri("/api/v1/investigations")
        .header("content-type", "application/json");
    if let Some(token) = token {
        builder = builder.header("authorization", format!("Bearer {token}"));
    }
    builder
        .body(Body::from(payload.to_string()))
        .expect("a request")
}

/// Counts real CAS reads while delegating storage and integrity to the file adapter.
struct ObservedBlobStore {
    inner: Arc<FileBlobStore>,
    reads: AtomicUsize,
}

#[async_trait]
impl BlobStore for ObservedBlobStore {
    async fn put(
        &self,
        bytes: &[u8],
    ) -> Result<hodei_evidence::ContentDigest, hodei_hub::blob::BlobError> {
        self.inner.put(bytes).await
    }
    async fn get(
        &self,
        digest: &hodei_evidence::ContentDigest,
    ) -> Result<Vec<u8>, hodei_hub::blob::BlobError> {
        self.reads.fetch_add(1, Ordering::SeqCst);
        self.inner.get(digest).await
    }
    async fn exists(
        &self,
        digest: &hodei_evidence::ContentDigest,
    ) -> Result<bool, hodei_hub::blob::BlobError> {
        self.inner.exists(digest).await
    }
    async fn begin(
        &self,
    ) -> Result<Box<dyn hodei_hub::blob::BlobWriteSession>, hodei_hub::blob::BlobError> {
        self.inner.begin().await
    }
    async fn get_with(
        &self,
        digest: &hodei_evidence::ContentDigest,
        policy: hodei_hub::blob::ReadPolicy,
    ) -> Result<Vec<u8>, hodei_hub::blob::BlobError> {
        self.reads.fetch_add(1, Ordering::SeqCst);
        self.inner.get_with(digest, policy).await
    }
    async fn length(
        &self,
        digest: &hodei_evidence::ContentDigest,
    ) -> Result<u64, hodei_hub::blob::BlobError> {
        self.inner.length(digest).await
    }
    async fn read_range(
        &self,
        digest: &hodei_evidence::ContentDigest,
        offset: u64,
        length: u64,
    ) -> Result<Vec<u8>, hodei_hub::blob::BlobError> {
        self.reads.fetch_add(1, Ordering::SeqCst);
        self.inner.read_range(digest, offset, length).await
    }
    async fn verify(
        &self,
        digest: &hodei_evidence::ContentDigest,
    ) -> Result<(), hodei_hub::blob::BlobError> {
        self.inner.verify(digest).await
    }
}

fn citation_request(payload: serde_json::Value) -> Request<Body> {
    let mut request = request(Some("alice"), &payload.to_string());
    *request.uri_mut() = "/api/v1/investigations/citations".parse().unwrap();
    request
}

fn graph_support_nodes(
    tenant: &Hrn,
    ids: &[&str],
    now: chrono::DateTime<chrono::Utc>,
) -> hodei_evidence::domain::graph::GraphChangeSet {
    ids.iter().fold(
        hodei_evidence::domain::graph::GraphChangeSet::empty(),
        |changes, id| {
            changes.with_node(GraphNode::new(
                hodei_evidence::application::projector::evidence_hrn(tenant, &EvidenceId::new(*id)),
                tenant.clone(),
                NodeKind::Evidence,
                now,
            ))
        },
    )
}

#[tokio::test]
async fn citation_documents_preserve_membership_live_support_revisions_and_cas_privacy() {
    use hodei_evidence::domain::graph::GraphChangeSet;
    use hodei_evidence::ports::graph::GraphWriter;
    let directory = Workdir::new();
    let mut config = AppConfig::default();
    config.security.investigation_api_enabled = true;
    directory.apply(&mut config);
    let state = bootstrap(
        &config,
        BootstrapConfig {
            register_iam_schema: false,
            schema_version: None,
            validate_schemas: false,
        },
    )
    .await
    .unwrap();
    let policy = format!(
        r#"permit(principal == Iam::User::"hrn:hodei:iam::acme:User/alice", action == Artifacts::Action::"Investigate", resource == Artifacts::Artifact::"{}");"#,
        subject()
    );
    let authorizer = Arc::new(SharedAuthorizer::new(Arc::new(
        CedarAuthorizer::from_policies_unchecked(
            &policy,
            Entities::empty(),
            Arc::new(HrnCedarMapper),
        )
        .unwrap(),
    )));
    let state = state.with_authorization(authorizer).with_repository_auth(
        Arc::new(TestAuthenticator),
        Arc::new(hodei_artifacts_api::repository::InMemoryRepositoryReader::empty()),
    );
    let stores = stores_of(&directory).await;
    let blobs = Arc::new(ObservedBlobStore {
        inner: stores.blobs.clone(),
        reads: AtomicUsize::new(0),
    });
    let content = "Recorded sbom content; Bearer secret-value-that-must-not-leak";
    let digest = blobs.put(content.as_bytes()).await.unwrap();
    let other =
        Hrn::from_string("hrn:hodei:artifacts:eu-west-1:acme:artifact/denied-neighbor").unwrap();
    let foreign = Hrn::from_string("hrn:hodei:artifacts:eu-west-1:other:artifact/private").unwrap();
    for (id, owner, subjects) in [
        ("visible-document", tenant(), vec![subject()]),
        ("missing-content", tenant(), vec![subject()]),
        ("unrelated-document", tenant(), vec![other.clone()]),
        ("foreign-document", foreign.clone(), vec![foreign.clone()]),
        ("retired-document", tenant(), vec![subject()]),
        ("co-support-a", tenant(), vec![subject()]),
        ("co-support-b", tenant(), vec![subject()]),
        ("denied-support", tenant(), vec![subject()]),
    ] {
        stores
            .evidence
            .put(
                EvidenceRecord::builder(EvidenceId::new(id), owner)
                    .subjects(subjects)
                    .evidence_type(EvidenceType::Sbom)
                    .producer(Producer::new("connector", "accepted-scanner").with_version("2.0"))
                    .content(ContentRef::by_digest(if id == "missing-content" {
                        hodei_evidence::ContentDigest::of_bytes(b"not stored in CAS")
                    } else {
                        digest.clone()
                    }))
                    .build(),
            )
            .await
            .unwrap();
    }
    let now = chrono::Utc::now();
    stores
        .graph
        .apply(
            graph_support_nodes(
                &tenant(),
                &[
                    "visible-document",
                    "restricted-relationship",
                    "relation-without-document",
                    "retired-document",
                    "co-support-a",
                    "co-support-b",
                    "denied-support",
                ],
                now,
            )
            .with_node(GraphNode::new(subject(), tenant(), NodeKind::Artifact, now))
            .with_node(GraphNode::new(
                other.clone(),
                tenant(),
                NodeKind::Artifact,
                now,
            ))
            .with_relation(GraphRelation::new(
                RelationType::Contains,
                subject(),
                subject(),
                tenant(),
                EvidenceId::new("visible-document"),
                now,
            ))
            .with_relation(GraphRelation::new(
                RelationType::DependsOn,
                subject(),
                subject(),
                tenant(),
                EvidenceId::new("visible-document"),
                now,
            ))
            .with_relation(GraphRelation::new(
                RelationType::Contains,
                subject(),
                other.clone(),
                tenant(),
                EvidenceId::new("restricted-relationship"),
                now,
            ))
            .with_relation(GraphRelation::new(
                RelationType::DescribedBy,
                subject(),
                other.clone(),
                tenant(),
                EvidenceId::new("denied-support"),
                now,
            ))
            .with_relation(GraphRelation::new(
                RelationType::DependsOn,
                subject(),
                subject(),
                tenant(),
                EvidenceId::new("relation-without-document"),
                now,
            ))
            .with_relation(GraphRelation::new(
                RelationType::DescribedBy,
                subject(),
                subject(),
                tenant(),
                EvidenceId::new("relation-without-document"),
                now,
            ))
            .with_relation(GraphRelation::new(
                RelationType::DescribedBy,
                subject(),
                subject(),
                tenant(),
                EvidenceId::new("visible-document"),
                now,
            )),
        )
        .await
        .unwrap();
    // HSP-477: a second support on the Contains relation, then two more
    // on DependsOn in sequence. The scalar rel.evidence ends with the
    // last writer (retired-document, co-support-b); the supports lists
    // keep every live supporter.
    for (relation, evidence) in [
        (RelationType::Contains, "retired-document"),
        (RelationType::DependsOn, "co-support-a"),
        (RelationType::DependsOn, "co-support-b"),
    ] {
        stores
            .graph
            .apply(
                GraphChangeSet::empty().with_relation(GraphRelation::new(
                    relation,
                    subject(),
                    subject(),
                    tenant(),
                    EvidenceId::new(evidence),
                    chrono::Utc::now(),
                )),
            )
            .await
            .unwrap();
    }
    let state = state
        .clone()
        .with_investigation(Arc::new(DgraphInvestigation::new(
            stores.evidence.clone(),
            Arc::new(CasContentStore::new(blobs.clone())),
            stores.graph.clone(),
            stores.ledger.clone(),
            state.authorize_resource.clone(),
            config.investigation.clone(),
        )));
    let app = build_router(state.clone(), &config);
    let mut absence = None;
    for id in [
        "not-present",
        "foreign-document",
        "unrelated-document",
        "restricted-relationship",
    ] {
        let before = blobs.reads.load(Ordering::SeqCst);
        let response = app.clone().oneshot(citation_request(serde_json::json!({"subject":subject().to_string(),"evidence_id":id,"read_set":{"generations":[["graph",0]],"stamps":[{"kind":"evidence","resource":id,"verified_by":digest.to_string()}]}}))).await.unwrap();
        assert_eq!(response.status(), StatusCode::NOT_FOUND);
        let body = the_json(response).await;
        if let Some(previous) = &absence {
            assert_eq!(previous, &body);
        }
        absence = Some(body);
        assert_eq!(
            before,
            blobs.reads.load(Ordering::SeqCst),
            "foreign/missing/denied references must not read CAS"
        );
    }
    let response = app.clone().oneshot(citation_request(serde_json::json!({"subject":subject().to_string(),"evidence_id":"visible-document","observed_digest":digest.to_string()}))).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let view = the_json(response).await;
    assert_eq!(view["content_state"], "loaded");
    assert!(
        !view["text"]
            .as_str()
            .unwrap()
            .contains("secret-value-that-must-not-leak")
    );
    assert_eq!(view["support_state"], "live");
    assert!(
        view.get("relations").is_none(),
        "do not attribute relationships from scalar evidence ids"
    );
    assert_eq!(view["sources"]["feed_revision"], serde_json::Value::Null);
    assert_eq!(
        view["sources"]["collector_revision"],
        serde_json::Value::Null
    );
    assert_eq!(view["provenance"]["producer_version"], "2.0");
    let before = blobs.reads.load(Ordering::SeqCst);
    let response = app
        .clone()
        .oneshot(citation_request(
            serde_json::json!({"subject":subject().to_string(),"evidence_id":"missing-content"}),
        ))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let missing_content = the_json(response).await;
    assert_eq!(missing_content["content_state"], "missing");
    assert_eq!(missing_content["text"], serde_json::Value::Null);
    assert_eq!(
        missing_content["support_state"], "withdrawn_only",
        "a complete enumeration with no live support is historical only, never live"
    );
    assert_eq!(before, blobs.reads.load(Ordering::SeqCst));
    for extra in [
        serde_json::json!({"observed_digest":"sha256:changed"}),
        serde_json::json!({"observed_graph_cursor":999999}),
    ] {
        let mut payload =
            serde_json::json!({"subject":subject().to_string(),"evidence_id":"visible-document"});
        payload
            .as_object_mut()
            .unwrap()
            .extend(extra.as_object().unwrap().clone());
        let response = app
            .clone()
            .oneshot(citation_request(payload))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::CONFLICT);
        assert_eq!(before, blobs.reads.load(Ordering::SeqCst));
    }
    // HSP-477 live support: every live supporter counts, not only the
    // scalar's last writer; a support whose far endpoint this reader
    // may not read does not count and is not disclosed.
    for (id, expected) in [
        ("retired-document", "live"),
        ("co-support-a", "live"),
        ("denied-support", "withdrawn_only"),
    ] {
        let response = app
            .clone()
            .oneshot(citation_request(
                serde_json::json!({"subject":subject().to_string(),"evidence_id":id}),
            ))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK, "{id}");
        let support_view = the_json(response).await;
        assert_eq!(support_view["support_state"], expected, "{id}");
        assert!(support_view.get("relations").is_none(), "{id}");
    }
    let before = blobs.reads.load(Ordering::SeqCst);
    let response = app.clone().oneshot(citation_request(serde_json::json!({"subject":subject().to_string(),"evidence_id":"relation-without-document"}))).await.unwrap();
    assert_eq!(response.status(), StatusCode::NOT_FOUND);
    assert_eq!(
        the_json(response).await,
        absence.clone().unwrap(),
        "a relation-only citation reveals no support metadata"
    );
    let mut withdrawal = GraphChangeSet::empty();
    for relation in [RelationType::DependsOn, RelationType::DescribedBy] {
        withdrawal = withdrawal.with_withdrawal(
            hodei_evidence::domain::graph::GraphRelationWithdrawal::new(
                relation,
                subject(),
                subject(),
                tenant(),
                EvidenceId::new("relation-without-document"),
                chrono::Utc::now(),
            ),
        );
    }
    stores.graph.apply(withdrawal).await.unwrap();
    let response = app.clone().oneshot(citation_request(serde_json::json!({"subject":subject().to_string(),"evidence_id":"relation-without-document"}))).await.unwrap();
    assert_eq!(
        response.status(),
        StatusCode::NOT_FOUND,
        "withdrawn supports are not attributed through the stale scalar evidence field"
    );
    assert_eq!(before, blobs.reads.load(Ordering::SeqCst));
    // HSP-477 retired support: withdrawing retired-document leaves the
    // Contains relation asserted through visible-document and keeps
    // the stale scalar naming retired-document. The verdict must read
    // the supports, not the scalar.
    stores
        .graph
        .apply(
            GraphChangeSet::empty().with_withdrawal(
                hodei_evidence::domain::graph::GraphRelationWithdrawal::new(
                    RelationType::Contains,
                    subject(),
                    subject(),
                    tenant(),
                    EvidenceId::new("retired-document"),
                    chrono::Utc::now(),
                ),
            ),
        )
        .await
        .unwrap();
    let response = app
        .clone()
        .oneshot(citation_request(
            serde_json::json!({"subject":subject().to_string(),"evidence_id":"retired-document"}),
        ))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let retired_view = the_json(response).await;
    assert_eq!(
        retired_view["support_state"], "withdrawn_only",
        "a withdrawn support is historical only even though the stale scalar still names it"
    );
    assert!(retired_view.get("relations").is_none());
    let response = app
        .clone()
        .oneshot(citation_request(
            serde_json::json!({"subject":subject().to_string(),"evidence_id":"visible-document"}),
        ))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let view = the_json(response).await;
    assert_eq!(view["support_state"], "live");
    assert!(
        view.get("relations").is_none(),
        "withdrawals do not turn the support contract into an attribution"
    );
    let before = blobs.reads.load(Ordering::SeqCst);
    let revoked = build_router(
        state.with_authorization(cedar_without_investigation()),
        &config,
    );
    let response = revoked
        .oneshot(citation_request(
            serde_json::json!({"subject":subject().to_string(),"evidence_id":"visible-document"}),
        ))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::FORBIDDEN);
    assert_eq!(
        before,
        blobs.reads.load(Ordering::SeqCst),
        "revoked authorization must be rechecked before CAS"
    );
}

/// Seeds only the namespace/CAS explicitly owned by the real console fixture.
#[tokio::test]
#[ignore = "fixture-only seeding; invoked explicitly with a private namespace manifest"]
async fn seed_console_citation() {
    use hodei_evidence::domain::graph::GraphChangeSet;
    use hodei_evidence::ports::graph::GraphWriter;
    use hodei_graph_client::{GraphClient, GraphClientConfig};
    let path = std::env::var("HODEI_CITATION_SEED_FILE")
        .expect("explicit private fixture manifest required");
    let seed: serde_json::Value = serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
    let endpoint = seed["endpoint"].as_str().unwrap();
    assert_eq!(endpoint, std::env::var("HODEI_GRAPH_IT_ENDPOINT").unwrap());
    let namespace = seed["namespace"].as_u64().unwrap();
    assert!(namespace > 0, "never seed the galaxy namespace");
    let subject = Hrn::from_string(seed["subject"].as_str().unwrap()).unwrap();
    assert_eq!(subject.account_id(), ACCOUNT);
    let cas = std::path::PathBuf::from(seed["cas_path"].as_str().unwrap())
        .canonicalize()
        .unwrap();
    let target = std::env::current_dir()
        .unwrap()
        .join("target")
        .canonicalize()
        .unwrap();
    assert!(
        cas.starts_with(target),
        "fixture CAS must remain in this worktree target"
    );
    let config = format!(
        "endpoint={}\nnamespace={}\n[tls]\nenabled=false\n[credentials]\nuserid=\"groot\"\npassword={}\n",
        serde_json::to_string(endpoint).unwrap(),
        namespace,
        serde_json::to_string(seed["password"].as_str().unwrap()).unwrap()
    );
    let mut client = GraphClient::connect(GraphClientConfig::from_toml_str(&config).unwrap())
        .await
        .unwrap();
    client
        .login()
        .await
        .expect("the fixture namespace authenticates through the product client");
    let client = Arc::new(client);
    let evidence = hodei_evidence_storage::DgraphEvidenceStore::open(client.clone())
        .await
        .expect("the product schema guard accepts the current fixture schema");
    let graph = hodei_evidence_storage::DgraphGraphStore::new(client);
    let blobs = FileBlobStore::new(&cas).unwrap();
    let content = "Console citation: recorded SBOM content from the accepted fixture producer.";
    let digest = blobs.put(content.as_bytes()).await.unwrap();
    let tenant = hodei_artifacts_api::config::InvestigationConfig::default()
        .the_graph_tenant(&subject)
        .unwrap();
    let id = EvidenceId::new("console-citation-document");
    let now = chrono::Utc::now();
    evidence
        .put(
            EvidenceRecord::builder(id.clone(), tenant.clone())
                .subjects(vec![subject.clone()])
                .evidence_type(EvidenceType::Sbom)
                .producer(
                    Producer::new("connector", "console-fixture-producer").with_version("1.0"),
                )
                .source(SourceRef::by_external_id("console-fixture-observation"))
                .content(ContentRef::by_digest(digest.clone()))
                .observed_at(now)
                .recorded_at(now)
                .verification(EvidenceVerification::unverified())
                .build(),
        )
        .await
        .unwrap();
    graph
        .apply(
            graph_support_nodes(
                &tenant,
                &[
                    "console-citation-document",
                    "console-relation-without-document",
                ],
                now,
            )
            .with_node(GraphNode::new(
                subject.clone(),
                tenant.clone(),
                NodeKind::Artifact,
                now,
            ))
            .with_relation(GraphRelation::new(
                RelationType::Contains,
                subject.clone(),
                subject.clone(),
                tenant.clone(),
                id.clone(),
                now,
            ))
            .with_relation(GraphRelation::new(
                RelationType::DependsOn,
                subject.clone(),
                subject.clone(),
                tenant.clone(),
                id.clone(),
                now,
            ))
            .with_relation(GraphRelation::new(
                RelationType::DescribedBy,
                subject.clone(),
                subject.clone(),
                tenant,
                EvidenceId::new("console-relation-without-document"),
                now,
            )),
        )
        .await
        .unwrap();
    let receipt = serde_json::json!({"status":"PASS","namespace":namespace,"subject":subject.to_string(),"evidence_id":id.to_string(),"digest":digest.to_string(),"schema_guard":"AcceptCurrent","content_store":"FileBlobStore","evidence_store":"DgraphEvidenceStore","graph_store":"DgraphGraphStore","documents":1,"relations":3});
    std::fs::write(
        seed["receipt_path"].as_str().unwrap(),
        serde_json::to_vec_pretty(&receipt).unwrap(),
    )
    .unwrap();
}

/// The response body, as JSON.
async fn the_json(response: axum::response::Response) -> serde_json::Value {
    serde_json::from_slice(
        &axum::body::to_bytes(response.into_body(), 1024 * 1024)
            .await
            .unwrap(),
    )
    .expect("the body is JSON")
}

/// A citation is a protected read, not a public URL derived from its opaque id.
#[tokio::test]
async fn citation_requests_revalidate_identity_account_and_investigation_permission() {
    let investigation = Arc::new(CountingInvestigation::new());
    let (allowed, _allowed_directory) = app_with(cedar(), Some(investigation.clone()), true).await;
    let (denied, _denied_directory) = app_with(
        cedar_without_investigation(),
        Some(investigation.clone()),
        true,
    )
    .await;
    let (disabled, _disabled_directory) =
        app_with(cedar(), Some(investigation.clone()), false).await;
    for (app, token, resource, expected) in [
        (
            &allowed,
            None,
            subject().to_string(),
            StatusCode::UNAUTHORIZED,
        ),
        (
            &allowed,
            Some("invalid"),
            subject().to_string(),
            StatusCode::UNAUTHORIZED,
        ),
        (
            &allowed,
            Some("carol"),
            subject().to_string(),
            StatusCode::NOT_FOUND,
        ),
        (
            &denied,
            Some("alice"),
            subject().to_string(),
            StatusCode::FORBIDDEN,
        ),
        (
            &disabled,
            Some("alice"),
            subject().to_string(),
            StatusCode::NOT_FOUND,
        ),
    ] {
        let mut request = request(
            token,
            &serde_json::json!({
                "subject": resource,
                "evidence_id": "opaque-evidence-id"
            })
            .to_string(),
        );
        *request.uri_mut() = "/api/v1/investigations/citations".parse().unwrap();
        let response = app.clone().oneshot(request).await.unwrap();
        assert_eq!(response.status(), expected);
        let response_text = String::from_utf8(
            axum::body::to_bytes(response.into_body(), 1024 * 1024)
                .await
                .unwrap()
                .to_vec(),
        )
        .unwrap();
        assert!(!response_text.contains("opaque-evidence-id"));
    }
    // Extraction runs before identity checks, including for anonymous requests.
    for (content_type, payload, expected) in [
        (None, "{}".to_string(), StatusCode::UNSUPPORTED_MEDIA_TYPE),
        (
            Some("text/plain"),
            "{}".to_string(),
            StatusCode::UNSUPPORTED_MEDIA_TYPE,
        ),
        (
            Some("application/json"),
            "{".to_string(),
            StatusCode::BAD_REQUEST,
        ),
        (
            Some("application/json"),
            "{}".to_string(),
            StatusCode::UNPROCESSABLE_ENTITY,
        ),
        (
            Some("application/json"),
            " ".repeat(2 * 1024 * 1024 + 1),
            StatusCode::PAYLOAD_TOO_LARGE,
        ),
    ] {
        let mut builder = Request::builder()
            .method("POST")
            .uri("/api/v1/investigations/citations");
        if let Some(content_type) = content_type {
            builder = builder.header("content-type", content_type);
        }
        let response = allowed
            .clone()
            .oneshot(builder.body(Body::from(payload)).unwrap())
            .await
            .unwrap();
        assert_eq!(response.status(), expected);
        assert!(
            response.headers()["content-type"]
                .to_str()
                .unwrap()
                .starts_with("text/plain")
        );
    }
    assert_eq!(
        investigation.calls(),
        0,
        "rejected citations must not retrieve content"
    );
}

/// The authorized query returns the investigator's report.
#[tokio::test]
async fn la_consulta_autorizada_devuelve_el_informe() {
    let investigation = Arc::new(CountingInvestigation::new());
    let (app, _tmp) = app_with(
        cedar(),
        Some(
            investigation.clone() as Arc<dyn hodei_artifacts_api::investigation::InvestigationPort>
        ),
        true,
    )
    .await;

    let response = app
        .oneshot(request(
            Some("alice"),
            &body(
                &subject().to_string(),
                r#","question":"why is it affected?""#,
            ),
        ))
        .await
        .expect("the request");
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(investigation.calls(), 1);

    let body = the_json(response).await;
    assert_eq!(body["schema_version"], "1");
    assert_eq!(body["subject"], subject().to_string());
    assert!(body["findings"].is_array());
    assert!(body["read_set"].is_object());
    // The query's scope is that of the subject and of the verified
    // account: the actor is the identity asking.
    let scope = investigation.the_scope();
    assert_eq!(scope.subject, subject());
    assert_eq!(scope.actor.account_id(), ACCOUNT);
}

/// What is not authenticated does not get to read anything.
#[tokio::test]
async fn sin_credencial_no_se_consulta_nada() {
    let investigation = Arc::new(CountingInvestigation::new());
    let (app, _tmp) = app_with(
        cedar(),
        Some(
            investigation.clone() as Arc<dyn hodei_artifacts_api::investigation::InvestigationPort>
        ),
        true,
    )
    .await;

    let response = app
        .oneshot(request(None, &body(&subject().to_string(), "")))
        .await
        .expect("the request");
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    assert_eq!(
        investigation.calls(),
        0,
        "the rejection happens before anything is read"
    );
}

/// The subject of another account is not there, and is not evaluated.
#[tokio::test]
async fn el_sujeto_de_otra_cuenta_no_esta() {
    let investigation = Arc::new(CountingInvestigation::new());
    let (app, _tmp) = app_with(
        cedar(),
        Some(
            investigation.clone() as Arc<dyn hodei_artifacts_api::investigation::InvestigationPort>
        ),
        true,
    )
    .await;
    let foreign = Hrn::with_region(
        "hodei".to_string(),
        "artifacts".to_string(),
        "eu-west-1".to_string(),
        "contoso".to_string(),
        "artifact".to_string(),
        "libs/sha256-0123456789abcdef".to_string(),
    );

    let response = app
        .oneshot(request(Some("alice"), &body(&foreign.to_string(), "")))
        .await
        .expect("the request");
    assert_eq!(response.status(), StatusCode::NOT_FOUND);
    assert_eq!(investigation.calls(), 0);
}

/// The subject has to be an artifact: a repository is not investigated.
#[tokio::test]
async fn un_sujeto_que_no_es_un_artefacto_no_esta() {
    let investigation = Arc::new(CountingInvestigation::new());
    let (app, _tmp) = app_with(
        cedar(),
        Some(
            investigation.clone() as Arc<dyn hodei_artifacts_api::investigation::InvestigationPort>
        ),
        true,
    )
    .await;
    let repository = Hrn::with_region(
        "hodei".to_string(),
        "artifacts".to_string(),
        "eu-west-1".to_string(),
        ACCOUNT.to_string(),
        "repository".to_string(),
        "releases".to_string(),
    );

    let response = app
        .oneshot(request(Some("alice"), &body(&repository.to_string(), "")))
        .await
        .expect("the request");
    assert_eq!(response.status(), StatusCode::NOT_FOUND);
    assert_eq!(investigation.calls(), 0);
}

/// The subject has to be a canonical HRN.
#[tokio::test]
async fn un_sujeto_que_no_es_un_hrn_no_valida() {
    let investigation = Arc::new(CountingInvestigation::new());
    let (app, _tmp) = app_with(
        cedar(),
        Some(
            investigation.clone() as Arc<dyn hodei_artifacts_api::investigation::InvestigationPort>
        ),
        true,
    )
    .await;

    let response = app
        .oneshot(request(Some("alice"), &body("no soy un HRN", "")))
        .await
        .expect("the request");
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    assert_eq!(investigation.calls(), 0);
}

/// Without permission there is no investigation.
#[tokio::test]
async fn sin_permiso_no_se_investiga() {
    let investigation = Arc::new(CountingInvestigation::new());
    let (app, _tmp) = app_with(
        cedar_without_investigation(),
        Some(
            investigation.clone() as Arc<dyn hodei_artifacts_api::investigation::InvestigationPort>
        ),
        true,
    )
    .await;

    let response = app
        .oneshot(request(Some("alice"), &body(&subject().to_string(), "")))
        .await
        .expect("the request");
    assert_eq!(response.status(), StatusCode::FORBIDDEN);
    assert_eq!(investigation.calls(), 0);
}

/// The question has a size, and the size is the deployment's.
#[tokio::test]
async fn una_pregunta_mas_larga_que_el_limite_no_pasa() {
    let investigation = Arc::new(CountingInvestigation::new());
    let (app, _tmp) = app_with(
        cedar(),
        Some(
            investigation.clone() as Arc<dyn hodei_artifacts_api::investigation::InvestigationPort>
        ),
        true,
    )
    .await;
    let question = "x".repeat(2001);

    let response = app
        .oneshot(request(
            Some("alice"),
            &body(
                &subject().to_string(),
                &format!(r#","question":"{question}""#),
            ),
        ))
        .await
        .expect("the request");
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    assert_eq!(investigation.calls(), 0);
}

/// The request NARROWS the deployment's budget, never widens it.
#[tokio::test]
async fn la_peticion_solo_acota_el_presupuesto() {
    let investigation = Arc::new(CountingInvestigation::new());
    let (app, _tmp) = app_with(
        cedar(),
        Some(
            investigation.clone() as Arc<dyn hodei_artifacts_api::investigation::InvestigationPort>
        ),
        true,
    )
    .await;

    let response = app
        .oneshot(request(
            Some("alice"),
            &body(
                &subject().to_string(),
                r#","max_evidence":5,"max_relations":7,"max_bytes":11"#,
            ),
        ))
        .await
        .expect("the request");
    assert_eq!(response.status(), StatusCode::OK);

    let scope = investigation.the_scope();
    assert_eq!(scope.budget.max_objects, 5);
    assert_eq!(scope.budget.max_relations, 7);
    assert_eq!(scope.budget.max_bytes, 11);

    // And what is requested beyond that is the deployment's limit.
    let investigation = Arc::new(CountingInvestigation::new());
    let (app, _tmp) = app_with(
        cedar(),
        Some(
            investigation.clone() as Arc<dyn hodei_artifacts_api::investigation::InvestigationPort>
        ),
        true,
    )
    .await;
    let response = app
        .oneshot(request(
            Some("alice"),
            &body(
                &subject().to_string(),
                r#","max_evidence":100000,"max_relations":100000,"max_bytes":100000000"#,
            ),
        ))
        .await
        .expect("the request");
    assert_eq!(response.status(), StatusCode::OK);

    let scope = investigation.the_scope();
    assert_eq!(scope.budget.max_objects, 100);
    assert_eq!(scope.budget.max_relations, 400);
    assert_eq!(scope.budget.max_bytes, 256 * 1024);
}

/// The surface is a read: it has no other method.
#[tokio::test]
async fn la_superficie_no_tiene_otros_metodos() {
    let (app, _tmp) = app_with(cedar(), None, true).await;

    for method in ["PUT", "DELETE", "PATCH", "GET"] {
        let request = Request::builder()
            .method(method)
            .uri("/api/v1/investigations")
            .header("authorization", "Bearer alice")
            .header("content-type", "application/json")
            .body(Body::from(body(&subject().to_string(), "")))
            .expect("a request");
        let response = app.clone().oneshot(request).await.expect("the request");
        assert_eq!(
            response.status(),
            StatusCode::METHOD_NOT_ALLOWED,
            "the surface only answers POST"
        );
    }
}

/// A deployment that does not declare the surface does not mount it.
#[tokio::test]
async fn un_despliegue_que_no_declara_la_superficie_no_la_monta() {
    let (app, _tmp) = app_with(cedar(), None, false).await;

    let response = app
        .oneshot(request(Some("alice"), &body(&subject().to_string(), "")))
        .await
        .expect("the request");
    assert_eq!(response.status(), StatusCode::NOT_FOUND);
}

/// The deployment wires the investigation over its stores.
///
/// In the graph profile the content store is mandatory and the
/// investigation is always wired: a deployment without a usable store does not
/// get to serve, so the surface can never return an empty report
/// that looks like an answer. Startup refuses, saying which
/// directory cannot be opened.
#[tokio::test]
async fn un_despliegue_sin_almacen_de_contenido_no_arranca() {
    let tmp = Workdir::new();
    let mut config = AppConfig::default();
    config.security.admin_api_enabled = false;
    config.security.investigation_api_enabled = true;
    tmp.apply(&mut config);
    // The content directory is a path under a regular file: it cannot exist.
    let file = tmp.path().join("not-a-directory");
    std::fs::write(&file, b"a file").expect("the file is written");
    config.content.cas_path = file.join("cas").to_string_lossy().into_owned();

    let error = match bootstrap(
        &config,
        BootstrapConfig {
            register_iam_schema: false,
            schema_version: None,
            validate_schemas: false,
        },
    )
    .await
    {
        Ok(_) => panic!("a deployment without a usable content store must not boot"),
        Err(error) => error.to_string(),
    };
    assert!(
        error.to_lowercase().contains("content directory"),
        "the refusal names the content store: {error}"
    );
}

/// The real investigation: the report cites the evidence and declares the coverage.
///
/// here the world is real: there is a piece of evidence with its content in
/// the CAS, and a graph relation that supports it. The report has to
/// say both things.
#[tokio::test]
async fn el_informe_cita_la_evidencia_y_declara_la_cobertura() {
    let tmp = Workdir::new();
    let mut config = AppConfig::default();
    config.security.admin_api_enabled = false;
    config.security.investigation_api_enabled = true;
    tmp.apply(&mut config);

    let state = bootstrap(
        &config,
        BootstrapConfig {
            register_iam_schema: false,
            schema_version: None,
            validate_schemas: false,
        },
    )
    .await
    .expect("bootstrap");
    let state = state.with_authorization(cedar()).with_repository_auth(
        Arc::new(TestAuthenticator),
        Arc::new(hodei_artifacts_api::repository::InMemoryRepositoryReader::empty()),
    );

    // The world of the investigation: the stores of the graph profile over
    // the Dgraph namespace of the deployment and its content store.
    let Stores {
        evidence,
        graph,
        ledger,
        blobs,
    } = stores_of(&tmp).await;

    // The evidence: its content in the CAS, with the digest that names it.
    let content = EVIDENCE_TEXT.as_bytes().to_vec();
    let digest = blobs.put(&content).await.expect("the content is stored");
    let record = EvidenceRecord::builder(EvidenceId::new("ev-hsp88-1"), tenant())
        .evidence_type(EvidenceType::Sbom)
        .subjects(vec![subject()])
        .source(SourceRef::by_external_id("external-hsp88-1"))
        .content(ContentRef::by_digest(digest.clone()))
        .observed_at(chrono::Utc::now())
        .recorded_at(chrono::Utc::now())
        .verification(EvidenceVerification::verified("dsse"))
        .normalization(Normalization::new("cyclonedx", "1.0.0"))
        .producer(Producer::new("connector", "pipelinek").with_version("1.0.0"))
        .build();
    evidence.put(record).await.expect("the evidence is stored");

    // The graph: the relation the evidence supports.
    use hodei_evidence::ports::graph::GraphWriter;
    let now = chrono::Utc::now();
    let changes = hodei_evidence::domain::graph::GraphChangeSet::empty()
        .with_node(GraphNode::new(subject(), tenant(), NodeKind::Artifact, now))
        .with_node(GraphNode::new(
            hodei_evidence::application::projector::evidence_hrn(
                &tenant(),
                &hodei_evidence::EvidenceId::new("ev-hsp88-1"),
            ),
            tenant(),
            NodeKind::Evidence,
            now,
        ))
        .with_relation(GraphRelation::new(
            RelationType::Contains,
            subject(),
            Hrn::with_region(
                "hodei".to_string(),
                "artifacts".to_string(),
                "eu-west-1".to_string(),
                ACCOUNT.to_string(),
                "artifact".to_string(),
                "libs/sha256-0123456789abcdef".to_string(),
            ),
            tenant(),
            hodei_evidence::EvidenceId::new("ev-hsp88-1"),
            now,
        ));
    graph.apply(changes).await.expect("the graph is written");

    let authorize = state.authorize_resource.clone();
    let state = state.with_investigation(Arc::new(DgraphInvestigation::new(
        evidence.clone() as Arc<dyn hodei_evidence::ports::EvidenceStore>,
        Arc::new(CasContentStore::new(blobs.clone() as Arc<dyn BlobStore>)),
        graph,
        ledger,
        authorize,
        config.investigation.clone(),
    )));
    let app = build_router(state, &config);

    let response = app
        .oneshot(request(
            Some("alice"),
            &body(
                &subject().to_string(),
                r#","question":"why is it affected?""#,
            ),
        ))
        .await
        .expect("the request");
    assert_eq!(response.status(), StatusCode::OK);
    let body = the_json(response).await;

    // The report declares what was read, with the digest that verifies it.
    let stamps = body["read_set"]["stamps"]
        .as_array()
        .expect("the read set has stamps");
    let evidence_stamp = stamps
        .iter()
        .find(|stamp| stamp["resource"] == "ev-hsp88-1")
        .expect("the evidence that was read is in the manifest");
    assert_eq!(evidence_stamp["kind"], "evidence");
    assert_eq!(
        evidence_stamp["verified_by"],
        digest.to_string(),
        "the manifest carries the digest, not the content"
    );

    // The coverage is declared: what was not read is not hidden.
    assert!(
        body["coverage"] == "complete" || body["coverage"]["partial"].is_object(),
        "the coverage is declared"
    );

    // And the report carries no decision: it describes.
    let report = body.as_object().expect("the report is an object");
    for key in report.keys() {
        assert!(
            !key.contains("decision"),
            "the report describes and does not decide"
        );
    }
}

/// What does not fit in the budget is DECLARED omitted.
///
/// With a budget of zero pieces of evidence, the evidence is not read
/// and the report says so: coverage is partial and says how many things
/// were left out.
#[tokio::test]
async fn lo_que_no_cabe_en_el_presupuesto_se_declara_omitido() {
    let tmp = Workdir::new();
    let mut config = AppConfig::default();
    config.security.admin_api_enabled = false;
    config.security.investigation_api_enabled = true;
    tmp.apply(&mut config);

    let state = bootstrap(
        &config,
        BootstrapConfig {
            register_iam_schema: false,
            schema_version: None,
            validate_schemas: false,
        },
    )
    .await
    .expect("bootstrap");
    let state = state.with_authorization(cedar()).with_repository_auth(
        Arc::new(TestAuthenticator),
        Arc::new(hodei_artifacts_api::repository::InMemoryRepositoryReader::empty()),
    );

    // The world of the investigation: the stores of the graph profile over
    // the Dgraph namespace of the deployment and its content store.
    let Stores {
        evidence,
        graph,
        ledger,
        blobs,
    } = stores_of(&tmp).await;

    let content = EVIDENCE_TEXT.as_bytes().to_vec();
    let digest = blobs.put(&content).await.expect("the content is stored");
    let record = EvidenceRecord::builder(EvidenceId::new("ev-hsp88-1"), tenant())
        .evidence_type(EvidenceType::Sbom)
        .subjects(vec![subject()])
        .source(SourceRef::by_external_id("external-hsp88-1"))
        .content(ContentRef::by_digest(digest))
        .observed_at(chrono::Utc::now())
        .recorded_at(chrono::Utc::now())
        .verification(EvidenceVerification::verified("dsse"))
        .normalization(Normalization::new("cyclonedx", "1.0.0"))
        .producer(Producer::new("connector", "pipelinek").with_version("1.0.0"))
        .build();
    evidence.put(record).await.expect("the evidence is stored");

    let authorize = state.authorize_resource.clone();
    let state = state.with_investigation(Arc::new(DgraphInvestigation::new(
        evidence.clone() as Arc<dyn hodei_evidence::ports::EvidenceStore>,
        Arc::new(CasContentStore::new(blobs.clone() as Arc<dyn BlobStore>)),
        graph,
        ledger,
        authorize,
        config.investigation.clone(),
    )));
    let app = build_router(state, &config);

    let response = app
        .oneshot(request(
            Some("alice"),
            &body(&subject().to_string(), r#","max_evidence":0"#),
        ))
        .await
        .expect("the request");
    assert_eq!(response.status(), StatusCode::OK);
    let body = the_json(response).await;

    assert_eq!(
        body["coverage"]["partial"]["omitted"], 1,
        "the evidence that did not fit is declared as omitted"
    );
}

/// Without a model, the question is declared unanswered.
///
/// The report says the question has no answer, and says it as an
/// uncertainty: an answer that pretends to have answered it is a
/// fabrication.
#[tokio::test]
async fn sin_modelo_la_pregunta_se_declara_sin_responder() {
    let tmp = Workdir::new();
    let mut config = AppConfig::default();
    config.security.admin_api_enabled = false;
    config.security.investigation_api_enabled = true;
    tmp.apply(&mut config);

    let state = bootstrap(
        &config,
        BootstrapConfig {
            register_iam_schema: false,
            schema_version: None,
            validate_schemas: false,
        },
    )
    .await
    .expect("bootstrap");
    let state = state.with_authorization(cedar()).with_repository_auth(
        Arc::new(TestAuthenticator),
        Arc::new(hodei_artifacts_api::repository::InMemoryRepositoryReader::empty()),
    );

    // The world of the investigation: the stores of the graph profile over
    // the Dgraph namespace of the deployment and its content store.
    let Stores {
        evidence,
        graph,
        ledger,
        blobs,
    } = stores_of(&tmp).await;

    let authorize = state.authorize_resource.clone();
    let state = state.with_investigation(Arc::new(DgraphInvestigation::new(
        evidence.clone() as Arc<dyn hodei_evidence::ports::EvidenceStore>,
        Arc::new(CasContentStore::new(blobs.clone() as Arc<dyn BlobStore>)),
        graph,
        ledger,
        authorize,
        config.investigation.clone(),
    )));
    let app = build_router(state, &config);

    let response = app
        .oneshot(request(
            Some("alice"),
            &body(
                &subject().to_string(),
                r#","question":"why is it affected?""#,
            ),
        ))
        .await
        .expect("the request");
    assert_eq!(response.status(), StatusCode::OK);
    let body = the_json(response).await;

    let findings = body["findings"].as_array().expect("the findings");
    let uncertainty = findings
        .iter()
        .find(|finding| finding["kind"] == "uncertainty")
        .expect("the uncertainty is declared");
    assert!(
        uncertainty["citations"]
            .as_array()
            .expect("the citations")
            .is_empty(),
        "an uncertainty cites nothing: it says what is not known"
    );
}
