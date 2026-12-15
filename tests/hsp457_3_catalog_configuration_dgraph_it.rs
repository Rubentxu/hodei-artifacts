//! The declared configuration of a catalog repository, over the real catalog.
//!
//! The conditional edit of the configuration is decided by the **durable**
//! store: what is measured here is that the expectation the caller carries
//! (`expected_version` in the body, `If-Match` in the headers) reaches the
//! transaction of the graph, and that a stale one is refused there — the
//! configuration moves under the editor, and the editor writes nothing —
//! instead of degrading into an overwrite. The redacted view and the freeze
//! writers that carry the same expectation are measured on the same real
//! router:
//!
//! - the read answers the version the `ETag` carries, and never the value
//!   of a key that names a credential;
//! - a `PATCH` with the version that is stored lands and moves the version;
//!   the same `PATCH` with the version it read **before** another accepted
//!   edit is a `412` from the store, and nothing is written;
//! - the publication freeze (`PUT`/`DELETE` .../freeze) with a stale
//!   `If-Match` refuses and writes nothing;
//! - the dependency freeze (`POST /api/v1/freezes`, `/freezes/unpin`) with a
//!   stale `expected_version` is refused before anything is pinned or
//!   released, with `E_VERSION_STALE`.
//!
//! Gated on `HODEI_GRAPH_IT_ENDPOINT` (host and port, gRPC, no scheme);
//! serialize with `--test-threads=1`.

use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use async_trait::async_trait;
use axum::{
    Router,
    body::{Body, to_bytes},
    http::{Request, StatusCode},
};
use hodei_artifacts_api::audit::InMemoryAuditSink;
use hodei_artifacts_api::authorization::{AuthorizerPort, SharedAuthorizer};
use hodei_artifacts_api::gc::GcService;
use hodei_artifacts_api::{AppConfig, BootstrapConfig, bootstrap, router::build_router};
use hodei_authz::cedar::CedarAuthorizer;
use hodei_authz::hrn_mapper::HrnCedarMapper;
use hodei_authz::{
    AccountId, AuthenticationError, Credentials, PrincipalAuthenticator, PrincipalClaims,
    PrincipalId,
};
use hodei_catalog::search::{SearchHit, SearchPage, SearchQuery};
use hodei_catalog::{
    AllowAllAuthorizer, CatalogReader, CatalogSearch, CatalogWriter, DigestScope,
    RepositoryConfig, RepositoryDescriptor, RepositoryFormat, RepositoryMode, repository_hrn,
};
use hodei_catalog_storage::DgraphCatalogStore;
use hodei_graph_client::{GraphClient, GraphClientConfig};
use hodei_hub::blob::{BlobStore, FileBlobStore};
use serde_json::{Value, json};
use tempfile::TempDir;
use tower::ServiceExt;

fn nonce() -> String {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("system clock")
        .as_nanos()
        .to_string()
}

fn skip_or_fail() {
    // A demanded run with a missing harness FAILS: a skip here would be a
    // green without execution.
    assert!(
        std::env::var("HODEI_REQUIRE_IT").as_deref() != Ok("1"),
        "HODEI_REQUIRE_IT=1 but HODEI_GRAPH_IT_ENDPOINT is not set: a skipped IT is a false green"
    );
    eprintln!("SKIP: HODEI_GRAPH_IT_ENDPOINT is not set");
}

/// Tokens are `<user>@<account>`: the authenticator trusts them like a test
/// double, the service still derives the account from the verified principal.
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

/// Alice reads, edits and freezes the repositories of her account.
fn policy(account: &str) -> String {
    format!(
        r#"
permit(principal == Iam::User::"hrn:hodei:iam::{account}:User/alice",
       action in [
           Artifacts::Action::"ReadRepository",
           Artifacts::Action::"ManageRepositoryConfiguration",
           Artifacts::Action::"ManageRepositoryTags",
           Artifacts::Action::"ManageRepositoryAdmission",
           Artifacts::Action::"ManageRepositoryFreeze",
           Artifacts::Action::"ManageDependencyFreeze"
       ],
       resource);
"#
    )
}

/// The search of the suite is not exercised: the honest empty page.
struct NoSearch;

#[async_trait]
impl CatalogSearch for NoSearch {
    async fn repositories(
        &self,
        _principal_account: &str,
    ) -> Result<Vec<RepositoryDescriptor>, hodei_catalog::CatalogError> {
        Ok(Vec::new())
    }

    async fn search(
        &self,
        _principal_account: &str,
        _permitted: &[RepositoryDescriptor],
        _query: &SearchQuery,
    ) -> Result<SearchPage, hodei_catalog::CatalogError> {
        Ok(SearchPage {
            results: Vec::<SearchHit>::new(),
            total: Some(0),
            limit: 0,
            offset: 0,
            more: false,
        })
    }
}

struct Vertical {
    app: Router,
    store: Arc<DgraphCatalogStore>,
    cas: Arc<FileBlobStore>,
    #[allow(dead_code)]
    tmp: TempDir,
}

async fn mount(account: &str) -> Option<Vertical> {
    let endpoint = std::env::var("HODEI_GRAPH_IT_ENDPOINT").ok()?;
    let mut text =
        format!("endpoint = \"{endpoint}\"\n\n[tls]\nenabled = false\nca_cert_path = \"\"\n");
    let user = std::env::var("HODEI_GRAPH_IT_USER").unwrap_or_default();
    let password = std::env::var("HODEI_GRAPH_IT_PASSWORD").unwrap_or_default();
    if !user.is_empty() {
        text.push_str(&format!(
            "\n[credentials]\nuserid = \"{user}\"\npassword = \"{password}\"\n"
        ));
    }
    let graph = GraphClientConfig::from_toml_str(&text).expect("the IT configuration validates");
    let mut client = GraphClient::connect(graph.clone()).await.expect("Dgraph connects");
    client.login().await.expect("Dgraph ACL login succeeds");
    let client = Arc::new(client);
    let mut store = None;
    let mut last = String::new();
    for _ in 0..3 {
        match DgraphCatalogStore::open(client.clone(), Arc::new(AllowAllAuthorizer)).await {
            Ok(opened) => {
                store = Some(Arc::new(opened));
                break;
            }
            Err(error) => last = error.to_string(),
        }
    }
    let store = store.unwrap_or_else(|| panic!("the dgraph catalog store does not open: {last}"));
    let tmp = tempfile::tempdir().expect("temp dir");
    let mut config = AppConfig::default();
    config.security.raw_api_enabled = true;
    config.security.admin_api_enabled = true;
    config.graph = Some(graph);
    config.content.cas_path = tmp.path().join("cas").to_string_lossy().into_owned();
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
    let reader: Arc<dyn CatalogReader> = store.clone();
    let writer: Arc<dyn CatalogWriter> = store.clone();
    let cas = Arc::new(FileBlobStore::new(tmp.path().join("cas")).expect("the CAS"));
    let content: Arc<dyn BlobStore> = cas.clone();
    let ledger: Arc<dyn hodei_catalog::ContentLedger> = store.clone();
    let gc = Arc::new(GcService::new(ledger, content.clone(), Duration::ZERO).expect("the GC"));
    let state = state
        .with_catalog(reader, writer)
        .with_catalog_search(Arc::new(NoSearch))
        .with_content_store(content)
        .with_gc(gc)
        .with_audit_sink(Arc::new(InMemoryAuditSink::default()))
        .with_authenticator(Arc::new(TokenAuthenticator))
        .with_authorization(cedar(&policy(account)));
    Some(Vertical { app: build_router(state, &config), store, cas, tmp })
}

/// Seeds one hosted raw repository directly through the durable store.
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
                created_at: chrono::Utc::now(),
                updated_at: chrono::Utc::now(),
            },
        )
        .await
        .expect("the repository is created");
}

/// One request against the real router.
async fn answer(
    app: &Router,
    method: &str,
    path: &str,
    token: &str,
    body: Option<&str>,
    if_match: Option<&str>,
) -> (StatusCode, String) {
    let mut builder = Request::builder().method(method).uri(path);
    builder = builder.header("authorization", format!("Bearer {token}"));
    if let Some(value) = if_match {
        builder = builder.header("if-match", value);
    }
    let request = match body {
        Some(body) => builder
            .header("content-type", "application/json")
            .body(Body::from(body.to_string()))
            .expect("a request"),
        None => builder.body(Body::empty()).expect("a request"),
    };
    let response = app.clone().oneshot(request).await.expect("the service answers");
    let status = response.status();
    let bytes = to_bytes(response.into_body(), usize::MAX)
        .await
        .expect("the body is readable");
    (status, String::from_utf8_lossy(&bytes).to_string())
}

/// The configuration edit is decided by the durable store: the stale
/// expectation is a `412` from the transaction of the graph and writes
/// nothing; the current one lands and moves the version.
#[tokio::test]
async fn the_edit_is_decided_by_the_durable_version() {
    let Some(v) = mount("cfg-it").await else {
        skip_or_fail();
        return;
    };
    let account = "cfg-it";
    let key = format!("conf-{}", nonce());
    seed(&v, account, &key, json!({})).await;

    // The read: version 1, and the ETag carries it.
    let (status, body) = answer(
        &v.app,
        "GET",
        &format!("/api/v1/catalog/repositories/{key}/configuration"),
        &format!("alice@{account}"),
        None,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let view: Value = serde_json::from_str(&body).expect("the view is a JSON document");
    assert_eq!(view["version"], 1, "{body}");

    // The edit with the version that is stored lands.
    let (status, body) = answer(
        &v.app,
        "PATCH",
        &format!("/api/v1/catalog/repositories/{key}/configuration"),
        &format!("alice@{account}"),
        Some(r#"{"expected_version": 1, "tags": ["prod"]}"#),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let written: Value = serde_json::from_str(&body).expect("the answer is a JSON document");
    assert_eq!(written["version"], 2, "{body}");

    // The same edit, carrying the version it read before: the durable store
    // refuses it, names both versions, and nothing is written.
    let (status, body) = answer(
        &v.app,
        "PATCH",
        &format!("/api/v1/catalog/repositories/{key}/configuration"),
        &format!("alice@{account}"),
        Some(r#"{"expected_version": 1, "tags": ["other"]}"#),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::PRECONDITION_FAILED, "{body}");
    assert!(body.contains("1") && body.contains("2"), "{body}");
    let (status, body) = answer(
        &v.app,
        "GET",
        &format!("/api/v1/catalog/repositories/{key}/configuration"),
        &format!("alice@{account}"),
        None,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let view: Value = serde_json::from_str(&body).expect("the view is a JSON document");
    assert_eq!(view["version"], 2, "{body}");
    assert_eq!(view["settings"]["tags"], json!(["prod"]), "{body}");
}

/// The redacted view over the real store: the reference of a credential is
/// never shown.
#[tokio::test]
async fn the_view_redacts_the_credential_of_the_upstream() {
    let Some(v) = mount("cfg-it").await else {
        skip_or_fail();
        return;
    };
    let account = "cfg-it";
    let key = format!("redacted-{}", nonce());
    seed(
        &v,
        account,
        &key,
        json!({
            "upstream": {
                "id": "central",
                "base": "https://central.example.com/",
                "scopes": ["release"],
                "credential_ref": "env:CENTRAL_TOKEN"
            }
        }),
    )
    .await;
    let (status, body) = answer(
        &v.app,
        "GET",
        &format!("/api/v1/catalog/repositories/{key}/configuration"),
        &format!("alice@{account}"),
        None,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(body.contains("credential_ref"), "{body}");
    assert!(body.contains("[REDACTED]"), "{body}");
    assert!(!body.contains("CENTRAL_TOKEN"), "{body}");
}

/// The publication freeze with a stale `If-Match` refuses at the durable
/// store and writes nothing; the release too.
#[tokio::test]
async fn the_publication_freeze_carries_the_version_to_the_durable_store() {
    let Some(v) = mount("cfg-it").await else {
        skip_or_fail();
        return;
    };
    let account = "cfg-it";
    let key = format!("freeze-{}", nonce());
    seed(&v, account, &key, json!({})).await;

    // Stale: nothing is written.
    let (status, body) = answer(
        &v.app,
        "PUT",
        &format!("/api/v1/catalog/repositories/{key}/freeze"),
        &format!("alice@{account}"),
        Some(r#"{"scope": "all", "reason": "audit"}"#),
        Some("\"99\""),
    )
    .await;
    assert_eq!(status, StatusCode::PRECONDITION_FAILED, "{body}");
    let (_, body) = answer(
        &v.app,
        "GET",
        &format!("/api/v1/catalog/repositories/{key}/configuration"),
        &format!("alice@{account}"),
        None,
        None,
    )
    .await;
    let view: Value = serde_json::from_str(&body).expect("the view is a JSON document");
    assert_eq!(view["version"], 1, "{body}");

    // Current: the freeze is declared, and the durable version moved.
    let (status, body) = answer(
        &v.app,
        "PUT",
        &format!("/api/v1/catalog/repositories/{key}/freeze"),
        &format!("alice@{account}"),
        Some(r#"{"scope": "all", "reason": "audit"}"#),
        Some("\"1\""),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");

    // The release with the stale version refuses too.
    let (status, body) = answer(
        &v.app,
        "DELETE",
        &format!("/api/v1/catalog/repositories/{key}/freeze"),
        &format!("alice@{account}"),
        None,
        Some("\"1\""),
    )
    .await;
    assert_eq!(status, StatusCode::PRECONDITION_FAILED, "{body}");
}

/// The dependency freeze with a stale `expected_version` places nothing,
/// and its release releases nothing.
#[tokio::test]
async fn the_dependency_freeze_carries_the_version_to_the_durable_store() {
    let Some(v) = mount("cfg-it").await else {
        skip_or_fail();
        return;
    };
    let account = "cfg-it";
    let key = format!("pin-{}", nonce());
    seed(&v, account, &key, json!({})).await;

    // Something under the prefix, in the durable CAS the freeze verifies.
    let bytes = b"the configuration the freeze pins".to_vec();
    v.cas.put(&bytes).await.expect("the content is stored");
    let digest = hodei_evidence::domain::content::ContentDigest::of_bytes(&bytes);
    let path = "app/config.txt";
    v.store
        .publish(
            account,
            hodei_catalog::Publication {
                repository: key.clone(),
                asset_path: path.to_string(),
                coordinates: hodei_catalog::PackageCoordinates {
                    package_name: "app".to_string(),
                    package_version: "1.0.0".to_string(),
                },
                digest,
                size_bytes: bytes.len() as u64,
                tags: Vec::new(),
                actor: "alice".to_string(),
                correlation_id: "it".to_string(),
                overwrite: false,
                precondition: None,
                subject: None,
            },
        )
        .await
        .expect("the asset is published");

    // Stale: nothing is pinned.
    let (status, body) = answer(
        &v.app,
        "POST",
        "/api/v1/freezes",
        &format!("alice@{account}"),
        Some(&json!({ "repository": key, "expected_version": 99 }).to_string()),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::PRECONDITION_FAILED, "{body}");
    assert!(body.contains("E_VERSION_STALE"), "{body}");

    // Current: the freeze is placed.
    let (status, body) = answer(
        &v.app,
        "POST",
        "/api/v1/freezes",
        &format!("alice@{account}"),
        Some(&json!({ "repository": key, "expected_version": 1 }).to_string()),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let created: Value = serde_json::from_str(&body).expect("the answer is a JSON document");
    let id = created["id"].as_str().expect("the freeze id").to_string();

    // The release with a stale expectation releases nothing.
    let (status, body) = answer(
        &v.app,
        "POST",
        "/api/v1/freezes/unpin",
        &format!("alice@{account}"),
        Some(&json!({ "id": id, "expected_version": 99 }).to_string()),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::PRECONDITION_FAILED, "{body}");
    assert!(body.contains("E_VERSION_STALE"), "{body}");

    // The release with the current version releases it.
    let (status, body) = answer(
        &v.app,
        "POST",
        "/api/v1/freezes/unpin",
        &format!("alice@{account}"),
        Some(&json!({ "id": id, "expected_version": 1 }).to_string()),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
}
