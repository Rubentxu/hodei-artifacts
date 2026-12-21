//! HSP-457.5 AC4: the admitted runtime observations against a real
//! Dgraph — the read projection over the stores the knowledge
//! surface already wires.
//!
//! Gated on `HODEI_GRAPH_IT_ENDPOINT` (the house graph IT harness,
//! `tests/support/graph_profile.rs`): without the gate this binary
//! prints the literal `NOT_RUN` line and passes — an unrun check is
//! never a green one. With `HODEI_REQUIRE_IT=1` a missing endpoint
//! fails instead of skipping.
//!
//! The seed writes what admission and the projector already
//! produce in production (covered by HSP-475 and the knowledge
//! vertical): an admitted `DeploymentObservation` record whose
//! content the blob store carries, and the asserted `DeployedAs`
//! change set the projector emits for it — the evidence node
//! named by the content digest and the relation supported by
//! that same digest, exactly as the acceptance and
//! `EvidenceGraphProjector` build it (the record identity is
//! the derived `evd-...` name; the support is the digest).
//! This suite proves the read side over those real
//! stores through the real router: observed with digest, instant
//! and TTL; expired declared expired, never withdrawn; withdrawn
//! out of the observed list; no configured inventory never
//! complete; a foreign artifact's honest empty.

use std::sync::Arc;

use async_trait::async_trait;
use axum::body::Body;
use axum::http::{Request, StatusCode};
use cedar_policy::Entities;
use chrono::{DateTime, Utc};
use hodei_artifacts_api::app_state::AppState;
use hodei_artifacts_api::authorization::AuthorizerPort;
use hodei_artifacts_api::composition_root::CompositionRoot;
use hodei_artifacts_api::handlers::knowledge::{DeploymentInventoryScope, KnowledgeStores};
use hodei_artifacts_api::trust::hrn::artifact_hrn;
use hodei_artifacts_api::{AppConfig, router::build_router};
use hodei_authz::cedar::CedarAuthorizer;
use hodei_authz::hrn_mapper::HrnCedarMapper;
use hodei_authz::{
    AccountId, AuthenticationError, Credentials, PrincipalAuthenticator, PrincipalClaims,
    PrincipalId,
};
use hodei_evidence::application::admission_profile::AdmissionProfileRegistry;
use hodei_evidence::domain::content::ContentRef;
use hodei_evidence::domain::evidence::{
    EvidenceId, EvidenceRecord, EvidenceType, EvidenceVerification, Normalization, Producer,
    SourceRef,
};
use hodei_evidence::domain::graph::{
    GraphChangeSet, GraphNode, GraphRelation, GraphRelationWithdrawal, NodeKind, RelationType,
};
use hodei_evidence::domain::standards::deployment_observation::{
    DEPLOYMENT_OBSERVATION_SCHEMA, DEPLOYMENT_OBSERVATION_SCHEMA_VERSION, DeploymentObservation,
    DeploymentObservationState, DeploymentOwner, DigestProvenance,
};
use hodei_evidence::ports::EvidenceStore;
use hodei_evidence::{ContentDigest, GraphWriter, evidence_hrn};
use hodei_evidence_storage::{
    DgraphEvidenceStore, DgraphGraphStore, DgraphProjectionFrontier,
};
use hodei_hub::blob::{BlobStore, FileBlobStore};
use kernel::Hrn;
use serde_json::{Value, json};
use tower::ServiceExt;

#[path = "support/graph_profile.rs"]
#[allow(dead_code)]
mod graph_profile;
use graph_profile::GraphTenant;

const ACCOUNT: &str = "acme";
const REGION: &str = "eu";
const REPOSITORY: &str = "widgets";
const CLUSTER: &str = "hodei-lab";

/// The credential verifier of the test: the token is the name of the person.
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
        let account = match token {
            "alice" => ACCOUNT,
            "bob" => "globex",
            _ => return Err(AuthenticationError::InvalidCredentials),
        };
        Ok(PrincipalClaims::new(
            PrincipalId::new(format!("hrn:hodei:iam::{account}:User/{token}")).unwrap(),
            AccountId::new(account).unwrap(),
        ))
    }
}

/// The schema storage of the test: this surface does not touch it.
#[derive(Clone)]
struct StubSchemaStorage;

#[async_trait]
impl hodei_policies::build_schema::ports::SchemaStoragePort for StubSchemaStorage {
    async fn save_schema(
        &self,
        _schema_json: String,
        _version: Option<String>,
    ) -> Result<String, hodei_policies::build_schema::error::BuildSchemaError> {
        Ok("stub".to_string())
    }

    async fn get_latest_schema(
        &self,
    ) -> Result<Option<String>, hodei_policies::build_schema::error::BuildSchemaError> {
        Ok(None)
    }

    async fn get_schema_by_version(
        &self,
        _version: &str,
    ) -> Result<Option<String>, hodei_policies::build_schema::error::BuildSchemaError> {
        Ok(None)
    }

    async fn delete_schema(
        &self,
        _schema_id: &str,
    ) -> Result<bool, hodei_policies::build_schema::error::BuildSchemaError> {
        Ok(false)
    }

    async fn list_schema_versions(
        &self,
    ) -> Result<Vec<String>, hodei_policies::build_schema::error::BuildSchemaError> {
        Ok(vec![])
    }
}

/// The policy adapter of the test: this surface does not touch the policies.
#[derive(Clone)]
struct StubPolicyAdapter;

#[async_trait]
impl hodei_iam::features::create_policy::ports::CreatePolicyPort for StubPolicyAdapter {
    async fn create(
        &self,
        _command: hodei_iam::features::create_policy::dto::CreatePolicyCommand,
    ) -> Result<
        hodei_iam::features::create_policy::dto::CreatedPolicy,
        hodei_iam::features::create_policy::error::CreatePolicyError,
    > {
        Err(
            hodei_iam::features::create_policy::error::CreatePolicyError::StorageError(
                "stub".into(),
            ),
        )
    }
}

#[async_trait]
impl hodei_iam::features::get_policy::ports::PolicyReader for StubPolicyAdapter {
    async fn get_by_hrn(
        &self,
        _hrn: &kernel::Hrn,
    ) -> Result<
        hodei_iam::features::get_policy::dto::PolicyView,
        hodei_iam::features::get_policy::error::GetPolicyError,
    > {
        Err(hodei_iam::features::get_policy::error::GetPolicyError::PolicyNotFound("stub".into()))
    }
}

#[async_trait]
impl hodei_iam::features::list_policies::ports::PolicyLister for StubPolicyAdapter {
    async fn list(
        &self,
        _query: hodei_iam::features::list_policies::dto::ListPoliciesQuery,
    ) -> Result<
        hodei_iam::features::list_policies::dto::ListPoliciesResponse,
        hodei_iam::features::list_policies::error::ListPoliciesError,
    > {
        Ok(
            hodei_iam::features::list_policies::dto::ListPoliciesResponse {
                policies: vec![],
                total_count: 0,
                has_next_page: false,
                has_previous_page: false,
            },
        )
    }
}

#[async_trait]
impl hodei_iam::features::update_policy::ports::UpdatePolicyPort for StubPolicyAdapter {
    async fn update(
        &self,
        _command: hodei_iam::features::update_policy::dto::UpdatePolicyCommand,
    ) -> Result<
        hodei_iam::features::update_policy::dto::PolicyView,
        hodei_iam::features::update_policy::error::UpdatePolicyError,
    > {
        Err(
            hodei_iam::features::update_policy::error::UpdatePolicyError::PolicyNotFound(
                "stub".into(),
            ),
        )
    }
}

#[async_trait]
impl hodei_iam::features::delete_policy::ports::DeletePolicyPort for StubPolicyAdapter {
    async fn delete(
        &self,
        _policy_id: &str,
    ) -> Result<(), hodei_iam::features::delete_policy::error::DeletePolicyError> {
        Ok(())
    }
}

#[async_trait]
impl hodei_iam::features::evaluate_iam_policies::ports::PolicyFinderPort for StubPolicyAdapter {
    async fn get_effective_policies(
        &self,
        _principal_hrn: &kernel::Hrn,
    ) -> Result<
        kernel::domain::policy::HodeiPolicySet,
        hodei_iam::features::evaluate_iam_policies::ports::PolicyFinderError,
    > {
        Ok(kernel::domain::policy::HodeiPolicySet::new(Vec::new()))
    }
}

fn permit_all() -> Arc<dyn AuthorizerPort> {
    Arc::new(hodei_artifacts_api::authorization::SharedAuthorizer::new(
        Arc::new(
            CedarAuthorizer::from_policies_unchecked(
                "permit(principal, action, resource);",
                Entities::empty(),
                Arc::new(HrnCedarMapper),
            )
            .expect("the authorizer of the test"),
        ),
    ))
}

fn hex64(c: char) -> String {
    c.to_string().repeat(64)
}

fn the_subject() -> Hrn {
    artifact_hrn(
        REGION,
        ACCOUNT,
        REPOSITORY,
        &ContentDigest::sha256(hex64('a')),
    )
}

fn deployment_hrn(name: &str) -> Hrn {
    Hrn::with_region(
        "hodei".to_string(),
        "artifacts".to_string(),
        REGION.to_string(),
        ACCOUNT.to_string(),
        "deployment".to_string(),
        format!("{CLUSTER}/fabric-dev/Deployment/{name}"),
    )
}

struct Mount {
    app: axum::Router,
    app_without_scope: axum::Router,
    evidence: Arc<DgraphEvidenceStore>,
    graph: Arc<DgraphGraphStore>,
    cas: Arc<FileBlobStore>,
    tenant: GraphTenant,
    #[allow(dead_code)]
    tmp: tempfile::TempDir,
}

fn router_with(state: AppState) -> axum::Router {
    let mut config = AppConfig::default();
    config.security.admin_api_enabled = true;
    build_router(state, &config)
}

async fn mount() -> Option<Mount> {
    if graph_profile::endpoint().is_none() {
        graph_profile::require_it_or_skip();
        eprintln!(
            "NOT_RUN: HODEI_GRAPH_IT_ENDPOINT is not set; the runtime observations read \
             projection against a real Dgraph did not run"
        );
        return None;
    }
    let tenant = GraphTenant::create();
    let tmp = tempfile::tempdir().expect("temp dir");
    let client = tenant.client().await;
    let evidence = Arc::new(
        DgraphEvidenceStore::open(client.clone())
            .await
            .expect("the evidence store opens"),
    );
    let graph = Arc::new(DgraphGraphStore::new(client.clone()));
    let cas = Arc::new(FileBlobStore::new(tmp.path().join("cas")).expect("the CAS"));
    let projection_frontier = Arc::new(
        DgraphProjectionFrontier::open(client.clone(), &tenant.namespace.to_string())
            .await
            .expect("the projection frontier opens"),
    );
    let stores = |scope: Option<DeploymentInventoryScope>| {
        Arc::new(KnowledgeStores {
            evidence: evidence.clone(),
            graph: graph.clone(),
            client: client.clone(),
            blob: cas.clone(),
            profiles: AdmissionProfileRegistry::new(vec![]),
            deployment_inventory: scope,
            projection_streams: Arc::new(
                hodei_artifacts_api::evidence_dgraph::ProjectionStreams::new(),
            ),
            projection_frontier: projection_frontier.clone(),
            presence: Arc::new(hodei_artifacts_api::deployment_collector::DeploymentPresence::new()),
        })
    };
    let scope = DeploymentInventoryScope {
        cluster: CLUSTER.to_string(),
        namespaces: vec!["fabric-dev".to_string()],
        ttl_secs: 600,
    };
    let base = || {
        AppState::from_composition_root(
            "test".to_string(),
            CompositionRoot::production(Arc::new(StubSchemaStorage), Arc::new(StubPolicyAdapter)),
        )
        .with_authorization(permit_all())
        .with_authenticator(Arc::new(TestAuthenticator))
    };
    Some(Mount {
        app: router_with(base().with_knowledge(stores(Some(scope)))),
        app_without_scope: router_with(base().with_knowledge(stores(None))),
        evidence,
        graph,
        cas,
        tenant,
        tmp,
    })
}

fn observation(
    name: &str,
    first: DateTime<Utc>,
    last: DateTime<Utc>,
    expires: DateTime<Utc>,
) -> DeploymentObservation {
    DeploymentObservation {
        schema: DEPLOYMENT_OBSERVATION_SCHEMA.to_string(),
        cluster: CLUSTER.to_string(),
        namespace: "fabric-dev".to_string(),
        kind: "Deployment".to_string(),
        name: name.to_string(),
        uid: format!("uid-{name}"),
        container: name.to_string(),
        desired_image: format!("127.0.0.1:32000/fabric-dev/{name}@sha256:{}", hex64('a')),
        effective_digest: format!("sha256:{}", hex64('a')),
        effective_image_id: format!("127.0.0.1:32000/fabric-dev/{name}@sha256:{}", hex64('a')),
        digest_provenance: DigestProvenance::PinnedInSpec,
        pod_names: vec![format!("{name}-abc")],
        generation: Some(3),
        resource_version: Some("991".to_string()),
        list_resource_version: Some("990".to_string()),
        deployment_revision: Some("7".to_string()),
        first_seen_at: first,
        last_seen_at: last,
        expires_at: expires,
        owner: DeploymentOwner {
            app_name: Some(name.to_string()),
            ..DeploymentOwner::default()
        },
        state: DeploymentObservationState::Observed,
    }
}

/// Admits one observation the way the pipeline holds it and asserts
/// its `DeployedAs` edge the way the projector writes it. Returns
/// the record identity and the content digest: the acceptance
/// names the support of a relation with the digest of the
/// evidence that said it (and the projector writes the evidence
/// node under that same digest), never with the derived record
/// identity.
async fn seed(mount: &Mount, observation: &DeploymentObservation) -> (EvidenceId, ContentDigest) {
    let subject = the_subject();
    let deployment = deployment_hrn(&observation.name);
    let bytes = observation.canonical_bytes();
    let digest = mount.cas.put(&bytes).await.expect("the content is stored");
    assert_eq!(digest, ContentDigest::of_bytes(&bytes));
    let record = EvidenceRecord::builder(
        EvidenceId::new(format!(
            "evd-deployment_observation-k8s-deployment-collector-{}-{}",
            observation.source_external_id(),
            digest
        )),
        subject.clone(),
    )
    .subjects(vec![subject.clone(), deployment.clone()])
    .evidence_type(EvidenceType::DeploymentObservation)
    .schema(
        DEPLOYMENT_OBSERVATION_SCHEMA,
        DEPLOYMENT_OBSERVATION_SCHEMA_VERSION,
    )
    .producer(Producer::new("connector", "k8s-deployment-collector").with_version("9.9"))
    .source(SourceRef::by_external_id(observation.source_external_id()))
    .content(ContentRef::by_digest(digest.clone()))
    .observed_at(observation.last_seen_at)
    .valid_from(observation.first_seen_at)
    .valid_to(observation.expires_at)
    .verification(EvidenceVerification::unverified())
    .normalization(Normalization::new("hodei-deployment-observation", "1.0.0"))
    .build();
    let evidence_id = mount
        .evidence
        .put(record)
        .await
        .expect("the evidence is stored");
    let now = Utc::now();
    let support = EvidenceId::new(digest.to_string());
    let changes = GraphChangeSet::empty()
        .with_node(GraphNode::new(
            evidence_hrn(&subject, &support),
            subject.clone(),
            NodeKind::Evidence,
            now,
        ))
        .with_node(GraphNode::new(
            subject.clone(),
            subject.clone(),
            NodeKind::Artifact,
            now,
        ))
        .with_node(GraphNode::new(
            deployment.clone(),
            subject.clone(),
            NodeKind::Deployment,
            now,
        ))
        .with_relation(GraphRelation::new(
            RelationType::DeployedAs,
            subject.clone(),
            deployment,
            subject,
            support,
            observation.last_seen_at,
        ));
    mount
        .graph
        .apply(changes)
        .await
        .expect("the edge is asserted");
    (evidence_id, digest)
}

async fn withdraw(mount: &Mount, deployment: &Hrn, support: &ContentDigest) {
    let subject = the_subject();
    let changes = GraphChangeSet::empty().with_withdrawal(GraphRelationWithdrawal::new(
        RelationType::DeployedAs,
        subject.clone(),
        deployment.clone(),
        subject,
        EvidenceId::new(support.to_string()),
        Utc::now(),
    ));
    mount
        .graph
        .apply(changes)
        .await
        .expect("the support is withdrawn");
}

async fn get(router: &axum::Router, subject: &Hrn, token: &str) -> (StatusCode, Value) {
    let encoded = subject.to_string().replace(':', "%3A").replace('/', "%2F");
    let response = router
        .clone()
        .oneshot(
            Request::builder()
                .method("GET")
                .uri(format!(
                    "/api/v1/runtime/observations?artifact_hrn={encoded}"
                ))
                .header("authorization", format!("Bearer {token}"))
                .body(Body::empty())
                .expect("request"),
        )
        .await
        .expect("the router answers");
    let status = response.status();
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .expect("body");
    let text = String::from_utf8(bytes.to_vec()).expect("utf8");
    (status, serde_json::from_str(&text).unwrap_or(Value::Null))
}

#[tokio::test]
async fn the_admitted_observations_project_over_the_real_stores() {
    let Some(mount) = mount().await else {
        return;
    };
    // The tenant guard keeps the namespace owned until the end.
    let _tenant = &mount.tenant;
    let subject = the_subject();
    let now = Utc::now();

    // Nothing admitted yet: honest empty, partial within the
    // configured inventory — absence is unknown, never a complete
    // empty — scope declared.
    let (status, body) = get(&mount.app, &subject, "alice").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["observations"], json!([]), "{body}");
    assert_eq!(body["coverage"], json!("partial"), "{body}");
    let missing = body["coverage_missing"]
        .as_array()
        .expect("the coverage reasons")
        .iter()
        .map(|reason| reason.as_str().expect("a reason"))
        .collect::<Vec<_>>();
    assert!(
        missing
            .iter()
            .any(|reason| reason.contains("absence is unknown, not observed-absent")),
        "the empty answer declares the unknown absence: {missing:?}"
    );
    assert_eq!(body["inventory_scope"]["cluster"], json!(CLUSTER), "{body}");
    assert_eq!(body["inventory_scope"]["ttl_secs"], json!(600), "{body}");

    // One live observation: digest, instants, deployment, TTL and
    // the accredited producer/projector facts travel.
    let live = observation(
        "controller",
        now - chrono::Duration::seconds(120),
        now - chrono::Duration::seconds(60),
        now + chrono::Duration::seconds(600),
    );
    let (live_record, live_digest) = seed(&mount, &live).await;
    let (status, body) = get(&mount.app, &subject, "alice").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["observation_count"], json!(1), "{body}");
    let entry = &body["observations"][0];
    assert_eq!(
        entry["effective_digest"],
        json!(live.effective_digest),
        "{body}"
    );
    assert_eq!(
        entry["first_seen_at"],
        json!(live.first_seen_at.to_rfc3339()),
        "{body}"
    );
    assert_eq!(
        entry["last_seen_at"],
        json!(live.last_seen_at.to_rfc3339()),
        "{body}"
    );
    assert_eq!(
        entry["expires_at"],
        json!(live.expires_at.to_rfc3339()),
        "{body}"
    );
    assert_eq!(entry["expired"], json!(false), "{body}");
    assert_eq!(entry["state"], json!("observed"), "{body}");
    assert_eq!(entry["cluster"], json!(CLUSTER), "{body}");
    assert_eq!(entry["namespace"], json!("fabric-dev"), "{body}");
    assert_eq!(entry["deployment_name"], json!("controller"), "{body}");
    assert_eq!(
        entry["producer"]["id"],
        json!("k8s-deployment-collector"),
        "{body}"
    );
    assert_eq!(
        entry["evidence_id"],
        json!(live_record.to_string()),
        "{body}"
    );
    assert_eq!(body["coverage"], json!("complete"), "{body}");

    // A second deployment whose TTL already ran out: declared
    // expired, still observed — never presented as withdrawn.
    let expired = observation(
        "sidecar",
        now - chrono::Duration::seconds(120),
        now - chrono::Duration::seconds(60),
        now - chrono::Duration::seconds(10),
    );
    seed(&mount, &expired).await;
    let (status, body) = get(&mount.app, &subject, "alice").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["observation_count"], json!(2), "{body}");
    let sidecar = body["observations"]
        .as_array()
        .expect("the observations")
        .iter()
        .find(|entry| entry["deployment_name"] == json!("sidecar"))
        .expect("the expired entry travels")
        .clone();
    assert_eq!(sidecar["expired"], json!(true), "{body}");
    assert_eq!(
        sidecar["state"],
        json!("observed"),
        "expiry is declared expired, never withdrawn: {body}"
    );

    // Withdrawing the live support removes its entry; the expired
    // one stays, declared expired.
    withdraw(&mount, &deployment_hrn("controller"), &live_digest).await;
    let (status, body) = get(&mount.app, &subject, "alice").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["observation_count"], json!(1), "{body}");
    assert_eq!(
        body["observations"][0]["deployment_name"],
        json!("sidecar"),
        "the withdrawn observation is out of the observed list: {body}"
    );

    // The same stores without a configured inventory: entries still
    // travel, but the answer is partial and says why — never a
    // complete empty, never a complete anything.
    let (status, body) = get(&mount.app_without_scope, &subject, "alice").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["observation_count"], json!(1), "{body}");
    assert_eq!(body["coverage"], json!("partial"), "{body}");
    assert_eq!(body["inventory_configured"], json!(false), "{body}");
    let missing = body["coverage_missing"]
        .as_array()
        .expect("the coverage reasons")
        .iter()
        .map(|reason| reason.as_str().expect("a reason"))
        .collect::<Vec<_>>();
    assert!(
        missing
            .iter()
            .any(|reason| reason.contains("deployment inventory not configured")),
        "the missing inventory is declared: {missing:?}"
    );

    // Another account's artifact: the same honest empty, its own
    // account declared, nothing of acme's travelling.
    let foreign = artifact_hrn(
        REGION,
        "globex",
        REPOSITORY,
        &ContentDigest::sha256(hex64('a')),
    );
    let (status, body) = get(&mount.app, &foreign, "alice").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["account"], json!(ACCOUNT), "{body}");
    assert_eq!(body["observations"], json!([]), "{body}");
    assert_eq!(
        body["coverage"],
        json!("partial"),
        "the foreign empty is partial, never complete: {body}"
    );
    let missing = body["coverage_missing"]
        .as_array()
        .expect("the coverage reasons")
        .iter()
        .map(|reason| reason.as_str().expect("a reason"))
        .collect::<Vec<_>>();
    assert!(
        missing
            .iter()
            .any(|reason| reason.contains("absence is unknown, not observed-absent")),
        "the foreign empty declares the same unknown absence: {missing:?}"
    );
}
