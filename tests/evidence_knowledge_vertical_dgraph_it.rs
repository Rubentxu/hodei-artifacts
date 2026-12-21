//! The knowledge vertical, end to end, against the real Dgraph evidence
//! store, the real ledger, the real projected graph and the real router
//! with the real Cedar engine.
//!
//! One vertical, in order: the raw surface stores the content, the
//! producer profile of the verified principal admits it as evidence
//! with the server-fixed tenant, verification, normalization and
//! accredited relation, the projection carries the relation into the
//! graph, the bounded query walks it under limits with every edge
//! authorized on its own, and the citation each edge names resolves, by
//! the evidence detail read, to the very record the admission left at
//! the beginning.
//!
//! The projection is NOT invoked from this test (HSP-589): the
//! application boots through the real `bootstrap` composition, which
//! spawns the evidence projector with checkpointed frontier commits,
//! and the test only polls the query surface until the admitted
//! relation becomes visible. The mount below reuses the projector
//! registry and frontier the composition wired -- it swaps in the
//! test's producer profiles and identity doubles, never the
//! projection path.
//!
//! What each case proves:
//!
//! - `the_vertical_admits_projects_queries_and_resolves_the_citation`:
//!   the admission is `created` with the server-fixed verification and
//!   the described-by relation; the query returns the edge with the
//!   five dimensions named and measured; the citation of the edge
//!   resolves to the original record — same identity, same digest, the
//!   principal as the producer, and the accredited relation beside it.
//! - `the_query_paged_in_two_covers_exactly_what_the_whole_query_covers`:
//!   two admissions give two edges; the whole query and the two pages
//!   cover the SAME edges, without duplicates and without gaps, and the
//!   last page closes the answer.
//! - `every_returned_edge_is_authorized_and_the_question_is_not_the_answer`:
//!   a principal who may investigate the artifact but not the nodes it
//!   reaches gets a `200` with every edge held back and counted, and
//!   the node the held-back edge reached does not travel either: the
//!   edges are withheld per edge, the nodes travel only behind an
//!   allowed edge and their own decision, and the answer says so
//!   instead of returning them.
//! - `the_profile_and_the_gate_fail_closed`: a principal without the
//!   read action is `403`; a principal without an admission profile is
//!   `403`; a kind of evidence the profile does not admit is `403`; a
//!   foreign account's subject is the same `404` as a missing one.
//! - `a_read_without_a_credential_is_401_with_the_bearer_challenge`.
//! - `the_query_declares_projection_lag_until_the_projector_catches_up`
//!   (HSP-589 AC2): with the projector's registry disconnected, an
//!   admitted relation stays invisible and the query says why --
//!   checkpoint, ledger head and a positive lag, with the coverage
//!   declaring the projection behind instead of reading absence.
//! - `after_a_restart_the_projection_resumes_without_duplicating_facts`
//!   (HSP-589 AC3): a second boot on the same tenant and content
//!   resumes from the durable checkpoint -- the relation is still
//!   there exactly once, and a new admission projects exactly once.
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
use cedar_policy::Entities;
use chrono::Utc;
use hodei_artifacts_api::audit::InMemoryAuditSink;
use hodei_artifacts_api::authorization::{AuthorizerPort, SharedAuthorizer};
use hodei_artifacts_api::handlers::knowledge::KnowledgeStores;
use hodei_evidence::application::admission_profile::{
    AdmissionAllowance, AdmissionProfileRegistry, ProducerProfile,
};
use hodei_artifacts_api::trust::hrn::artifact_hrn;
use hodei_artifacts_api::{AppConfig, BootstrapConfig, bootstrap, router::build_router};
use hodei_authz::cedar::CedarAuthorizer;
use hodei_authz::hrn_mapper::HrnCedarMapper;
use hodei_authz::{
    AccountId, AuthenticationError, Credentials, PrincipalAuthenticator, PrincipalClaims,
    PrincipalId,
};
use hodei_catalog::{CatalogReader, CatalogWriter, DigestScope, RepositoryConfig,
    RepositoryDescriptor, RepositoryFormat, RepositoryMode, repository_hrn};
use hodei_evidence::application::projector::evidence_hrn as evidence_node_hrn;
use hodei_evidence::ContentDigest;
use hodei_evidence_storage::{
    DgraphEvidenceStore, DgraphGraphStore, DgraphProjectionFrontier,
};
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
const REPOSITORY: &str = "widgets";
/// The bytes the raw surface stores and every step of the vertical
/// speaks about.
const CONTENT: &[u8] = b"knowledge vertical artifact body\n";
const VERIFICATION: &str = "platform-digest";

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
            Entities::empty(),
            Arc::new(HrnCedarMapper),
        )
        .expect("the policy parses"),
    )))
}

/// The subject of the vertical, known before anything is stored: the
/// bytes are fixed, so their digest and their artifact name are too.
fn the_subject() -> Hrn {
    let digest = ContentDigest::of_bytes(CONTENT);
    artifact_hrn(REGION, ACCOUNT, REPOSITORY, &digest)
}

/// alice admits and reads everything. bob reads bytes but holds
/// neither the read action of the knowledge surface nor the admission.
/// carol may investigate ONE subject — the artifact — and nothing it
/// reaches. mallory belongs to another account and holds everything in
/// hers.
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
permit(principal == Iam::User::"hrn:hodei:iam::{ACCOUNT}:User/bob",
       action in [Artifacts::Action::"UploadAsset", Artifacts::Action::"DownloadAsset"],
       resource);
permit(principal == Iam::User::"hrn:hodei:iam::{ACCOUNT}:User/carol",
       action == Artifacts::Action::"Investigate",
       resource == {artifact_entity});
permit(principal == Iam::User::"hrn:hodei:iam::other:User/mallory",
       action in [Artifacts::Action::"UploadAsset", Artifacts::Action::"DownloadAsset",
                  Artifacts::Action::"IngestExecutionReceipt",
                  Artifacts::Action::"Investigate"],
       resource);
"#
    )
}

struct Vertical {
    app: Router,
    #[allow(dead_code)]
    cas: Arc<FileBlobStore>,
    #[allow(dead_code)]
    audit: Arc<InMemoryAuditSink>,
    #[allow(dead_code)]
    tmp: TempDir,
    #[allow(dead_code)]
    tenant: GraphTenant,
}

async fn mount() -> Option<Vertical> {
    mount_connected(true).await
}

/// Boots the application the way the product does for this tenant:
/// through the real `bootstrap` graph profile, which wires the
/// evidence stores AND spawns the evidence projector (HSP-589). The
/// mount then swaps only the test doubles -- catalog read/write over
/// the tenant, the CAS the raw surface writes, the token
/// authenticator and Cedar bundle, and alice's producer profiles --
/// reusing the projector registry and frontier the composition
/// spawned, so the projection path under test is the product's.
///
/// With `connected` false the knowledge stores get a fresh registry
/// nobody drains: admissions land in the ledger and stay unprojected,
/// which is the state the AC2 lag case needs deterministically.
async fn mount_connected(connected: bool) -> Option<Vertical> {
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
    let cas_dir = tmp.path().join("cas");
    Some(mount_on(tenant, tmp, cas_dir, connected).await)
}

/// One boot of the vertical on an existing tenant and CAS directory:
/// the restart case boots a second time here (HSP-589 AC3).
async fn mount_on(
    tenant: GraphTenant,
    tmp: TempDir,
    cas_dir: std::path::PathBuf,
    connected: bool,
) -> Vertical {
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

    // The projector the composition spawned: same registry, same
    // frontier. Disconnected mounts leave both behind and wire their
    // own undrained pair instead.
    let wired = state.knowledge().expect("bootstrap wires the knowledge surface");
    let (projection_streams, projection_frontier) = if connected {
        (wired.projection_streams.clone(), wired.projection_frontier.clone())
    } else {
        let client = tenant.client().await;
        let frontier = Arc::new(
            DgraphProjectionFrontier::open(client, &tenant.namespace.to_string())
                .await
                .expect("the projection frontier opens"),
        );
        (
            Arc::new(hodei_artifacts_api::evidence_dgraph::ProjectionStreams::new()),
            frontier,
        )
    };

    let store = Arc::new(tenant.catalog_store().await);
    let reader: Arc<dyn CatalogReader> = store.clone();
    let writer: Arc<dyn CatalogWriter> = store.clone();
    let cas = Arc::new(FileBlobStore::new(&cas_dir).expect("the CAS"));
    let audit = Arc::new(InMemoryAuditSink::new());
    let content: Arc<dyn hodei_hub::blob::BlobStore> = cas.clone();
    let state = state
        .with_catalog(reader, writer)
        .with_content_store(content)
        .with_audit_sink(audit.clone())
        .with_authenticator(Arc::new(TokenAuthenticator))
        .with_authorization(cedar(&policy()));

    let client = tenant.client().await;
    let evidence = Arc::new(
        DgraphEvidenceStore::open(client.clone())
            .await
            .expect("the evidence store opens"),
    );
    // The deployment names its producers on purpose: alice admits sbom
    // and scan-result evidence, both with the verification the server
    // performs over the stored bytes and the described-by relation.
    let profiles = AdmissionProfileRegistry::new(vec![ProducerProfile {
        principal: format!("hrn:hodei:iam::{ACCOUNT}:User/alice"),
        allowances: vec![
            AdmissionAllowance::platform_verified(hodei_evidence::EvidenceType::Sbom),
            AdmissionAllowance::platform_verified(hodei_evidence::EvidenceType::ScanResult),
        ],
    }]);
    let knowledge = Arc::new(KnowledgeStores {
        evidence: evidence.clone(),
        graph: Arc::new(DgraphGraphStore::new(client.clone())),
        client: client.clone(),
        blob: cas.clone(),
        profiles,
        deployment_inventory: None,
        projection_streams,
        projection_frontier,
        presence: Arc::new(hodei_artifacts_api::deployment_collector::DeploymentPresence::new()),
    });
    let app = build_router(state.with_knowledge(knowledge), &config);
    Vertical {
        app,
        cas,
        audit,
        tmp,
        tenant,
    }
}

/// Seeds a hosted raw repository, the way every graph IT of the
/// account does.
async fn seed_repository(v: &Vertical, key: &str) {
    let store = v.tenant.catalog_store().await;
    store
        .create_repository(
            ACCOUNT,
            RepositoryDescriptor {
                hrn: repository_hrn("hodei", "artifacts", REGION, ACCOUNT, key),
                account: ACCOUNT.to_string(),
                repo_key: key.to_string(),
                format: RepositoryFormat::Raw,
                mode: RepositoryMode::Hosted,
                config: RepositoryConfig::new(DigestScope::Global),
                created_at: Utc::now(),
                updated_at: Utc::now(),
            },
        )
        .await
        .expect("the repository is seeded");
}

/// Stores the content of the vertical by the raw surface, so it is
/// already stored when the admission offers it.
async fn store_content(v: &Vertical, key: &str, path: &str) -> StatusCode {
    let (status, _) = send(
        &v.app,
        Method::PUT,
        &format!("/repository/{key}/{path}"),
        Some(&format!("alice@{ACCOUNT}")),
        CONTENT.to_vec(),
    )
    .await;
    status
}

/// Admits the stored content through the profile of alice.
async fn admit(
    v: &Vertical,
    key: &str,
    path: &str,
    evidence_type: &str,
    token: &str,
) -> (StatusCode, Value) {
    let body = json!({
        "repository": key,
        "path": path,
        "evidence_type": evidence_type,
    });
    send_json(
        &v.app,
        Method::POST,
        "/api/v1/evidence/admissions",
        Some(token),
        body,
    )
    .await
}

/// Waits until the projector the composition spawned has carried the
/// admitted relations into the graph, observed only through the query
/// surface (HSP-589 AC1): the test never projects by hand. Between
/// passes the answer may still declare its projection lag; the wait
/// ends on the relation itself, with the lag settled at zero.
async fn wait_visible(v: &Vertical, subject: &Hrn, expected_total: usize) -> Value {
    let token = format!("alice@{ACCOUNT}");
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(60);
    loop {
        let (status, answer) = query(
            v,
            Some(&token),
            json!({ "subject": subject.to_string(), "page_size": 500 }),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{answer}");
        let total = answer["total_edges"].as_u64().unwrap_or(0) as usize;
        if total >= expected_total && answer["projection_lag"] == json!(0) {
            return answer;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "the projector never made {expected_total} edge(s) visible for {subject}: {answer}"
        );
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
    }
}

async fn query(
    v: &Vertical,
    token: Option<&str>,
    body: Value,
) -> (StatusCode, Value) {
    send_json(
        &v.app,
        Method::POST,
        "/api/v1/knowledge/query",
        token,
        body,
    )
    .await
}

async fn evidence_detail(v: &Vertical, token: Option<&str>, id: &str) -> (StatusCode, Value) {
    let (status, bytes) = send(
        &v.app,
        Method::GET,
        &format!("/api/v1/evidence/{}", percent_encode(id)),
        token,
        Vec::new(),
    )
    .await;
    (status, json_of(&bytes))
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

/// Every byte that is not an unreserved path character is
/// percent-encoded, so an identifier full of separators stays one
/// segment of the route.
fn percent_encode(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for byte in text.as_bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' => {
                out.push(*byte as char)
            }
            other => out.push_str(&format!("%{other:02X}")),
        }
    }
    out
}

/// The edges of a query answer, as the (relation, from, to, evidence)
/// tuples the order of the answer uses.
fn edges_of(answer: &Value) -> Vec<String> {
    answer["edges"]
        .as_array()
        .map(|edges| {
            edges
                .iter()
                .map(|edge| {
                    format!(
                        "{}|{}|{}|{}",
                        edge["relation"].as_str().unwrap_or(""),
                        edge["from"].as_str().unwrap_or(""),
                        edge["to"].as_str().unwrap_or(""),
                        edge["evidence_id"].as_str().unwrap_or(""),
                    )
                })
                .collect()
        })
        .unwrap_or_default()
}

/// `admite → proyecta → consulta → cita`: the citation the query's
/// edge names resolves, by the evidence detail, to the record the
/// admission left at the beginning.
#[tokio::test]
async fn the_vertical_admits_projects_queries_and_resolves_the_citation() {
    let Some(v) = mount().await else { return };
    seed_repository(&v, REPOSITORY).await;
    assert_eq!(
        store_content(&v, REPOSITORY, "app.bin").await,
        StatusCode::CREATED,
        "the content is stored by the raw surface"
    );

    // ADMITE: the profile of alice admits the sbom kind with the
    // verification the server fixes and the relation it accredits.
    let (status, admitted) = admit(&v, REPOSITORY, "app.bin", "sbom", &format!("alice@{ACCOUNT}")).await;
    assert_eq!(status, StatusCode::CREATED, "{admitted}");
    assert_eq!(admitted["result"], "created");
    let evidence_id = admitted["evidence_id"].as_str().expect("the evidence id").to_string();
    assert_eq!(admitted["verification"]["status"], "VERIFIED");
    assert_eq!(admitted["verification"]["method"], VERIFICATION);
    assert_eq!(admitted["accredited_relation"], "described_by");

    // The same delivery twice is the acceptance that already exists.
    let (status, again) = admit(&v, REPOSITORY, "app.bin", "sbom", &format!("alice@{ACCOUNT}")).await;
    assert_eq!(status, StatusCode::OK, "{again}");
    assert_eq!(again["result"], "already_accepted");
    assert_eq!(again["evidence_id"], json!(evidence_id));

    // PROYECTA (HSP-589): the projector the composition spawned
    // carries the accepted claim into the graph on its own; this test
    // never invokes a projection pass, it only observes the query.
    wait_visible(&v, &the_subject(), 1).await;

    // CONSULTA: the bounded walk returns the edge, and the five
    // dimensions are named and measured.
    let subject = the_subject();
    let (status, answer) = query(
        &v,
        Some(&format!("alice@{ACCOUNT}")),
        json!({ "subject": subject.to_string() }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{answer}");
    // The projector has caught up in full: the answer carries its
    // position and the lag is settled (HSP-589 AC2).
    assert_eq!(answer["projection_lag"], json!(0), "{answer}");
    assert!(answer["projection_checkpoint"].is_number(), "{answer}");
    assert!(answer["projection_head"].is_number(), "{answer}");
    assert!(
        answer["coverage"].is_object()
            && answer["authenticity"].is_object()
            && answer["contradiction"].is_object()
            && answer["freshness"].is_object()
            && answer["read_set"].is_object(),
        "the five dimensions travel separated and named: {answer}"
    );
    // HSP-475: no DeployedAs edge was admitted for this subject and
    // no deployment inventory is configured, so the coverage of the
    // deployment question stays partial and says why, even though
    // the graph walk itself was complete.
    assert_eq!(answer["coverage"]["state"], "partial");
    let deployment_missing = answer["coverage"]["coverage"]["partial"]["missing"]
        .as_array()
        .expect("the coverage names what it did not cover");
    assert!(
        deployment_missing
            .iter()
            .any(|reason| reason.as_str().unwrap_or_default().contains("not configured")),
        "the missing deployment inventory is declared: {answer}"
    );
    assert_eq!(answer["coverage"]["subject_projected"], true);
    assert_eq!(answer["authenticity"]["state"], "measured");
    assert_eq!(answer["authenticity"]["accredited_edges"], 1);
    assert_eq!(answer["contradiction"]["state"], "measured");
    assert_eq!(answer["freshness"]["state"], "measured");
    assert!(
        !answer["read_set"]["read_set"]["stamps"].as_array().unwrap_or(&Vec::new()).is_empty(),
        "the manifest of the reads is stamped: {answer}"
    );
    let edges = edges_of(&answer);
    assert_eq!(edges.len(), 1, "{answer}");
    assert!(edges[0].starts_with("described_by|"), "{edges:?}");
    let nodes = answer["nodes"].as_array().expect("the answer carries the nodes");
    assert_eq!(nodes.len(), 1, "{answer}",);
    assert_eq!(
        nodes[0]["id"],
        answer["edges"][0]["to"],
        "the node the allowed edge reached is the one that travels"
    );
    let cited = answer["edges"][0]["evidence_id"].as_str().unwrap().to_string();
    assert_eq!(cited, evidence_id, "the edge names the admitted record");

    // CITA: the citation resolves to the ORIGINAL record: same
    // identity, same digest, the principal as the producer, the
    // server-fixed verification, and the accredited relation beside
    // it.
    let (status, detail) = evidence_detail(&v, Some(&format!("alice@{ACCOUNT}")), &cited).await;
    assert_eq!(status, StatusCode::OK, "{detail}");
    assert_eq!(detail["evidence_id"], json!(evidence_id));
    assert_eq!(detail["subject"], json!(subject.to_string()));
    assert_eq!(
        detail["content_digest"],
        json!(ContentDigest::of_bytes(CONTENT).to_string()),
        "the original content, by its digest"
    );
    assert_eq!(detail["producer"]["kind"], "principal");
    assert_eq!(
        detail["producer"]["id"],
        json!(format!("hrn:hodei:iam::{ACCOUNT}:User/alice")),
        "the principal who admitted it is the producer of the record"
    );
    assert_eq!(detail["verification"]["status"], "VERIFIED");
    assert_eq!(detail["verification"]["method"], VERIFICATION);
    assert_eq!(detail["normalization"]["normalizer"], "hodei-admission");
    let relations = detail["relations_accredited"].as_array().expect("the relations");
    assert_eq!(relations.len(), 1, "{detail}");
    assert_eq!(relations[0]["relation"], "described_by");
    assert_eq!(
        relations[0]["to"],
        json!(evidence_node_hrn(&subject, &hodei_evidence::EvidenceId::new(evidence_id.clone())).to_string()),
        "the relation the graph holds is the one the admission accredited"
    );
}

/// A query split in two pages covers EXACTLY what the whole query
/// covers: no duplicates, no gaps, and the last page closes the
/// answer.
#[tokio::test]
async fn the_query_paged_in_two_covers_exactly_what_the_whole_query_covers() {
    let Some(v) = mount().await else { return };
    let repo = "paged";
    seed_repository(&v, repo).await;
    assert_eq!(store_content(&v, repo, "app.bin").await, StatusCode::CREATED);
    let (status, first) = admit(&v, repo, "app.bin", "sbom", &format!("alice@{ACCOUNT}")).await;
    assert_eq!(status, StatusCode::CREATED, "{first}");
    let (status, second) = admit(&v, repo, "app.bin", "scan_result", &format!("alice@{ACCOUNT}")).await;
    assert_eq!(status, StatusCode::CREATED, "{second}");
    assert_ne!(
        first["evidence_id"], second["evidence_id"],
        "two kinds are two claims about the same content"
    );
    wait_visible(
        &v,
        &artifact_hrn(REGION, ACCOUNT, repo, &ContentDigest::of_bytes(CONTENT)),
        2,
    )
    .await;

    let subject = artifact_hrn(REGION, ACCOUNT, repo, &ContentDigest::of_bytes(CONTENT));
    let token = format!("alice@{ACCOUNT}");
    let (status, whole) = query(
        &v,
        Some(&token),
        json!({ "subject": subject.to_string(), "page_size": 500 }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{whole}");
    let all = edges_of(&whole);
    assert_eq!(all.len(), 2, "{whole}");

    let (status, page_one) = query(
        &v,
        Some(&token),
        json!({ "subject": subject.to_string(), "page_size": 1 }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{page_one}");
    let one = edges_of(&page_one);
    assert_eq!(one.len(), 1, "{page_one}");
    let cursor = page_one["next_cursor"].as_str().expect("edges are left").to_string();

    let (status, page_two) = query(
        &v,
        Some(&token),
        json!({ "subject": subject.to_string(), "page_size": 1, "cursor": cursor }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{page_two}");
    let two = edges_of(&page_two);
    assert_eq!(two.len(), 1, "{page_two}");
    assert!(
        page_two["next_cursor"].is_null(),
        "the last page closes the answer: {page_two}"
    );

    let mut paged = one;
    paged.extend(two);
    paged.sort();
    let mut sorted_all = all.clone();
    sorted_all.sort();
    assert_eq!(
        paged, sorted_all,
        "the two pages cover the whole exactly once, without duplicates and without gaps"
    );
}

/// The authorization of the question is not the authorization of the
/// answer: a principal who may investigate the artifact but nothing it
/// reaches gets every edge held back, and the count says so.
#[tokio::test]
async fn every_returned_edge_is_authorized_and_the_question_is_not_the_answer() {
    let Some(v) = mount().await else { return };
    seed_repository(&v, REPOSITORY).await;
    assert_eq!(store_content(&v, REPOSITORY, "app.bin").await, StatusCode::CREATED);
    let (status, admitted) = admit(&v, REPOSITORY, "app.bin", "sbom", &format!("alice@{ACCOUNT}")).await;
    assert_eq!(status, StatusCode::CREATED, "{admitted}");
    wait_visible(&v, &the_subject(), 1).await;

    let subject = the_subject();
    let (status, answer) = query(
        &v,
        Some("carol@acme"),
        json!({ "subject": subject.to_string() }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{answer}");
    assert!(
        edges_of(&answer).is_empty(),
        "carol may investigate the subject, but not the node the edge reaches"
    );
    assert_eq!(answer["withheld_edges"], 1, "{answer}");
    assert_eq!(answer["total_edges"], 0);
    assert!(
        answer["nodes"]
            .as_array()
            .expect("the answer carries the nodes")
            .is_empty(),
        "the node the held-back edge reached does not travel either: the walk's visit is not a permission: {answer}"
    );

    // The citation of a withheld edge is its own decision on its own
    // resource: the record speaks about the subject, and carol may
    // investigate the subject, so the citation resolves for her —
    // the withheld edge never leaked through it either way.
    let cited = admitted["evidence_id"].as_str().unwrap();
    let (status, detail) = evidence_detail(&v, Some("carol@acme"), cited).await;
    assert_eq!(status, StatusCode::OK, "{detail}");
    assert_eq!(detail["evidence_id"], json!(cited));
}

/// The profile and the gate fail closed: no action is `403`, no
/// profile is `403`, a kind the profile does not admit is `403`, and a
/// foreign account's subject is the same `404` as a missing one.
#[tokio::test]
async fn the_profile_and_the_gate_fail_closed() {
    let Some(v) = mount().await else { return };
    seed_repository(&v, REPOSITORY).await;
    assert_eq!(store_content(&v, REPOSITORY, "app.bin").await, StatusCode::CREATED);
    let subject = the_subject();

    // bob holds no read action of the knowledge surface.
    let (status, _) = query(
        &v,
        Some("bob@acme"),
        json!({ "subject": subject.to_string() }),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);

    // bob holds no admission action either.
    let (status, _) = admit(&v, REPOSITORY, "app.bin", "sbom", "bob@acme").await;
    assert_eq!(status, StatusCode::FORBIDDEN);

    // alice is a producer, but the profile does not admit this kind.
    let (status, body) = admit(&v, REPOSITORY, "app.bin", "vex", &format!("alice@{ACCOUNT}")).await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");

    // mallory holds everything in her account, and the subject of
    // another account is the same absence as a missing one.
    let (status, _) = query(
        &v,
        Some("mallory@other"),
        json!({ "subject": subject.to_string() }),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let (status, _) = admit(&v, REPOSITORY, "app.bin", "sbom", "mallory@other").await;
    assert_eq!(status, StatusCode::FORBIDDEN, "the repository is not hers: the gate refuses before the stores answer");
}

/// A read without a credential is `401`, with the bearer challenge the
/// surface itself answers with.
#[tokio::test]
async fn a_read_without_a_credential_is_401_with_the_bearer_challenge() {
    let Some(v) = mount().await else { return };
    let (status, bytes, headers) = send_with_headers(
        &v.app,
        Method::GET,
        &format!("/api/v1/evidence/{}", percent_encode("evd-absent")),
        None,
        Vec::new(),
    )
    .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    assert_eq!(
        headers,
        Some("Bearer".to_string()),
        "the handler authenticates by itself, so the challenge is declared"
    );
    let body = String::from_utf8_lossy(&bytes);
    assert!(body.contains("unauthenticated"), "{body}");

    let (status, _, _) = send_with_headers(
        &v.app,
        Method::POST,
        "/api/v1/knowledge/query",
        None,
        br#"{"subject":"hrn:hodei:artifacts:eu:acme:artifact/x"}"#.to_vec(),
    )
    .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
}

/// HSP-589 AC2: while the projector has not caught up, the query
/// declares the lag instead of reading an empty graph as an absence.
/// The mount wires a registry nobody drains, so the admission is
/// durable in the ledger and deterministically unprojected.
#[tokio::test]
async fn the_query_declares_projection_lag_until_the_projector_catches_up() {
    let Some(v) = mount_connected(false).await else { return };
    seed_repository(&v, REPOSITORY).await;
    assert_eq!(store_content(&v, REPOSITORY, "app.bin").await, StatusCode::CREATED);
    let (status, admitted) = admit(&v, REPOSITORY, "app.bin", "sbom", &format!("alice@{ACCOUNT}")).await;
    assert_eq!(status, StatusCode::CREATED, "{admitted}");

    let subject = the_subject();
    let (status, answer) = query(
        &v,
        Some(&format!("alice@{ACCOUNT}")),
        json!({ "subject": subject.to_string() }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{answer}");
    assert!(
        edges_of(&answer).is_empty(),
        "nothing was projected: {answer}"
    );
    let lag = answer["projection_lag"].as_u64().expect("the lag is declared");
    assert!(lag > 0, "the delivery is ahead of the projection: {answer}");
    assert!(
        answer["projection_head"].is_number(),
        "the delivered head is named: {answer}"
    );
    let missing = answer["coverage"]["coverage"]["partial"]["missing"]
        .as_array()
        .expect("the coverage names what it did not cover");
    assert!(
        missing
            .iter()
            .any(|reason| reason.as_str().unwrap_or_default().contains("projection behind")),
        "the coverage declares the lag in words: {answer}"
    );
}

/// HSP-589 AC3: a restart resumes from the durable checkpoint. The
/// relation admitted before the restart is still there exactly once
/// -- no duplicated fact, no replay -- its citation still resolves,
/// and a new admission after the restart projects exactly once.
#[tokio::test]
async fn after_a_restart_the_projection_resumes_without_duplicating_facts() {
    let Some(first) = mount().await else { return };
    seed_repository(&first, REPOSITORY).await;
    assert_eq!(
        store_content(&first, REPOSITORY, "app.bin").await,
        StatusCode::CREATED
    );
    let (status, admitted) = admit(&first, REPOSITORY, "app.bin", "sbom", &format!("alice@{ACCOUNT}")).await;
    assert_eq!(status, StatusCode::CREATED, "{admitted}");
    let subject = the_subject();
    let before = wait_visible(&first, &subject, 1).await;
    assert_eq!(edges_of(&before).len(), 1, "{before}");
    let cited_before = before["edges"][0]["evidence_id"].as_str().unwrap().to_string();

    // The restart: a fresh boot on the same tenant namespace and the
    // same content store. The first boot's projector loop may still
    // be alive in this process; the frontier serializes both on the
    // same checkpoint, which is part of what is being proven.
    let locator = first.tenant.locator();
    let tenant = GraphTenant::from_locator(&locator).expect("the tenant locator resolves");
    let cas_dir = first.tmp.path().join("cas");
    let second = mount_on(tenant, tempfile::tempdir().expect("temp dir"), cas_dir, true).await;

    let (status, after) = query(
        &second,
        Some(&format!("alice@{ACCOUNT}")),
        json!({ "subject": subject.to_string(), "page_size": 500 }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{after}");
    assert_eq!(
        edges_of(&after),
        edges_of(&before),
        "the restart neither lost nor duplicated the projected relation: {after}"
    );
    assert_eq!(after["total_edges"], json!(1), "{after}");
    assert_eq!(after["projection_lag"], json!(0), "{after}");

    let (status, detail) = evidence_detail(&second, Some(&format!("alice@{ACCOUNT}")), &cited_before).await;
    assert_eq!(status, StatusCode::OK, "{detail}");
    assert_eq!(detail["evidence_id"], json!(cited_before));

    // A new admission after the restart projects exactly once more:
    // two edges, distinct, no replay of the first.
    let (status, second_admission) = admit(&second, REPOSITORY, "app.bin", "scan_result", &format!("alice@{ACCOUNT}")).await;
    assert_eq!(status, StatusCode::CREATED, "{second_admission}");
    let settled = wait_visible(&second, &subject, 2).await;
    let edges = edges_of(&settled);
    assert_eq!(edges.len(), 2, "{settled}");
    let mut distinct = edges.clone();
    distinct.sort();
    distinct.dedup();
    assert_eq!(distinct.len(), 2, "no fact was projected twice: {settled}");
    assert!(
        edges.iter().any(|edge| edge.contains(&cited_before)),
        "the pre-restart citation still sustains its edge: {settled}"
    );
}

async fn send_with_headers(
    app: &Router,
    method: Method,
    uri: &str,
    token: Option<&str>,
    body: Vec<u8>,
) -> (StatusCode, Vec<u8>, Option<String>) {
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
    let challenge = response
        .headers()
        .get(header::WWW_AUTHENTICATE)
        .map(|value| value.to_str().expect("the header is text").to_string());
    let bytes = to_bytes(response.into_body(), usize::MAX).await.unwrap();
    (status, bytes.to_vec(), challenge)
}
