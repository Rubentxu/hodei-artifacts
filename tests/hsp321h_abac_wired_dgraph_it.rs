//! HSP-321 tramo h: ABAC by resource tags, wired into the real decision points.
//!
//! The trusted namespace and tags of a repository (`config_settings.tags`)
//! travel with every repository decision (`authorize_repository`), so a Cedar
//! policy can read `resource.tags`. This suite drives the real router (raw
//! publish and download) over the real Dgraph catalog with a real Cedar engine:
//!
//! - a principal whose policy asks for the tag is admitted (publish + download);
//! - the same principal on a repository without the tag is denied (403);
//! - an account that has a same-named repository without the tag does not
//!   inherit the tag of the other account's repository;
//! - an undecidable outcome (a policy that errors, a malformed stored tag)
//!   is a denial, never a permit;
//! - declaring tags needs `ManageRepositoryTags`; `CreateRepository` alone
//!   (the only repository-writing grant that exists) neither writes nor
//!   escalates through tags.
//!
//! Gated on `HODEI_GRAPH_IT_ENDPOINT`; serialize with `--test-threads=1`.

use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use async_trait::async_trait;
use axum::{
    Router,
    body::{Body, to_bytes},
    http::{Method, Request, StatusCode, header},
};
use cedar_policy::Entities;
use chrono::Utc;
use hodei_artifacts_api::audit::{AuditResult, InMemoryAuditSink};
use hodei_artifacts_api::authorization::{AuthorizerPort, CachedAuthorizer, SharedAuthorizer};
use hodei_artifacts_api::{AppConfig, BootstrapConfig, bootstrap, router::build_router};
use hodei_authz::cedar::CedarAuthorizer;
use hodei_authz::hrn_mapper::HrnCedarMapper;
use hodei_authz::{
    AccountId, AuthenticationError, Credentials, PrincipalAuthenticator, PrincipalClaims,
    PrincipalId,
};
use hodei_catalog::{
    AllowAllAuthorizer, CatalogError, CatalogReader, CatalogWriter, DigestScope, RepositoryConfig,
    RepositoryDescriptor, RepositoryFormat, RepositoryMode, repository_hrn,
};
use hodei_catalog_storage::DgraphCatalogStore;
use hodei_graph_client::{GraphClient, GraphClientConfig};
use hodei_hub::blob::FileBlobStore;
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

fn config_from_env() -> Option<GraphClientConfig> {
    let endpoint = std::env::var("HODEI_GRAPH_IT_ENDPOINT").ok()?;
    let user = std::env::var("HODEI_GRAPH_IT_USER").unwrap_or_default();
    let password = std::env::var("HODEI_GRAPH_IT_PASSWORD").unwrap_or_default();
    let mut text =
        format!("endpoint = \"{endpoint}\"\n\n[tls]\nenabled = false\nca_cert_path = \"\"\n");
    if !user.is_empty() {
        text.push_str(&format!(
            "\n[credentials]\nuserid = \"{user}\"\npassword = \"{password}\"\n"
        ));
    }
    Some(GraphClientConfig::from_toml_str(&text).expect("the IT configuration validates"))
}

async fn open_store() -> Option<Arc<DgraphCatalogStore>> {
    let Some(config) = config_from_env() else {
        eprintln!("SKIP: HODEI_GRAPH_IT_ENDPOINT is not set");
        return None;
    };
    let mut client = GraphClient::connect(config).await.expect("Dgraph connects");
    client.login().await.expect("Dgraph ACL login succeeds");
    let client = Arc::new(client);
    let mut last = String::new();
    for _ in 0..3 {
        match DgraphCatalogStore::open(client.clone(), Arc::new(AllowAllAuthorizer)).await {
            Ok(store) => return Some(Arc::new(store)),
            Err(error) => {
                last = error.to_string();
                tokio::time::sleep(std::time::Duration::from_millis(250)).await;
            }
        }
    }
    panic!("the dgraph catalog store does not open: {last}");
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
            Entities::empty(),
            Arc::new(HrnCedarMapper),
        )
        .expect("the policy parses"),
    )))
}

/// The bundle of the suite, for the accounts `a` and `b`.
fn policy(a: &str, b: &str) -> String {
    format!(
        r#"
// alice reads and publishes only what carries the `prod` tag.
permit(principal == Iam::User::"hrn:hodei:iam::{a}:User/alice",
       action in [Artifacts::Action::"UploadAsset", Artifacts::Action::"DownloadAsset"],
       resource) when {{ resource.tags.contains("prod") }};
// mallory (another account) has the very same ABAC grant.
permit(principal == Iam::User::"hrn:hodei:iam::{b}:User/mallory",
       action in [Artifacts::Action::"UploadAsset", Artifacts::Action::"DownloadAsset"],
       resource) when {{ resource.tags.contains("prod") }};
// erin's policy cannot be evaluated: the resource has no `owner` attribute.
permit(principal == Iam::User::"hrn:hodei:iam::{a}:User/erin",
       action == Artifacts::Action::"DownloadAsset",
       resource) when {{ resource.owner == "erin" }};
// frank is unconditionally permitted: only a broken scope can stop him.
permit(principal == Iam::User::"hrn:hodei:iam::{a}:User/frank",
       action in [Artifacts::Action::"UploadAsset", Artifacts::Action::"DownloadAsset"],
       resource);
// gina reads the repository by the tag too (control for erin's failure).
permit(principal == Iam::User::"hrn:hodei:iam::{a}:User/gina",
       action == Artifacts::Action::"DownloadAsset",
       resource) when {{ resource.tags.contains("prod") }};
// zoe has a general grant; a forbid by tag cuts it (tag-based forbid).
permit(principal == Iam::User::"hrn:hodei:iam::{a}:User/zoe",
       action in [Artifacts::Action::"UploadAsset", Artifacts::Action::"DownloadAsset"],
       resource);
forbid(principal, action, resource)
       when {{ resource has tags && resource.tags.contains("frozen") }};
// creator may create repositories and nothing else; it holds NO tag grant.
permit(principal == Iam::User::"hrn:hodei:iam::{a}:User/creator",
       action == Artifacts::Action::"CreateRepository", resource);
// manager may create repositories AND manage their tags.
permit(principal == Iam::User::"hrn:hodei:iam::{a}:User/manager",
       action in [Artifacts::Action::"CreateRepository", Artifacts::Action::"ManageRepositoryTags"],
       resource);
"#
    )
}

struct Vertical {
    app: Router,
    store: Arc<DgraphCatalogStore>,
    audit: Arc<InMemoryAuditSink>,
    #[allow(dead_code)]
    tmp: TempDir,
}

async fn mount(account_a: &str, account_b: &str) -> Option<Vertical> {
    mount_with_authorizer(cedar(&policy(account_a, account_b))).await
}

async fn mount_with_authorizer(authorizer: Arc<dyn AuthorizerPort>) -> Option<Vertical> {
    let store = open_store().await?;
    let tmp = tempfile::tempdir().expect("temp dir");
    let mut config = AppConfig::default();
    config.security.raw_api_enabled = true;
    config.security.oci_api_enabled = true;
    config.graph = config_from_env();
    config.content.cas_path = tmp
        .path()
        .join("bootstrap-cas")
        .to_string_lossy()
        .into_owned();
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
    let content: Arc<dyn hodei_hub::blob::BlobStore> =
        Arc::new(FileBlobStore::new(tmp.path().join("cas")).expect("the CAS"));
    let audit = Arc::new(InMemoryAuditSink::new());
    let state = state
        .with_catalog(reader, writer)
        .with_catalog_search(store.clone())
        .with_content_store(content)
        .with_audit_sink(audit.clone())
        .with_authenticator(Arc::new(TokenAuthenticator))
        .with_authorization(authorizer);
    Some(Vertical {
        app: build_router(state, &config),
        store,
        audit,
        tmp,
    })
}

async fn seed(store: &DgraphCatalogStore, account: &str, key: &str, settings: Value) {
    seed_as(store, account, key, settings, RepositoryFormat::Raw).await;
}

async fn seed_as(
    store: &DgraphCatalogStore,
    account: &str,
    key: &str,
    settings: Value,
    format: RepositoryFormat,
) {
    seed_with_mode(
        store,
        account,
        key,
        settings,
        format,
        RepositoryMode::Hosted,
    )
    .await;
}

async fn seed_with_mode(
    store: &DgraphCatalogStore,
    account: &str,
    key: &str,
    settings: Value,
    format: RepositoryFormat,
    mode: RepositoryMode,
) {
    let mut config = RepositoryConfig::new(DigestScope::Global);
    config.config_settings = settings;
    store
        .create_repository(
            account,
            RepositoryDescriptor {
                hrn: repository_hrn("hodei", "artifacts", "eu", account, key),
                account: account.to_string(),
                repo_key: key.to_string(),
                format,
                mode,
                config,
                created_at: Utc::now(),
                updated_at: Utc::now(),
            },
        )
        .await
        .expect("the repository is seeded");
}

async fn update_settings(store: &DgraphCatalogStore, account: &str, key: &str, settings: Value) {
    let existing = store
        .repository(account, key)
        .await
        .expect("the repository exists");
    let mut config = existing.config;
    config.config_settings = settings;
    store
        .update_config(account, key, config)
        .await
        .expect("the repository config updates");
}

async fn send(
    app: &Router,
    method: Method,
    uri: &str,
    token: &str,
    body: Vec<u8>,
) -> (StatusCode, Vec<u8>) {
    let mut builder = Request::builder()
        .method(method)
        .uri(uri)
        .header(header::HOST, "127.0.0.1")
        .header(header::AUTHORIZATION, format!("Bearer {token}"));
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

async fn put(app: &Router, repo: &str, token: &str) -> StatusCode {
    send(
        app,
        Method::PUT,
        &format!("/repository/{repo}/file.txt"),
        token,
        b"payload".to_vec(),
    )
    .await
    .0
}

async fn get(app: &Router, repo: &str, token: &str) -> (StatusCode, Vec<u8>) {
    send(
        app,
        Method::GET,
        &format!("/repository/{repo}/file.txt"),
        token,
        Vec::new(),
    )
    .await
}

async fn create(app: &Router, token: &str, name: &str, settings: Option<Value>) -> StatusCode {
    let mut body = json!({"name": name, "format": "raw", "mode": "hosted"});
    if let Some(settings) = settings {
        body["settings"] = settings;
    }
    send(
        app,
        Method::POST,
        "/api/v1/catalog/repositories",
        token,
        serde_json::to_vec(&body).unwrap(),
    )
    .await
    .0
}

#[tokio::test]
async fn a_tag_in_the_policy_admits_publish_and_download_and_nothing_else() {
    let (a, b) = (
        format!("h{}a", &nonce()[8..]),
        format!("h{}b", &nonce()[8..]),
    );
    let Some(v) = mount(&a, &b).await else { return };
    seed(&v.store, &a, "tagged", json!({"tags": ["prod", "eu"]})).await;
    seed(&v.store, &a, "plain", json!({})).await;
    seed(&v.store, &b, "tagged", json!({"tags": ["prod"]})).await; // same key, same tag
    let alice = format!("alice@{a}");

    // Allowed tag: publish and download succeed end to end.
    assert!(put(&v.app, "tagged", &alice).await.is_success());
    let (status, body) = get(&v.app, "tagged", &alice).await;
    assert_eq!(
        (status, body.as_slice()),
        (StatusCode::OK, b"payload".as_slice())
    );

    // Same principal, repository without the tag: denied on both paths.
    assert_eq!(put(&v.app, "plain", &alice).await, StatusCode::FORBIDDEN);
    assert_eq!(get(&v.app, "plain", &alice).await.0, StatusCode::FORBIDDEN);

    // Account isolation: account B holds a same-named repository with the
    // SAME tag. The grant of A's alice does not serve B's principals, and
    // B's own grant does not serve A's.
    let (mallory, bob, alice_in_b) = (
        format!("mallory@{b}"),
        format!("bob@{b}"),
        format!("alice@{b}"),
    );
    assert!(
        put(&v.app, "tagged", &mallory).await.is_success(),
        "B's own grant works in B"
    );
    assert_eq!(get(&v.app, "tagged", &mallory).await.1, b"payload");
    assert_eq!(
        get(&v.app, "tagged", &bob).await.0,
        StatusCode::FORBIDDEN,
        "no grant in B"
    );
    assert_eq!(
        get(&v.app, "tagged", &alice_in_b).await.0,
        StatusCode::FORBIDDEN,
        "A's alice grant is bound to A's principal, not to the name"
    );
    // A's alice still reads A's repository, never B's content.
    assert_eq!(get(&v.app, "tagged", &alice).await.0, StatusCode::OK);
}

#[tokio::test]
async fn an_undecidable_outcome_is_a_denial_never_a_permit() {
    let (a, b) = (
        format!("h{}a", &nonce()[8..]),
        format!("h{}b", &nonce()[8..]),
    );
    let Some(v) = mount(&a, &b).await else { return };
    seed(&v.store, &a, "tagged", json!({"tags": ["prod"]})).await;
    // A malformed stored tag: the scope cannot be built.
    seed(&v.store, &a, "broken", json!({"tags": ["Not A Tag!"]})).await;
    seed(&v.store, &a, "notarray", json!({"tags": "prod"})).await;

    // A policy that errors while evaluating (Indeterminate) denies.
    let erin = format!("erin@{a}");
    // Control: gina, on the very same repository, is admitted by its tag, so
    // the repository and its scope are sound and the failure is the
    // evaluation error of erin's policy (a missing attribute).
    let gina = format!("gina@{a}");
    assert_eq!(
        get(&v.app, "tagged", &gina).await.0,
        StatusCode::NOT_FOUND,
        "admitted, asset absent"
    );
    // 500, not 403: an evaluation error is Indeterminate, distinct from a Deny.
    assert_eq!(
        get(&v.app, "tagged", &erin).await.0,
        StatusCode::INTERNAL_SERVER_ERROR
    );

    // frank is unconditionally permitted by policy: a scope that cannot be
    // built still blocks him (fail closed), on both paths.
    let frank = format!("frank@{a}");
    for repo in ["broken", "notarray"] {
        assert!(!put(&v.app, repo, &frank).await.is_success(), "{repo}");
        assert!(!get(&v.app, repo, &frank).await.0.is_success(), "{repo}");
    }
    // Control: the same frank on a well formed repository is admitted.
    assert!(put(&v.app, "tagged", &frank).await.is_success());
}

#[tokio::test]
async fn declaring_tags_needs_manage_repository_tags_and_create_alone_never_escalates() {
    let (a, b) = (
        format!("h{}a", &nonce()[8..]),
        format!("h{}b", &nonce()[8..]),
    );
    let Some(v) = mount(&a, &b).await else { return };
    let (creator, manager, alice) = (
        format!("creator@{a}"),
        format!("manager@{a}"),
        format!("alice@{a}"),
    );

    // CreateRepository without tags keeps working (no regression).
    assert_eq!(
        create(&v.app, &creator, "no-tags", Some(json!({}))).await,
        StatusCode::CREATED
    );

    // The creator tries to give itself the tag alice's policy needs: refused,
    // and the repository does not exist afterwards.
    let denied = create(&v.app, &creator, "sneaky", Some(json!({"tags": ["prod"]}))).await;
    assert_eq!(denied, StatusCode::FORBIDDEN);
    let absent = v.store.repository(&a, "sneaky").await;
    assert!(
        matches!(absent, Err(CatalogError::Missing { .. })),
        "{absent:?}"
    );
    assert_eq!(put(&v.app, "sneaky", &alice).await, StatusCode::NOT_FOUND);

    // Even an empty tag declaration is a tag write and needs the action.
    assert_eq!(
        create(&v.app, &creator, "empty-tags", Some(json!({"tags": []}))).await,
        StatusCode::FORBIDDEN
    );

    // The manager holds the explicit grant: the repository is created with
    // its tags and alice is admitted end to end by them.
    assert_eq!(
        create(&v.app, &manager, "blessed", Some(json!({"tags": ["prod"]}))).await,
        StatusCode::CREATED
    );
    assert!(put(&v.app, "blessed", &alice).await.is_success());
    assert_eq!(get(&v.app, "blessed", &alice).await.0, StatusCode::OK);

    // An invalid tag is a bad request, not a stored scope.
    assert_eq!(
        create(&v.app, &manager, "bad", Some(json!({"tags": ["NOT OK"]}))).await,
        StatusCode::BAD_REQUEST
    );
}

#[tokio::test]
async fn a_forbid_by_tag_cuts_every_wired_decision_point() {
    let (a, b) = (
        format!("h{}a", &nonce()[8..]),
        format!("h{}b", &nonce()[8..]),
    );
    let Some(v) = mount(&a, &b).await else { return };
    seed(&v.store, &a, "frozen-raw", json!({"tags": ["frozen"]})).await;
    seed(&v.store, &a, "open-raw", json!({"tags": ["prod"]})).await;
    seed_as(
        &v.store,
        &a,
        "frozen-oci",
        json!({"tags": ["frozen"]}),
        RepositoryFormat::Oci,
    )
    .await;
    seed_as(&v.store, &a, "open-oci", json!({}), RepositoryFormat::Oci).await;
    let zoe = format!("zoe@{a}");

    // raw publish and download.
    assert_eq!(put(&v.app, "frozen-raw", &zoe).await, StatusCode::FORBIDDEN);
    assert_eq!(
        get(&v.app, "frozen-raw", &zoe).await.0,
        StatusCode::FORBIDDEN
    );
    assert!(put(&v.app, "open-raw", &zoe).await.is_success());
    assert_eq!(get(&v.app, "open-raw", &zoe).await.0, StatusCode::OK);

    // OCI pull path (tag list): decision before any content lookup.
    let oci = |repo: &str| format!("/v2/{repo}/tags/list");
    let frozen = send(&v.app, Method::GET, &oci("frozen-oci"), &zoe, Vec::new())
        .await
        .0;
    assert_eq!(frozen, StatusCode::FORBIDDEN, "OCI must see the tags");
    let open = send(&v.app, Method::GET, &oci("open-oci"), &zoe, Vec::new())
        .await
        .0;
    assert_eq!(open, StatusCode::OK);

    // The package view: the decision precedes the asset lookup (absent asset
    // is 404 when admitted, 403 when the tag forbids).
    let package = |repo: &str| format!("/api/v1/packages/{repo}/none.bin");
    assert_eq!(
        send(
            &v.app,
            Method::GET,
            &package("frozen-raw"),
            &zoe,
            Vec::new()
        )
        .await
        .0,
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        send(&v.app, Method::GET, &package("open-raw"), &zoe, Vec::new())
            .await
            .0,
        StatusCode::NOT_FOUND
    );
}

#[tokio::test]
async fn cargo_proxy_reads_enforce_abac_tags_and_forbid_before_upstream() {
    let (a, b) = (
        format!("h{}a", &nonce()[8..]),
        format!("h{}b", &nonce()[8..]),
    );
    let cached = Arc::new(CachedAuthorizer::new(cedar(&policy(&a, &b)), 64));
    let Some(v) = mount_with_authorizer(cached.clone()).await else {
        return;
    };
    let proxy_settings = |tags: Value| {
        json!({
            "tags": tags,
            "proxy": {
                "upstream": {
                    "id": "lab",
                    "url": "http://127.0.0.1:1/",
                    "scopes": ["/"],
                    "max_bytes": 1_048_576,
                }
            }
        })
    };
    seed_with_mode(
        &v.store,
        &a,
        "frozen-cargo",
        proxy_settings(json!(["frozen"])),
        RepositoryFormat::Cargo,
        RepositoryMode::Proxy,
    )
    .await;
    seed_with_mode(
        &v.store,
        &a,
        "open-cargo",
        proxy_settings(json!(["prod"])),
        RepositoryFormat::Cargo,
        RepositoryMode::Proxy,
    )
    .await;
    let zoe = format!("zoe@{a}");

    // Account-wide permit + tag forbid: both Cargo proxy index and download
    // are denied with 403 before reaching guard_against_hosted or upstream.
    for path in [
        "/cargo/frozen-cargo/ho/de/hodei-pkg",
        "/cargo/frozen-cargo/api/v1/crates/hodei-pkg/1.0.0/download",
    ] {
        assert_eq!(
            send(&v.app, Method::GET, path, &zoe, Vec::new()).await.0,
            StatusCode::FORBIDDEN,
            "cargo proxy must enforce ABAC on {path}"
        );
    }

    // Without the forbid tag, zoe passes the authorization gate (fails later
    // in the proxy layer because no proxy plane/upstream is wired, never 403).
    for path in [
        "/cargo/open-cargo/ho/de/hodei-pkg",
        "/cargo/open-cargo/api/v1/crates/hodei-pkg/1.0.0/download",
    ] {
        let status = send(&v.app, Method::GET, path, &zoe, Vec::new()).await.0;
        assert_ne!(
            status,
            StatusCode::FORBIDDEN,
            "open cargo proxy must pass ABAC on {path}"
        );
    }
    assert!(
        cached.cached_decisions() > 0,
        "decisions must be cached before tag revocation"
    );

    // Tag revocation: adding `frozen` changes the resource attribute
    // fingerprint, so CachedAuthorizer immediately recomputes and denies.
    update_settings(
        &v.store,
        &a,
        "open-cargo",
        proxy_settings(json!(["prod", "frozen"])),
    )
    .await;
    for path in [
        "/cargo/open-cargo/ho/de/hodei-pkg",
        "/cargo/open-cargo/api/v1/crates/hodei-pkg/1.0.0/download",
    ] {
        assert_eq!(
            send(&v.app, Method::GET, path, &zoe, Vec::new()).await.0,
            StatusCode::FORBIDDEN,
            "revoked cargo proxy must not serve a stale cached permit on {path}"
        );
    }
}

#[tokio::test]
async fn terraform_discovery_filters_by_abac_and_fails_closed_on_corrupt_tags() {
    let (a, b) = (
        format!("h{}a", &nonce()[8..]),
        format!("h{}b", &nonce()[8..]),
    );
    let cached = Arc::new(CachedAuthorizer::new(cedar(&policy(&a, &b)), 64));
    let Some(v) = mount_with_authorizer(cached.clone()).await else {
        return;
    };
    seed_as(
        &v.store,
        &a,
        "tf-open",
        json!({"tags": ["prod"]}),
        RepositoryFormat::Terraform,
    )
    .await;
    seed_as(
        &v.store,
        &a,
        "tf-frozen",
        json!({"tags": ["frozen"]}),
        RepositoryFormat::Terraform,
    )
    .await;
    let zoe = format!("zoe@{a}");
    let frank = format!("frank@{a}");

    // zoe is forbidden on tf-frozen by tag: discovery sees only tf-open (200),
    // never 409 and never leaking tf-frozen.
    let (status, body) = send(
        &v.app,
        Method::GET,
        "/.well-known/terraform.json",
        &zoe,
        Vec::new(),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let doc: Value = serde_json::from_slice(&body).expect("discovery JSON");
    assert_eq!(doc["modules.v1"], "/terraform/tf-open/v1/modules/");
    assert!(
        cached.cached_decisions() > 0,
        "decisions must be cached before tag revocation"
    );

    // Revocation via tag update: freezing tf-open immediately hides it (404),
    // with no stale cached permit reused.
    update_settings(&v.store, &a, "tf-open", json!({"tags": ["prod", "frozen"]})).await;
    assert_eq!(
        send(
            &v.app,
            Method::GET,
            "/.well-known/terraform.json",
            &zoe,
            Vec::new(),
        )
        .await
        .0,
        StatusCode::NOT_FOUND
    );

    // Without a tag limit on two repositories: discovery keeps its 409 behavior.
    update_settings(&v.store, &a, "tf-open", json!({})).await;
    update_settings(&v.store, &a, "tf-frozen", json!({})).await;
    assert_eq!(
        send(
            &v.app,
            Method::GET,
            "/.well-known/terraform.json",
            &frank,
            Vec::new(),
        )
        .await
        .0,
        StatusCode::CONFLICT
    );

    // Malformed stored tag -> Indeterminate fails closed (500), never 404.
    update_settings(&v.store, &a, "tf-frozen", json!({"tags": ["Bad Tag!"]})).await;
    assert_eq!(
        send(
            &v.app,
            Method::GET,
            "/.well-known/terraform.json",
            &frank,
            Vec::new(),
        )
        .await
        .0,
        StatusCode::INTERNAL_SERVER_ERROR
    );
}

#[tokio::test]
async fn yum_hosted_metadata_enforces_abac_before_primary_checksum_lookup() {
    let (a, b) = (
        format!("h{}a", &nonce()[8..]),
        format!("h{}b", &nonce()[8..]),
    );
    let cached = Arc::new(CachedAuthorizer::new(cedar(&policy(&a, &b)), 64));
    let Some(v) = mount_with_authorizer(cached.clone()).await else {
        return;
    };
    seed_as(
        &v.store,
        &a,
        "yum-frozen",
        json!({"tags": ["frozen"]}),
        RepositoryFormat::Rpm,
    )
    .await;
    seed_as(
        &v.store,
        &a,
        "yum-open",
        json!({"tags": ["prod"]}),
        RepositoryFormat::Rpm,
    )
    .await;
    let zoe = format!("zoe@{a}");
    let wrong_primary = format!("/yum/yum-frozen/repodata/{}-primary.xml.gz", "0".repeat(64));

    // Every hosted yum metadata route must deny with 403 before computing
    // repodata or comparing the primary checksum (no 404 checksum oracle).
    for path in [
        "/yum/yum-frozen/repodata/repomd.xml",
        "/yum/yum-frozen/repodata/repomd.xml.asc",
        wrong_primary.as_str(),
    ] {
        assert_eq!(
            send(&v.app, Method::GET, path, &zoe, Vec::new()).await.0,
            StatusCode::FORBIDDEN,
            "yum hosted metadata must return 403 before checksum/catalog lookup on {path}"
        );
    }

    // Without the forbid tag, repomd serves 200 and a wrong primary checksum
    // answers 404 (previous behavior intact).
    assert_eq!(
        send(
            &v.app,
            Method::GET,
            "/yum/yum-open/repodata/repomd.xml",
            &zoe,
            Vec::new(),
        )
        .await
        .0,
        StatusCode::OK
    );
    let open_wrong_primary = format!("/yum/yum-open/repodata/{}-primary.xml.gz", "0".repeat(64));
    assert_eq!(
        send(&v.app, Method::GET, &open_wrong_primary, &zoe, Vec::new())
            .await
            .0,
        StatusCode::NOT_FOUND
    );
    assert!(
        cached.cached_decisions() > 0,
        "decisions must be cached before tag revocation"
    );

    // Revocation via tag update immediately turns yum-open into 403.
    update_settings(
        &v.store,
        &a,
        "yum-open",
        json!({"tags": ["prod", "frozen"]}),
    )
    .await;
    assert_eq!(
        send(
            &v.app,
            Method::GET,
            "/yum/yum-open/repodata/repomd.xml",
            &zoe,
            Vec::new(),
        )
        .await
        .0,
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        send(&v.app, Method::GET, &open_wrong_primary, &zoe, Vec::new())
            .await
            .0,
        StatusCode::FORBIDDEN
    );
}

#[tokio::test]
async fn nuget_authenticated_service_index_enforces_abac_while_anonymous_stays_open() {
    let (a, b) = (
        format!("h{}a", &nonce()[8..]),
        format!("h{}b", &nonce()[8..]),
    );
    let cached = Arc::new(CachedAuthorizer::new(cedar(&policy(&a, &b)), 64));
    let Some(v) = mount_with_authorizer(cached.clone()).await else {
        return;
    };
    seed_as(
        &v.store,
        &a,
        "nuget-frozen",
        json!({"tags": ["frozen"]}),
        RepositoryFormat::NuGet,
    )
    .await;
    seed_as(
        &v.store,
        &a,
        "nuget-open",
        json!({"tags": ["prod"]}),
        RepositoryFormat::NuGet,
    )
    .await;
    let zoe = format!("zoe@{a}");

    // Authenticated service index obeys ABAC tag forbid and audits the denial.
    assert_eq!(
        send(
            &v.app,
            Method::GET,
            "/nuget/nuget-frozen/v3/index.json",
            &zoe,
            Vec::new(),
        )
        .await
        .0,
        StatusCode::FORBIDDEN
    );
    assert!(
        v.audit.events().iter().any(|event| {
            event.resource == "nuget-frozen/index"
                && event.result == AuditResult::Denied
                && event.actor() == format!("hrn:hodei:iam::{a}:User/zoe")
        }),
        "denied authenticated NuGet ServiceIndex must emit an AuditResult::Denied event"
    );
    let (open_status, open_body) = send(
        &v.app,
        Method::GET,
        "/nuget/nuget-open/v3/index.json",
        &zoe,
        Vec::new(),
    )
    .await;
    assert_eq!(open_status, StatusCode::OK);
    let index_doc: Value = serde_json::from_slice(&open_body).expect("service index JSON");
    assert_eq!(index_doc["version"], "3.0.0");

    // Anonymous service index (dotnet nuget push contract) does not touch the
    // catalog and keeps returning 200.
    let anonymous = v
        .app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::GET)
                .uri("/nuget/nuget-frozen/v3/index.json")
                .header(header::HOST, "127.0.0.1")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .expect("a response");
    assert_eq!(anonymous.status(), StatusCode::OK);
    assert!(
        cached.cached_decisions() > 0,
        "decisions must be cached before tag revocation"
    );

    // Revocation via tag update immediately denies authenticated reads and
    // records the denial in the audit trail.
    update_settings(
        &v.store,
        &a,
        "nuget-open",
        json!({"tags": ["prod", "frozen"]}),
    )
    .await;
    assert_eq!(
        send(
            &v.app,
            Method::GET,
            "/nuget/nuget-open/v3/index.json",
            &zoe,
            Vec::new(),
        )
        .await
        .0,
        StatusCode::FORBIDDEN
    );
    assert!(
        v.audit.events().iter().any(|event| {
            event.resource == "nuget-open/index" && event.result == AuditResult::Denied
        }),
        "revoked authenticated NuGet ServiceIndex must emit an AuditResult::Denied event"
    );
}

#[tokio::test]
async fn group_members_fail_closed_on_indeterminate_scope_and_skip_denied_members() {
    let (a, b) = (
        format!("h{}a", &nonce()[8..]),
        format!("h{}b", &nonce()[8..]),
    );
    let Some(v) = mount(&a, &b).await else { return };
    seed(&v.store, &a, "m-frozen", json!({"tags": ["frozen"]})).await;
    seed(&v.store, &a, "m-open", json!({"tags": ["prod"]})).await;
    seed(&v.store, &a, "m-broken", json!({"tags": ["Bad Tag!"]})).await;
    seed_with_mode(
        &v.store,
        &a,
        "grp-skip",
        json!({"group": {"members": ["m-frozen", "m-open"]}}),
        RepositoryFormat::Raw,
        RepositoryMode::Group,
    )
    .await;
    seed_with_mode(
        &v.store,
        &a,
        "grp-broken",
        json!({"group": {"members": ["m-broken", "m-open"]}}),
        RepositoryFormat::Raw,
        RepositoryMode::Group,
    )
    .await;
    seed_as(
        &v.store,
        &a,
        "oci-broken",
        json!({"tags": ["Bad Tag!"]}),
        RepositoryFormat::Oci,
    )
    .await;
    seed_with_mode(
        &v.store,
        &a,
        "oci-grp-broken",
        json!({"group": {"members": ["oci-broken"]}}),
        RepositoryFormat::Oci,
        RepositoryMode::Group,
    )
    .await;

    let zoe = format!("zoe@{a}");
    let frank = format!("frank@{a}");

    // Publish into m-open so grp-skip has content after skipping m-frozen.
    assert!(put(&v.app, "m-open", &zoe).await.is_success());
    let (status, body) = get(&v.app, "grp-skip", &zoe).await;
    assert_eq!(
        (status, body.as_slice()),
        (StatusCode::OK, b"payload".as_slice())
    );

    // A member with a corrupt ABAC tag (Indeterminate) must fail closed
    // instead of silently skipping to the next member.
    assert_eq!(
        get(&v.app, "grp-broken", &frank).await.0,
        StatusCode::INTERNAL_SERVER_ERROR
    );
    assert_eq!(
        send(
            &v.app,
            Method::GET,
            "/v2/oci-grp-broken/tags/list",
            &frank,
            Vec::new(),
        )
        .await
        .0,
        StatusCode::SERVICE_UNAVAILABLE
    );
}

struct SwappableAuthorizer {
    inner: std::sync::RwLock<Arc<dyn AuthorizerPort>>,
}

impl SwappableAuthorizer {
    fn new(inner: Arc<dyn AuthorizerPort>) -> Self {
        Self {
            inner: std::sync::RwLock::new(inner),
        }
    }

    fn swap(&self, next: Arc<dyn AuthorizerPort>) {
        *self
            .inner
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = next;
    }
}

impl AuthorizerPort for SwappableAuthorizer {
    fn authorize(
        &self,
        request: &hodei_authz::AuthorizationRequest,
    ) -> hodei_authz::AuthorizationOutcome {
        self.inner
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .authorize(request)
    }
}

#[tokio::test]
async fn policy_revocation_invalidates_cached_decisions_on_closed_surface_gaps() {
    let (a, b) = (
        format!("h{}a", &nonce()[8..]),
        format!("h{}b", &nonce()[8..]),
    );
    let swappable = Arc::new(SwappableAuthorizer::new(cedar(&policy(&a, &b))));
    let cached = Arc::new(CachedAuthorizer::new(swappable.clone(), 64));
    let Some(v) = mount_with_authorizer(cached.clone()).await else {
        return;
    };
    seed_as(
        &v.store,
        &a,
        "rev-tf",
        json!({"tags": ["prod"]}),
        RepositoryFormat::Terraform,
    )
    .await;
    seed_as(
        &v.store,
        &a,
        "rev-yum",
        json!({"tags": ["prod"]}),
        RepositoryFormat::Rpm,
    )
    .await;
    seed_as(
        &v.store,
        &a,
        "rev-nuget",
        json!({"tags": ["prod"]}),
        RepositoryFormat::NuGet,
    )
    .await;
    seed_with_mode(
        &v.store,
        &a,
        "rev-cargo",
        json!({
            "tags": ["prod"],
            "proxy": {
                "upstream": {
                    "id": "lab",
                    "url": "http://127.0.0.1:1/",
                    "scopes": ["/"],
                    "max_bytes": 1_048_576,
                }
            }
        }),
        RepositoryFormat::Cargo,
        RepositoryMode::Proxy,
    )
    .await;
    seed(&v.store, &a, "rev-member", json!({"tags": ["prod"]})).await;
    seed_with_mode(
        &v.store,
        &a,
        "rev-grp",
        json!({"group": {"members": ["rev-member"]}}),
        RepositoryFormat::Raw,
        RepositoryMode::Group,
    )
    .await;
    let zoe = format!("zoe@{a}");

    // Warm the decision cache with permitted reads across the closed surfaces.
    assert_eq!(
        send(
            &v.app,
            Method::GET,
            "/.well-known/terraform.json",
            &zoe,
            Vec::new(),
        )
        .await
        .0,
        StatusCode::OK
    );
    assert_eq!(
        send(
            &v.app,
            Method::GET,
            "/yum/rev-yum/repodata/repomd.xml",
            &zoe,
            Vec::new(),
        )
        .await
        .0,
        StatusCode::OK
    );
    assert_eq!(
        send(
            &v.app,
            Method::GET,
            "/nuget/rev-nuget/v3/index.json",
            &zoe,
            Vec::new(),
        )
        .await
        .0,
        StatusCode::OK
    );
    assert_ne!(
        send(
            &v.app,
            Method::GET,
            "/cargo/rev-cargo/ho/de/hodei-pkg",
            &zoe,
            Vec::new(),
        )
        .await
        .0,
        StatusCode::FORBIDDEN
    );
    assert!(put(&v.app, "rev-member", &zoe).await.is_success());
    assert_eq!(get(&v.app, "rev-grp", &zoe).await.0, StatusCode::OK);
    assert!(cached.cached_decisions() >= 6);

    // Revoke zoe's access by swapping the policy bundle with a tag forbid on
    // `prod` and invalidating through replace_policies: no stale permit may
    // survive on any route.
    let revoked_policy = format!(
        r#"
permit(principal == Iam::User::"hrn:hodei:iam::{a}:User/zoe",
       action in [Artifacts::Action::"UploadAsset", Artifacts::Action::"DownloadAsset"],
       resource);
forbid(principal, action, resource)
       when {{ resource has tags && resource.tags.contains("prod") }};
"#
    );
    cached.replace_policies(|| swappable.swap(cedar(&revoked_policy)));

    assert_eq!(
        send(
            &v.app,
            Method::GET,
            "/.well-known/terraform.json",
            &zoe,
            Vec::new(),
        )
        .await
        .0,
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        send(
            &v.app,
            Method::GET,
            "/yum/rev-yum/repodata/repomd.xml",
            &zoe,
            Vec::new(),
        )
        .await
        .0,
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        send(
            &v.app,
            Method::GET,
            "/nuget/rev-nuget/v3/index.json",
            &zoe,
            Vec::new(),
        )
        .await
        .0,
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        send(
            &v.app,
            Method::GET,
            "/cargo/rev-cargo/ho/de/hodei-pkg",
            &zoe,
            Vec::new(),
        )
        .await
        .0,
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        send(
            &v.app,
            Method::GET,
            "/cargo/rev-cargo/api/v1/crates/hodei-pkg/1.0.0/download",
            &zoe,
            Vec::new(),
        )
        .await
        .0,
        StatusCode::FORBIDDEN
    );
    // Group itself has no `prod` tag (permitted), while its member `rev-member`
    // is now forbidden by tag and must not be served from a stale cached permit.
    assert_eq!(get(&v.app, "rev-grp", &zoe).await.0, StatusCode::NOT_FOUND);
}
