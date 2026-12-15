//! The storage plans, the placements and the resumable operations over
//! the REAL binding: the router, Cedar, the durable catalog over a real
//! Dgraph alpha, the location journal, and the operations registry over
//! the graph authority.
//!
//! One vertical, in order: the repository holds the asset its content
//! root references, the operator fixes the plan (judged by the executor
//! against the facts, nothing placed), the placement confirms plan and
//! version and the machinery copies, verifies and switches with the
//! origin intact, and the identity of every operation lives in the graph
//! authority -- so a fresh boot over the SAME authority reads the same
//! rows, repeats the same body into the same operation, and retakes what
//! the dead process said before anybody is answered.
//!
//! What each case proves:
//!
//! - `the_identity_survives_the_restart`: the plan said on one boot is
//!   readable on a fresh boot over the same authority, and the same body
//!   said again on the fresh boot is the SAME operation, never a second
//!   one.
//! - `a_row_said_and_never_run_is_retaken_before_the_first_answer`: an
//!   operation said and abandoned (the shape of a process that died
//!   after saying) is retaken by the fresh boot's recovery pass, in the
//!   SAME row, and finishes completed.
//! - `the_placement_moves_the_bytes_and_keeps_the_origin`: the confirmed
//!   plan drives the executor; the destination verifies the bytes by
//!   re-hash, the journal switches the reads, the origin copy stays byte
//!   for byte, and the result names the phases apart with
//!   `origin_retained` true.
//!
//! Gated on `HODEI_GRAPH_IT_ENDPOINT` (with `HODEI_REQUIRE_IT=1` a
//! missing harness fails instead of skipping); serialize with
//! `--test-threads=1`.

use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use axum::{
    Router,
    body::{Body, to_bytes},
    http::{Method, Request, StatusCode, header},
};
use chrono::Utc;
use hodei_artifacts_api::authorization::{AuthorizerPort, SharedAuthorizer};
use hodei_artifacts_api::config::InvestigationConfig;
use hodei_artifacts_api::gc::GcService;
use hodei_artifacts_api::operations::{OperationsAuthority, TERMINAL_RETENTION_SECS};
use hodei_artifacts_api::operations_dgraph::DgraphOperationLedger;
use hodei_artifacts_api::recovery::{Migrator, Relocator};
use hodei_artifacts_api::tiering::{TierConfig, TieringAdvisor, TieringConfig};
use hodei_artifacts_api::{AppConfig, BootstrapConfig, bootstrap, router::build_router};
use hodei_authz::cedar::CedarAuthorizer;
use hodei_authz::hrn_mapper::HrnCedarMapper;
use hodei_authz::{
    AccountId, AuthenticationError, Credentials, PrincipalAuthenticator, PrincipalClaims,
    PrincipalId,
};
use hodei_catalog::{
    CatalogReader, CatalogWriter, ContentLedger, DigestScope, LocationJournal, RepositoryConfig,
    RepositoryDescriptor, RepositoryFormat, RepositoryMode, repository_hrn,
};
use hodei_evidence::ContentDigest;
use hodei_graph_client::GraphClient;
use hodei_hub::blob::{BlobStore, FileBlobStore};
use serde_json::{Value, json};
use tempfile::TempDir;
use tower::ServiceExt;

#[path = "support/graph_profile.rs"]
mod graph_profile;
use graph_profile::GraphTenant;

const REGION: &str = "eu";
const ACCOUNT: &str = "acme";
const REPOSITORY: &str = "tiering-ops";
const BLOB: &[u8] = b"the storage operations vertical: the plan fixes, the placement moves\n";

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

fn cedar() -> Arc<dyn AuthorizerPort> {
    let account = ACCOUNT;
    Arc::new(SharedAuthorizer::new(Arc::new(
        CedarAuthorizer::from_policies_unchecked(
            &format!(
                r#"
permit(principal == Iam::User::"hrn:hodei:iam::{account}:User/alice",
       action in [Admin::Action::"AccessAdminApi",
                  Artifacts::Action::"UploadAsset", Artifacts::Action::"DownloadAsset",
                  Artifacts::Action::"ManageStorageTieringPlans",
                  Artifacts::Action::"PlaceStorageTiering",
                  Artifacts::Action::"ManageTrustReevaluation"],
       resource);
"#
            ),
            cedar_policy::Entities::empty(),
            Arc::new(HrnCedarMapper),
        )
        .expect("the policy parses"),
    )))
}

/// The ladder of the integration: a hot tier without conditions; the
/// placement opt-in is explicit.
fn the_advisor() -> Arc<TieringAdvisor> {
    let config = TieringConfig {
        cost_unit: "USD".to_string(),
        tiers: vec![TierConfig {
            name: "hot".to_string(),
            monthly_cost_micro_per_gib: 23_000_000,
            min_age_secs: 0,
            min_size_bytes: 0,
            max_references: None,
        }],
        max_digests: 200,
        max_rows: 10_000,
        max_response_bytes: 256 * 1024,
        timeout_secs: 20,
        max_concurrent: 4,
        placement_enabled: true,
        usage_guard: None,
    };
    Arc::new(TieringAdvisor::new(config).expect("the ladder validates"))
}

struct World {
    app_first: Router,
    app_fresh: Router,
    authority_first: Arc<OperationsAuthority>,
    authority_fresh: Arc<OperationsAuthority>,
    origin: Arc<FileBlobStore>,
    destination: Arc<FileBlobStore>,
    store: Arc<hodei_catalog_storage::DgraphCatalogStore>,
    #[allow(dead_code)]
    tenant: GraphTenant,
    #[allow(dead_code)]
    tmp: TempDir,
}

async fn mount() -> Option<World> {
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
    let origin = Arc::new(FileBlobStore::new(tmp.path().join("origin")).expect("the origin"));
    let destination =
        Arc::new(FileBlobStore::new(tmp.path().join("destination")).expect("the destination"));
    let ledger: Arc<dyn ContentLedger> = store.clone();
    let journal: Arc<dyn LocationJournal> = store.clone();
    let gc = Arc::new(
        GcService::new(ledger.clone(), origin.clone(), Duration::ZERO).expect("the GC service"),
    );
    let migrator = Arc::new(Migrator::new(
        origin.clone() as Arc<dyn hodei_hub::blob::BlobStore>,
        destination.clone() as Arc<dyn hodei_hub::blob::BlobStore>,
        1 << 20,
        1 << 21,
    ));
    let relocator = Arc::new(
        Relocator::new(
            origin.clone() as Arc<dyn hodei_hub::blob::BlobStore>,
            destination.clone() as Arc<dyn hodei_hub::blob::BlobStore>,
            journal,
            ledger,
            1 << 20,
        )
        .with_lease(Duration::from_secs(90)),
    );

    // The durable registry of the operations, over the SAME graph
    // authority both boots share.
    let client: Arc<GraphClient> = tenant.client().await;
    let ledger_operations = Arc::new(
        DgraphOperationLedger::open(client)
            .await
            .expect("the operations ledger opens"),
    );
    let authority_first = Arc::new(OperationsAuthority::over(ledger_operations.clone()));
    let authority_fresh = Arc::new(OperationsAuthority::over(ledger_operations.clone()));

    let investigation = InvestigationConfig::default();
    let build = |authority: Arc<OperationsAuthority>| {
        let state = state
            .clone()
            .with_catalog(reader.clone(), writer.clone())
            .with_content_store(origin.clone() as Arc<dyn hodei_hub::blob::BlobStore>)
            .with_gc(gc.clone())
            .with_migrator(migrator.clone())
            .with_relocator(relocator.clone())
            .with_tiering(the_advisor())
            .with_operations(authority)
            .with_investigation_limits(investigation.clone())
            .with_authenticator(Arc::new(TokenAuthenticator))
            .with_authorization(cedar());
        build_router(state, &config)
    };
    Some(World {
        app_first: build(authority_first.clone()),
        app_fresh: build(authority_fresh.clone()),
        authority_first,
        authority_fresh,
        origin,
        destination,
        store,
        tenant,
        tmp,
    })
}

/// The repository of the integration and the asset its content root
/// references, through the real catalog writer and the raw surface.
async fn seed(world: &World) -> String {
    let mut config = RepositoryConfig::new(DigestScope::Global);
    config.config_settings = json!({});
    world
        .store
        .create_repository(
            ACCOUNT,
            RepositoryDescriptor {
                hrn: repository_hrn("hodei", "artifacts", REGION, ACCOUNT, REPOSITORY),
                account: ACCOUNT.to_string(),
                repo_key: REPOSITORY.to_string(),
                format: RepositoryFormat::Raw,
                mode: RepositoryMode::Hosted,
                config,
                created_at: Utc::now(),
                updated_at: Utc::now(),
            },
        )
        .await
        .expect("the repository is seeded");
    let (status, body) = send(
        &world.app_first,
        &format!("/repository/{REPOSITORY}/the-asset"),
        "alice@acme",
        Method::PUT,
        BLOB.to_vec(),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::CREATED,
        "{}",
        String::from_utf8_lossy(&body)
    );
    ContentDigest::of_bytes(BLOB).to_string()
}

async fn send(
    app: &Router,
    uri: &str,
    token: &str,
    method: Method,
    body: Vec<u8>,
) -> (StatusCode, Vec<u8>) {
    let request = Request::builder()
        .method(method)
        .uri(uri)
        .header(header::HOST, "127.0.0.1")
        .header(header::AUTHORIZATION, format!("Bearer {token}"))
        .body(Body::from(body))
        .unwrap();
    let response = app.clone().oneshot(request).await.expect("a response");
    let status = response.status();
    let bytes = to_bytes(response.into_body(), usize::MAX).await.unwrap();
    (status, bytes.to_vec())
}

async fn post_json(app: &Router, uri: &str, token: &str, body: &Value) -> (StatusCode, Value) {
    let (status, bytes) = send(app, uri, token, Method::POST, body.to_string().into_bytes()).await;
    (
        status,
        serde_json::from_slice(&bytes).unwrap_or(Value::Null),
    )
}

async fn get_json(app: &Router, uri: &str, token: &str) -> (StatusCode, Value) {
    let (status, bytes) = send(app, uri, token, Method::GET, Vec::new()).await;
    (
        status,
        serde_json::from_slice(&bytes).unwrap_or(Value::Null),
    )
}

fn plan_body(digest: &str) -> Value {
    json!({
        "repository": REPOSITORY,
        "decisions": [{"digest": digest, "tier": "hot"}],
        "decided_by": "operator/alice"
    })
}

/// The identity survives the restart, and the same body is the same
/// operation ACROSS boots: what one boot said, a fresh boot over the
/// same authority reads, answers and deduplicates.
#[tokio::test]
async fn the_identity_survives_the_restart() {
    let Some(world) = mount().await else {
        return;
    };
    let digest = seed(&world).await;

    // The first boot says the plan.
    let (status, plan) = post_json(
        &world.app_first,
        "/api/v1/storage/tiering/plans",
        "alice@acme",
        &plan_body(&digest),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{plan}");
    assert_eq!(plan["state"], "completed");
    let id = plan["id"].as_str().expect("the identity").to_string();
    let version = plan["result"]["version"].as_u64().expect("the version");

    // A fresh boot over the SAME authority reads the same row.
    let (status, read) = get_json(
        &world.app_fresh,
        &format!("/api/v1/operations/{id}"),
        "alice@acme",
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{read}");
    assert_eq!(
        read["id"], id,
        "the row the fresh boot reads is the SAME operation"
    );
    assert_eq!(read["state"], "completed");
    assert_eq!(
        read["retention_secs"].as_u64(),
        Some(TERMINAL_RETENTION_SECS)
    );

    // The fresh boot answers the same body with the same operation.
    let (status, again) = post_json(
        &world.app_fresh,
        "/api/v1/storage/tiering/plans",
        "alice@acme",
        &plan_body(&digest),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{again}");
    assert_eq!(
        again["id"], id,
        "the same body is the same operation across boots"
    );
    assert_eq!(again["result"]["version"], version);

    // The discoverable read of the plans walks the SAME ledger: the
    // fresh authority lists the account's plans and names the said row,
    // with the repository it was said for.
    let listed = world
        .authority_fresh
        .list_by_kind(
            ACCOUNT,
            hodei_artifacts_api::operations::OperationKind::TieringPlan,
            25,
        )
        .await
        .expect("the account's plans list");
    assert_eq!(listed.len(), 1, "the one plan the account said");
    assert_eq!(listed[0].identity, id, "the list names the SAME operation");
    assert_eq!(
        listed[0].payload["repository"], REPOSITORY,
        "the list carries what the plan is about"
    );
}

/// An operation said and abandoned (the shape of a process that died
/// after saying) is retaken by the fresh boot's recovery pass BEFORE the
/// first answer: the SAME row finishes completed, and a second boot
/// finds it terminal.
#[tokio::test]
async fn a_row_said_and_never_run_is_retaken_before_the_first_answer() {
    let Some(world) = mount().await else {
        return;
    };
    let digest = seed(&world).await;

    // The dead process got as far as saying the plan.
    let (record, fresh) = world
        .authority_first
        .start(
            hodei_artifacts_api::operations::OperationKind::TieringPlan,
            ACCOUNT,
            "hrn:hodei:iam::acme:User/alice",
            plan_body(&digest),
            Utc::now(),
        )
        .await
        .expect("the row is said");
    assert!(fresh);
    let identity = record.identity.clone();

    // The fresh boot answers its first request: the recovery pass runs
    // before the answer, and the row is retaken in the SAME identity.
    let (status, read) = get_json(
        &world.app_fresh,
        &format!("/api/v1/operations/{identity}"),
        "alice@acme",
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{read}");
    assert_eq!(
        read["state"], "completed",
        "the retaken plan finished in its own row"
    );
    assert!(read["result"].is_object(), "the judgment is in the row");

    // The next boot finds it terminal: nothing is run twice.
    let (status, terminal) = get_json(
        &world.app_first,
        &format!("/api/v1/operations/{identity}"),
        "alice@acme",
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{terminal}");
    assert_eq!(terminal["state"], "completed");
    assert_eq!(terminal["id"], identity);
}

/// The confirmed plan drives the executor over the real machinery: the
/// destination verifies the bytes by re-hash, the journal switches the
/// reads, the origin stays byte for byte, and the result names the
/// phases apart with `origin_retained` true.
#[tokio::test]
async fn the_placement_moves_the_bytes_and_keeps_the_origin() {
    let Some(world) = mount().await else {
        return;
    };
    let digest = seed(&world).await;

    let (status, plan) = post_json(
        &world.app_first,
        "/api/v1/storage/tiering/plans",
        "alice@acme",
        &plan_body(&digest),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{plan}");
    let confirmation = json!({
        "repository": REPOSITORY,
        "plan": plan["id"],
        "plan_version": plan["result"]["version"],
    });
    let (status, placement) = post_json(
        &world.app_first,
        "/api/v1/placements",
        "alice@acme",
        &confirmation,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{placement}");
    let entry = &placement["result"]["entries"][0];
    assert_eq!(entry["outcome"], "placed", "{entry}");
    assert_eq!(entry["copy"], "copied");
    assert_eq!(entry["verify"], "verified");
    assert_eq!(entry["switch"], "switched");
    assert_eq!(placement["result"]["origin_retained"], true);

    // The effect, by modified storage: the destination now holds the
    // bytes, verified; the origin holds them still.
    let placed = world
        .destination
        .get(&ContentDigest::sha256(digest.trim_start_matches("sha256:")))
        .await
        .expect("the destination verifies the copy");
    assert_eq!(placed, BLOB);
    let original = world
        .origin
        .get(&ContentDigest::sha256(digest.trim_start_matches("sha256:")))
        .await
        .expect("the origin copy is intact");
    assert_eq!(original, BLOB, "a placement never retires the origin");

    // The operation the fresh boot reads says the same phases.
    let id = placement["id"].as_str().expect("the identity").to_string();
    let (status, read) = get_json(
        &world.app_fresh,
        &format!("/api/v1/operations/{id}"),
        "alice@acme",
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{read}");
    assert_eq!(read["result"]["entries"][0]["switch"], "switched");
}

/// A row a restart left behind whose work nobody here can retake is
/// DECLARED interrupted over the graph, with the reason it stands and
/// its dead lease released; the declaration stands on a second pass,
/// and the row is never readable as a success or a failure.
#[tokio::test]
async fn a_row_nobody_can_retake_is_declared_interrupted() {
    let Some(world) = mount().await else {
        return;
    };

    // The dead process got as far as saying the reevaluation.
    let (record, fresh) = world
        .authority_first
        .start(
            hodei_artifacts_api::operations::OperationKind::Reevaluation,
            ACCOUNT,
            "hrn:hodei:iam::acme:User/alice",
            json!({"repository": REPOSITORY}),
            Utc::now(),
        )
        .await
        .expect("the row is said");
    assert!(fresh, "the row is new");

    // A pass whose work answers nothing for the kind declares the row.
    let retaken = world
        .authority_fresh
        .resume(|_: &hodei_artifacts_api::operations::OperationRecord| None)
        .await
        .expect("the pass runs");
    assert_eq!(retaken, 0, "nothing was retaken");
    let standing = world
        .authority_fresh
        .read(&record.identity)
        .await
        .expect("the row is readable")
        .expect("the row is there");
    assert_eq!(
        standing.state,
        hodei_artifacts_api::operations::OperationState::Interrupted
    );
    let failure = standing
        .failure
        .expect("the declaration carries its reason");
    assert!(
        failure.reason.contains("no worker"),
        "the reason says why it stands: {}",
        failure.reason
    );
    assert_eq!(
        failure.retryable, None,
        "a declaration is not a retryable answer"
    );
    assert_eq!(standing.lease_owner, None, "the dead lease went");

    // The second pass finds the declaration standing: the row is not
    // re-marked and not read as work to do.
    let declared_at = standing.updated_at;
    let retaken = world
        .authority_fresh
        .resume(|_: &hodei_artifacts_api::operations::OperationRecord| None)
        .await
        .expect("the second pass runs");
    assert_eq!(retaken, 0);
    let standing = world
        .authority_fresh
        .read(&record.identity)
        .await
        .expect("the row is readable")
        .expect("the row is there");
    assert_eq!(
        standing.state,
        hodei_artifacts_api::operations::OperationState::Interrupted
    );
    assert_eq!(standing.updated_at, declared_at, "the row did not churn");
}
