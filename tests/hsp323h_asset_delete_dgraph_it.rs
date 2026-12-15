//! HSP-323 slice 7 (origin HSP-113 AC3): deleting an asset keeps the search, the
//! download and the garbage collection consistent, through the real router over
//! the real Dgraph catalog, the real Cedar engine, the real GC service and the
//! real file CAS. Every test owns an ACL namespace.
//!
//! What this suite proves (each case is a behaviour of
//! `DELETE /repository/{repository}/{*path}`):
//!
//! - after a deletion the path is gone from the search and from the download,
//!   the blob is left in the CAS for the collector, and the collector reclaims
//!   it only when nothing else names it: a dependency freeze (a hold) keeps the
//!   bytes of what it pinned and releasing the freeze hands them back; the
//!   control is a path that was not deleted, whose bytes are never touched;
//! - without the dedicated Cedar action `DeleteAsset` there is no deletion
//!   (403, audited) and the asset is still found and served;
//! - another account's repository is the same 404 as one that never existed,
//!   nothing of the owner changes and the stranger's search is byte-identical
//!   before and after the owner deletes (no name, no total, no timing field);
//! - repeating a deletion is harmless (`deleted: false`, no new audit fact), a
//!   path can be published again and deleted again, and the history of a path
//!   replaced under `raw.replace: allow` goes with it;
//! - a store failure is closed: the deletion answers 503 and nothing is hidden;
//! - promotion and re-evaluation (grant and revoke in the trust ledger) are
//!   reflected by the search of a trusted repository at once, and a deleted
//!   asset stays gone even when a grant is still active.
//!
//! Gated on `HODEI_GRAPH_IT_ENDPOINT` (with `HODEI_REQUIRE_IT=1` a missing
//! harness fails instead of skipping); serialize with `--test-threads=1`.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use async_trait::async_trait;
use axum::{
    Router,
    body::{Body, to_bytes},
    http::{Method, Request, StatusCode, header},
};
use cedar_policy::Entities;
use chrono::Utc;
use hodei_artifacts_api::audit::{AuditResult, InMemoryAuditSink};
use hodei_artifacts_api::authorization::{AuthorizerPort, SharedAuthorizer};
use hodei_artifacts_api::gc::GcService;
use hodei_artifacts_api::{AppConfig, BootstrapConfig, bootstrap, router::build_router};
use hodei_authz::cedar::CedarAuthorizer;
use hodei_authz::hrn_mapper::HrnCedarMapper;
use hodei_authz::{
    AccountId, AuthenticationError, Credentials, PrincipalAuthenticator, PrincipalClaims,
    PrincipalId,
};
use hodei_catalog::{
    AssetDeletion, AssetRecord, CatalogError, CatalogReader, CatalogSearch, CatalogWriter,
    ContentLedger, DigestScope, HoldScope, MutableTag, PackageCoordinates, Publication,
    PublishOutcome, RepositoryConfig, RepositoryDescriptor, RepositoryFormat, RepositoryMode,
    TrustGrant, TrustLedger, repository_hrn,
};
use hodei_catalog_storage::DgraphCatalogStore;
use hodei_evidence::ContentDigest;
use hodei_hub::blob::{BlobStore, FileBlobStore};
use hodei_trust_policy_storage::DgraphTrustStore;
use serde_json::{Value, json};
use tempfile::TempDir;
use tower::ServiceExt;

#[path = "support/graph_profile.rs"]
mod graph_profile;
use graph_profile::GraphTenant;

const ACCOUNT: &str = "acme";
const OTHER: &str = "other";

/// Without the harness the suite skips, unless the run demands it.
fn harness_available() -> bool {
    if graph_profile::endpoint().is_some() {
        return true;
    }
    assert!(
        std::env::var("HODEI_REQUIRE_IT").as_deref() != Ok("1"),
        "HODEI_REQUIRE_IT=1 but HODEI_GRAPH_IT_ENDPOINT is not set: a skipped IT is a false green"
    );
    eprintln!("SKIP: HODEI_GRAPH_IT_ENDPOINT is not set");
    false
}

/// Tokens are `<user>@<account>`; the service derives the account from the
/// verified principal.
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

/// alice: reads, publishes, deletes and operates freezes. bob can read and
/// publish but does NOT hold `DeleteAsset`. mallory belongs to another account
/// and holds the deletion in hers.
fn policy() -> String {
    format!(
        r#"
permit(principal == Iam::User::"hrn:hodei:iam::{ACCOUNT}:User/alice",
       action in [Artifacts::Action::"UploadAsset", Artifacts::Action::"DownloadAsset",
                  Artifacts::Action::"DeleteAsset",
                  Artifacts::Action::"ManageDependencyFreeze"],
       resource);
permit(principal == Iam::User::"hrn:hodei:iam::{ACCOUNT}:User/bob",
       action in [Artifacts::Action::"UploadAsset", Artifacts::Action::"DownloadAsset"],
       resource);
permit(principal == Iam::User::"hrn:hodei:iam::{OTHER}:User/mallory",
       action in [Artifacts::Action::"UploadAsset", Artifacts::Action::"DownloadAsset",
                  Artifacts::Action::"DeleteAsset"],
       resource);
"#
    )
}

/// The real Dgraph catalog writer whose deletion can be made to fail, as a
/// graph that goes down between the authorization and the write would.
struct Flaky {
    inner: Arc<DgraphCatalogStore>,
    down: Arc<AtomicBool>,
}

#[async_trait]
impl CatalogWriter for Flaky {
    async fn create_repository(
        &self,
        account: &str,
        descriptor: RepositoryDescriptor,
    ) -> Result<RepositoryDescriptor, CatalogError> {
        self.inner.create_repository(account, descriptor).await
    }
    async fn update_config(
        &self,
        account: &str,
        repo_key: &str,
        config: RepositoryConfig,
    ) -> Result<RepositoryDescriptor, CatalogError> {
        self.inner.update_config(account, repo_key, config).await
    }
    async fn publish(
        &self,
        account: &str,
        publication: Publication,
    ) -> Result<PublishOutcome, CatalogError> {
        self.inner.publish(account, publication).await
    }
    async fn move_tag(
        &self,
        account: &str,
        repository: &str,
        tag_name: &str,
        coordinates: PackageCoordinates,
    ) -> Result<MutableTag, CatalogError> {
        self.inner
            .move_tag(account, repository, tag_name, coordinates)
            .await
    }
    async fn move_asset(
        &self,
        account: &str,
        repository: &str,
        asset_path: &str,
        coordinates: PackageCoordinates,
    ) -> Result<AssetRecord, CatalogError> {
        self.inner
            .move_asset(account, repository, asset_path, coordinates)
            .await
    }
    async fn delete_asset(
        &self,
        account: &str,
        repository: &str,
        asset_path: &str,
        actor: &str,
        correlation_id: &str,
    ) -> Result<AssetDeletion, CatalogError> {
        if self.down.load(Ordering::SeqCst) {
            return Err(CatalogError::unavailable("the graph is down"));
        }
        self.inner
            .delete_asset(account, repository, asset_path, actor, correlation_id)
            .await
    }
}

struct Vertical {
    app: Router,
    store: Arc<DgraphCatalogStore>,
    trust: Arc<DgraphTrustStore>,
    cas: Arc<FileBlobStore>,
    gc: Arc<GcService>,
    audit: Arc<InMemoryAuditSink>,
    down: Arc<AtomicBool>,
    #[allow(dead_code)]
    tmp: TempDir,
    #[allow(dead_code)]
    tenant: GraphTenant,
}

async fn mount() -> Option<Vertical> {
    mount_with(None).await
}

/// `cap`: how many versions one deletion may remove (the store's bound).
async fn mount_with(cap: Option<usize>) -> Option<Vertical> {
    if !harness_available() {
        return None;
    }
    let tenant = GraphTenant::create();
    let tmp = tempfile::tempdir().expect("temp dir");
    let mut config = AppConfig::default();
    config.security.raw_api_enabled = true;
    config.security.admin_api_enabled = true;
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

    let trust = Arc::new(tenant.trust_store().await);
    let store = tenant
        .catalog_store()
        .await
        .with_trust_ledger(trust.clone());
    let store = Arc::new(match cap {
        Some(cap) => store.with_delete_versions_cap(cap),
        None => store,
    });
    let down = Arc::new(AtomicBool::new(false));
    let reader: Arc<dyn CatalogReader> = store.clone();
    let writer: Arc<dyn CatalogWriter> = Arc::new(Flaky {
        inner: store.clone(),
        down: down.clone(),
    });
    let searcher: Arc<dyn CatalogSearch> = store.clone();
    let cas = Arc::new(FileBlobStore::new(tmp.path().join("cas")).expect("the CAS"));
    let ledger: Arc<dyn ContentLedger> = store.clone();
    let gc = Arc::new(GcService::new(ledger, cas.clone(), Duration::ZERO).expect("the GC service"));
    let audit = Arc::new(InMemoryAuditSink::new());
    let content: Arc<dyn BlobStore> = cas.clone();
    let state = state
        .with_catalog(reader, writer)
        .with_catalog_search(searcher)
        .with_trust_ledger(trust.clone())
        .with_content_store(content)
        .with_gc(gc.clone())
        .with_audit_sink(audit.clone())
        .with_authenticator(Arc::new(TokenAuthenticator))
        .with_authorization(cedar(&policy()));
    Some(Vertical {
        app: build_router(state, &config),
        store,
        trust,
        cas,
        gc,
        audit,
        down,
        tmp,
        tenant,
    })
}

async fn seed(v: &Vertical, account: &str, key: &str, settings: Value) {
    let mut config = RepositoryConfig::new(DigestScope::Global);
    config.config_settings = settings;
    v.store
        .create_repository(
            account,
            RepositoryDescriptor {
                hrn: repository_hrn("hodei", "artifacts", "eu", account, key),
                account: account.to_string(),
                repo_key: key.to_string(),
                format: RepositoryFormat::Raw,
                mode: RepositoryMode::Hosted,
                config,
                created_at: Utc::now(),
                updated_at: Utc::now(),
            },
        )
        .await
        .expect("the repository is seeded");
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

fn json_of(bytes: &[u8]) -> Value {
    serde_json::from_slice(bytes).unwrap_or(Value::Null)
}

fn alice() -> String {
    format!("alice@{ACCOUNT}")
}

async fn upload(v: &Vertical, repo: &str, token: &str, path: &str, bytes: &[u8]) {
    let (status, body) = send(
        &v.app,
        Method::PUT,
        &format!("/repository/{repo}/{path}"),
        Some(token),
        bytes.to_vec(),
    )
    .await;
    // 201 creates the path, 200 replaces it (`raw.replace: allow`).
    assert!(
        matches!(status, StatusCode::CREATED | StatusCode::OK),
        "{status}: {}",
        String::from_utf8_lossy(&body)
    );
}

async fn download(v: &Vertical, token: &str, repo: &str, path: &str) -> (StatusCode, Vec<u8>) {
    send(
        &v.app,
        Method::GET,
        &format!("/repository/{repo}/{path}"),
        Some(token),
        Vec::new(),
    )
    .await
}

async fn delete(v: &Vertical, token: &str, repo: &str, path: &str) -> (StatusCode, Vec<u8>) {
    send(
        &v.app,
        Method::DELETE,
        &format!("/repository/{repo}/{path}"),
        Some(token),
        Vec::new(),
    )
    .await
}

/// The raw answer of a search of the repository, and the paths it names.
async fn search_raw(v: &Vertical, token: &str, query: &str) -> (StatusCode, Vec<u8>) {
    send(
        &v.app,
        Method::GET,
        &format!("/api/v1/search?{query}"),
        Some(token),
        Vec::new(),
    )
    .await
}

async fn found(v: &Vertical, token: &str, query: &str) -> Vec<String> {
    let (status, body) = search_raw(v, token, query).await;
    assert_eq!(status, StatusCode::OK, "{}", String::from_utf8_lossy(&body));
    let answer = json_of(&body);
    let mut paths: Vec<String> = answer["results"]
        .as_array()
        .expect("results")
        .iter()
        .map(|hit| hit["asset_path"].as_str().unwrap().to_string())
        .collect();
    paths.sort();
    paths
}

fn digest_of(bytes: &[u8]) -> ContentDigest {
    ContentDigest::of_bytes(bytes)
}

async fn in_cas(v: &Vertical, bytes: &[u8]) -> bool {
    v.cas
        .exists(&digest_of(bytes))
        .await
        .expect("the CAS answers")
}

fn results_of(v: &Vertical) -> Vec<AuditResult> {
    v.audit
        .events()
        .iter()
        .filter(|event| event.action == ACTION)
        .map(|event| event.result)
        .collect()
}

const ACTION: &str = "Artifacts::Action::\"DeleteAsset\"";

const KEEP: &[u8] = b"keep: pinned by a dependency freeze, so the collector must not take it";
const DROP: &[u8] = b"drop: deleted and not pinned by anything, the collector takes it";
const STAY: &[u8] = b"stay: never deleted, the control of the whole case";

#[tokio::test]
async fn a_deleted_asset_leaves_the_search_and_the_download_and_the_collector_honors_holds() {
    let Some(v) = mount().await else { return };
    seed(&v, ACCOUNT, "reg", json!({})).await;
    upload(&v, "reg", &alice(), "keep/k.bin", KEEP).await;
    upload(&v, "reg", &alice(), "drop/d.bin", DROP).await;
    upload(&v, "reg", &alice(), "stay/s.bin", STAY).await;

    // Before: everything is found, served and kept by its own reference.
    assert_eq!(
        found(&v, &alice(), "repository=reg").await,
        ["drop/d.bin", "keep/k.bin", "stay/s.bin"]
    );
    v.gc.sweep_platform("alice", ACCOUNT)
        .await
        .expect("a sweep");
    assert!(in_cas(&v, KEEP).await && in_cas(&v, DROP).await && in_cas(&v, STAY).await);

    // A freeze pins what is under `keep/` (a hold), nothing else.
    let (status, body) = send(
        &v.app,
        Method::POST,
        "/api/v1/freezes",
        Some(&alice()),
        serde_json::to_vec(&json!({"repository": "reg", "prefix": "keep/"})).unwrap(),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::CREATED,
        "{}",
        String::from_utf8_lossy(&body)
    );
    let freeze = json_of(&body)["id"].as_str().unwrap().to_string();

    // Deleting answers what it released and never touches a byte.
    let (status, body) = delete(&v, &alice(), "reg", "keep/k.bin").await;
    assert_eq!(status, StatusCode::OK, "{}", String::from_utf8_lossy(&body));
    let answer = json_of(&body);
    assert_eq!(answer["deleted"], true, "{answer}");
    assert_eq!(answer["released"], json!([digest_of(KEEP).to_string()]));
    let (status, _) = delete(&v, &alice(), "reg", "drop/d.bin").await;
    assert_eq!(status, StatusCode::OK);
    assert!(
        in_cas(&v, KEEP).await && in_cas(&v, DROP).await,
        "the deletion is logical: the bytes wait for the collector"
    );

    // After: gone from the search (by path listing, text, package and digest)
    // and from the download; the control is untouched.
    assert_eq!(found(&v, &alice(), "repository=reg").await, ["stay/s.bin"]);
    assert!(found(&v, &alice(), "text=d.bin").await.is_empty());
    assert!(found(&v, &alice(), "package=drop/d.bin").await.is_empty());
    assert!(
        found(&v, &alice(), &format!("digest={}", digest_of(DROP)))
            .await
            .is_empty()
    );
    assert_eq!(
        download(&v, &alice(), "reg", "drop/d.bin").await.0,
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        download(&v, &alice(), "reg", "keep/k.bin").await.0,
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        download(&v, &alice(), "reg", "stay/s.bin").await,
        (StatusCode::OK, STAY.to_vec())
    );

    // The collector reclaims what nothing names and keeps what a hold names.
    let report =
        v.gc.sweep_platform("alice", ACCOUNT)
            .await
            .expect("a sweep");
    assert!(report.deleted >= 1, "{report:?}");
    assert!(!in_cas(&v, DROP).await, "no root and no hold: reclaimed");
    assert!(in_cas(&v, KEEP).await, "the freeze's hold keeps the bytes");
    assert!(in_cas(&v, STAY).await, "the control is never reclaimed");

    // Releasing the freeze hands the bytes back to the general rule.
    let (status, body) = send(
        &v.app,
        Method::POST,
        "/api/v1/freezes/unpin",
        Some(&alice()),
        serde_json::to_vec(&json!({"id": freeze})).unwrap(),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{}", String::from_utf8_lossy(&body));
    v.gc.sweep_platform("alice", ACCOUNT)
        .await
        .expect("a sweep");
    assert!(!in_cas(&v, KEEP).await, "released: reclaimed");
    assert!(in_cas(&v, STAY).await);

    // Two deletions were facts and were said; nothing else was.
    assert_eq!(results_of(&v), vec![AuditResult::Allowed; 2]);
}

#[tokio::test]
async fn without_the_dedicated_action_nothing_is_deleted_and_the_denial_is_audited() {
    let Some(v) = mount().await else { return };
    seed(&v, ACCOUNT, "reg", json!({})).await;
    upload(&v, "reg", &alice(), "a/one.bin", KEEP).await;
    let bob = format!("bob@{ACCOUNT}");

    // bob uploads and downloads, but neither implies deleting.
    let (status, _) = delete(&v, &bob, "reg", "a/one.bin").await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    let (status, _) = send(
        &v.app,
        Method::DELETE,
        "/repository/reg/a/one.bin",
        None,
        Vec::new(),
    )
    .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);

    assert_eq!(found(&v, &alice(), "repository=reg").await, ["a/one.bin"]);
    assert_eq!(
        download(&v, &bob, "reg", "a/one.bin").await,
        (StatusCode::OK, KEEP.to_vec())
    );
    assert_eq!(results_of(&v), vec![AuditResult::Denied]);

    // Control: the same request with the action is the deletion.
    let (status, _) = delete(&v, &alice(), "reg", "a/one.bin").await;
    assert_eq!(status, StatusCode::OK);
    assert!(found(&v, &alice(), "repository=reg").await.is_empty());
}

#[tokio::test]
async fn another_account_neither_deletes_nor_learns_anything() {
    let Some(v) = mount().await else { return };
    seed(&v, ACCOUNT, "reg", json!({})).await;
    upload(&v, "reg", &alice(), "secret/plan.bin", KEEP).await;
    let mallory = format!("mallory@{OTHER}");

    // The stranger's search is empty and stays byte-identical when the owner
    // deletes: not a name, not a total, not a timestamp moves.
    let before = search_raw(&v, &mallory, "").await;
    assert_eq!(before.0, StatusCode::OK);
    assert_eq!(json_of(&before.1)["total"], 0);
    assert!(
        !String::from_utf8_lossy(&before.1).contains("plan.bin"),
        "no name of another account"
    );

    // A repository of the owner is, for the stranger, the same 404 as one that
    // never existed, whatever she holds in her own account.
    let foreign = delete(&v, &mallory, "reg", "secret/plan.bin").await;
    let unknown = delete(&v, &mallory, "never-existed", "secret/plan.bin").await;
    assert_eq!(foreign.0, StatusCode::NOT_FOUND);
    assert_eq!(
        (foreign.0, &foreign.1),
        (unknown.0, &unknown.1),
        "indistinguishable from absence"
    );
    // Same-named repository in HER account: it is hers, the path is not there,
    // and the owner's asset is untouched.
    seed(&v, OTHER, "reg", json!({})).await;
    let (status, body) = delete(&v, &mallory, "reg", "secret/plan.bin").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(json_of(&body)["deleted"], false);
    assert_eq!(
        download(&v, &alice(), "reg", "secret/plan.bin").await,
        (StatusCode::OK, KEEP.to_vec())
    );

    let (status, _) = delete(&v, &alice(), "reg", "secret/plan.bin").await;
    assert_eq!(status, StatusCode::OK);
    let after = search_raw(&v, &mallory, "").await;
    assert_eq!(
        before, after,
        "the owner's deletion is invisible to the stranger"
    );
}

#[tokio::test]
async fn deleting_twice_is_harmless_and_the_path_can_be_published_and_deleted_again() {
    let Some(v) = mount().await else { return };
    // `raw.replace: allow` leaves the replaced content as a version of the path.
    seed(&v, ACCOUNT, "reg", json!({"raw": {"replace": "allow"}})).await;
    let first: &[u8] = b"first release of the path";
    let second: &[u8] = b"second release of the path";
    upload(&v, "reg", &alice(), "lib/x.bin", first).await;
    upload(&v, "reg", &alice(), "lib/x.bin", second).await;
    upload(&v, "reg", &alice(), "lib/y.bin", STAY).await;

    let (status, body) = delete(&v, &alice(), "reg", "lib/x.bin").await;
    assert_eq!(status, StatusCode::OK);
    let answer = json_of(&body);
    assert_eq!(answer["deleted"], true);
    assert_eq!(
        answer["versions_removed"], 2,
        "the history goes with the path"
    );
    assert_eq!(found(&v, &alice(), "repository=reg").await, ["lib/y.bin"]);

    // Again: nothing to remove, nothing written, no new fact.
    let (status, body) = delete(&v, &alice(), "reg", "lib/x.bin").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(json_of(&body)["deleted"], false);
    assert_eq!(results_of(&v), vec![AuditResult::Allowed]);

    // Both versions are reclaimable (no row names them); the sibling is not.
    v.gc.sweep_platform("alice", ACCOUNT)
        .await
        .expect("a sweep");
    assert!(!in_cas(&v, first).await && !in_cas(&v, second).await);
    assert!(in_cas(&v, STAY).await);

    // The path is free again: publish the same bytes and delete them again
    // (the once-only marker of the first deletion must not swallow this one).
    upload(&v, "reg", &alice(), "lib/x.bin", first).await;
    assert_eq!(
        found(&v, &alice(), "repository=reg").await,
        ["lib/x.bin", "lib/y.bin"]
    );
    assert_eq!(
        download(&v, &alice(), "reg", "lib/x.bin").await,
        (StatusCode::OK, first.to_vec())
    );
    let (_, body) = delete(&v, &alice(), "reg", "lib/x.bin").await;
    assert_eq!(json_of(&body)["deleted"], true);
    assert_eq!(found(&v, &alice(), "repository=reg").await, ["lib/y.bin"]);
}

#[tokio::test]
async fn a_failing_store_fails_closed_and_hides_nothing() {
    let Some(v) = mount().await else { return };
    seed(&v, ACCOUNT, "reg", json!({})).await;
    upload(&v, "reg", &alice(), "a/one.bin", KEEP).await;

    v.down.store(true, Ordering::SeqCst);
    let (status, _) = delete(&v, &alice(), "reg", "a/one.bin").await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(
        found(&v, &alice(), "repository=reg").await,
        ["a/one.bin"],
        "a deletion that failed does not hide the asset"
    );
    assert_eq!(
        download(&v, &alice(), "reg", "a/one.bin").await,
        (StatusCode::OK, KEEP.to_vec())
    );
    assert_eq!(results_of(&v), vec![AuditResult::Failed]);

    // The graph comes back: the same request now does what it says.
    v.down.store(false, Ordering::SeqCst);
    let (status, _) = delete(&v, &alice(), "reg", "a/one.bin").await;
    assert_eq!(status, StatusCode::OK);
    assert!(found(&v, &alice(), "repository=reg").await.is_empty());
}

fn grant(digest: &ContentDigest, decision: &str) -> TrustGrant {
    TrustGrant {
        account: ACCOUNT.to_string(),
        repository: "tools".to_string(),
        digest: digest.clone(),
        decision_id: decision.to_string(),
        actor: format!("hrn:hodei:iam::{ACCOUNT}:User/alice"),
        granted_at: Utc::now(),
        revoked_at: None,
        revoked_by: None,
        revoke_reason: None,
        subject: None,
        policy_version: Some("1.0.0".to_string()),
        capsule_hash: None,
        risk_version: None,
        valid_until: Some(Utc::now() + chrono::Duration::hours(1)),
    }
}

#[tokio::test]
async fn promotion_and_reevaluation_are_reflected_by_the_search_and_a_deleted_asset_stays_gone() {
    let Some(v) = mount().await else { return };
    seed(&v, ACCOUNT, "tools", json!({"trust": {"serve": "trusted"}})).await;
    upload(&v, "tools", &alice(), "bin/tool", KEEP).await;
    upload(&v, "tools", &alice(), "bin/other", DROP).await;
    let (kept, other) = (digest_of(KEEP), digest_of(DROP));
    let trusted = "repository=tools&attribute=channel%3Dtrusted";

    // Nobody promoted anything: the trusted channel hides both, in the search
    // and in the download.
    assert!(found(&v, &alice(), trusted).await.is_empty());
    assert_eq!(
        download(&v, &alice(), "tools", "bin/tool").await.0,
        StatusCode::NOT_FOUND
    );

    // Promotion: the next search lists it, the next download serves it.
    v.trust
        .grant(&[grant(&kept, "dec-1"), grant(&other, "dec-1")])
        .await
        .expect("the promotion");
    assert_eq!(
        found(&v, &alice(), trusted).await,
        ["bin/other", "bin/tool"]
    );
    assert_eq!(
        download(&v, &alice(), "tools", "bin/tool").await,
        (StatusCode::OK, KEEP.to_vec())
    );

    // Re-evaluation (the revocation of a decision for the account, the call
    // the reaction to a new advisory makes): both vanish at once.
    let revoked = v
        .trust
        .revoke_decision_for_account(ACCOUNT, "dec-1", "reactor", "re-evaluated", Utc::now())
        .await
        .expect("the re-evaluation");
    assert_eq!(revoked, 2);
    assert!(found(&v, &alice(), trusted).await.is_empty());
    assert_eq!(
        download(&v, &alice(), "tools", "bin/tool").await.0,
        StatusCode::NOT_FOUND
    );

    // Promoted again under a new decision, then deleted: a live grant does not
    // resurrect a deleted asset, and the other one is untouched.
    v.trust
        .grant(&[grant(&kept, "dec-2"), grant(&other, "dec-2")])
        .await
        .expect("the second promotion");
    assert_eq!(found(&v, &alice(), trusted).await.len(), 2);
    let (status, _) = delete(&v, &alice(), "tools", "bin/tool").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(found(&v, &alice(), trusted).await, ["bin/other"]);
}

/// The audit events the catalog outbox holds for deletions (the durable ones,
/// written in the removal's own transaction).
async fn outbox_deletions(v: &Vertical) -> Vec<(String, Option<String>)> {
    use hodei_audit::AuditOutbox;
    let outbox = hodei_catalog_storage::DgraphAuditOutbox::new(v.tenant.client().await);
    let mut events: Vec<(String, Option<String>)> = outbox
        .pending(Utc::now(), 500)
        .await
        .expect("the outbox answers")
        .into_iter()
        .filter(|entry| entry.event.action == "delete")
        .map(|entry| (entry.event.resource.clone(), entry.event.digest.clone()))
        .collect();
    events.sort();
    events
}

#[tokio::test]
async fn a_repository_or_account_hold_refuses_the_deletion_until_it_is_released() {
    let Some(v) = mount().await else { return };
    seed(&v, ACCOUNT, "reg", json!({})).await;
    seed(&v, ACCOUNT, "other-reg", json!({})).await;
    upload(&v, "reg", &alice(), "a/one.bin", KEEP).await;
    upload(&v, "other-reg", &alice(), "a/two.bin", DROP).await;

    for (label, scope) in [
        (
            "repository",
            HoldScope::Repository {
                account: ACCOUNT.to_string(),
                repository: "reg".to_string(),
            },
        ),
        (
            "account",
            HoldScope::Account {
                account: ACCOUNT.to_string(),
            },
        ),
    ] {
        let hold =
            v.gc.place_hold("legal", scope, "legal hold", None)
                .await
                .expect("the hold is placed");
        let (status, body) = delete(&v, &alice(), "reg", "a/one.bin").await;
        assert_eq!(status, StatusCode::CONFLICT, "{label}");
        assert_eq!(json_of(&body)["error"], "E_DELETE_HELD", "{label}");
        assert_eq!(
            found(&v, &alice(), "repository=reg").await,
            ["a/one.bin"],
            "{label}: nothing was removed"
        );
        assert_eq!(
            download(&v, &alice(), "reg", "a/one.bin").await,
            (StatusCode::OK, KEEP.to_vec())
        );
        // Even a path that is not there answers the hold, not a 200.
        assert_eq!(
            delete(&v, &alice(), "reg", "a/none.bin").await.0,
            StatusCode::CONFLICT
        );
        if label == "repository" {
            // The hold of one repository does not reach another.
            let (status, _) = delete(&v, &alice(), "other-reg", "a/two.bin").await;
            assert_eq!(status, StatusCode::OK);
        }
        assert!(v.gc.release_hold(&hold.id).await.expect("released"));
    }
    assert_eq!(
        results_of(&v)
            .iter()
            .filter(|r| **r == AuditResult::Denied)
            .count(),
        4
    );

    // Released: the same request deletes.
    let (status, _) = delete(&v, &alice(), "reg", "a/one.bin").await;
    assert_eq!(status, StatusCode::OK);
    assert!(found(&v, &alice(), "repository=reg").await.is_empty());
}

#[tokio::test]
async fn the_event_is_written_with_the_removal_and_says_what_happened() {
    let Some(v) = mount().await else { return };
    seed(&v, ACCOUNT, "reg", json!({})).await;
    upload(&v, "reg", &alice(), "a/one.bin", KEEP).await;
    assert!(outbox_deletions(&v).await.is_empty());

    let (status, _) = delete(&v, &alice(), "reg", "a/one.bin").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        outbox_deletions(&v).await,
        vec![(
            "reg/a/one.bin".to_string(),
            Some(digest_of(KEEP).to_string())
        )],
        "one durable event, naming the path and the content released"
    );
    // A failed deletion leaves no event, and a no-op adds none.
    v.down.store(true, Ordering::SeqCst);
    delete(&v, &alice(), "reg", "a/one.bin").await;
    v.down.store(false, Ordering::SeqCst);
    delete(&v, &alice(), "reg", "a/one.bin").await;
    assert_eq!(outbox_deletions(&v).await.len(), 1);
}

#[tokio::test]
async fn more_versions_than_the_bound_are_removed_by_repeating_the_request() {
    let Some(v) = mount_with(Some(2)).await else {
        return;
    };
    seed(&v, ACCOUNT, "reg", json!({"raw": {"replace": "allow"}})).await;
    let releases: Vec<Vec<u8>> = (0..5)
        .map(|n| format!("release number {n}").into_bytes())
        .collect();
    for bytes in &releases {
        upload(&v, "reg", &alice(), "lib/x.bin", bytes).await;
    }

    // First call: the asset and two versions go, the rest is asked for again.
    let (status, body) = delete(&v, &alice(), "reg", "lib/x.bin").await;
    assert_eq!(status, StatusCode::CONFLICT);
    let answer = json_of(&body);
    assert_eq!(answer["error"], "E_DELETE_PARTIAL", "{answer}");
    assert_eq!(answer["versions_removed"], 2);
    assert!(found(&v, &alice(), "repository=reg").await.is_empty());

    let mut rounds = 0;
    loop {
        rounds += 1;
        assert!(rounds < 5, "the repetition converges");
        let (status, body) = delete(&v, &alice(), "reg", "lib/x.bin").await;
        if status == StatusCode::OK {
            assert_eq!(json_of(&body)["deleted"], true);
            break;
        }
        assert_eq!(status, StatusCode::CONFLICT);
    }
    // Nothing of the history is left for the collector to be held back by.
    v.gc.sweep_platform("alice", ACCOUNT)
        .await
        .expect("a sweep");
    for bytes in &releases {
        assert!(!in_cas(&v, bytes).await);
    }
    // The answer lists a bounded number of digests and counts the rest.
    let (_, body) = delete(&v, &alice(), "reg", "lib/x.bin").await;
    assert_eq!(json_of(&body)["deleted"], false);
}

#[tokio::test]
async fn hsp344_package_key_delete_is_independent_of_distractor_corpus_and_never_truncates() {
    // Cap deliberately much smaller than the distractor corpus: with the old
    // `func: eq(version.repository, ...), first: cap` query, `first: 4` would
    // truncate before reaching `target-pkg` and orphan its version.
    let Some(v) = mount_with(Some(4)).await else {
        return;
    };
    seed(&v, ACCOUNT, "reg", json!({})).await;

    const DISTRACTORS: usize = 200;
    for i in 0..DISTRACTORS {
        let path = format!("distractor-{i:04}/1.0.0.bin");
        let payload = format!("distractor-payload-{i:04}");
        upload(&v, "reg", &alice(), &path, payload.as_bytes()).await;
    }

    // Publish the target package with two assets sharing the same package_name
    // (`target-pkg`) so deleting the first asset must preserve the version,
    // and deleting the last asset must remove it even with 200 distractors >> cap.
    let bytes_a = b"hsp344-target-asset-a";
    let bytes_b = b"hsp344-target-asset-b";
    let digest_a = v.cas.put(bytes_a).await.expect("put blob a in CAS");
    let digest_b = v.cas.put(bytes_b).await.expect("put blob b in CAS");
    for (path, version, digest, len, corr) in [
        (
            "target/a.bin",
            "1.0.0",
            digest_a,
            bytes_a.len() as u64,
            "hsp344-a",
        ),
        (
            "target/b.bin",
            "2.0.0",
            digest_b,
            bytes_b.len() as u64,
            "hsp344-b",
        ),
    ] {
        v.store
            .publish(
                ACCOUNT,
                Publication {
                    repository: "reg".into(),
                    asset_path: path.into(),
                    coordinates: PackageCoordinates {
                        package_name: "target-pkg".into(),
                        package_version: version.into(),
                    },
                    digest,
                    size_bytes: len,
                    tags: Vec::new(),
                    actor: "alice".into(),
                    correlation_id: corr.into(),
                    overwrite: false,
                    precondition: None,
                    subject: None,
                },
            )
            .await
            .expect("target asset publication must succeed");
    }

    // Deleting the intermediate asset must preserve the sibling asset and the
    // package version.
    let (status_del_a, body_del_a) = delete(&v, &alice(), "reg", "target/a.bin").await;
    assert_eq!(status_del_a, StatusCode::OK);
    let del_a = json_of(&body_del_a);
    assert_eq!(del_a["deleted"], true);
    assert_eq!(del_a["versions_removed"], 0);

    // Sibling asset is still readable.
    let (status_get_b, _) = download(&v, &alice(), "reg", "target/b.bin").await;
    assert_eq!(status_get_b, StatusCode::OK);

    // Deleting the LAST asset of the package must remove its version even with
    // 200 distractors >> cap (4) in the same repository.
    let (status_del_b, body_del_b) = delete(&v, &alice(), "reg", "target/b.bin").await;
    assert_eq!(status_del_b, StatusCode::OK);
    let del_b = json_of(&body_del_b);
    assert_eq!(del_b["deleted"], true);
    assert_eq!(
        del_b["versions_removed"], 2,
        "last asset deletion must remove both package versions without truncation"
    );

    // Distractor corpus remains intact.
    let distractor_probe = v
        .store
        .asset(ACCOUNT, "reg", "distractor-0000/1.0.0.bin")
        .await
        .expect("distractor asset must remain intact");
    assert_eq!(
        distractor_probe.coordinates.package_name,
        "distractor-0000/1.0.0.bin"
    );

    // Audit recorded both deletions.
    let delete_events = results_of(&v)
        .iter()
        .filter(|r| **r == AuditResult::Allowed)
        .count();
    assert!(
        delete_events >= 2,
        "expected at least 2 allowed delete audit events, got {delete_events}"
    );
}

/// Counts `CatalogAsset` and `CatalogVersion` nodes currently missing their
/// canonical `package_key` predicate directly in Dgraph.
async fn count_legacy_without_package_key(
    client: &hodei_graph_client::GraphClient,
) -> (usize, usize) {
    let query = "{ \
        assets(func: type(CatalogAsset)) @filter(NOT has(hodei.catalog.asset.package_key)) { uid } \
        versions(func: type(CatalogVersion)) @filter(NOT has(hodei.catalog.version.package_key)) { uid } \
    }";
    let resp = client
        .execute_dql(query)
        .await
        .expect("legacy count query must succeed");
    let assets = resp
        .json
        .get("assets")
        .and_then(Value::as_array)
        .map_or(0, Vec::len);
    let versions = resp
        .json
        .get("versions")
        .and_then(Value::as_array)
        .map_or(0, Vec::len);
    (assets, versions)
}

/// Strips `hodei.catalog.{asset,version}.package_key` from every asset and
/// version belonging to `package_names` in `(account, repository)`, recreating
/// the exact pre-HSP-344 legacy state inside Dgraph while leaving other
/// packages untouched.
async fn strip_package_keys_for_packages(
    client: &hodei_graph_client::GraphClient,
    account: &str,
    repository: &str,
    package_names: &[&str],
) {
    use hodei_graph_client::{
        GraphMutationBlock, GraphMutationPort, GraphUpsertTransaction, dql_string,
    };
    for pkg in package_names {
        let query = format!(
            "{{ \
                a as var(func: eq(hodei.catalog.asset.package_name, {pkg})) \
                  @filter(eq(hodei.catalog.asset.account, {acc}) AND eq(hodei.catalog.asset.repository, {repo})) \
                v as var(func: eq(hodei.catalog.version.package_name, {pkg})) \
                  @filter(eq(hodei.catalog.version.account, {acc}) AND eq(hodei.catalog.version.repository, {repo})) \
            }}",
            pkg = dql_string(pkg),
            acc = dql_string(account),
            repo = dql_string(repository),
        );
        let tx = GraphUpsertTransaction {
            query,
            blocks: vec![GraphMutationBlock {
                cond: None,
                set_nquads: String::new(),
                delete_nquads: "uid(a) <hodei.catalog.asset.package_key> * .\n\
                                uid(v) <hodei.catalog.version.package_key> * .\n"
                    .to_owned(),
            }],
            commit_now: true,
        };
        client
            .upsert(tx)
            .await
            .expect("stripping package_key to simulate legacy rows must succeed");
    }
}

/// Publishes one package asset/version directly into `ACCOUNT`/`reg`.
async fn publish_package_asset(
    store: &DgraphCatalogStore,
    cas: &FileBlobStore,
    path: &str,
    coordinates: PackageCoordinates,
    payload: &[u8],
    correlation: &str,
) -> ContentDigest {
    let digest = cas.put(payload).await.expect("put blob in CAS");
    store
        .publish(
            ACCOUNT,
            Publication {
                repository: "reg".into(),
                asset_path: path.into(),
                coordinates,
                digest: digest.clone(),
                size_bytes: payload.len() as u64,
                tags: Vec::new(),
                actor: "alice".into(),
                correlation_id: correlation.into(),
                overwrite: false,
                precondition: None,
                subject: None,
            },
        )
        .await
        .expect("publication must succeed");
    digest
}

#[tokio::test]
async fn hsp345_open_backfills_legacy_nodes_and_preserves_full_package_consistency() {
    let Some(v) = mount_with(Some(4)).await else {
        return;
    };
    seed(&v, ACCOUNT, "reg", json!({})).await;

    // Seed distractors (> delete_versions_cap=4), a multi-asset legacy package,
    // a single-asset legacy package, and an already-migrated control package.
    let mut legacy_packages: Vec<String> = Vec::new();
    let mut distractor_blobs: Vec<Vec<u8>> = Vec::new();
    for i in 0..7usize {
        let pkg = format!("legacy-dist-{i:02}");
        let path = format!("{pkg}/1.0.0.bin");
        let payload = format!("hsp345-distractor-payload-{i:02}").into_bytes();
        publish_package_asset(
            &v.store,
            &v.cas,
            &path,
            PackageCoordinates {
                package_name: pkg.clone(),
                package_version: "1.0.0".into(),
            },
            &payload,
            &format!("hsp345-dist-{i}"),
        )
        .await;
        distractor_blobs.push(payload);
        legacy_packages.push(pkg);
    }

    let multi_a = b"hsp345-legacy-multi-a";
    let multi_b = b"hsp345-legacy-multi-b";
    let solo_bytes = b"hsp345-legacy-solo";
    let control_bytes = b"hsp345-already-migrated-control";

    let digest_multi_a = publish_package_asset(
        &v.store,
        &v.cas,
        "legacy-multi/a.bin",
        PackageCoordinates {
            package_name: "legacy-multi".into(),
            package_version: "1.0.0".into(),
        },
        multi_a,
        "hsp345-multi-a",
    )
    .await;
    let digest_multi_b = publish_package_asset(
        &v.store,
        &v.cas,
        "legacy-multi/b.bin",
        PackageCoordinates {
            package_name: "legacy-multi".into(),
            package_version: "2.0.0".into(),
        },
        multi_b,
        "hsp345-multi-b",
    )
    .await;
    let digest_solo = publish_package_asset(
        &v.store,
        &v.cas,
        "legacy-solo/only.bin",
        PackageCoordinates {
            package_name: "legacy-solo".into(),
            package_version: "1.0.0".into(),
        },
        solo_bytes,
        "hsp345-solo",
    )
    .await;
    let digest_control = publish_package_asset(
        &v.store,
        &v.cas,
        "already-migrated/ok.bin",
        PackageCoordinates {
            package_name: "already-migrated".into(),
            package_version: "1.0.0".into(),
        },
        control_bytes,
        "hsp345-control",
    )
    .await;

    legacy_packages.push("legacy-multi".into());
    legacy_packages.push("legacy-solo".into());
    let legacy_refs: Vec<&str> = legacy_packages.iter().map(String::as_str).collect();

    // Simulate pre-HSP-344 legacy state: strip package_key from the 10 legacy
    // assets and 10 legacy versions while keeping `already-migrated` untouched.
    let client = v.tenant.client().await;
    strip_package_keys_for_packages(&client, ACCOUNT, "reg", &legacy_refs).await;
    assert_eq!(
        count_legacy_without_package_key(&client).await,
        (10, 10),
        "expected 10 legacy assets and 10 legacy versions without package_key before reopen"
    );

    // Sanity check: before backfill, package-scoped search cannot find legacy rows.
    assert!(
        found(&v, &alice(), "repository=reg&package=legacy-multi")
            .await
            .is_empty(),
        "without package_key, legacy rows must be invisible to package_key-rooted search"
    );

    // Reopen via DgraphCatalogStore::open() — must automatically backfill all
    // legacy nodes and leave the store immediately consistent.
    let reopened =
        DgraphCatalogStore::open(client.clone(), Arc::new(hodei_catalog::AllowAllAuthorizer))
            .await
            .expect("DgraphCatalogStore::open must backfill legacy nodes cleanly");
    assert_eq!(
        count_legacy_without_package_key(&client).await,
        (0, 0),
        "DgraphCatalogStore::open must migrate every legacy CatalogAsset and CatalogVersion"
    );

    // Idempotency: a second backfill pass updates 0 assets, 0 versions, 0 batches.
    let second_pass = reopened
        .backfill_package_keys()
        .await
        .expect("idempotent second pass must succeed");
    assert_eq!(
        second_pass,
        hodei_catalog_storage::PackageKeyBackfillReport {
            assets_updated: 0,
            versions_updated: 0,
            batches: 0,
            more_remaining: false,
        }
    );

    // Package search, versions and references are all visible after backfill.
    assert_eq!(
        found(&v, &alice(), "repository=reg&package=legacy-multi").await,
        vec!["legacy-multi/a.bin", "legacy-multi/b.bin"]
    );
    assert!(
        v.store
            .version(
                ACCOUNT,
                "reg",
                &PackageCoordinates {
                    package_name: "legacy-multi".into(),
                    package_version: "1.0.0".into(),
                }
            )
            .await
            .is_ok()
    );
    assert!(
        v.store
            .version(
                ACCOUNT,
                "reg",
                &PackageCoordinates {
                    package_name: "legacy-multi".into(),
                    package_version: "2.0.0".into(),
                }
            )
            .await
            .is_ok()
    );
    assert!(
        v.store
            .reference(ACCOUNT, "reg", "legacy-multi/a.bin")
            .await
            .is_ok()
    );
    assert!(
        v.store
            .reference(ACCOUNT, "reg", "legacy-multi/b.bin")
            .await
            .is_ok()
    );

    // 1. Delete intermediate asset: sibling exists, so both versions stay alive.
    let (status_a, body_a) = delete(&v, &alice(), "reg", "legacy-multi/a.bin").await;
    assert_eq!(status_a, StatusCode::OK);
    let del_a = json_of(&body_a);
    assert_eq!(del_a["deleted"], true);
    assert_eq!(
        del_a["versions_removed"], 0,
        "intermediate asset deletion on migrated legacy package must preserve versions"
    );
    assert_eq!(
        download(&v, &alice(), "reg", "legacy-multi/b.bin").await.0,
        StatusCode::OK
    );
    assert!(matches!(
        v.store
            .reference(ACCOUNT, "reg", "legacy-multi/a.bin")
            .await,
        Err(CatalogError::Missing { .. })
    ));
    assert!(
        v.store
            .reference(ACCOUNT, "reg", "legacy-multi/b.bin")
            .await
            .is_ok()
    );
    assert_eq!(outbox_deletions(&v).await.len(), 1);

    // 2. Delete last asset of multi-asset package: both versions must be removed.
    let (status_b, body_b) = delete(&v, &alice(), "reg", "legacy-multi/b.bin").await;
    assert_eq!(status_b, StatusCode::OK);
    let del_b = json_of(&body_b);
    assert_eq!(del_b["deleted"], true);
    assert_eq!(
        del_b["versions_removed"], 2,
        "last asset deletion on migrated legacy package must remove both versions"
    );
    for ver in ["1.0.0", "2.0.0"] {
        assert!(matches!(
            v.store
                .version(
                    ACCOUNT,
                    "reg",
                    &PackageCoordinates {
                        package_name: "legacy-multi".into(),
                        package_version: ver.into(),
                    }
                )
                .await,
            Err(CatalogError::Missing { .. })
        ));
    }
    assert!(matches!(
        v.store
            .reference(ACCOUNT, "reg", "legacy-multi/b.bin")
            .await,
        Err(CatalogError::Missing { .. })
    ));
    assert_eq!(outbox_deletions(&v).await.len(), 2);

    // 3. Delete single-asset legacy package: its single version and reference go.
    let (status_solo, body_solo) = delete(&v, &alice(), "reg", "legacy-solo/only.bin").await;
    assert_eq!(status_solo, StatusCode::OK);
    let del_solo = json_of(&body_solo);
    assert_eq!(del_solo["deleted"], true);
    assert_eq!(del_solo["versions_removed"], 1);
    assert!(matches!(
        v.store
            .version(
                ACCOUNT,
                "reg",
                &PackageCoordinates {
                    package_name: "legacy-solo".into(),
                    package_version: "1.0.0".into(),
                }
            )
            .await,
        Err(CatalogError::Missing { .. })
    ));
    assert_eq!(outbox_deletions(&v).await.len(), 3);

    // 4. Content ledger references and GC reclaim deleted legacy blobs without
    //    touching distractors or the already-migrated control package.
    assert_eq!(
        v.store
            .live_reference_count(&digest_multi_a)
            .await
            .expect("live_reference_count"),
        0
    );
    assert_eq!(
        v.store
            .live_reference_count(&digest_multi_b)
            .await
            .expect("live_reference_count"),
        0
    );
    assert_eq!(
        v.store
            .live_reference_count(&digest_solo)
            .await
            .expect("live_reference_count"),
        0
    );
    assert!(
        v.store
            .live_reference_count(&digest_control)
            .await
            .expect("live_reference_count")
            >= 1
    );
    let gc_report =
        v.gc.sweep_platform("alice", ACCOUNT)
            .await
            .expect("GC sweep over migrated catalog must succeed");
    assert!(
        gc_report.deleted >= 3,
        "expected >= 3 reclaimed blobs: {gc_report:?}"
    );
    assert!(!in_cas(&v, multi_a).await);
    assert!(!in_cas(&v, multi_b).await);
    assert!(!in_cas(&v, solo_bytes).await);
    assert!(in_cas(&v, control_bytes).await);
    for blob in &distractor_blobs {
        assert!(in_cas(&v, blob).await);
    }

    // 5. Quota usage endpoint stays consistent with fresh uploads and no leaked
    //    in-flight reservations after operating on migrated legacy packages.
    let fresh_payload = b"hsp345-post-migration-quota-check";
    upload(&v, "reg", &alice(), "post-migration/new.bin", fresh_payload).await;
    let (usage_status, usage_body) = send(
        &v.app,
        Method::GET,
        "/api/v1/account/usage",
        Some(&alice()),
        Vec::new(),
    )
    .await;
    assert_eq!(usage_status, StatusCode::OK);
    let usage = json_of(&usage_body);
    assert_eq!(usage["account"], ACCOUNT);
    assert_eq!(usage["stored_bytes"], fresh_payload.len() as u64);
    assert_eq!(usage["in_flight_bytes"], 0);
    assert_eq!(usage["active_uploads"], 0);
}

#[tokio::test]
async fn hsp345_backfill_is_paginated_resumable_and_idempotent_across_small_batches() {
    if !harness_available() {
        return;
    }
    let tenant = GraphTenant::create();
    let tmp = tempfile::tempdir().expect("temp dir");
    let cas = FileBlobStore::new(tmp.path().join("cas")).expect("CAS");
    let store = tenant.catalog_store().await;
    let client = tenant.client().await;

    // Seed repository with `raw.replace: allow` so we can also exercise real
    // multi-version history on a single asset (more CatalogVersion than
    // CatalogAsset nodes, proving asymmetric exhaustion across batches).
    let mut cfg = RepositoryConfig::new(DigestScope::Global);
    cfg.config_settings = json!({ "raw": { "replace": "allow" } });
    store
        .create_repository(
            ACCOUNT,
            RepositoryDescriptor {
                hrn: repository_hrn("hodei", "artifacts", "eu", ACCOUNT, "reg"),
                account: ACCOUNT.to_string(),
                repo_key: "reg".to_string(),
                format: RepositoryFormat::Raw,
                mode: RepositoryMode::Hosted,
                config: cfg,
                created_at: Utc::now(),
                updated_at: Utc::now(),
            },
        )
        .await
        .expect("seed repository");

    // Interleave already-migrated nodes BEFORE, BETWEEN, and AFTER 9 legacy
    // packages, and overwrite one legacy asset 3 extra times (9 legacy assets
    // and 12 legacy versions total) so UID pagination with holes and asymmetric
    // assets/versions exhaustion are both proven on real Dgraph.
    let mut legacy_pkgs: Vec<String> = Vec::new();
    for i in 0..13usize {
        let is_legacy = !matches!(i, 0 | 1 | 6 | 12);
        let pkg = if is_legacy {
            format!("legacy-batch-{i:02}")
        } else {
            format!("migrated-control-{i:02}")
        };
        let path = format!("{pkg}/1.0.0.bin");
        let payload = format!("hsp345-batch-payload-{i:02}").into_bytes();
        publish_package_asset(
            &store,
            &cas,
            &path,
            PackageCoordinates {
                package_name: pkg.clone(),
                package_version: "1.0.0".into(),
            },
            &payload,
            &format!("hsp345-batch-{i}"),
        )
        .await;
        if is_legacy {
            legacy_pkgs.push(pkg);
        }
    }
    for extra in 2..=4usize {
        let payload = format!("hsp345-batch-02-v{extra}").into_bytes();
        let digest = cas.put(&payload).await.expect("put replacement blob");
        store
            .publish(
                ACCOUNT,
                Publication {
                    repository: "reg".into(),
                    asset_path: "legacy-batch-02/1.0.0.bin".into(),
                    coordinates: PackageCoordinates {
                        package_name: "legacy-batch-02".into(),
                        package_version: format!("{extra}.0.0"),
                    },
                    digest,
                    size_bytes: payload.len() as u64,
                    tags: Vec::new(),
                    actor: "alice".into(),
                    correlation_id: format!("hsp345-batch-02-v{extra}"),
                    overwrite: true,
                    precondition: None,
                    subject: None,
                },
            )
            .await
            .expect("replacement publication must succeed");
    }
    assert_eq!(legacy_pkgs.len(), 9);

    let legacy_refs: Vec<&str> = legacy_pkgs.iter().map(String::as_str).collect();
    strip_package_keys_for_packages(&client, ACCOUNT, "reg", &legacy_refs).await;
    assert_eq!(count_legacy_without_package_key(&client).await, (9, 12));

    // Zero batch_size fails closed with InvalidRequest.
    assert!(matches!(
        store.backfill_package_keys_with_batch(0).await,
        Err(CatalogError::InvalidRequest { .. })
    ));

    // Simulate interruption after committing exactly 1 batch of size 3.
    let partial = store
        .backfill_package_keys_bounded(3, Some(1))
        .await
        .expect("bounded first batch must succeed");
    assert_eq!(
        partial,
        hodei_catalog_storage::PackageKeyBackfillReport {
            assets_updated: 3,
            versions_updated: 3,
            batches: 1,
            more_remaining: true,
        }
    );
    assert_eq!(
        count_legacy_without_package_key(&client).await,
        (6, 9),
        "exactly 6 assets and 9 versions must remain after 1 interrupted batch of 3"
    );

    // Resume from scratch with batch_size=3: must migrate the exact remaining 6
    // assets and 9 versions across 3 batches (the 3rd batch committing
    // versions-only after assets exhaust) without duplicates or losses.
    let resumed = store
        .backfill_package_keys_with_batch(3)
        .await
        .expect("resumed backfill must succeed");
    assert_eq!(
        resumed,
        hodei_catalog_storage::PackageKeyBackfillReport {
            assets_updated: 6,
            versions_updated: 9,
            batches: 3,
            more_remaining: false,
        }
    );
    assert_eq!(count_legacy_without_package_key(&client).await, (0, 0));

    // Idempotent repeat updates 0 assets, 0 versions, 0 batches.
    let repeat = store
        .backfill_package_keys_with_batch(3)
        .await
        .expect("idempotent repeat must succeed");
    assert_eq!(
        repeat,
        hodei_catalog_storage::PackageKeyBackfillReport {
            assets_updated: 0,
            versions_updated: 0,
            batches: 0,
            more_remaining: false,
        }
    );
}

#[tokio::test]
async fn hsp345_backfill_and_open_fail_closed_on_corrupt_legacy_node() {
    use hodei_graph_client::{GraphMutationBlock, GraphMutationPort, GraphUpsertTransaction};

    if !harness_available() {
        return;
    }
    let tenant = GraphTenant::create();
    // Initial open installs catalog schema cleanly on empty tenant.
    let _initial = tenant.catalog_store().await;
    let client = tenant.client().await;

    // 1. Insert a corrupt legacy CatalogAsset missing `package_name` (and without package_key).
    client
        .upsert(GraphUpsertTransaction {
            query: "{ q(func: uid(0x1)) { uid } }".into(),
            blocks: vec![GraphMutationBlock::set(
                "_:bad_asset <dgraph.type> \"CatalogAsset\" .\n\
                 _:bad_asset <hodei.catalog.asset.key> \"acme|reg|corrupt/no-pkg.bin\" .\n\
                 _:bad_asset <hodei.catalog.asset.account> \"acme\" .\n\
                 _:bad_asset <hodei.catalog.asset.repository> \"reg\" .\n\
                 _:bad_asset <hodei.catalog.asset.asset_path> \"corrupt/no-pkg.bin\" .\n",
            )],
            commit_now: true,
        })
        .await
        .expect("seed corrupt legacy asset");

    let Err(err) =
        DgraphCatalogStore::open(client.clone(), Arc::new(hodei_catalog::AllowAllAuthorizer)).await
    else {
        panic!("open() must fail closed when a legacy CatalogAsset lacks package_name");
    };
    assert!(
        matches!(err, CatalogError::Corrupt { kind: "asset", ref detail, .. }
            if detail.contains("hodei.catalog.asset.package_name")),
        "expected Corrupt error diagnosing missing asset package_name, got {err:?}"
    );

    // Clean up corrupt asset and verify corrupt legacy CatalogVersion (blank account) also fails closed.
    client
        .upsert(GraphUpsertTransaction {
            query:
                "{ bad as var(func: eq(hodei.catalog.asset.key, \"acme|reg|corrupt/no-pkg.bin\")) \
                     q(func: uid(bad)) { uid } }"
                    .into(),
            blocks: vec![GraphMutationBlock {
                cond: None,
                set_nquads: String::new(),
                delete_nquads: "uid(bad) * * .\n".into(),
            }],
            commit_now: true,
        })
        .await
        .expect("remove corrupt legacy asset");

    client
        .upsert(GraphUpsertTransaction {
            query: "{ q(func: uid(0x1)) { uid } }".into(),
            blocks: vec![GraphMutationBlock::set(
                "_:bad_ver <dgraph.type> \"CatalogVersion\" .\n\
                 _:bad_ver <hodei.catalog.version.key> \"acme|reg|corrupt-pkg|1.0.0\" .\n\
                 _:bad_ver <hodei.catalog.version.account> \"   \" .\n\
                 _:bad_ver <hodei.catalog.version.repository> \"reg\" .\n\
                 _:bad_ver <hodei.catalog.version.package_name> \"corrupt-pkg\" .\n\
                 _:bad_ver <hodei.catalog.version.package_version> \"1.0.0\" .\n",
            )],
            commit_now: true,
        })
        .await
        .expect("seed corrupt legacy version");

    let Err(err_v) =
        DgraphCatalogStore::open(client.clone(), Arc::new(hodei_catalog::AllowAllAuthorizer)).await
    else {
        panic!("open() must fail closed when a legacy CatalogVersion has blank account");
    };
    assert!(
        matches!(err_v, CatalogError::Corrupt { kind: "version", ref detail, .. }
            if detail.contains("hodei.catalog.version.account")),
        "expected Corrupt error diagnosing blank version account, got {err_v:?}"
    );
}

#[tokio::test]
async fn backfill_conditional_blocks_prevent_ghost_uids_and_overwrites_on_concurrent_changes() {
    use hodei_graph_client::{GraphMutationBlock, GraphMutationPort, GraphUpsertTransaction};

    if !harness_available() {
        return;
    }
    let tenant = GraphTenant::create();
    let tmp = tempfile::tempdir().expect("temp dir");
    let cas = FileBlobStore::new(tmp.path().join("cas")).expect("CAS");
    let store = tenant.catalog_store().await;
    let client = tenant.client().await;

    store
        .create_repository(
            ACCOUNT,
            RepositoryDescriptor {
                hrn: repository_hrn("hodei", "artifacts", "eu", ACCOUNT, "reg"),
                account: ACCOUNT.to_string(),
                repo_key: "reg".to_string(),
                format: RepositoryFormat::Raw,
                mode: RepositoryMode::Hosted,
                config: RepositoryConfig::new(DigestScope::Global),
                created_at: Utc::now(),
                updated_at: Utc::now(),
            },
        )
        .await
        .expect("seed repository");

    for pkg in ["pkg-deleted", "pkg-modified", "pkg-survivor"] {
        let path = format!("{pkg}/1.0.0.bin");
        let payload = format!("payload-{pkg}").into_bytes();
        publish_package_asset(
            &store,
            &cas,
            &path,
            PackageCoordinates {
                package_name: pkg.into(),
                package_version: "1.0.0".into(),
            },
            &payload,
            &format!("corr-{pkg}"),
        )
        .await;
    }

    strip_package_keys_for_packages(
        &client,
        ACCOUNT,
        "reg",
        &["pkg-deleted", "pkg-modified", "pkg-survivor"],
    )
    .await;
    assert_eq!(count_legacy_without_package_key(&client).await, (3, 3));

    // Between the legacy page read and the batch upsert commit:
    // 1. Delete `pkg-deleted` (both CatalogAsset and CatalogVersion) concurrently.
    // 2. Populate `pkg-modified` concurrently with a sentinel package_key value.
    // 3. Leave `pkg-survivor` as a legacy node so it must be migrated in the same batch.
    let sentinel_key = "acme|reg|p|concurrent-newer-state";
    let hook_client = client.clone();
    let report = store
        .backfill_package_keys_with_before_commit_hook(16, None, move |batch_idx| {
            let hook_client = hook_client.clone();
            async move {
                if batch_idx != 0 {
                    return;
                }
                hook_client
                    .upsert(GraphUpsertTransaction {
                        query: "{ \
                            del_a as var(func: eq(hodei.catalog.asset.package_name, \"pkg-deleted\")) \
                            del_v as var(func: eq(hodei.catalog.version.package_name, \"pkg-deleted\")) \
                            mod_a as var(func: eq(hodei.catalog.asset.package_name, \"pkg-modified\")) \
                            mod_v as var(func: eq(hodei.catalog.version.package_name, \"pkg-modified\")) \
                            q(func: uid(del_a, del_v, mod_a, mod_v)) { uid } \
                        }"
                        .into(),
                        blocks: vec![
                            GraphMutationBlock {
                                cond: None,
                                set_nquads: String::new(),
                                delete_nquads: "uid(del_a) * * .\nuid(del_v) * * .\n".into(),
                            },
                            GraphMutationBlock::set(format!(
                                "uid(mod_a) <hodei.catalog.asset.package_key> \"{sentinel_key}\" .\n\
                                 uid(mod_v) <hodei.catalog.version.package_key> \"{sentinel_key}\" .\n"
                            )),
                        ],
                        commit_now: true,
                    })
                    .await
                    .expect("concurrent delete and update before backfill commit must succeed");
            }
        })
        .await
        .expect("backfill with concurrent modifications must succeed");

    assert_eq!(
        report,
        hodei_catalog_storage::PackageKeyBackfillReport {
            assets_updated: 1,
            versions_updated: 1,
            batches: 1,
            more_remaining: false,
        },
        "only the surviving legacy asset and version may be counted as updated"
    );
    assert_eq!(count_legacy_without_package_key(&client).await, (0, 0));

    let verify = client
        .execute_dql(
            "{ \
                ghost_assets(func: has(hodei.catalog.asset.package_key)) @filter(NOT type(CatalogAsset)) { uid } \
                ghost_versions(func: has(hodei.catalog.version.package_key)) @filter(NOT type(CatalogVersion)) { uid } \
                deleted_assets(func: eq(hodei.catalog.asset.package_key, \"acme|reg|p|pkg-deleted\")) { uid } \
                deleted_versions(func: eq(hodei.catalog.version.package_key, \"acme|reg|p|pkg-deleted\")) { uid } \
                modified_assets(func: eq(hodei.catalog.asset.package_name, \"pkg-modified\")) { hodei.catalog.asset.package_key } \
                modified_versions(func: eq(hodei.catalog.version.package_name, \"pkg-modified\")) { hodei.catalog.version.package_key } \
                survivor_assets(func: eq(hodei.catalog.asset.package_key, \"acme|reg|p|pkg-survivor\")) @filter(type(CatalogAsset)) { uid } \
                survivor_versions(func: eq(hodei.catalog.version.package_key, \"acme|reg|p|pkg-survivor\")) @filter(type(CatalogVersion)) { uid } \
            }",
        )
        .await
        .expect("post-backfill verification DQL must succeed");

    let count = |key: &str| {
        verify
            .json
            .get(key)
            .and_then(Value::as_array)
            .map_or(0, Vec::len)
    };
    assert_eq!(
        count("ghost_assets"),
        0,
        "deleted legacy asset must not produce a ghost UID without dgraph.type"
    );
    assert_eq!(
        count("ghost_versions"),
        0,
        "deleted legacy version must not produce a ghost UID without dgraph.type"
    );
    assert_eq!(
        count("deleted_assets"),
        0,
        "deleted legacy asset must not be resurrected with package_key"
    );
    assert_eq!(
        count("deleted_versions"),
        0,
        "deleted legacy version must not be resurrected with package_key"
    );
    assert_eq!(
        verify.json["modified_assets"]
            .as_array()
            .and_then(|arr| arr.first())
            .and_then(|n| n.get("hodei.catalog.asset.package_key"))
            .and_then(Value::as_str),
        Some(sentinel_key),
        "concurrently updated asset package_key must not be overwritten"
    );
    assert_eq!(
        verify.json["modified_versions"]
            .as_array()
            .and_then(|arr| arr.first())
            .and_then(|n| n.get("hodei.catalog.version.package_key"))
            .and_then(Value::as_str),
        Some(sentinel_key),
        "concurrently updated version package_key must not be overwritten"
    );
    assert_eq!(
        count("survivor_assets"),
        1,
        "surviving legacy asset in the same batch must be migrated"
    );
    assert_eq!(
        count("survivor_versions"),
        1,
        "surviving legacy version in the same batch must be migrated"
    );
}
