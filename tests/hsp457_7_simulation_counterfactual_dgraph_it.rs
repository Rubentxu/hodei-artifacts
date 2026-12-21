//! The simulation and the counterfactual over the REAL binding: the
//! router, Cedar, the projected graph, the evidence store and the trust
//! plane, in process against a real Dgraph alpha.
//!
//! One vertical, in order: the graph holds the subject's relation with
//! its evidence, the simulation question overlays a typed hypothesis on
//! that world, ONE execution produces the result and its read manifest,
//! the counterfactual joins the same question with its cause through
//! the seal, and the graph's state fingerprint and its delta watermark
//! are the SAME before and after both answers -- the no-mutation proof,
//! asserted and not promised.
//!
//! What each case proves:
//!
//! - `the_simulation_answers_with_one_manifest_and_the_world_does_not_move`:
//!   the structural diff says what appears and what disappears, the
//!   answer carries `applied: false` and the manifest of its one
//!   execution, the baseline says UNKNOWN where nobody measured, and
//!   the fingerprint plus the watermark before and after are equal.
//! - `the_counterfactual_joins_the_cause_with_the_hypothesis`: the
//!   report carries the investigation and the simulation with their
//!   epistemic labels and a coherent seal, the manifest of the one
//!   simulation execution travels beside it, and the world did not
//!   move either.
//! - `the_gates_hold`: a principal without the read action is `403`; a
//!   subject of another account is the same `404` as a missing one; a
//!   read without a credential is `401` with the bearer challenge.
//!
//! Gated on `HODEI_GRAPH_IT_ENDPOINT` (with `HODEI_REQUIRE_IT=1` a
//! missing harness fails instead of skipping); serialize with
//! `--test-threads=1`.

use std::sync::Arc;

use async_trait::async_trait;
use axum::{
    Router,
    body::{Body, to_bytes},
    http::{Method, Request, StatusCode, header},
};
use chrono::Utc;
use hodei_artifacts_api::audit::InMemoryAuditSink;
use hodei_artifacts_api::authorization::{AuthorizerPort, SharedAuthorizer};
use hodei_artifacts_api::handlers::knowledge::KnowledgeStores;
use hodei_artifacts_api::investigation::CasContentStore;
use hodei_artifacts_api::investigation_dgraph::DgraphInvestigation;
use hodei_artifacts_api::trust::promotion::TrustPlane;
use hodei_artifacts_api::{AppConfig, BootstrapConfig, bootstrap, router::build_router};
use hodei_authz::cedar::CedarAuthorizer;
use hodei_authz::hrn_mapper::HrnCedarMapper;
use hodei_authz::{
    AccountId, AuthenticationError, Credentials, PrincipalAuthenticator, PrincipalClaims,
    PrincipalId,
};
use hodei_catalog::{CatalogReader, CatalogWriter};
use hodei_evidence::application::projection::ProjectionDelivery;
use hodei_evidence::domain::delta::RelationDeltaLedger;
use hodei_evidence::domain::evidence::{
    EvidenceRecord, EvidenceType, EvidenceVerification, Normalization, Producer, SourceRef,
};
use hodei_evidence::domain::graph::{
    GraphChangeSet, GraphNode, GraphRelation, NodeKind, RelationType,
};
use hodei_evidence::{ContentRef, EvidenceStore};
use hodei_evidence_storage::{
    DgraphDeltaLedger, DgraphEvidenceStore, DgraphGraphStore, DgraphProjectionFrontier,
};
use hodei_hub::blob::{BlobStore, FileBlobStore};
use hodei_trust_policy::{PolicyRegistry, TrustPolicy};
use kernel::Hrn;
use serde_json::{Value, json};
use tempfile::TempDir;
use tower::ServiceExt;

#[path = "support/graph_profile.rs"]
mod graph_profile;
use graph_profile::GraphTenant;

const REGION: &str = "eu";
const EVIDENCE_TEXT: &str = "simulation vertical sbom: the subject depends on the component\n";

/// Tokens are `<user>@<account>`; the service derives the account from
/// the verified principal.
struct TokenAuthenticator;

#[async_trait]
impl PrincipalAuthenticator for TokenAuthenticator {
    async fn authenticate(
        &self,
        credentials: &Credentials,
    ) -> Result<PrincipalClaims, AuthenticationError> {
        let Credentials::Bearer(token) = credentials else {
            return Err(AuthenticationError::InvalidCredentials);
        };
        let (user, account) = token
            .split_once('@')
            .ok_or(AuthenticationError::InvalidCredentials)?;
        Ok(PrincipalClaims::new(
            PrincipalId::new(format!("hrn:hodei:iam::{account}:User/{user}")).unwrap(),
            AccountId::new(account).unwrap(),
        ))
    }
}

fn cedar(policy: &str) -> Arc<dyn AuthorizerPort> {
    Arc::new(SharedAuthorizer::new(Arc::new(
        CedarAuthorizer::from_policies_unchecked(
            policy,
            cedar_policy::Entities::empty(),
            Arc::new(HrnCedarMapper),
        )
        .expect("the policy parses"),
    )))
}

struct SimulationWorld {
    app: Router,
    graph: Arc<DgraphGraphStore>,
    deltas: Arc<DgraphDeltaLedger>,
    tenant_hrn: Hrn,
    subject: Hrn,
    component: Hrn,
    upgraded: Hrn,
    #[allow(dead_code)]
    cas: Arc<FileBlobStore>,
    #[allow(dead_code)]
    audit: Arc<InMemoryAuditSink>,
    #[allow(dead_code)]
    tmp: TempDir,
    #[allow(dead_code)]
    tenant: GraphTenant,
}

async fn mount() -> Option<SimulationWorld> {
    if graph_profile::endpoint().is_none() {
        assert!(
            std::env::var("HODEI_REQUIRE_IT").as_deref() != Ok("1"),
            "HODEI_REQUIRE_IT=1 but HODEI_GRAPH_IT_ENDPOINT is not set: a skipped IT is a false green"
        );
        eprintln!("SKIP: HODEI_GRAPH_IT_ENDPOINT is not set");
        return None;
    }
    let tenant = GraphTenant::create();
    let tmp = tempfile::tempdir().expect("temp dir");
    let mut config = AppConfig::default();
    config.security.raw_api_enabled = true;
    config.security.admin_api_enabled = true;
    config.security.investigation_api_enabled = true;
    tenant.apply(&mut config, &tmp.path().join("bootstrap-cas"));
    let state = bootstrap(
        &config,
        BootstrapConfig {
            register_iam_schema: false,
            schema_version: None,
            validate_schemas: false,
        },
    )
    .await
    .expect("bootstrap must succeed");

    let store = Arc::new(tenant.catalog_store().await);
    let reader: Arc<dyn CatalogReader> = store.clone();
    let writer: Arc<dyn CatalogWriter> = store.clone();
    let cas = Arc::new(FileBlobStore::new(tmp.path().join("cas")).expect("the CAS"));
    let audit = Arc::new(InMemoryAuditSink::new());
    let content: Arc<dyn hodei_hub::blob::BlobStore> = cas.clone();
    let state = state
        .with_catalog(reader, writer)
        .with_content_store(content.clone())
        .with_audit_sink(audit.clone())
        .with_authenticator(Arc::new(TokenAuthenticator))
        .with_authorization(cedar(&the_policy()));

    let client = tenant.client().await;
    let evidence = Arc::new(
        DgraphEvidenceStore::open(client.clone())
            .await
            .expect("the evidence store opens"),
    );
    let graph = Arc::new(DgraphGraphStore::new(client.clone()));
    let namespace = tenant.namespace.to_string();
    let frontier = Arc::new(
        DgraphProjectionFrontier::open(client.clone(), &namespace)
            .await
            .expect("the frontier opens"),
    );
    let deltas = Arc::new(DgraphDeltaLedger::new(frontier.clone()));

    // The investigation of the counterfactual, over the same stores the
    // deployment wires.
    let investigation = Arc::new(DgraphInvestigation::new(
        evidence.clone() as Arc<dyn EvidenceStore>,
        Arc::new(CasContentStore::new(content.clone())),
        graph.clone(),
        deltas.clone(),
        state.authorize_resource.clone(),
        config.investigation.clone(),
    ));

    // The policy the account decides with: one set, activated, so the
    // fork carries a real base policy.
    let registry = PolicyRegistry::empty();
    registry.activate(
        TrustPolicy::new("it-policy", "1.0.0", Vec::new()),
        "operator",
        "the IT seed",
        Utc::now(),
    );
    let plane = Arc::new(TrustPlane::new(
        Arc::new(InMemoryDecisions::default()),
        registry,
        "it-policy",
        chrono::Duration::hours(1),
    ));

    let knowledge = Arc::new(KnowledgeStores {
        evidence: evidence.clone(),
        graph: graph.clone(),
        client: client.clone(),
        blob: cas.clone(),
        profiles: hodei_evidence::application::admission_profile::AdmissionProfileRegistry::default(
        ),
        deployment_inventory: None,
        projection_streams: Arc::new(
            hodei_artifacts_api::evidence_dgraph::ProjectionStreams::new(),
        ),
        projection_frontier: frontier.clone(),
        presence: Arc::new(hodei_artifacts_api::deployment_collector::DeploymentPresence::new()),
    });
    let state = state
        .with_knowledge(knowledge)
        .with_investigation(investigation)
        .with_investigation_limits(config.investigation.clone())
        .with_trust_plane(plane);
    let app = build_router(state, &config);

    // The subject of the question and the world it holds: one relation
    // with its evidence, projected THROUGH the frontier so the delta
    // story has a version to pin.
    let world = seed(&config, &evidence, &cas, &frontier).await;
    Some(SimulationWorld {
        app,
        graph,
        deltas,
        tenant_hrn: world.0,
        subject: world.1,
        component: world.2,
        upgraded: world.3,
        cas,
        audit,
        tmp,
        tenant,
    })
}

/// alice may read everything of her account. bob moves bytes but holds
/// neither the read action of the surface. mallory belongs to another
/// account.
fn the_policy() -> String {
    let account = ACCOUNT;
    format!(
        r#"
permit(principal == Iam::User::"hrn:hodei:iam::{account}:User/alice",
       action in [Artifacts::Action::"UploadAsset", Artifacts::Action::"DownloadAsset",
                  Artifacts::Action::"Investigate"],
       resource);
permit(principal == Iam::User::"hrn:hodei:iam::{account}:User/bob",
       action in [Artifacts::Action::"UploadAsset", Artifacts::Action::"DownloadAsset"],
       resource);
permit(principal == Iam::User::"hrn:hodei:iam::other:User/mallory",
       action in [Artifacts::Action::"UploadAsset", Artifacts::Action::"DownloadAsset",
                  Artifacts::Action::"Investigate"],
       resource);
"#
    )
}

const ACCOUNT: &str = "acme";

fn artifact(name: &str) -> Hrn {
    Hrn::from_string(&format!(
        "hrn:hodei:artifacts:{REGION}:{ACCOUNT}:artifact/{name}"
    ))
    .expect("an artifact HRN")
}

type Seeded = (Hrn, Hrn, Hrn, Hrn);

/// The world: the evidence record, the content behind its digest, and
/// the relation the frontier projects with its deltas.
async fn seed(
    config: &AppConfig,
    evidence: &Arc<DgraphEvidenceStore>,
    cas: &Arc<FileBlobStore>,
    frontier: &Arc<DgraphProjectionFrontier>,
) -> Seeded {
    let subject = artifact("app-1.0.0");
    let component = artifact("lib-1.0.0");
    let upgraded = artifact("lib-2.0.0");
    let tenant_hrn = config
        .investigation
        .the_graph_tenant(&subject)
        .expect("the tenant template names an HRN");

    let digest = cas
        .put(EVIDENCE_TEXT.as_bytes())
        .await
        .expect("the content is stored");
    let evidence_id = "ev-simulation-it";
    let record = EvidenceRecord::builder(
        hodei_evidence::EvidenceId::new(evidence_id.to_string()),
        tenant_hrn.clone(),
    )
    .evidence_type(EvidenceType::Sbom)
    .subjects(vec![subject.clone()])
    .source(SourceRef::by_external_id(format!("ext-{evidence_id}")))
    .content(ContentRef::by_digest(digest.clone()))
    .observed_at(Utc::now())
    .recorded_at(Utc::now())
    .verification(EvidenceVerification::verified("dsse"))
    .normalization(Normalization::new("cyclonedx", "1.0.0"))
    .producer(Producer::new("connector", "simulation-it").with_version("1.0.0"))
    .build();
    evidence.put(record).await.expect("the evidence is stored");

    let now = Utc::now();
    let changes = GraphChangeSet::empty()
        .with_node(GraphNode::new(
            subject.clone(),
            tenant_hrn.clone(),
            NodeKind::Artifact,
            now,
        ))
        .with_node(GraphNode::new(
            component.clone(),
            tenant_hrn.clone(),
            NodeKind::Artifact,
            now,
        ))
        .with_node(GraphNode::new(
            upgraded.clone(),
            tenant_hrn.clone(),
            NodeKind::Artifact,
            now,
        ))
        .with_relation(GraphRelation::new(
            RelationType::Contains,
            subject.clone(),
            component.clone(),
            tenant_hrn.clone(),
            hodei_evidence::EvidenceId::new(evidence_id.to_string()),
            now,
        ))
        .with_cause(evidence_id.to_string());
    frontier
        .apply_and_checkpoint_with(
            &changes,
            &ProjectionDelivery {
                consumer: "simulation-it".to_string(),
                stream_id: "stream-simulation-it".to_string(),
                position: 0,
                event_id: "evt-0-simulation-it".to_string(),
            },
            true,
        )
        .await
        .expect("the relation is projected");
    (tenant_hrn, subject, component, upgraded)
}

async fn send_json(
    app: &Router,
    method: Method,
    uri: &str,
    token: Option<&str>,
    body: Value,
) -> (StatusCode, Value, Option<String>) {
    let mut builder = Request::builder()
        .method(method)
        .uri(uri)
        .header(header::CONTENT_TYPE, "application/json");
    if let Some(token) = token {
        builder = builder.header(header::AUTHORIZATION, format!("Bearer {token}"));
    }
    let response = app
        .clone()
        .oneshot(
            builder
                .body(Body::from(body.to_string()))
                .expect("the request builds"),
        )
        .await
        .expect("the router answers");
    let status = response.status();
    let challenge = response
        .headers()
        .get(header::WWW_AUTHENTICATE)
        .map(|value| value.to_str().expect("the header is text").to_string());
    let bytes = to_bytes(response.into_body(), 4 * 1024 * 1024)
        .await
        .expect("the body is read");
    let body = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
    (status, body, challenge)
}

async fn simulate(
    world: &SimulationWorld,
    token: Option<&str>,
    body: Value,
) -> (StatusCode, Value, Option<String>) {
    send_json(&world.app, Method::POST, "/api/v1/simulations", token, body).await
}

async fn counterfactual(
    world: &SimulationWorld,
    token: Option<&str>,
    body: Value,
) -> (StatusCode, Value, Option<String>) {
    send_json(
        &world.app,
        Method::POST,
        "/api/v1/counterfactuals",
        token,
        body,
    )
    .await
}

/// The world's identity: the fingerprint of what the graph holds and
/// the version its story reached. Neither moves when a question is
/// answered, and both together are the no-mutation proof.
async fn the_world_identity(world: &SimulationWorld) -> (String, u64) {
    let fingerprint = world
        .graph
        .state_fingerprint(&world.tenant_hrn)
        .await
        .expect("the state fingerprint answers");
    let watermark = world
        .deltas
        .version_of(&world.tenant_hrn)
        .await
        .expect("the watermark answers");
    (fingerprint, watermark)
}

fn the_hypothesis(world: &SimulationWorld) -> Value {
    json!({
        "relation": {
            "relation": "contains",
            "from": world.subject.to_string(),
            "to": world.upgraded.to_string(),
            "replaces": {
                "relation": "contains",
                "from": world.subject.to_string(),
                "to": world.component.to_string(),
            },
        },
    })
}

fn the_question(world: &SimulationWorld) -> Value {
    json!({
        "subject": world.subject.to_string(),
        "subjects": [world.subject.to_string(), world.component.to_string()],
        "hypotheses": [the_hypothesis(world)],
    })
}

/// The simulation answers with the diff, the manifest of its ONE
/// execution and an honest baseline, and the world does not move: the
/// fingerprint and the watermark before and after are the SAME.
#[tokio::test(flavor = "multi_thread")]
async fn the_simulation_answers_with_one_manifest_and_the_world_does_not_move() {
    let Some(world) = mount().await else {
        return;
    };
    let before = the_world_identity(&world).await;

    let alice = format!("alice@{ACCOUNT}");
    let (status, body, _) = simulate(&world, Some(&alice), the_question(&world)).await;
    assert_eq!(status, StatusCode::OK, "the simulation answers: {body}");
    assert_eq!(
        body["applied"],
        json!(false),
        "the simulation never applies"
    );
    assert_eq!(
        body["result"]["structural"]["appeared"]
            .as_array()
            .map(Vec::len),
        Some(1),
        "the hypothesis replaces one relation: {body}"
    );
    assert_eq!(
        body["result"]["structural"]["disappeared"]
            .as_array()
            .map(Vec::len),
        Some(1)
    );
    assert_eq!(
        body["result"]["structural"]["appeared"][0]["to"]["resource_id"],
        json!("lib-2.0.0"),
        "the relation that appears is the one the hypothesis names"
    );
    // The manifest of the one execution: the graph source is named with
    // the version it was read at, beside the result.
    let generations = body["read_set"]["generations"]
        .as_array()
        .expect("the manifest");
    assert!(
        generations.iter().any(|source| source[0] == json!("graph")),
        "the manifest names the graph: {generations:?}"
    );
    // The baseline is honest: the deployment wires the SAME impact view
    // the promotion measures against, and with no advisory ever accepted
    // nothing was measured. Established FALSE, the legacy exposure
    // UNKNOWN, the accepted statements 0: never an established zero by
    // absence. The version the view declares travels beside it.
    assert_eq!(body["risk_baseline"]["established"], json!(false));
    assert_eq!(body["risk_baseline"]["exposure"], json!("UNKNOWN"));
    assert_eq!(body["risk_baseline"]["vex_accepted"], json!(0));
    assert!(
        body["risk_baseline"]["risk_version"].is_u64(),
        "the baseline says which version of the sources it read"
    );

    let after = the_world_identity(&world).await;
    assert_eq!(before, after, "the world did not move");
}

/// The counterfactual joins the cause with the hypothesis: the report
/// carries the investigation and the simulation with their epistemic
/// labels, a coherent seal, the manifest of the one simulation
/// execution, and the world did not move either.
#[tokio::test(flavor = "multi_thread")]
async fn the_counterfactual_joins_the_cause_with_the_hypothesis() {
    let Some(world) = mount().await else {
        return;
    };
    let before = the_world_identity(&world).await;
    let watermark = before.1;

    let alice = format!("alice@{ACCOUNT}");
    let mut question = the_question(&world);
    question["question"] = json!("why would this dependency change matter?");
    let (status, body, _) = counterfactual(&world, Some(&alice), question).await;
    assert_eq!(status, StatusCode::OK, "the counterfactual answers: {body}");
    assert_eq!(body["applied"], json!(false));
    assert_eq!(body["report"]["version"], json!("1.0.0"));
    let statements = body["report"]["statements"]
        .as_array()
        .expect("the statements");
    assert!(
        statements
            .iter()
            .any(|statement| statement["label"] == json!("hypothetical")),
        "the hypothesis is a hypothesis: {statements:?}"
    );
    assert!(
        statements
            .iter()
            .any(|statement| statement["label"] == json!("verified")),
        "the investigation verified what it verified"
    );
    assert_eq!(body["report"]["seal"]["coherent"], json!(true));
    let shared = body["report"]["seal"]["shared"]
        .as_array()
        .expect("the shared sources");
    assert!(
        shared.iter().any(|source| source[0] == json!("graph")),
        "the two halves share the graph: an empty intersection is not one world: {shared:?}"
    );
    assert_eq!(
        body["report"]["base"]["generation"],
        json!(watermark),
        "the base says against which version of the world it was computed"
    );
    assert!(
        body["simulation_read_set"]["generations"].is_array(),
        "the manifest of the one simulation execution travels beside the report"
    );

    let after = the_world_identity(&world).await;
    assert_eq!(before, after, "the world did not move");
}

/// The gates: no credential is 401 with the bearer challenge, a
/// principal without the read action is 403, and a subject of another
/// account is the same 404 as a missing one.
#[tokio::test(flavor = "multi_thread")]
async fn the_gates_hold() {
    let Some(world) = mount().await else {
        return;
    };
    let (status, _, challenge) = simulate(&world, None, the_question(&world)).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    assert_eq!(challenge.as_deref(), Some("Bearer"), "the bearer challenge");

    let bob = format!("bob@{ACCOUNT}");
    let (status, _, _) = simulate(&world, Some(&bob), the_question(&world)).await;
    assert_eq!(
        status,
        StatusCode::FORBIDDEN,
        "no Cedar permission, no simulation"
    );

    let alice = format!("alice@{ACCOUNT}");
    let foreign = json!({
        "subject": "hrn:hodei:artifacts:eu:other:artifact/app-1.0.0",
        "subjects": [],
        "hypotheses": [],
    });
    let (status, _, _) = simulate(&world, Some(&alice), foreign).await;
    assert_eq!(
        status,
        StatusCode::NOT_FOUND,
        "a foreign subject is the same absence"
    );

    let (status, _, _) = counterfactual(
        &world,
        Some(&bob),
        json!({
            "subject": world.subject.to_string(),
            "question": "why?",
        }),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::FORBIDDEN,
        "no Cedar permission, no counterfactual"
    );
}

/// The decision store of the plane: it holds what it is given and
/// answers for it.
#[derive(Default)]
struct InMemoryDecisions(std::sync::Mutex<Vec<hodei_trust_policy::PromotionDecision>>);

#[async_trait]
impl hodei_trust_policy::DecisionStore for InMemoryDecisions {
    async fn put(
        &self,
        decision: &hodei_trust_policy::PromotionDecision,
    ) -> Result<(), hodei_trust_policy::DecisionStoreError> {
        self.0.lock().expect("the decisions").push(decision.clone());
        Ok(())
    }

    async fn get(
        &self,
        id: &hodei_trust_policy::DecisionId,
    ) -> Result<Option<hodei_trust_policy::PromotionDecision>, hodei_trust_policy::DecisionStoreError>
    {
        Ok(self
            .0
            .lock()
            .expect("the decisions")
            .iter()
            .find(|decision| &decision.id == id)
            .cloned())
    }

    async fn list_for_subject(
        &self,
        _: &str,
        _: &str,
    ) -> Result<Vec<hodei_trust_policy::PromotionDecision>, hodei_trust_policy::DecisionStoreError>
    {
        Ok(Vec::new())
    }

    async fn find_by_correlation(
        &self,
        _: &str,
    ) -> Result<Option<hodei_trust_policy::PromotionDecision>, hodei_trust_policy::DecisionStoreError>
    {
        Ok(None)
    }
}
