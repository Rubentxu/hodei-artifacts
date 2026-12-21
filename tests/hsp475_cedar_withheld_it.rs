//! HSP-475 acceptance cut: the Cedar `withheld_edges` path for the
//! new node type `deployment/…`, through the real router, the real
//! Cedar engine and a real Dgraph in an own lab namespace.
//!
//! The integrated cut declared this door unexercised: the deployment
//! inventory admits `DeployedAs` edges to deployment nodes, and the
//! knowledge query decides every edge on the node it reaches — but
//! no test had ever asked Cedar about a `deployment/…` HRN. This
//! suite closes that gap with the harness of
//! `evidence_knowledge_vertical_dgraph_it`:
//!
//! - the production `DeploymentIngestor` admits one observation
//!   (the collector's own path: profile gate, envelope, ledger);
//! - the projection carries `artifact -[DeployedAs]-> deployment/…`
//!   into the graph;
//! - alice, who may investigate anything, gets the `deployed_as`
//!   edge and the deployment node travels behind it;
//! - carol, who may investigate only the artifact subject, gets a
//!   `200` with the edge held back and counted
//!   (`withheld_edges == 1`), no edges, and the deployment node does
//!   not travel either: the walk's visit is not a permission.
//!
//! Gated on `HODEI_GRAPH_IT_ENDPOINT` like every neighbour (with
//! `HODEI_REQUIRE_IT=1` a missing endpoint fails instead of
//! skipping); serialize with `--test-threads=1`.

use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use axum::{
    Router,
    body::{Body, to_bytes},
    http::{Method, Request, StatusCode, header},
};
use cedar_policy::Entities;
use chrono::Utc;
use hodei_artifacts_api::audit::InMemoryAuditSink;
use hodei_artifacts_api::authorization::{AuthorizerPort, SharedAuthorizer};
use hodei_artifacts_api::deployment_collector::{DeploymentIngestor, DeploymentSink};
use hodei_artifacts_api::handlers::knowledge::{DeploymentInventoryScope, KnowledgeStores};
use hodei_artifacts_api::trust::hrn::artifact_hrn;
use hodei_artifacts_api::{AppConfig, BootstrapConfig, bootstrap, router::build_router};
use hodei_authz::cedar::CedarAuthorizer;
use hodei_authz::hrn_mapper::HrnCedarMapper;
use hodei_authz::{
    AccountId, AuthenticationError, Credentials, PrincipalAuthenticator, PrincipalClaims,
    PrincipalId,
};
use hodei_catalog::{CatalogReader, CatalogWriter};
use hodei_evidence::application::admission_profile::{
    AdmissionAllowance, AdmissionProfileRegistry, ProducerProfile,
};
use hodei_evidence::domain::standards::deployment_observation::{
    DeploymentObservation, DeploymentObservationState, DeploymentOwner, DigestProvenance,
};
use hodei_evidence::ports::{EventLedger, LedgerCursor};
use hodei_evidence::{ContentDigest, EvidenceGraphProjector, GraphProjector, GraphWriter};
use hodei_evidence_storage::{
    DgraphEvidenceStore, DgraphGraphStore, DgraphProjectionFrontier,
};
use hodei_graph_client::GraphClient;
use hodei_hub::blob::FileBlobStore;
use kernel::Hrn;
use serde_json::{Value, json};
use tempfile::TempDir;
use tower::ServiceExt;

#[path = "support/graph_profile.rs"]
mod graph_profile;
use graph_profile::GraphTenant;

const ACCOUNT: &str = "acme";
const REGION: &str = "eu";
const CLUSTER: &str = "hodei-lab";
const NAMESPACE: &str = "fabric-dev";
const DEPLOYMENT_NAME: &str = "controller";
/// The repository path the ingestor derives from the imageID
/// (registry host stripped), and the hex of the effective digest.
const REPOSITORY_PATH: &str = "fabric-dev/controller";
const DIGEST_HEX: &str = concat!(
    "aaaaaaaa", "aaaaaaaa", "aaaaaaaa", "aaaaaaaa", "aaaaaaaa", "aaaaaaaa", "aaaaaaaa", "aaaaaaaa"
);

/// Tokens are `<user>@<account>`; the service derives the account from
/// the verified principal. Identical to the vertical harness.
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
            Entities::empty(),
            Arc::new(HrnCedarMapper),
        )
        .expect("the policy parses"),
    )))
}

/// The artifact the observation speaks about: derived exactly as the
/// ingestor derives it (repository path of the imageID + digest), so
/// the subject is known before anything is admitted.
fn the_subject() -> Hrn {
    let digest = ContentDigest::sha256(DIGEST_HEX);
    artifact_hrn(REGION, ACCOUNT, REPOSITORY_PATH, &digest)
}

/// The deployment node the ingestor's claim reaches.
fn the_deployment() -> String {
    format!(
        "hrn:hodei:artifacts:{REGION}:{ACCOUNT}:deployment/{CLUSTER}/{NAMESPACE}/Deployment/{DEPLOYMENT_NAME}"
    )
}

/// alice investigates anything. carol may investigate ONE subject —
/// the artifact — and nothing it reaches, deployment nodes included.
fn policy() -> String {
    let subject = the_subject();
    let artifact_entity = format!("Artifacts::Artifact::\"{subject}\"");
    format!(
        r#"
permit(principal == Iam::User::"hrn:hodei:iam::{ACCOUNT}:User/alice",
       action in [Artifacts::Action::"UploadAsset", Artifacts::Action::"DownloadAsset",
                  Artifacts::Action::"IngestExecutionReceipt",
                  Artifacts::Action::"ReadCapsule", Artifacts::Action::"Investigate"],
       resource);
permit(principal == Iam::User::"hrn:hodei:iam::{ACCOUNT}:User/carol",
       action == Artifacts::Action::"Investigate",
       resource == {artifact_entity});
"#
    )
}

struct Vertical {
    app: Router,
    graph: Arc<DgraphGraphStore>,
    client: Arc<GraphClient>,
    evidence: Arc<DgraphEvidenceStore>,
    #[allow(dead_code)]
    cas: Arc<FileBlobStore>,
    #[allow(dead_code)]
    tmp: TempDir,
    #[allow(dead_code)]
    tenant: GraphTenant,
}

async fn mount() -> Option<Vertical> {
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
        .with_content_store(content)
        .with_audit_sink(audit)
        .with_authenticator(Arc::new(TokenAuthenticator))
        .with_authorization(cedar(&policy()));

    let client = tenant.client().await;
    let evidence = Arc::new(
        DgraphEvidenceStore::open(client.clone())
            .await
            .expect("the evidence store opens"),
    );
    // The profiles the deployment names: alice is the producer the
    // collector's ingestor admits deployment observations through.
    let profiles = AdmissionProfileRegistry::new(vec![ProducerProfile {
        principal: format!("hrn:hodei:iam::{ACCOUNT}:User/alice"),
        allowances: vec![AdmissionAllowance::observed_deployment()],
    }]);
    let projection_frontier = Arc::new(
        DgraphProjectionFrontier::open(client.clone(), &tenant.namespace.to_string())
            .await
            .expect("the projection frontier opens"),
    );
    let knowledge = Arc::new(KnowledgeStores {
        evidence: evidence.clone(),
        graph: Arc::new(DgraphGraphStore::new(client.clone())),
        client: client.clone(),
        blob: cas.clone(),
        profiles,
        deployment_inventory: Some(DeploymentInventoryScope {
            cluster: CLUSTER.to_string(),
            namespaces: vec![NAMESPACE.to_string()],
            ttl_secs: 300,
        }),
        projection_streams: Arc::new(
            hodei_artifacts_api::evidence_dgraph::ProjectionStreams::new(),
        ),
        projection_frontier,
        presence: Arc::new(hodei_artifacts_api::deployment_collector::DeploymentPresence::new()),
    });
    let app = build_router(state.with_knowledge(knowledge), &config);
    Some(Vertical {
        app,
        graph: Arc::new(DgraphGraphStore::new(client.clone())),
        client,
        evidence,
        cas,
        tmp,
        tenant,
    })
}

/// One pinned-in-spec observation of the deployment, valid against
/// its own contract (the digest its imageID carries is the digest
/// the spec pins).
fn the_observation() -> DeploymentObservation {
    let now = Utc::now();
    let image = format!("127.0.0.1:32000/{REPOSITORY_PATH}@sha256:{DIGEST_HEX}");
    DeploymentObservation {
        schema:
            hodei_evidence::domain::standards::deployment_observation::DEPLOYMENT_OBSERVATION_SCHEMA
                .to_string(),
        cluster: CLUSTER.to_string(),
        namespace: NAMESPACE.to_string(),
        kind: "Deployment".to_string(),
        name: DEPLOYMENT_NAME.to_string(),
        uid: "uid-475-cedar".to_string(),
        container: DEPLOYMENT_NAME.to_string(),
        desired_image: image.clone(),
        effective_digest: format!("sha256:{DIGEST_HEX}"),
        effective_image_id: image,
        digest_provenance: DigestProvenance::PinnedInSpec,
        pod_names: vec![format!("{DEPLOYMENT_NAME}-abc123")],
        generation: Some(1),
        resource_version: Some("1".to_string()),
        list_resource_version: Some("1".to_string()),
        deployment_revision: Some("1".to_string()),
        first_seen_at: now - chrono::Duration::seconds(60),
        last_seen_at: now,
        expires_at: now + chrono::Duration::seconds(300),
        owner: DeploymentOwner::default(),
        state: DeploymentObservationState::Observed,
    }
}

/// Admits the observation through the production ingestor, gated by
/// alice's profile, exactly as the collector's sink does.
async fn admit_observation(v: &Vertical) -> String {
    let profiles = AdmissionProfileRegistry::new(vec![ProducerProfile {
        principal: format!("hrn:hodei:iam::{ACCOUNT}:User/alice"),
        allowances: vec![AdmissionAllowance::observed_deployment()],
    }]);
    let blob: Arc<dyn hodei_hub::blob::BlobStore> = v.cas.clone();
    let ingestor = DeploymentIngestor::new(
        v.evidence.clone(),
        v.client.clone(),
        blob,
        profiles,
        format!("hrn:hodei:iam::{ACCOUNT}:User/alice"),
        ACCOUNT.to_string(),
        REGION.to_string(),
        Duration::from_secs(300),
    );
    ingestor
        .admit(&the_observation())
        .await
        .expect("the observation is admitted")
}

/// Projects every event of the account's ledger through the projector
/// and applies the change sets to the graph, as a projection pass
/// does (the vertical harness's `project`).
async fn project(v: &Vertical) -> usize {
    let projector = EvidenceGraphProjector::new();
    let ledger = hodei_evidence_storage::DgraphEventLedger::open(v.client.clone(), ACCOUNT)
        .await
        .expect("the ledger opens");
    let mut applied = 0;
    let mut cursor = LedgerCursor::from_position(format!("tenant-{ACCOUNT}"), 0);
    loop {
        let page = ledger
            .read(cursor.clone(), 256)
            .await
            .expect("the ledger answers");
        let done = page.next_cursor.is_none();
        for event in &page.events {
            let changes = projector.project(event).expect("the event projects");
            if !changes.is_empty() {
                v.graph
                    .apply(changes)
                    .await
                    .expect("the change set applies");
                applied += 1;
            }
        }
        if done {
            break;
        }
        cursor = page.next_cursor.expect("a cursor to resume from");
    }
    applied
}

async fn query(v: &Vertical, token: &str, subject: &Hrn) -> (StatusCode, Value) {
    send_json(
        &v.app,
        Method::POST,
        "/api/v1/knowledge/query",
        Some(token),
        json!({ "subject": subject.to_string() }),
    )
    .await
}

async fn send(
    app: &Router,
    method: Method,
    uri: &str,
    token: Option<&str>,
    body: Vec<u8>,
) -> (StatusCode, Vec<u8>) {
    let mut builder = Request::builder()
        .method(method)
        .uri(uri)
        .header(header::HOST, "127.0.0.1");
    if let Some(token) = token {
        builder = builder.header(header::AUTHORIZATION, format!("Bearer {token}"));
    }
    if !body.is_empty() {
        builder = builder.header(header::CONTENT_TYPE, "application/json");
    }
    let response = app
        .clone()
        .oneshot(builder.body(Body::from(body)).unwrap())
        .await
        .expect("a response");
    let status = response.status();
    let bytes = to_bytes(response.into_body(), usize::MAX).await.unwrap();
    (status, bytes.to_vec())
}

async fn send_json(
    app: &Router,
    method: Method,
    uri: &str,
    token: Option<&str>,
    body: Value,
) -> (StatusCode, Value) {
    let (status, bytes) = send(app, method, uri, token, body.to_string().into_bytes()).await;
    (status, json_of(&bytes))
}

fn json_of(bytes: &[u8]) -> Value {
    serde_json::from_slice(bytes).unwrap_or(Value::Null)
}

/// The authorization of the question is not the authorization of the
/// answer, for the new node type: alice (investigate on any
/// resource) receives the `deployed_as` edge and the deployment node
/// travels behind it; carol (investigate only on the artifact)
/// receives the same `200` with the edge held back and counted, and
/// the `deployment/…` node does not travel either.
#[tokio::test]
async fn the_deployment_edge_is_withheld_per_edge_for_who_cannot_investigate_it() {
    let Some(v) = mount().await else { return };
    let admitted = admit_observation(&v).await;
    assert!(!admitted.is_empty(), "the admission left a record");
    project(&v).await;

    let subject = the_subject();
    let deployment = the_deployment();

    // alice: the deployment edge is admitted and its node travels.
    let (status, answer) = query(&v, &format!("alice@{ACCOUNT}"), &subject).await;
    assert_eq!(status, StatusCode::OK, "{answer}");
    let edges = answer["edges"]
        .as_array()
        .expect("the answer carries edges");
    let deployed = edges
        .iter()
        .find(|edge| edge["relation"] == "deployed_as")
        .unwrap_or_else(|| panic!("alice receives the deployed_as edge: {answer}"));
    assert_eq!(deployed["from"], json!(subject.to_string()));
    assert_eq!(deployed["to"], json!(deployment));
    assert_eq!(answer["withheld_edges"], 0, "{answer}");
    let nodes = answer["nodes"]
        .as_array()
        .expect("the answer carries nodes");
    assert!(
        nodes
            .iter()
            .any(|node| node["id"] == json!(deployment) && node["kind"] == "deployment"),
        "the deployment node travels behind its allowed edge: {answer}"
    );

    // carol: same question, authorized on the artifact; the edge to
    // the deployment node is withheld per edge and counted, and the
    // node does not travel behind a held-back edge.
    let (status, answer) = query(&v, &format!("carol@{ACCOUNT}"), &subject).await;
    assert_eq!(status, StatusCode::OK, "{answer}");
    assert!(
        answer["edges"]
            .as_array()
            .expect("the answer carries edges")
            .is_empty(),
        "carol may investigate the subject, but not the deployment node it reaches: {answer}"
    );
    assert_eq!(answer["withheld_edges"], 1, "{answer}");
    assert_eq!(answer["total_edges"], 0, "{answer}");
    assert!(
        answer["nodes"]
            .as_array()
            .expect("the answer carries the nodes")
            .iter()
            .all(|node| node["id"] != json!(deployment)),
        "the deployment node never travels behind a withheld edge: {answer}"
    );
}
