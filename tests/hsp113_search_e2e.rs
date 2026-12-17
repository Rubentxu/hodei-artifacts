//! The search and the detail view, against the real router.
//!
//! What is measured here is not the SQL: that is in the contract of the
//! port, against the real database. What is measured is the **surface**:
//! that the account comes from the verified principal, that Cedar narrows
//! what is seen, and that the detail view does not confuse "nobody said
//! it is good" with "it is good".
//!
//! The two accounts are the hard case: the other account has an asset
//! with the same name and the same path, and the search of one account
//! cannot return neither the name nor the total of the other.

use std::sync::Arc;

use async_trait::async_trait;
use axum::body::Body;
use axum::http::{Request, StatusCode};
use cedar_policy::Entities;
use hodei_artifacts_api::authorization::{AuthorizerPort, SharedAuthorizer};
use hodei_artifacts_api::{AppConfig, BootstrapConfig, bootstrap, router::build_router};
use hodei_authz::cedar::CedarAuthorizer;
use hodei_authz::hrn_mapper::HrnCedarMapper;
use hodei_authz::{
    AccountId, AuthenticationError, AuthorizationOutcome, AuthorizationRequest, Credentials,
    IndeterminateReason, PrincipalAuthenticator, PrincipalClaims, PrincipalId,
};
use hodei_catalog::{
    CatalogWriter, DigestScope, PackageCoordinates, Publication, RepositoryConfig,
    RepositoryDescriptor, RepositoryFormat, RepositoryMode, TrustGrant, TrustLedger,
    repository_hrn,
};
use hodei_catalog_storage::DgraphCatalogStore;
use hodei_evidence::ContentDigest;
use serde_json::json;
use tower::ServiceExt;

// The graph profile of the harness: a REAL Dgraph namespace per application.
#[path = "support/graph_profile.rs"]
mod graph_profile;
use graph_profile::Workdir;

/// The first account.
const ACCOUNT: &str = "acme";
/// The second account.
const OTHER: &str = "other";
/// The repository the first account may read.
const READABLE: &str = "libs";
/// The repository the first account **cannot** read.
const UNREADABLE: &str = "private";
/// The repository of the second account.
const THEIRS: &str = "secrets";
/// The repository served on the trusted channel.
const TOOLS: &str = "tools";

/// The credential verifier of the test.
///
/// The token is the name of the person: there is no secret here, and the
/// account comes from the token and not from a header.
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
            "alice" => (ACCOUNT, "alice"),
            "carol" => (OTHER, "carol"),
            _ => return Err(AuthenticationError::InvalidCredentials),
        };
        Ok(PrincipalClaims::new(
            PrincipalId::new(format!("hrn:hodei:iam::{account}:User/{name}")).unwrap(),
            AccountId::new(account).unwrap(),
        ))
    }
}

/// The policy of the test.
///
/// Alice may read the content of two repositories of her account and not
/// the third: what Cedar does not grant, the search neither names nor
/// counts. Carol may only read hers.
///
/// The action is `DownloadAsset`, the one of the content: a listing says
/// what is inside, and that is what the search says.
fn cedar() -> Arc<dyn AuthorizerPort> {
    let policy = r#"permit(
        principal == Iam::User::"hrn:hodei:iam::acme:User/alice",
        action == Artifacts::Action::"DownloadAsset",
        resource == Artifacts::Repository::"hrn:hodei:artifacts:eu:acme:repository/libs"
    );
    permit(
        principal == Iam::User::"hrn:hodei:iam::acme:User/alice",
        action == Artifacts::Action::"DownloadAsset",
        resource == Artifacts::Repository::"hrn:hodei:artifacts:eu:acme:repository/apps"
    );
    permit(
        principal == Iam::User::"hrn:hodei:iam::acme:User/alice",
        action == Artifacts::Action::"DownloadAsset",
        resource == Artifacts::Repository::"hrn:hodei:artifacts:eu:acme:repository/tools"
    );
    permit(
        principal == Iam::User::"hrn:hodei:iam::other:User/carol",
        action == Artifacts::Action::"DownloadAsset",
        resource == Artifacts::Repository::"hrn:hodei:artifacts:eu:other:repository/secrets"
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

/// An authorizer that cannot decide.
///
/// The evaluation failed: it is not a denial, and it is not a permit
/// either. The surface must not answer as if it were a denial, because
/// an empty page says that there is nothing there, and nobody asked.
struct IndeterminateAuthorizer;

impl AuthorizerPort for IndeterminateAuthorizer {
    fn authorize(&self, _request: &AuthorizationRequest) -> AuthorizationOutcome {
        AuthorizationOutcome::indeterminate(IndeterminateReason::EvaluationError)
    }
}

/// A repository of the catalog.
fn descriptor(account: &str, key: &str, format: RepositoryFormat) -> RepositoryDescriptor {
    descriptor_with(account, key, format, serde_json::json!({}))
}

/// A repository of the catalog, with its settings.
fn descriptor_with(
    account: &str,
    key: &str,
    format: RepositoryFormat,
    settings: serde_json::Value,
) -> RepositoryDescriptor {
    let mut config = RepositoryConfig::new(DigestScope::Global);
    config.config_settings = settings;
    RepositoryDescriptor {
        hrn: repository_hrn("hodei", "artifacts", "eu", account, key),
        account: account.to_string(),
        repo_key: key.to_string(),
        format,
        mode: RepositoryMode::Hosted,
        config,
        created_at: chrono::Utc::now(),
        updated_at: chrono::Utc::now(),
    }
}

/// The application with a real catalog behind it.
async fn app() -> (
    axum::Router,
    Arc<DgraphCatalogStore>,
    Arc<hodei_trust_policy_storage::DgraphTrustStore>,
    Workdir,
) {
    app_with(cedar()).await
}

/// The application with the authorizer that is given.
async fn app_with(
    authorizer: Arc<dyn AuthorizerPort>,
) -> (
    axum::Router,
    Arc<DgraphCatalogStore>,
    Arc<hodei_trust_policy_storage::DgraphTrustStore>,
    Workdir,
) {
    app_with_content_routes(authorizer, true).await
}

async fn app_with_content_routes(
    authorizer: Arc<dyn AuthorizerPort>,
    enabled: bool,
) -> (
    axum::Router,
    Arc<DgraphCatalogStore>,
    Arc<hodei_trust_policy_storage::DgraphTrustStore>,
    Workdir,
) {
    let tmp = Workdir::new();
    let store = Arc::new(tmp.tenant().catalog_store().await);

    let mut config = AppConfig::default();
    config.security.admin_api_enabled = false;
    config.security.raw_api_enabled = enabled;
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
    let trust = Arc::new(tmp.tenant().trust_store().await);
    // The search and the trust ledger are the ones the production bootstrap
    // of the graph profile wired: this suite measures that wiring, not a
    // hand-built one. The catalog reader is the plain store: the one the
    // bootstrap wires verifies in the content store the bytes of every asset
    // it reads, and this suite publishes metadata only. `store` and `trust`
    // are handles on the same namespace, to seed it.
    let state = state
        .with_authorization(authorizer)
        .with_authenticator(Arc::new(TestAuthenticator))
        .with_catalog(store.clone(), store.clone());

    (build_router(state, &config), store, trust, tmp)
}

/// Publishes an asset and returns its digest.
async fn publish(
    store: &DgraphCatalogStore,
    account: &str,
    repository: &str,
    package: &str,
    version: &str,
    path: &str,
    subject: Option<ContentDigest>,
) -> ContentDigest {
    let digest = ContentDigest::of_bytes(path.as_bytes());
    store
        .publish(
            account,
            Publication {
                repository: repository.to_string(),
                asset_path: path.to_string(),
                coordinates: PackageCoordinates {
                    package_name: package.to_string(),
                    package_version: version.to_string(),
                },
                digest: digest.clone(),
                size_bytes: path.len() as u64,
                tags: Vec::new(),
                actor: format!("hrn:hodei:iam::{account}:User/alice"),
                correlation_id: "corr-hsp113".to_string(),
                overwrite: false,
                precondition: None,
                subject,
            },
        )
        .await
        .expect("published");
    digest
}

/// A catalog with two accounts, a repository that alice cannot read and
/// an asset with the same name in both.
async fn a_catalog(store: &DgraphCatalogStore) {
    for (account, key, format) in [
        (ACCOUNT, READABLE, RepositoryFormat::PyPi),
        (ACCOUNT, "apps", RepositoryFormat::Npm),
        (ACCOUNT, UNREADABLE, RepositoryFormat::Raw),
        (OTHER, THEIRS, RepositoryFormat::PyPi),
    ] {
        store
            .create_repository(account, descriptor(account, key, format))
            .await
            .expect("the repository is created");
    }
    // The repository served on the trusted channel: what is not granted
    // there does not come out.
    store
        .create_repository(
            ACCOUNT,
            descriptor_with(
                ACCOUNT,
                TOOLS,
                RepositoryFormat::Npm,
                serde_json::json!({ "trust": { "serve": "trusted" } }),
            ),
        )
        .await
        .expect("the repository is created");

    publish(
        store,
        ACCOUNT,
        READABLE,
        "labpkg",
        "1.0",
        "labpkg-1.0.whl",
        None,
    )
    .await;
    publish(
        store,
        ACCOUNT,
        READABLE,
        "labpkg",
        "1.1",
        "labpkg-1.1.whl",
        None,
    )
    .await;
    publish(
        store,
        ACCOUNT,
        "apps",
        "left-pad",
        "1.0.0",
        "left-pad-1.0.0.tgz",
        None,
    )
    .await;
    publish(
        store,
        ACCOUNT,
        UNREADABLE,
        "secretpkg",
        "1.0",
        "secretpkg-1.0.tar.gz",
        None,
    )
    .await;
    // The other account has an asset with the same name and the same path.
    publish(
        store,
        OTHER,
        THEIRS,
        "labpkg",
        "1.0",
        "labpkg-1.0.whl",
        None,
    )
    .await;
}

/// A search request.
fn search_request(token: &str, query: &str) -> Request<Body> {
    Request::builder()
        .method("GET")
        .uri(format!("/api/v1/search{query}"))
        .header("authorization", format!("Bearer {token}"))
        .body(Body::empty())
        .expect("a request")
}

/// A request for the detail of a package.
fn package_request(token: &str, repository: &str, path: &str) -> Request<Body> {
    Request::builder()
        .method("GET")
        .uri(format!("/api/v1/packages/{repository}/{path}"))
        .header("authorization", format!("Bearer {token}"))
        .body(Body::empty())
        .expect("a request")
}

/// The body of the response, as JSON.
async fn the_body(response: axum::response::Response) -> serde_json::Value {
    serde_json::from_slice(
        &axum::body::to_bytes(response.into_body(), 4 * 1024 * 1024)
            .await
            .expect("the body"),
    )
    .expect("the body is JSON")
}

/// The search of an account finds its own and not the foreign one.
#[tokio::test]
async fn the_search_finds_its_own_and_not_the_other_account() {
    let (app, store, _trust, _tmp) = app().await;
    a_catalog(&store).await;

    let response = app
        .clone()
        .oneshot(search_request("alice", "?package=labpkg"))
        .await
        .expect("the request");
    assert_eq!(response.status(), StatusCode::OK);
    let body = the_body(response).await;

    assert_eq!(body["total"], json!(2), "the two versions of the package");
    let results = body["results"].as_array().expect("the results");
    assert_eq!(results.len(), 2);
    for result in results {
        assert_eq!(result["repository"], READABLE);
        assert_eq!(result["package_name"], "labpkg");
    }
}

/// The other account does not come out in the names nor in the totals.
#[tokio::test]
async fn the_other_account_does_not_appear_in_the_names_nor_in_the_totals() {
    let (app, store, _trust, _tmp) = app().await;
    a_catalog(&store).await;

    let response = app
        .clone()
        .oneshot(search_request("carol", "?package=labpkg"))
        .await
        .expect("the request");
    assert_eq!(response.status(), StatusCode::OK);
    let body = the_body(response).await;

    // The total is the one of its account: the same name in the other
    // account does not add up, because a total that added up what is
    // foreign would say there is something where there is nothing to
    // see.
    assert_eq!(body["total"], json!(1), "the count of the other account");
    let results = body["results"].as_array().expect("the results");
    assert_eq!(results.len(), 1);
    assert_eq!(results[0]["repository"], THEIRS);

    // And the body names nothing of the other account.
    let text = serde_json::to_string(&body).expect("the body");
    assert!(!text.contains(READABLE), "the other repository is named");
    assert!(!text.contains("apps"), "the other repository is named");
    assert!(!text.contains(UNREADABLE), "the other repository is named");
}

/// The repository that Cedar does not grant neither comes out nor is counted.
#[tokio::test]
async fn a_repository_without_permission_neither_appears_nor_is_counted() {
    let (app, store, _trust, _tmp) = app().await;
    a_catalog(&store).await;

    let response = app
        .clone()
        .oneshot(search_request("alice", "?text=secretpkg"))
        .await
        .expect("the request");
    assert_eq!(response.status(), StatusCode::OK);
    let body = the_body(response).await;

    assert_eq!(
        body["total"],
        json!(0),
        "the unreadable repository is counted"
    );
    assert!(body["results"].as_array().expect("the results").is_empty());
}

/// A search without a credential is not a search.
#[tokio::test]
async fn the_search_needs_a_credential() {
    let (app, store, _trust, _tmp) = app().await;
    a_catalog(&store).await;

    let request = Request::builder()
        .method("GET")
        .uri("/api/v1/search?package=labpkg")
        .body(Body::empty())
        .expect("a request");
    let response = app.oneshot(request).await.expect("the request");
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
}

/// A query that does not say what it says is a 400.
#[tokio::test]
async fn a_query_that_does_not_say_what_it_says_is_a_400() {
    let (app, store, _trust, _tmp) = app().await;
    a_catalog(&store).await;

    for query in [
        "?pakcage=labpkg",
        "?package=labpkg&package=left-pad",
        "?limit=0",
        "?limit=not-a-number",
        "?digest=sha256:zz",
        "?attribute=colour=red",
    ] {
        let response = app
            .clone()
            .oneshot(search_request("alice", query))
            .await
            .expect("the request");
        assert_eq!(response.status(), StatusCode::BAD_REQUEST, "{query}");
    }
}

/// A request without filters is the walk over what there is, and the walk
/// does not name what the principal cannot read.
#[tokio::test]
async fn a_request_without_filters_is_the_walk_of_what_there_is() {
    let (app, store, _trust, _tmp) = app().await;
    a_catalog(&store).await;

    let response = app
        .clone()
        .oneshot(search_request("alice", ""))
        .await
        .expect("the request");
    assert_eq!(response.status(), StatusCode::OK);
    let body = the_body(response).await;

    // The two repositories that Cedar grants, and not the third.
    assert_eq!(
        body["total"],
        json!(3),
        "the assets of the readable repositories"
    );
    let repositories: Vec<&str> = body["results"]
        .as_array()
        .expect("the results")
        .iter()
        .map(|result| result["repository"].as_str().unwrap_or(""))
        .collect();
    assert!(repositories.contains(&READABLE));
    assert!(repositories.contains(&"apps"));
    assert!(!repositories.contains(&UNREADABLE));
}

#[tokio::test]
async fn detail_disables_downloads_when_content_routes_are_not_mounted() {
    let (app, store, _trust, _tmp) = app_with_content_routes(cedar(), false).await;
    for (repo, format, path, surface) in [
        (
            READABLE,
            RepositoryFormat::Raw,
            "demo/file.bin",
            "repository",
        ),
        (
            TOOLS,
            RepositoryFormat::Maven2,
            "com/acme/demo/1/demo-1.jar",
            "repository",
        ),
        (
            "apps",
            RepositoryFormat::Npm,
            "widget/-/widget-1.0.0.tgz",
            "npm",
        ),
    ] {
        store
            .create_repository(ACCOUNT, descriptor(ACCOUNT, repo, format))
            .await
            .unwrap();
        publish(&store, ACCOUNT, repo, "demo", "1", path, None).await;
        let response = app
            .clone()
            .oneshot(package_request("alice", repo, path))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let body = the_body(response).await;
        assert_eq!(body["download"]["kind"], "unavailable");
        assert!(
            body["download"]["reason"]
                .as_str()
                .unwrap()
                .contains("disabled")
        );
        assert!(body["download"].get("surface").is_none());
        let request = Request::builder()
            .uri(format!("/{surface}/{repo}/{path}"))
            .header("authorization", "Bearer alice")
            .body(Body::empty())
            .unwrap();
        assert_eq!(
            app.clone().oneshot(request).await.unwrap().status(),
            StatusCode::NOT_FOUND
        );
    }
}

#[tokio::test]
async fn detail_reports_format_specific_download_operations() {
    use hodei_hub::blob::{BlobStore, FileBlobStore};
    let (app, store, _trust, tmp) = app().await;
    let content = FileBlobStore::new(tmp.path().join("cas")).unwrap();
    store
        .create_repository(
            ACCOUNT,
            descriptor(ACCOUNT, READABLE, RepositoryFormat::Raw),
        )
        .await
        .unwrap();
    store
        .create_repository(ACCOUNT, descriptor(ACCOUNT, "apps", RepositoryFormat::Npm))
        .await
        .unwrap();
    publish(
        &store,
        ACCOUNT,
        READABLE,
        "demo",
        "1",
        "demo/file.bin",
        None,
    )
    .await;
    publish(
        &store,
        ACCOUNT,
        "apps",
        "widget",
        "1.0.0",
        "widget/-/widget-1.0.0.tgz",
        None,
    )
    .await;
    publish(
        &store, ACCOUNT, "apps", "widget", "metadata", "widget", None,
    )
    .await;
    store
        .create_repository(
            ACCOUNT,
            descriptor(ACCOUNT, TOOLS, RepositoryFormat::Maven2),
        )
        .await
        .unwrap();
    let maven_path = "com/acme/demo/1/demo-1.jar";
    publish(
        &store,
        ACCOUNT,
        TOOLS,
        "com.acme:demo",
        "1",
        maven_path,
        None,
    )
    .await;
    for (repo, path, expected) in [
        (
            TOOLS,
            maven_path,
            json!({"kind":"direct", "surface":"repository", "repository":TOOLS, "path":maven_path}),
        ),
        (
            READABLE,
            "demo/file.bin",
            json!({"kind":"direct", "surface":"repository", "repository":READABLE, "path":"demo/file.bin"}),
        ),
        (
            "apps",
            "widget/-/widget-1.0.0.tgz",
            json!({"kind":"direct", "surface":"npm", "repository":"apps", "path":"widget/-/widget-1.0.0.tgz"}),
        ),
    ] {
        let response = app
            .clone()
            .oneshot(package_request("alice", repo, path))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let body = the_body(response).await;
        assert_eq!(body["download"], expected);
        assert!(body["capsule"].is_object());
        content.put(path.as_bytes()).await.unwrap();
        let operation = &body["download"];
        let uri = format!(
            "/{}/{}/{}",
            operation["surface"].as_str().unwrap(),
            operation["repository"].as_str().unwrap(),
            operation["path"].as_str().unwrap()
        );
        let response = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri(&uri)
                    .header("authorization", "Bearer alice")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK, "{uri}");
        let bytes = axum::body::to_bytes(response.into_body(), 4096)
            .await
            .unwrap();
        assert_eq!(&bytes[..], path.as_bytes());
        let response = app
            .clone()
            .oneshot(Request::builder().uri(&uri).body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    }
    let response = app
        .oneshot(package_request("alice", "apps", "widget"))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(the_body(response).await["download"]["kind"], "unavailable");
}

#[tokio::test]
async fn npm_build_metadata_downloads_keep_literal_plus() {
    use hodei_hub::blob::{BlobStore, FileBlobStore};
    let (app, store, _trust, tmp) = app().await;
    store
        .create_repository(ACCOUNT, descriptor(ACCOUNT, "apps", RepositoryFormat::Npm))
        .await
        .unwrap();
    let content = FileBlobStore::new(tmp.path().join("cas")).unwrap();
    for (name, path) in [
        ("widget", "widget/-/widget-1.0.0+build.tgz"),
        ("@acme/widget", "@acme/widget/-/widget-1.0.0+build.tgz"),
    ] {
        publish(&store, ACCOUNT, "apps", name, "1.0.0+build", path, None).await;
        content.put(path.as_bytes()).await.unwrap();
        let response = app
            .clone()
            .oneshot(package_request("alice", "apps", path))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let body = the_body(response).await;
        assert_eq!(
            body["download"],
            json!({
                "kind": "direct", "surface": "npm", "repository": "apps", "path": path,
            })
        );
        // This is the protocol URI expected independently by the consumer's URL test.
        let uri = format!("/npm/apps/{}", path.replace('@', "%40"));
        let request = |uri: &str| {
            Request::builder()
                .uri(uri)
                .header("authorization", "Bearer alice")
                .body(Body::empty())
                .unwrap()
        };
        let response = app.clone().oneshot(request(&uri)).await.unwrap();
        assert_eq!(response.status(), StatusCode::OK, "{uri}");
        let bytes = axum::body::to_bytes(response.into_body(), 4096)
            .await
            .unwrap();
        assert_eq!(&bytes[..], path.as_bytes());
        let encoded_plus = uri.replace('+', "%2B");
        assert_eq!(
            app.clone()
                .oneshot(request(&encoded_plus))
                .await
                .unwrap()
                .status(),
            StatusCode::NOT_FOUND,
            "the npm grammar does not decode an escaped plus"
        );
    }
}

#[tokio::test]
async fn npm_destination_enforces_authorization_trust_and_format() {
    use hodei_hub::blob::{BlobStore, FileBlobStore};
    let (app, store, trust, tmp) = app().await;
    store
        .create_repository(
            ACCOUNT,
            descriptor(ACCOUNT, UNREADABLE, RepositoryFormat::Npm),
        )
        .await
        .unwrap();
    store
        .create_repository(
            ACCOUNT,
            descriptor_with(
                ACCOUNT,
                TOOLS,
                RepositoryFormat::Npm,
                json!({"trust": {"serve": "trusted"}}),
            ),
        )
        .await
        .unwrap();
    let path = "widget/-/widget-1.0.0.tgz";
    let digest = publish(&store, ACCOUNT, TOOLS, "widget", "1.0.0", path, None).await;
    FileBlobStore::new(tmp.path().join("cas"))
        .unwrap()
        .put(path.as_bytes())
        .await
        .unwrap();
    let request = |repo: &str, surface: &str| {
        Request::builder()
            .method("GET")
            .uri(format!("/{surface}/{repo}/{path}"))
            .header("authorization", "Bearer alice")
            .body(Body::empty())
            .unwrap()
    };
    assert_eq!(
        app.clone()
            .oneshot(request(UNREADABLE, "npm"))
            .await
            .unwrap()
            .status(),
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        app.clone()
            .oneshot(request(TOOLS, "npm"))
            .await
            .unwrap()
            .status(),
        StatusCode::NOT_FOUND
    );
    trust
        .grant(&[TrustGrant {
            account: ACCOUNT.to_owned(),
            repository: TOOLS.to_owned(),
            digest,
            decision_id: "dec-download".to_owned(),
            actor: "alice".to_owned(),
            granted_at: chrono::Utc::now(),
            revoked_at: None,
            revoked_by: None,
            revoke_reason: None,
            subject: None,
            policy_version: Some("1.0.0".to_owned()),
            capsule_hash: None,
            risk_version: None,
            valid_until: Some(chrono::Utc::now() + chrono::Duration::hours(1)),
        }])
        .await
        .unwrap();
    assert_eq!(
        app.clone()
            .oneshot(request(TOOLS, "npm"))
            .await
            .unwrap()
            .status(),
        StatusCode::OK
    );
    assert_eq!(
        app.oneshot(request(TOOLS, "repository"))
            .await
            .unwrap()
            .status(),
        StatusCode::NOT_FOUND
    );
}

/// The detail view says where the bytes are, what was published, what
/// it hangs from, what the evidence says and what has been decided.
#[tokio::test]
async fn the_detail_view_links_the_blob_the_metadata_and_the_decision() {
    let (app, store, _trust, _tmp) = app().await;
    a_catalog(&store).await;

    let response = app
        .clone()
        .oneshot(package_request("alice", READABLE, "labpkg-1.0.whl"))
        .await
        .expect("the request");
    assert_eq!(response.status(), StatusCode::OK);
    let body = the_body(response).await;

    assert_eq!(body["repository"], READABLE);
    assert_eq!(body["asset_path"], "labpkg-1.0.whl");
    assert_eq!(body["package_name"], "labpkg");
    assert_eq!(body["package_version"], "1.0");

    // The blob: where the bytes are.
    assert_eq!(body["blob"]["scope"], "global");
    assert!(body["blob"]["digest"]["value"].is_string());
    assert_eq!(body["blob"]["size_bytes"], body["size_bytes"]);

    // The original metadata: the version as it was published.
    assert_eq!(body["published"]["package_name"], "labpkg");
    assert_eq!(body["published"]["package_version"], "1.0");
    assert!(body["published"]["published_at"].is_string());

    // The line: what it hangs from.
    assert!(body["lineage"]["subject"].is_null());
    assert!(
        body["lineage"]["referrers"]
            .as_array()
            .expect("the referrers")
            .is_empty()
    );

    // The capsule: what the evidence says.
    assert!(
        !body["capsule"]["content_hash"]
            .as_str()
            .unwrap_or("")
            .is_empty()
    );

    // And the decision: without a grant, quarantined. There are no
    // findings, but that is not a trust: it is a silence.
    assert_eq!(body["trust"]["state"], "quarantined");
    assert!(body["trust"]["decision"].is_null());
}

/// A referrer hangs from the asset and the view says so.
#[tokio::test]
async fn the_view_says_whose_the_content_is() {
    let (app, store, _trust, _tmp) = app().await;
    a_catalog(&store).await;
    let subject = ContentDigest::of_bytes(b"labpkg-1.0.whl");
    publish(
        &store,
        ACCOUNT,
        READABLE,
        "sbom",
        "1.0",
        "sbom-1.0.spdx.json",
        Some(subject.clone()),
    )
    .await;

    let response = app
        .clone()
        .oneshot(package_request("alice", READABLE, "labpkg-1.0.whl"))
        .await
        .expect("the request");
    assert_eq!(response.status(), StatusCode::OK);
    let body = the_body(response).await;

    let referrers = body["lineage"]["referrers"]
        .as_array()
        .expect("the referrers");
    assert_eq!(referrers.len(), 1, "the referrer is not there");
    assert_eq!(referrers[0]["asset_path"], "sbom-1.0.spdx.json");
    assert_eq!(referrers[0]["subject"]["value"], subject.value);
}

/// The grant is what says the content is trusted, and it says it with
/// its decision.
#[tokio::test]
async fn the_grant_is_the_decision_that_says_it_is_trusted() {
    let (app, store, trust, _tmp) = app().await;
    a_catalog(&store).await;
    let digest = ContentDigest::of_bytes(b"labpkg-1.0.whl");
    trust
        .grant(&[TrustGrant {
            account: ACCOUNT.to_string(),
            repository: READABLE.to_string(),
            digest: digest.clone(),
            decision_id: "dec-hsp113".to_string(),
            actor: "hrn:hodei:iam::acme:User/alice".to_string(),
            granted_at: chrono::Utc::now(),
            revoked_at: None,
            revoked_by: None,
            revoke_reason: None,
            subject: None,
            policy_version: Some("1.0.0".to_string()),
            capsule_hash: None,
            risk_version: None,
            valid_until: Some(chrono::Utc::now() + chrono::Duration::hours(1)),
        }])
        .await
        .expect("the grant");

    let response = app
        .clone()
        .oneshot(package_request("alice", READABLE, "labpkg-1.0.whl"))
        .await
        .expect("the request");
    assert_eq!(response.status(), StatusCode::OK);
    let body = the_body(response).await;

    assert_eq!(body["trust"]["state"], "trusted");
    assert_eq!(body["trust"]["decision"]["decision_id"], "dec-hsp113");

    // And the search says it too, without rewriting anything.
    let response = app
        .oneshot(search_request("alice", "?package=labpkg"))
        .await
        .expect("the request");
    let body = the_body(response).await;
    let states: Vec<&str> = body["results"]
        .as_array()
        .expect("the results")
        .iter()
        .map(|result| result["trust_state"].as_str().unwrap_or(""))
        .collect();
    assert!(
        states.contains(&"trusted"),
        "the promotion is not in the search: {states:?}"
    );
}

/// The detail of an asset of another account does not exist.
#[tokio::test]
async fn the_detail_of_another_account_asset_does_not_exist() {
    let (app, store, _trust, _tmp) = app().await;
    a_catalog(&store).await;

    // The repository is not of carol's account: the same 404 as if it did
    // not exist, because answering differently would say it does.
    let response = app
        .clone()
        .oneshot(package_request("carol", READABLE, "labpkg-1.0.whl"))
        .await
        .expect("the request");
    assert_eq!(response.status(), StatusCode::NOT_FOUND);

    // And hers, which exists, is seen.
    let response = app
        .oneshot(package_request("carol", THEIRS, "labpkg-1.0.whl"))
        .await
        .expect("the request");
    assert_eq!(response.status(), StatusCode::OK);
}

/// The detail of an asset of a repository without permission is not seen.
#[tokio::test]
async fn the_detail_of_a_repository_without_permission_is_not_seen() {
    let (app, store, _trust, _tmp) = app().await;
    a_catalog(&store).await;

    let response = app
        .clone()
        .oneshot(package_request("alice", UNREADABLE, "secretpkg-1.0.tar.gz"))
        .await
        .expect("the request");
    assert_eq!(response.status(), StatusCode::FORBIDDEN);
}

/// The detail needs a credential.
#[tokio::test]
async fn the_detail_needs_a_credential() {
    let (app, store, _trust, _tmp) = app().await;
    a_catalog(&store).await;

    let request = Request::builder()
        .method("GET")
        .uri(format!("/api/v1/packages/{READABLE}/labpkg-1.0.whl"))
        .body(Body::empty())
        .expect("a request");
    let response = app.oneshot(request).await.expect("the request");
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
}

/// The paths of the results of a page.
fn the_paths(body: &serde_json::Value) -> Vec<String> {
    body["results"]
        .as_array()
        .expect("the results")
        .iter()
        .map(|result| result["asset_path"].as_str().expect("a path").to_string())
        .collect()
}

/// The search pages, and says whether there is more behind the page.
#[tokio::test]
async fn the_search_pages_and_says_whether_there_is_more() {
    let (app, store, _trust, _tmp) = app().await;
    a_catalog(&store).await;

    let first = app
        .clone()
        .oneshot(search_request("alice", "?limit=2"))
        .await
        .expect("the request");
    assert_eq!(first.status(), StatusCode::OK);
    let body = the_body(first).await;
    assert_eq!(body["total"], json!(3), "the three assets she can read");
    assert_eq!(body["more"], json!(true), "and there is one behind");
    assert_eq!(body["limit"], json!(2));
    assert_eq!(body["offset"], json!(0));
    let first_paths = the_paths(&body);

    let last = app
        .clone()
        .oneshot(search_request("alice", "?limit=2&offset=2"))
        .await
        .expect("the request");
    assert_eq!(last.status(), StatusCode::OK);
    let body = the_body(last).await;
    assert_eq!(body["more"], json!(false), "the last page is the last page");
    assert_eq!(body["offset"], json!(2));
    let last_paths = the_paths(&body);

    // No asset is repeated and none is lost.
    let mut all: Vec<String> = first_paths
        .iter()
        .chain(last_paths.iter())
        .cloned()
        .collect();
    let seen = all.len();
    all.sort();
    all.dedup();
    assert_eq!(all.len(), seen, "no asset is repeated");
    assert_eq!(seen, 3, "and none is lost");
}

/// A total that does not fit is not said, and the page says there is
/// more.
#[tokio::test]
async fn a_total_that_does_not_fit_is_not_said() {
    let (app, store, _trust, _tmp) = app().await;
    a_catalog(&store).await;

    // More assets than are counted: the total does not fit, and a number
    // that was not counted is not said.
    for index in 0..300 {
        publish(
            &store,
            ACCOUNT,
            READABLE,
            &format!("cargado-{index:05}"),
            "1.0",
            &format!("cargado-{index:05}.whl"),
            None,
        )
        .await;
    }

    let response = app
        .clone()
        .oneshot(search_request("alice", "?limit=10"))
        .await
        .expect("the request");
    assert_eq!(response.status(), StatusCode::OK);
    let body = the_body(response).await;

    assert_eq!(
        body["total"],
        serde_json::Value::Null,
        "the total is not said"
    );
    assert_eq!(body["more"], json!(true), "and there is more");
    assert_eq!(body["results"].as_array().expect("the results").len(), 10);
}

/// The filters of the search are the ones the client writes.
#[tokio::test]
async fn the_filters_of_the_search_are_the_ones_the_client_writes() {
    let (app, store, _trust, _tmp) = app().await;
    a_catalog(&store).await;

    // The attribute of the repository.
    let response = app
        .clone()
        .oneshot(search_request("alice", "?attribute=format%3Dpypi"))
        .await
        .expect("the request");
    assert_eq!(response.status(), StatusCode::OK);
    let body = the_body(response).await;
    assert_eq!(
        body["total"],
        json!(2),
        "the two assets of the PyPI repository"
    );

    // The digest of the content.
    let digest = ContentDigest::of_bytes(b"labpkg-1.0.whl");
    let response = app
        .clone()
        .oneshot(search_request(
            "alice",
            &format!("?digest=sha256:{}", digest.value),
        ))
        .await
        .expect("the request");
    assert_eq!(response.status(), StatusCode::OK);
    let body = the_body(response).await;
    assert_eq!(body["total"], json!(1), "the asset of that digest");
    assert_eq!(body["results"][0]["asset_path"], "labpkg-1.0.whl");

    // And the tag, which narrows by its coordinates.
    store
        .move_tag(
            ACCOUNT,
            READABLE,
            "latest",
            PackageCoordinates {
                package_name: "labpkg".to_string(),
                package_version: "1.1".to_string(),
            },
        )
        .await
        .expect("the tag moves");
    let response = app
        .clone()
        .oneshot(search_request("alice", "?tag=latest"))
        .await
        .expect("the request");
    assert_eq!(response.status(), StatusCode::OK);
    let body = the_body(response).await;
    assert_eq!(body["total"], json!(1), "the tag points at one version");
    assert_eq!(body["results"][0]["package_version"], "1.1");
}

/// The search by digest is resolved through the index of the digest, and
/// that index does not know of accounts.
///
/// Both accounts publish the same bytes, so the same digest is a row in
/// the graph twice, once per account. The digest roots the query and the
/// account and the repository stay as filters: the answer is the one row
/// of the account that asks, never the row of the other one, and a digest
/// that nobody published is an empty page.
#[tokio::test]
async fn the_digest_search_roots_at_the_digest_and_keeps_the_accounts_apart() {
    let (app, store, _trust, _tmp) = app().await;
    a_catalog(&store).await;

    let digest = ContentDigest::of_bytes(b"labpkg-1.0.whl");
    let response = app
        .clone()
        .oneshot(search_request(
            "alice",
            &format!("?digest=sha256:{}", digest.value),
        ))
        .await
        .expect("the request");
    assert_eq!(response.status(), StatusCode::OK);
    let body = the_body(response).await;
    assert_eq!(
        body["total"],
        json!(1),
        "the digest of the other account does not come out"
    );
    let results = body["results"].as_array().expect("the results");
    assert_eq!(results.len(), 1);
    assert_eq!(results[0]["repository"], READABLE);
    assert_eq!(results[0]["asset_path"], "labpkg-1.0.whl");

    // The same digest with the repository named: the digest still roots
    // the query and the repository narrows it, and the answer is the same
    // one row.
    let response = app
        .clone()
        .oneshot(search_request(
            "alice",
            &format!("?repository={READABLE}&digest=sha256:{}", digest.value),
        ))
        .await
        .expect("the request");
    assert_eq!(response.status(), StatusCode::OK);
    let body = the_body(response).await;
    assert_eq!(
        body["total"],
        json!(1),
        "the repository filter does not change the digest answer"
    );
    assert_eq!(body["results"][0]["asset_path"], "labpkg-1.0.whl");

    // A digest that nobody published is an empty page, and the detail of
    // what does not exist says that it does not exist.
    let nowhere = ContentDigest::of_bytes(b"no-such-asset-in-any-account");
    let response = app
        .clone()
        .oneshot(search_request(
            "alice",
            &format!("?digest=sha256:{}", nowhere.value),
        ))
        .await
        .expect("the request");
    assert_eq!(response.status(), StatusCode::OK);
    let body = the_body(response).await;
    assert_eq!(
        body["total"],
        json!(0),
        "a digest that does not exist is not a row"
    );
    assert!(body["results"].as_array().expect("the results").is_empty());
}

/// A repository served on the trusted channel does not show what has no
/// grant, and its detail answers that it does not exist.
#[tokio::test]
async fn the_trusted_channel_does_not_show_what_has_no_grant() {
    let (app, store, trust, _tmp) = app().await;
    a_catalog(&store).await;
    let digest = publish(
        &store,
        ACCOUNT,
        TOOLS,
        "toolpkg",
        "1.0.0",
        "toolpkg-1.0.0.tgz",
        None,
    )
    .await;

    // The search does not name it.
    let response = app
        .clone()
        .oneshot(search_request("alice", "?repository=tools"))
        .await
        .expect("the request");
    assert_eq!(response.status(), StatusCode::OK);
    let body = the_body(response).await;
    assert_eq!(
        body["total"],
        json!(0),
        "what is not granted is not counted"
    );
    assert!(body["results"].as_array().expect("the results").is_empty());

    // And the detail answers that it does not exist: a 403 would say
    // that the content exists.
    let response = app
        .clone()
        .oneshot(package_request("alice", TOOLS, "toolpkg-1.0.0.tgz"))
        .await
        .expect("the request");
    assert_eq!(response.status(), StatusCode::NOT_FOUND);

    // Granted, it comes out and its detail comes with it.
    trust
        .grant(&[TrustGrant {
            account: ACCOUNT.to_string(),
            repository: TOOLS.to_string(),
            digest: digest.clone(),
            decision_id: "dec-hsp113-e2e".to_string(),
            actor: "hrn:hodei:iam:acme:User/alice".to_string(),
            granted_at: chrono::Utc::now(),
            revoked_at: None,
            revoked_by: None,
            revoke_reason: None,
            subject: None,
            policy_version: Some("1.0.0".to_string()),
            capsule_hash: None,
            risk_version: None,
            valid_until: Some(chrono::Utc::now() + chrono::Duration::hours(1)),
        }])
        .await
        .expect("the grant");
    let response = app
        .clone()
        .oneshot(search_request("alice", "?repository=tools"))
        .await
        .expect("the request");
    assert_eq!(response.status(), StatusCode::OK);
    let body = the_body(response).await;
    assert_eq!(body["total"], json!(1), "the granted asset comes out");
    assert_eq!(body["results"][0]["trust_state"], "trusted");

    let response = app
        .clone()
        .oneshot(package_request("alice", TOOLS, "toolpkg-1.0.0.tgz"))
        .await
        .expect("the request");
    assert_eq!(response.status(), StatusCode::OK);
    let body = the_body(response).await;
    assert_eq!(body["trust"]["state"], "trusted");
    assert_eq!(body["trust"]["decision"]["decision_id"], "dec-hsp113-e2e");
}

/// An authorizer that cannot decide answers that it cannot answer.
///
/// A denial is a decision and the page leaves the repository out. An
/// authorizer that could not decide did not deny anything: an empty
/// page would say that there is nothing there, and nobody asked.
#[tokio::test]
async fn an_authorizer_that_cannot_decide_is_not_an_empty_page() {
    let (app, store, _trust, _tmp) = app_with(Arc::new(IndeterminateAuthorizer)).await;
    a_catalog(&store).await;

    let response = app
        .clone()
        .oneshot(search_request("alice", ""))
        .await
        .expect("the request");
    assert_eq!(
        response.status(),
        StatusCode::INTERNAL_SERVER_ERROR,
        "the search says that it cannot answer"
    );

    let response = app
        .clone()
        .oneshot(package_request("alice", READABLE, "labpkg-1.0.whl"))
        .await
        .expect("the request");
    assert_eq!(
        response.status(),
        StatusCode::INTERNAL_SERVER_ERROR,
        "and so does the detail"
    );
}

/// Free-text search requires at least 3 trimmed characters (HSP-335):
/// shorter inputs are rejected with 400 Bad Request before reaching Dgraph.
#[tokio::test]
async fn a_short_text_filter_is_rejected_with_400() {
    let (app, store, _trust, _tmp) = app().await;
    a_catalog(&store).await;

    for query in ["?text=", "?text=%20%20"] {
        let response = app
            .clone()
            .oneshot(search_request("alice", query))
            .await
            .expect("the request");
        assert_eq!(response.status(), StatusCode::BAD_REQUEST, "{query}");
    }

    for query in ["?text=a", "?text=ab", "?text=%20a%20", "?text=%20ab%20"] {
        let response = app
            .clone()
            .oneshot(search_request("alice", query))
            .await
            .expect("the request");
        assert_eq!(response.status(), StatusCode::BAD_REQUEST, "{query}");
        let body = the_body(response).await;
        let text = serde_json::to_string(&body).expect("json");
        assert!(
            text.contains("at least 3 characters"),
            "400 body must explain minimum length for {query}: {text}"
        );
    }

    // Exactly 3 characters succeeds and resolves through the trigram index.
    let response = app
        .clone()
        .oneshot(search_request("alice", "?text=lab"))
        .await
        .expect("the request");
    assert_eq!(response.status(), StatusCode::OK);
    let body = the_body(response).await;
    assert_eq!(body["total"], json!(2));
}

/// HSP-335 AC2: free-text search over 10,000+ assets over HTTP stays fast
/// (no deadline timeout) and Dgraph `/query?debug=true` confirms `num_uids`
/// scales with matches rather than repository size.
#[tokio::test]
async fn the_text_search_handles_ten_thousand_assets_without_scanning_the_repository() {
    use hodei_graph_client::{
        GraphMutationBlock, GraphMutationPort, GraphUpsertTransaction, dql_string,
    };
    use std::time::{Duration, Instant};

    let (app, store, _trust, tmp) = app().await;
    a_catalog(&store).await;

    // Seed 10,000 distractor CatalogAsset rows directly into Dgraph in chunks
    // of 1,000 so the trigram and exact indexes hold a genuine 10k+ corpus.
    let client = tmp.tenant().client().await;
    let total_distractors: usize = 10_000;
    let chunk_size: usize = 1_000;
    let now = "2026-12-01T00:00:00.000Z";
    let digest_hex = "a".repeat(64);
    for chunk_start in (0..total_distractors).step_by(chunk_size) {
        let mut nquads = String::with_capacity(chunk_size * 512);
        for index in chunk_start..(chunk_start + chunk_size) {
            let pkg = format!("bulkpkg-{index:05}");
            let path = format!("bulk/pkg-{index:05}/artifact-{index:05}.whl");
            let key = format!("{ACCOUNT}|{READABLE}|{path}");
            let pkg_key = format!("{ACCOUNT}|{READABLE}|p|{pkg}");
            let node = format!("_:a{index}");
            nquads.push_str(&format!(
                "{node} <dgraph.type> \"CatalogAsset\" .\n\
                 {node} <hodei.catalog.asset.key> {key} .\n\
                 {node} <hodei.catalog.asset.account> {account} .\n\
                 {node} <hodei.catalog.asset.repository> {repo} .\n\
                 {node} <hodei.catalog.asset.asset_path> {path} .\n\
                 {node} <hodei.catalog.asset.package_name> {pkg} .\n\
                 {node} <hodei.catalog.asset.package_key> {pkg_key} .\n\
                 {node} <hodei.catalog.asset.package_version> \"1.0.0\" .\n\
                 {node} <hodei.catalog.asset.digest_algorithm> \"sha256\" .\n\
                 {node} <hodei.catalog.asset.digest> \"{digest_hex}\" .\n\
                 {node} <hodei.catalog.asset.size_bytes> \"64\" .\n\
                 {node} <hodei.catalog.asset.updated_at> \"{now}\" .\n",
                key = dql_string(&key),
                account = dql_string(ACCOUNT),
                repo = dql_string(READABLE),
                path = dql_string(&path),
                pkg = dql_string(&pkg),
                pkg_key = dql_string(&pkg_key),
            ));
        }
        client
            .upsert(GraphUpsertTransaction {
                query: "{ q(func: uid(0x0)) { uid } }".to_string(),
                blocks: vec![GraphMutationBlock::set(nquads)],
                commit_now: true,
            })
            .await
            .expect("bulk seed chunk commits");
    }

    // Publish needles through the real CatalogWriter: one matches only
    // package_name, one matches only asset_path, one matches both (must be
    // deduplicated by uid(by_pkg, by_path)), plus needles in an unreadable
    // repository and another account that must remain invisible.
    publish(
        &store,
        ACCOUNT,
        READABLE,
        "needle-hsp335-pkg",
        "1.0",
        "z-matches/01-by-pkg.whl",
        None,
    )
    .await;
    publish(
        &store,
        ACCOUNT,
        READABLE,
        "unrelated-pkg",
        "1.0",
        "z-matches/02-needle-hsp335-path.whl",
        None,
    )
    .await;
    publish(
        &store,
        ACCOUNT,
        READABLE,
        "needle-hsp335-both",
        "2.0",
        "z-matches/03-needle-hsp335-both.whl",
        None,
    )
    .await;
    publish(
        &store,
        ACCOUNT,
        UNREADABLE,
        "needle-hsp335-hidden",
        "1.0",
        "needle-hsp335-hidden.whl",
        None,
    )
    .await;
    publish(
        &store,
        OTHER,
        THEIRS,
        "needle-hsp335-foreign",
        "1.0",
        "needle-hsp335-foreign.whl",
        None,
    )
    .await;

    // Confirm the repository genuinely holds 10,000+ assets.
    let count_resp = client
        .execute_dql(&format!(
            "{{ c(func: eq(hodei.catalog.asset.repository, {})) {{ total: count(uid) }} }}",
            dql_string(READABLE)
        ))
        .await
        .expect("count query succeeds");
    let repo_assets = count_resp.json["c"][0]["total"]
        .as_u64()
        .expect("numeric asset count");
    assert!(
        repo_assets >= 10_005,
        "expected 10,000+ assets in {READABLE}, found {repo_assets}"
    );

    // HTTP search by text across the 10k+ repository must answer quickly and
    // return the exact 3 deduplicated matches in asset_path order.
    let started = Instant::now();
    let response = app
        .clone()
        .oneshot(search_request(
            "alice",
            &format!("?repository={READABLE}&text=NEEDLE-HSP335&limit=20"),
        ))
        .await
        .expect("the request");
    let elapsed = started.elapsed();
    assert_eq!(response.status(), StatusCode::OK);
    assert!(
        elapsed < Duration::from_secs(2),
        "trigram HTTP search over {repo_assets} assets took {elapsed:?}"
    );
    let body = the_body(response).await;
    assert_eq!(body["total"], json!(3));
    assert_eq!(body["more"], json!(false));
    assert_eq!(
        the_paths(&body),
        vec![
            "z-matches/01-by-pkg.whl",
            "z-matches/02-needle-hsp335-path.whl",
            "z-matches/03-needle-hsp335-both.whl",
        ]
    );

    // Cursor pagination over the trigram search walks without skips or duplicates.
    let page1 = app
        .clone()
        .oneshot(search_request("alice", "?text=needle-hsp335&limit=2"))
        .await
        .expect("page 1");
    assert_eq!(page1.status(), StatusCode::OK);
    let body1 = the_body(page1).await;
    assert_eq!(body1["total"], json!(3));
    assert_eq!(body1["more"], json!(true));
    assert_eq!(
        the_paths(&body1),
        vec![
            "z-matches/01-by-pkg.whl",
            "z-matches/02-needle-hsp335-path.whl",
        ]
    );
    let cursor = body1["next_cursor"]
        .as_str()
        .expect("page 1 emits next_cursor");
    let page2 = app
        .clone()
        .oneshot(search_request(
            "alice",
            &format!(
                "?text=needle-hsp335&limit=2&cursor={}",
                cursor.replace('|', "%7C")
            ),
        ))
        .await
        .expect("page 2");
    assert_eq!(page2.status(), StatusCode::OK);
    let body2 = the_body(page2).await;
    assert_eq!(body2["more"], json!(false));
    assert_eq!(
        the_paths(&body2),
        vec!["z-matches/03-needle-hsp335-both.whl"]
    );

    // Empty trigram union (neither package_name nor asset_path matches) answers 200 empty.
    let empty = app
        .clone()
        .oneshot(search_request("alice", "?text=zzz-no-trigram-match"))
        .await
        .expect("empty search");
    assert_eq!(empty.status(), StatusCode::OK);
    let empty_body = the_body(empty).await;
    assert_eq!(empty_body["total"], json!(0));
    assert!(
        empty_body["results"]
            .as_array()
            .expect("results")
            .is_empty()
    );

    // Verify directly via Dgraph `/query?debug=true` that the trigram-rooted
    // query's `num_uids` scales with matches (NOT the 10k repository), whereas
    // the legacy repository-rooted query scans >= 10,000 UIDs.
    let endpoint = std::env::var("HODEI_GRAPH_IT_ENDPOINT").expect("endpoint");
    let admin = std::env::var("HODEI_GRAPH_IT_ADMIN").unwrap_or_else(|_| {
        let host = endpoint
            .rsplit_once(':')
            .map_or(endpoint.as_str(), |(h, _)| h);
        format!("{host}:8080")
    });
    let http = reqwest::Client::builder()
        .timeout(Duration::from_secs(30))
        .build()
        .expect("http client");
    let tenant = tmp.tenant();
    let login_query = format!(
        "mutation {{ login(userId: \"groot\", password: \"{}\", namespace: {}) {{ response {{ accessJWT }} }} }}",
        tenant.password, tenant.namespace
    );
    let login_resp: serde_json::Value = http
        .post(format!("http://{admin}/admin"))
        .json(&json!({ "query": login_query }))
        .send()
        .await
        .expect("admin login")
        .json()
        .await
        .expect("login json");
    let jwt = login_resp
        .pointer("/data/login/response/accessJWT")
        .and_then(serde_json::Value::as_str)
        .expect("tenant accessJWT");

    let trigram_dql = format!(
        "{{ by_pkg as var(func: regexp(hodei.catalog.asset.package_name, /needle-hsp335/i)) \
          @filter(eq(hodei.catalog.asset.repository, {repo}) AND eq(hodei.catalog.asset.account, {account})) \
          by_path as var(func: regexp(hodei.catalog.asset.asset_path, /needle-hsp335/i)) \
          @filter(eq(hodei.catalog.asset.repository, {repo}) AND eq(hodei.catalog.asset.account, {account})) \
          q(func: uid(by_pkg, by_path), orderasc: hodei.catalog.asset.asset_path, first: 21) \
          {{ hodei.catalog.asset.key hodei.catalog.asset.asset_path hodei.catalog.asset.package_name }} }}",
        repo = dql_string(READABLE),
        account = dql_string(ACCOUNT),
    );
    let trigram_resp: serde_json::Value = http
        .post(format!("http://{admin}/query?debug=true"))
        .header("X-Dgraph-AccessToken", jwt)
        .header("Content-Type", "application/dql")
        .body(trigram_dql)
        .send()
        .await
        .expect("trigram debug query")
        .json()
        .await
        .expect("trigram debug json");
    assert!(
        trigram_resp.get("errors").is_none(),
        "trigram query returned errors: {trigram_resp}"
    );
    let trigram_uids = trigram_resp
        .pointer("/extensions/metrics/num_uids/_total")
        .and_then(serde_json::Value::as_u64)
        .expect("trigram num_uids._total");

    let legacy_dql = format!(
        "{{ q(func: eq(hodei.catalog.asset.repository, {repo}), orderasc: hodei.catalog.asset.asset_path, first: 21) \
          @filter(eq(hodei.catalog.asset.account, {account}) AND \
          (regexp(hodei.catalog.asset.package_name, /needle-hsp335/i) OR \
           regexp(hodei.catalog.asset.asset_path, /needle-hsp335/i))) \
          {{ hodei.catalog.asset.key hodei.catalog.asset.asset_path hodei.catalog.asset.package_name }} }}",
        repo = dql_string(READABLE),
        account = dql_string(ACCOUNT),
    );
    let legacy_resp: serde_json::Value = http
        .post(format!("http://{admin}/query?debug=true"))
        .header("X-Dgraph-AccessToken", jwt)
        .header("Content-Type", "application/dql")
        .body(legacy_dql)
        .send()
        .await
        .expect("legacy debug query")
        .json()
        .await
        .expect("legacy debug json");
    let legacy_uids = legacy_resp
        .pointer("/extensions/metrics/num_uids/_total")
        .and_then(serde_json::Value::as_u64)
        .expect("legacy num_uids._total");

    eprintln!(
        "[hsp335-debug] repo_assets={repo_assets} trigram_num_uids_total={trigram_uids} legacy_num_uids_total={legacy_uids} http_elapsed_ms={}",
        elapsed.as_millis()
    );
    assert!(
        trigram_uids < 200,
        "trigram search must scale with matches, not repository size (got {trigram_uids} vs {repo_assets} assets)"
    );
    assert!(
        legacy_uids >= 10_000,
        "legacy repository-rooted query should scan >= 10,000 UIDs (got {legacy_uids})"
    );
}

/// The served contract document, embedded by path so this suite checks the
/// live detail answer against the very schema the service announces.
const SERVED_CONTRACT: &str = include_str!("../docs/openapi/served.json");

/// The fields the served `PackageView` schema requires, read from the
/// document instead of restated here: if the contract renames a field, this
/// helper follows the contract and the live answer must follow it too.
fn the_served_package_fields() -> Vec<String> {
    let document: serde_json::Value =
        serde_json::from_str(SERVED_CONTRACT).expect("the served contract is JSON");
    let operation = &document["paths"]["/api/v1/packages/{repository}/{*path}"]["get"];
    assert_eq!(
        operation["responses"]["200"]["content"]["application/json"]["schema"]["$ref"],
        "#/components/schemas/PackageView",
        "the served detail is the PackageView JSON schema"
    );
    document["components"]["schemas"]["PackageView"]["required"]
        .as_array()
        .expect("PackageView declares its required fields")
        .iter()
        .map(|field| field.as_str().expect("a field name").to_string())
        .collect()
}

/// A live detail answer, simple and nested, matches the served schema.
///
/// The nested asset keeps every segment of its path through the terminal
/// wildcard, and both answers carry the `download` and `promote` actions
/// the schema declares, with the digest the publication wrote.
#[tokio::test]
async fn the_detail_matches_the_served_package_view_schema() {
    let (app, store, _trust, _tmp) = app().await;
    a_catalog(&store).await;
    let required = the_served_package_fields();

    for path in ["labpkg-1.0.whl", "dist/nested/labpkg-9.9.whl"] {
        let published_digest = if path == "labpkg-1.0.whl" {
            None
        } else {
            Some(publish(&store, ACCOUNT, READABLE, "labpkg", "9.9", path, None).await)
        };
        let response = app
            .clone()
            .oneshot(package_request("alice", READABLE, path))
            .await
            .expect("the request");
        assert_eq!(response.status(), StatusCode::OK, "the detail of {path}");
        let body = the_body(response).await;
        for field in &required {
            assert!(
                body.get(field).is_some(),
                "the detail of {path} carries the served field {field}"
            );
        }
        assert_eq!(body["repository"], READABLE);
        assert_eq!(
            body["asset_path"], path,
            "the wildcard keeps every segment of {path}"
        );
        let digest = &body["digest"];
        assert!(
            digest["algorithm"].is_string(),
            "the digest names its algorithm"
        );
        assert!(digest["value"].as_str().is_some_and(|v| !v.is_empty()));
        if let Some(published_digest) = published_digest {
            assert_eq!(
                digest["value"], published_digest.value,
                "the detail digest is the published digest"
            );
            assert_eq!(digest["algorithm"], published_digest.algorithm.to_string());
        }
        let download_kind = body["download"]["kind"]
            .as_str()
            .expect("a download action");
        assert!(
            ["direct", "unavailable"].contains(&download_kind),
            "the download action is one the schema declares: {download_kind}"
        );
        let promote_kind = body["promote"]["kind"].as_str().expect("a promote preview");
        assert!(
            ["available", "unavailable"].contains(&promote_kind),
            "the promote preview is one the schema declares: {promote_kind}"
        );
    }
}

/// A denied detail answer carries no data of the artifact.
///
/// The 403 body names neither the digest the publication wrote, nor the
/// path, nor the package: a refusal that described the artifact would say
/// what the caller may not have.
#[tokio::test]
async fn a_denied_detail_carries_no_artifact_data() {
    let (app, store, _trust, _tmp) = app().await;
    a_catalog(&store).await;
    let digest = publish(
        &store,
        ACCOUNT,
        UNREADABLE,
        "hiddenpkg",
        "1.0",
        "hiddenpkg-1.0.tar.gz",
        None,
    )
    .await;

    let response = app
        .clone()
        .oneshot(package_request("alice", UNREADABLE, "hiddenpkg-1.0.tar.gz"))
        .await
        .expect("the request");
    assert_eq!(response.status(), StatusCode::FORBIDDEN);
    let bytes = axum::body::to_bytes(response.into_body(), 4096)
        .await
        .expect("the denied body");
    let text = String::from_utf8_lossy(&bytes);
    assert!(
        !text.contains(&digest.value),
        "the denial names no digest: {text}"
    );
    assert!(
        !text.contains("hiddenpkg"),
        "the denial names no package: {text}"
    );
    assert!(
        !text.contains("hiddenpkg-1.0.tar.gz"),
        "the denial names no path: {text}"
    );
}
