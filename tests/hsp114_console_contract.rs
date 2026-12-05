//! The console's view of the repositories of the catalog.
//!
//! What is measured here is the surface: that the list says which
//! repositories of the account the principal may read, that the creation
//! refuses what the release would not serve, and that a decision that
//! could not be taken is not answered with an empty list.
//!
//! The capabilities endpoint is measured too, because it is what the
//! console offers: if it said a modality that the API does not serve, the
//! console would offer a repository that cannot work.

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
    CatalogError, CatalogReader, CatalogSearch, CatalogWriter, DigestScope, RepositoryConfig,
    RepositoryDescriptor, RepositoryFormat, RepositoryMode, repository_hrn,
    search::{SearchPage, SearchQuery},
};
use hodei_catalog_storage::DgraphCatalogStore;
use serde_json::{Value, json};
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
            "bob" => (ACCOUNT, "bob"),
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
/// Alice may read one repository of her account and not the other, and she
/// may create repositories. Bob may read nothing and create nothing.
///
/// The action of the list is `ReadRepository`: the list says which
/// repositories exist, not what is inside them.
fn cedar() -> Arc<dyn AuthorizerPort> {
    let policy = r#"permit(
        principal == Iam::User::"hrn:hodei:iam::acme:User/alice",
        action == Artifacts::Action::"ReadRepository",
        resource == Artifacts::Repository::"hrn:hodei:artifacts:eu:acme:repository/libs"
    );
    permit(
        principal == Iam::User::"hrn:hodei:iam::acme:User/alice",
        action == Artifacts::Action::"CreateRepository",
        resource
    );
    permit(
        principal == Iam::User::"hrn:hodei:iam::other:User/carol",
        action == Artifacts::Action::"ReadRepository",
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
struct IndeterminateAuthorizer;

impl AuthorizerPort for IndeterminateAuthorizer {
    fn authorize(&self, _request: &AuthorizationRequest) -> AuthorizationOutcome {
        AuthorizationOutcome::indeterminate(IndeterminateReason::EvaluationError)
    }
}

/// A catalog whose rows cannot be read.
///
/// It is what a repository written by a release that knew a format this
/// one does not looks like: the row is there, and it cannot be read.
struct CorruptCatalog;

#[async_trait]
impl CatalogSearch for CorruptCatalog {
    async fn repositories(
        &self,
        _principal_account: &str,
    ) -> Result<Vec<RepositoryDescriptor>, CatalogError> {
        Err(CatalogError::corrupt(
            "repository",
            READABLE,
            "the repository declares a format this release does not know: quilt",
        ))
    }

    async fn search(
        &self,
        _principal_account: &str,
        _repositories: &[RepositoryDescriptor],
        _query: &SearchQuery,
    ) -> Result<SearchPage, CatalogError> {
        Err(CatalogError::corrupt(
            "catalog",
            ACCOUNT,
            "the catalog cannot be read",
        ))
    }
}

/// A repository of the catalog.
fn descriptor(account: &str, key: &str, format: RepositoryFormat) -> RepositoryDescriptor {
    RepositoryDescriptor {
        hrn: repository_hrn("hodei", "artifacts", "eu", account, key),
        account: account.to_string(),
        repo_key: key.to_string(),
        format,
        mode: RepositoryMode::Hosted,
        config: RepositoryConfig::new(DigestScope::Global),
        created_at: chrono::Utc::now(),
        updated_at: chrono::Utc::now(),
    }
}

/// A repository of the catalog that is served only with a concession.
fn a_guarded_descriptor(account: &str, key: &str) -> RepositoryDescriptor {
    let mut descriptor = descriptor(account, key, RepositoryFormat::Raw);
    descriptor.config.config_settings = json!({ "trust": { "serve": "trusted" } });
    descriptor
}

/// The application with a real catalog behind it.
async fn app_with(
    authorizer: Arc<dyn AuthorizerPort>,
) -> (axum::Router, Arc<DgraphCatalogStore>, Workdir) {
    app_with_search(authorizer, None).await
}

/// The application with the catalog that is asked for.
///
/// Without one, the catalog is the real one. With one, it is the catalog
/// that is broken, so that what the console says about it can be measured.
async fn app_with_search(
    authorizer: Arc<dyn AuthorizerPort>,
    searcher: Option<Arc<dyn CatalogSearch>>,
) -> (axum::Router, Arc<DgraphCatalogStore>, Workdir) {
    let tmp = Workdir::new();
    let store = Arc::new(tmp.tenant().catalog_store().await);

    let mut config = AppConfig::default();
    config.security.admin_api_enabled = false;
    tmp.apply(&mut config);
    config.public_url.public_base_url = Some("https://artifacts.example.com".to_string());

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
    let state = state
        .with_authorization(authorizer)
        .with_repository_auth(
            Arc::new(TestAuthenticator),
            Arc::new(hodei_artifacts_api::repository::InMemoryRepositoryReader::empty()),
        )
        .with_catalog(store.clone(), store.clone())
        .with_catalog_search(match searcher {
            Some(searcher) => searcher,
            None => store.clone(),
        })
        .with_trust_ledger(Arc::new(tmp.tenant().trust_store().await));

    (build_router(state, &config), store, tmp)
}

/// The application with the policy of the test.
async fn app() -> (axum::Router, Arc<DgraphCatalogStore>, Workdir) {
    app_with(cedar()).await
}

/// A catalog with two accounts and a repository that alice cannot read.
async fn a_catalog(store: &DgraphCatalogStore) {
    for (account, key, format) in [
        (ACCOUNT, READABLE, RepositoryFormat::PyPi),
        (ACCOUNT, UNREADABLE, RepositoryFormat::Raw),
        (OTHER, THEIRS, RepositoryFormat::PyPi),
    ] {
        store
            .create_repository(account, descriptor(account, key, format))
            .await
            .expect("the repository is created");
    }
}

/// A request with a credential.
fn request(method: &str, path: &str, token: &str, body: Option<Value>) -> Request<Body> {
    let builder = Request::builder()
        .method(method)
        .uri(path)
        .header("authorization", format!("Bearer {token}"));
    match body {
        Some(body) => builder
            .header("content-type", "application/json")
            .body(Body::from(body.to_string()))
            .expect("a request"),
        None => builder.body(Body::empty()).expect("a request"),
    }
}

/// The names of the repositories of the list.
fn the_names(body: &Value) -> Vec<String> {
    body["repositories"]
        .as_array()
        .expect("the repositories")
        .iter()
        .map(|repository| repository["name"].as_str().unwrap().to_string())
        .collect()
}

#[tokio::test]
async fn the_list_names_the_repositories_of_the_account_that_can_be_read() {
    let (app, store, _tmp) = app().await;
    a_catalog(&store).await;

    let response = app
        .oneshot(request(
            "GET",
            "/api/v1/catalog/repositories",
            "alice",
            None,
        ))
        .await
        .expect("the response");
    assert_eq!(response.status(), StatusCode::OK);
    let body: Value = serde_json::from_slice(
        &axum::body::to_bytes(response.into_body(), 1024 * 1024)
            .await
            .expect("the body"),
    )
    .expect("json");

    let names = the_names(&body);
    assert_eq!(names, vec![READABLE.to_string()], "the readable one");
    assert!(
        !names.contains(&UNREADABLE.to_string()),
        "the one Cedar does not grant does not come out"
    );
    assert!(
        !names.contains(&THEIRS.to_string()),
        "the one of the other account does not come out"
    );
}

#[tokio::test]
async fn the_list_says_the_format_the_modality_and_the_channel() {
    let (app, store, _tmp) = app().await;
    a_catalog(&store).await;

    let response = app
        .oneshot(request(
            "GET",
            "/api/v1/catalog/repositories",
            "alice",
            None,
        ))
        .await
        .expect("the response");
    let body: Value = serde_json::from_slice(
        &axum::body::to_bytes(response.into_body(), 1024 * 1024)
            .await
            .expect("the body"),
    )
    .expect("json");
    let repository = &body["repositories"][0];
    assert_eq!(repository["format"], "pypi");
    assert_eq!(repository["mode"], "hosted");
    assert_eq!(repository["channel"], "open");
}

#[tokio::test]
async fn the_channel_of_a_repository_that_needs_a_concession_is_the_trusted_one() {
    let (app, store, _tmp) = app().await;
    store
        .create_repository(ACCOUNT, a_guarded_descriptor(ACCOUNT, READABLE))
        .await
        .expect("the repository is created");

    let response = app
        .oneshot(request(
            "GET",
            "/api/v1/catalog/repositories",
            "alice",
            None,
        ))
        .await
        .expect("the response");
    let body: Value = serde_json::from_slice(
        &axum::body::to_bytes(response.into_body(), 1024 * 1024)
            .await
            .expect("the body"),
    )
    .expect("json");

    let repository = &body["repositories"][0];
    assert_eq!(repository["name"], READABLE);
    assert_eq!(
        repository["channel"], "trusted",
        "the channel goes on the wire with the name it is read with"
    );
}

#[tokio::test]
async fn the_list_of_the_other_account_names_only_what_it_may_read() {
    let (app, store, _tmp) = app().await;
    a_catalog(&store).await;

    let response = app
        .oneshot(request(
            "GET",
            "/api/v1/catalog/repositories",
            "carol",
            None,
        ))
        .await
        .expect("the response");
    assert_eq!(response.status(), StatusCode::OK);
    let body: Value = serde_json::from_slice(
        &axum::body::to_bytes(response.into_body(), 1024 * 1024)
            .await
            .expect("the body"),
    )
    .expect("json");
    assert_eq!(the_names(&body), vec![THEIRS.to_string()]);
}

#[tokio::test]
async fn a_list_that_cannot_be_decided_is_not_an_empty_list() {
    let (app, store, _tmp) = app_with(Arc::new(IndeterminateAuthorizer)).await;
    a_catalog(&store).await;

    let response = app
        .oneshot(request(
            "GET",
            "/api/v1/catalog/repositories",
            "alice",
            None,
        ))
        .await
        .expect("the response");
    assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
    let body: Value = serde_json::from_slice(
        &axum::body::to_bytes(response.into_body(), 1024 * 1024)
            .await
            .expect("the body"),
    )
    .expect("json");
    assert_eq!(
        body["error"], "indeterminate",
        "the console has to be able to tell it apart from an empty list"
    );
}

#[tokio::test]
async fn a_repository_is_created_in_the_modality_that_the_format_serves() {
    let (app, store, _tmp) = app().await;

    let response = app
        .oneshot(request(
            "POST",
            "/api/v1/catalog/repositories",
            "alice",
            Some(json!({
                "name": "releases",
                "format": "npm",
                "mode": "proxy",
                "region": "eu",
                "settings": {
                    "proxy": {
                        "upstream": {
                            "id": "central",
                            "url": "https://registry.example.org/",
                            "scopes": ["/"]
                        }
                    }
                }
            })),
        ))
        .await
        .expect("the response");
    assert_eq!(response.status(), StatusCode::CREATED);
    let body: Value = serde_json::from_slice(
        &axum::body::to_bytes(response.into_body(), 1024 * 1024)
            .await
            .expect("the body"),
    )
    .expect("json");
    assert_eq!(body["name"], "releases");
    assert_eq!(body["format"], "npm");
    assert_eq!(body["mode"], "proxy");

    let created = store
        .repository(ACCOUNT, "releases")
        .await
        .expect("the repository is in the catalog");
    assert_eq!(created.mode, RepositoryMode::Proxy);
}

#[tokio::test]
async fn a_format_that_does_not_serve_the_modality_is_refused() {
    let (app, _store, _tmp) = app().await;

    let response = app
        .oneshot(request(
            "POST",
            "/api/v1/catalog/repositories",
            "alice",
            Some(json!({ "name": "images", "format": "oci", "mode": "proxy" })),
        ))
        .await
        .expect("the response");
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    let body: Value = serde_json::from_slice(
        &axum::body::to_bytes(response.into_body(), 1024 * 1024)
            .await
            .expect("the body"),
    )
    .expect("json");
    assert_eq!(body["error"], "invalid");
}

#[tokio::test]
async fn a_proxy_without_an_upstream_is_refused() {
    let (app, _store, _tmp) = app().await;

    let response = app
        .oneshot(request(
            "POST",
            "/api/v1/catalog/repositories",
            "alice",
            Some(json!({ "name": "mirror", "format": "raw", "mode": "proxy" })),
        ))
        .await
        .expect("the response");
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn a_group_without_members_is_refused() {
    let (app, _store, _tmp) = app().await;

    let response = app
        .oneshot(request(
            "POST",
            "/api/v1/catalog/repositories",
            "alice",
            Some(json!({ "name": "everything", "format": "raw", "mode": "group" })),
        ))
        .await
        .expect("the response");
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn a_creation_without_the_permission_is_refused() {
    let (app, _store, _tmp) = app().await;

    let response = app
        .oneshot(request(
            "POST",
            "/api/v1/catalog/repositories",
            "bob",
            Some(json!({ "name": "releases", "format": "raw", "mode": "hosted" })),
        ))
        .await
        .expect("the response");
    assert_eq!(response.status(), StatusCode::FORBIDDEN);
}

#[tokio::test]
async fn capabilities_publish_the_configured_public_url_not_an_untrusted_forwarded_host() {
    let (app, _store, _tmp) = app().await;

    let response = app
        .oneshot(
            Request::builder()
                .method("GET")
                .uri("/api/v1/capabilities")
                .header("authorization", "Bearer alice")
                .header("x-forwarded-host", "evil.example")
                .header("x-forwarded-proto", "http")
                .body(Body::empty())
                .expect("a request"),
        )
        .await
        .expect("the response");
    assert_eq!(response.status(), StatusCode::OK);
    let body: Value = serde_json::from_slice(
        &axum::body::to_bytes(response.into_body(), 1024 * 1024)
            .await
            .expect("the body"),
    )
    .expect("json");
    assert_eq!(
        body["public_base_url"], "https://artifacts.example.com",
        "the declared, validated URL wins over forwarded headers from an untrusted peer"
    );
}

#[tokio::test]
async fn the_capabilities_say_what_can_be_created() {
    let (app, _store, _tmp) = app().await;

    let response = app
        .oneshot(request("GET", "/api/v1/capabilities", "alice", None))
        .await
        .expect("the response");
    assert_eq!(response.status(), StatusCode::OK);
    let body: Value = serde_json::from_slice(
        &axum::body::to_bytes(response.into_body(), 1024 * 1024)
            .await
            .expect("the body"),
    )
    .expect("json");
    let formats = body["formats"].as_array().expect("the formats");
    let of = |name: &str| {
        formats
            .iter()
            .find(|format| format["name"] == name)
            .unwrap_or_else(|| panic!("the format {name} is not offered"))
    };
    assert_eq!(
        of("raw")["modes"],
        json!(["hosted", "proxy", "group"]),
        "the raw surface serves the three modalities"
    );
    assert_eq!(
        of("oci")["modes"],
        json!(["hosted", "proxy", "group"]),
        "the OCI surface serves the hosted, the proxy and the group one (HSP-228)"
    );
    assert_eq!(of("npm")["modes"], json!(["hosted", "proxy", "group"]));
    assert_eq!(
        of("cargo")["modes"],
        json!(["hosted", "proxy", "group"]),
        "the sparse index serves what cargo reads, what cargo publishes \
         and what the upstream brings, and composes the group across its \
         members with the real client (HSP-363)"
    );
    assert_eq!(
        of("go")["modes"],
        json!(["hosted", "proxy", "group"]),
        "the go surface serves the three modalities"
    );
    assert_eq!(of("nuget")["modes"], json!(["hosted", "proxy", "group"]));
    assert_eq!(
        of("apt")["modes"],
        json!(["hosted", "proxy", "group"]),
        "the apt surface serves the hosted, the proxy and the group one"
    );
    assert_eq!(
        of("rpm")["modes"],
        json!(["hosted", "proxy", "group"]),
        "the rpm surface serves the three modalities"
    );
    assert_eq!(
        of("terraform")["modes"],
        json!(["hosted"]),
        "without signing keys the provider mirror is not announced as served: \
         the archive URLs it must hand out cannot be issued"
    );
    assert_eq!(
        of("conan")["modes"],
        json!(["hosted", "proxy", "group"]),
        "the conan remote serves what conan publishes, what conan resolves, what the upstream \
         holds and the composition of the members of the account"
    );
    assert_eq!(
        of("galaxy")["modes"],
        json!(["hosted", "proxy", "group"]),
        "the galaxy surface serves what ansible-galaxy publishes, what it resolves and the \
         composition of the members of the account"
    );
    assert_eq!(
        of("helm")["modes"],
        json!(["hosted", "proxy", "group"]),
        "the helm classic surface serves hosted, proxy and group index repositories the helm client reads"
    );
    assert_eq!(
        of("hf")["modes"],
        json!(["proxy"]),
        "without signing keys the hosted modality of models is not announced as served: \
         the upload URL it must hand out cannot be issued; the proxy of models is \
         served (HSP-368, HSP-369)"
    );

    // Every served format carries structured operations matching the common
    // catalog registry (dialect, declarable, served, native-client status).
    // The registry speaks of the release; the wire speaks of **this
    // deployment**: a release-served cell is only offered as served when every
    // deployment capability it requires is available (HSP-356: the terraform
    // mirror needs the signing ring).
    let deployment = &body["deployment"];
    let the_requirements_hold = |op: &Value| {
        op["requires"].as_array().is_none_or(|features| {
            features.iter().all(|feature| {
                deployment[feature.as_str().expect("a feature name")]["available"] == true
            })
        })
    };
    for &format in RepositoryFormat::served() {
        let wire = of(format.as_str());
        let operations = wire["operations"].as_array().expect("operations array");
        assert_eq!(operations.len(), format.serves_modes().len());
        for &mode in format.serves_modes() {
            let cell = hodei_catalog::conformance_cell(format, mode);
            let op = operations
                .iter()
                .find(|entry| entry["mode"] == mode.as_str())
                .unwrap_or_else(|| {
                    panic!("missing operation {}/{}", format.as_str(), mode.as_str())
                });
            assert_eq!(op["dialect"], cell.dialect);
            assert_eq!(op["declarable"], cell.declarable);
            assert_eq!(
                op["served"],
                cell.served && the_requirements_hold(op),
                "{}/{} is served exactly when the release serves it and this deployment has every required capability",
                format.as_str(),
                mode.as_str()
            );
            assert_eq!(op["accreditation"], cell.status.wire_str());
            assert_eq!(
                op["accredited_with_native_client"],
                cell.status.is_native_client_accredited()
            );
        }
    }

    // Deployment capabilities reflect what is actually wired in this instance.
    assert_eq!(body["deployment"]["repository_creation"]["available"], true);
    assert_eq!(body["deployment"]["proxy"]["available"], true);
    assert_eq!(body["deployment"]["apt_snapshots"]["available"], true);
    assert_eq!(body["deployment"]["rpm_snapshots"]["available"], true);
    assert_eq!(body["deployment"]["trusted_channel"]["available"], true);
    assert_eq!(body["deployment"]["signed_urls"]["available"], false);
    let rpm_proxy_op = of("rpm")["operations"]
        .as_array()
        .expect("rpm operations")
        .iter()
        .find(|op| op["mode"] == "proxy")
        .expect("rpm proxy operation");
    assert_eq!(rpm_proxy_op["requires"], json!(["proxy", "rpm_snapshots"]));
    assert!(
        body["deployment"]["signed_urls"]["reason"]
            .as_str()
            .is_some_and(|reason| reason.contains("[signing]")),
        "unconfigured signing keys must report an explicit reason"
    );
}

#[tokio::test]
async fn missing_deployment_dependencies_are_refused_coherently_between_capabilities_and_creation()
{
    let tmp = Workdir::new();
    let store = Arc::new(tmp.tenant().catalog_store().await);

    let mut config = AppConfig::default();
    config.security.admin_api_enabled = false;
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
    .expect("bootstrap")
    .with_authorization(cedar())
    .with_repository_auth(
        Arc::new(TestAuthenticator),
        Arc::new(hodei_artifacts_api::repository::InMemoryRepositoryReader::empty()),
    )
    .with_catalog(store.clone(), store.clone())
    .with_catalog_search(store.clone())
    .without_proxy_plane()
    .without_apt_snapshot_store()
    .without_trust_ledger();
    let app = build_router(state, &config);

    // Capabilities reflect the missing dependencies and never offer unservable
    // modes in `formats[].modes`.
    let cap_response = app
        .clone()
        .oneshot(request("GET", "/api/v1/capabilities", "alice", None))
        .await
        .expect("capabilities response");
    assert_eq!(cap_response.status(), StatusCode::OK);
    let cap_body: Value = serde_json::from_slice(
        &axum::body::to_bytes(cap_response.into_body(), 1024 * 1024)
            .await
            .expect("capabilities body"),
    )
    .expect("json");
    assert_eq!(cap_body["deployment"]["proxy"]["available"], false);
    assert_eq!(cap_body["deployment"]["apt_snapshots"]["available"], false);
    assert_eq!(
        cap_body["deployment"]["trusted_channel"]["available"],
        false
    );

    let formats = cap_body["formats"].as_array().expect("formats");
    for entry in formats {
        let modes = entry["modes"].as_array().expect("modes");
        assert!(
            modes.iter().all(|mode| mode != "proxy"),
            "proxy must not be offered when proxy_plane is unconfigured: {}",
            entry["name"]
        );
    }
    let apt = formats
        .iter()
        .find(|entry| entry["name"] == "apt")
        .expect("apt hosted remains served");
    assert_eq!(apt["modes"], json!(["hosted"]));
    let apt_group_op = apt["operations"]
        .as_array()
        .expect("apt operations")
        .iter()
        .find(|op| op["mode"] == "group")
        .expect("apt group operation");
    assert_eq!(apt_group_op["declarable"], true);
    assert_eq!(apt_group_op["served"], false);
    assert!(apt_group_op["unavailable_reason"].as_str().is_some());

    // Creating a proxy repository is explicitly refused with 501.
    let proxy_create = app
        .clone()
        .oneshot(request(
            "POST",
            "/api/v1/catalog/repositories",
            "alice",
            Some(json!({
                "name": "blocked-proxy",
                "format": "npm",
                "mode": "proxy",
                "settings": {
                    "proxy": {
                        "upstream": {
                            "id": "central",
                            "url": "https://registry.example.org/",
                            "scopes": ["/"]
                        }
                    }
                }
            })),
        ))
        .await
        .expect("proxy create response");
    assert_eq!(proxy_create.status(), StatusCode::NOT_IMPLEMENTED);
    let proxy_body: Value = serde_json::from_slice(
        &axum::body::to_bytes(proxy_create.into_body(), 1024 * 1024)
            .await
            .expect("body"),
    )
    .expect("json");
    assert_eq!(proxy_body["error"], "unavailable");
    assert_eq!(
        proxy_body["message"],
        cap_body["deployment"]["proxy"]["reason"]
    );

    // Creating an APT group is explicitly refused with 501.
    let apt_group_create = app
        .clone()
        .oneshot(request(
            "POST",
            "/api/v1/catalog/repositories",
            "alice",
            Some(json!({
                "name": "blocked-apt-group",
                "format": "apt",
                "mode": "group",
                "settings": { "group": { "members": ["upstream-apt"] } }
            })),
        ))
        .await
        .expect("apt group create response");
    assert_eq!(apt_group_create.status(), StatusCode::NOT_IMPLEMENTED);
    let apt_body: Value = serde_json::from_slice(
        &axum::body::to_bytes(apt_group_create.into_body(), 1024 * 1024)
            .await
            .expect("body"),
    )
    .expect("json");
    assert_eq!(apt_body["error"], "unavailable");
    assert_eq!(
        apt_body["message"],
        cap_body["deployment"]["apt_snapshots"]["reason"]
    );

    // Creating a hosted repository with trusted channel is explicitly refused with 501.
    let trusted_create = app
        .clone()
        .oneshot(request(
            "POST",
            "/api/v1/catalog/repositories",
            "alice",
            Some(json!({
                "name": "blocked-trusted",
                "format": "raw",
                "mode": "hosted",
                "settings": { "trust": { "serve": "trusted" } }
            })),
        ))
        .await
        .expect("trusted create response");
    assert_eq!(trusted_create.status(), StatusCode::NOT_IMPLEMENTED);
    let trusted_body: Value = serde_json::from_slice(
        &axum::body::to_bytes(trusted_create.into_body(), 1024 * 1024)
            .await
            .expect("body"),
    )
    .expect("json");
    assert_eq!(trusted_body["error"], "unavailable");
    assert_eq!(
        trusted_body["message"],
        cap_body["deployment"]["trusted_channel"]["reason"]
    );

    // An open hosted repository without missing dependencies still succeeds.
    let ok_create = app
        .oneshot(request(
            "POST",
            "/api/v1/catalog/repositories",
            "alice",
            Some(json!({
                "name": "open-raw",
                "format": "raw",
                "mode": "hosted"
            })),
        ))
        .await
        .expect("open create response");
    assert_eq!(ok_create.status(), StatusCode::CREATED);
}

#[tokio::test]
async fn missing_rpm_snapshot_store_is_refused_coherently_between_capabilities_and_creation() {
    let tmp = Workdir::new();
    let store = Arc::new(tmp.tenant().catalog_store().await);

    let mut config = AppConfig::default();
    config.security.admin_api_enabled = false;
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
    .expect("bootstrap")
    .with_authorization(cedar())
    .with_repository_auth(
        Arc::new(TestAuthenticator),
        Arc::new(hodei_artifacts_api::repository::InMemoryRepositoryReader::empty()),
    )
    .with_catalog(store.clone(), store.clone())
    .with_catalog_search(store.clone())
    .without_rpm_snapshot_store();
    let app = build_router(state, &config);

    // Capabilities report `deployment.rpm_snapshots.available == false`, drop
    // `proxy` from `rpm.modes`, and keep `rpm/hosted`, `rpm/group`, and other
    // proxy formats (e.g. `npm/proxy`) served.
    let cap_response = app
        .clone()
        .oneshot(request("GET", "/api/v1/capabilities", "alice", None))
        .await
        .expect("capabilities response");
    assert_eq!(cap_response.status(), StatusCode::OK);
    let cap_body: Value = serde_json::from_slice(
        &axum::body::to_bytes(cap_response.into_body(), 1024 * 1024)
            .await
            .expect("capabilities body"),
    )
    .expect("json");
    assert_eq!(cap_body["deployment"]["proxy"]["available"], true);
    assert_eq!(cap_body["deployment"]["rpm_snapshots"]["available"], false);
    let expected_reason = cap_body["deployment"]["rpm_snapshots"]["reason"]
        .as_str()
        .expect("rpm_snapshots unavailable reason");

    let formats = cap_body["formats"].as_array().expect("formats");
    let rpm = formats
        .iter()
        .find(|entry| entry["name"] == "rpm")
        .expect("rpm hosted and group remain served");
    assert_eq!(rpm["modes"], json!(["hosted", "group"]));
    let rpm_ops = rpm["operations"].as_array().expect("rpm operations");
    let rpm_proxy_op = rpm_ops
        .iter()
        .find(|op| op["mode"] == "proxy")
        .expect("rpm proxy operation");
    assert_eq!(rpm_proxy_op["declarable"], true);
    assert_eq!(rpm_proxy_op["served"], false);
    assert_eq!(rpm_proxy_op["requires"], json!(["proxy", "rpm_snapshots"]));
    assert_eq!(rpm_proxy_op["unavailable_reason"], expected_reason);
    let rpm_group_op = rpm_ops
        .iter()
        .find(|op| op["mode"] == "group")
        .expect("rpm group operation");
    assert_eq!(rpm_group_op["served"], true);
    assert!(rpm_group_op.get("unavailable_reason").is_none());

    let npm = formats
        .iter()
        .find(|entry| entry["name"] == "npm")
        .expect("npm served");
    assert_eq!(npm["modes"], json!(["hosted", "proxy", "group"]));

    // Creating an RPM proxy repository is explicitly refused with 501 and the
    // exact same unavailability reason advertised by `/api/v1/capabilities`.
    let rpm_proxy_create = app
        .clone()
        .oneshot(request(
            "POST",
            "/api/v1/catalog/repositories",
            "alice",
            Some(json!({
                "name": "blocked-rpm-proxy",
                "format": "rpm",
                "mode": "proxy",
                "settings": {
                    "proxy": {
                        "upstream": {
                            "id": "fedora",
                            "url": "https://mirror.example.org/fedora/",
                            "scopes": ["/"]
                        }
                    }
                }
            })),
        ))
        .await
        .expect("rpm proxy create response");
    assert_eq!(rpm_proxy_create.status(), StatusCode::NOT_IMPLEMENTED);
    let rpm_proxy_body: Value = serde_json::from_slice(
        &axum::body::to_bytes(rpm_proxy_create.into_body(), 1024 * 1024)
            .await
            .expect("body"),
    )
    .expect("json");
    assert_eq!(rpm_proxy_body["error"], "unavailable");
    assert_eq!(rpm_proxy_body["message"], expected_reason);

    // RPM hosted and RPM group do not depend on `rpm_snapshot_store` and still succeed.
    let rpm_hosted_create = app
        .clone()
        .oneshot(request(
            "POST",
            "/api/v1/catalog/repositories",
            "alice",
            Some(json!({
                "name": "ok-rpm-hosted",
                "format": "rpm",
                "mode": "hosted"
            })),
        ))
        .await
        .expect("rpm hosted create response");
    assert_eq!(rpm_hosted_create.status(), StatusCode::CREATED);

    let rpm_group_create = app
        .oneshot(request(
            "POST",
            "/api/v1/catalog/repositories",
            "alice",
            Some(json!({
                "name": "ok-rpm-group",
                "format": "rpm",
                "mode": "group",
                "settings": { "group": { "members": ["ok-rpm-hosted"] } }
            })),
        ))
        .await
        .expect("rpm group create response");
    assert_eq!(rpm_group_create.status(), StatusCode::CREATED);
}

#[tokio::test]
async fn missing_signing_keys_are_refused_coherently_between_capabilities_and_creation() {
    let tmp = Workdir::new();
    let store = Arc::new(tmp.tenant().catalog_store().await);

    let mut config = AppConfig::default();
    config.security.admin_api_enabled = false;
    tmp.apply(&mut config);

    // No `[signing]` key is configured: the provider mirror cannot issue the
    // credential-less archive URLs terraform downloads with.
    let state = bootstrap(
        &config,
        BootstrapConfig {
            register_iam_schema: false,
            schema_version: None,
            validate_schemas: false,
        },
    )
    .await
    .expect("bootstrap")
    .with_authorization(cedar())
    .with_repository_auth(
        Arc::new(TestAuthenticator),
        Arc::new(hodei_artifacts_api::repository::InMemoryRepositoryReader::empty()),
    )
    .with_catalog(store.clone(), store.clone())
    .with_catalog_search(store.clone())
    .with_trust_ledger(Arc::new(tmp.tenant().trust_store().await));
    let app = build_router(state, &config);

    // Capabilities report `deployment.signed_urls.available == false`, drop
    // `proxy` from `terraform.modes`, and keep the module registry (hosted)
    // and every other proxy format served.
    let cap_response = app
        .clone()
        .oneshot(request("GET", "/api/v1/capabilities", "alice", None))
        .await
        .expect("capabilities response");
    assert_eq!(cap_response.status(), StatusCode::OK);
    let cap_body: Value = serde_json::from_slice(
        &axum::body::to_bytes(cap_response.into_body(), 1024 * 1024)
            .await
            .expect("capabilities body"),
    )
    .expect("json");
    assert_eq!(cap_body["deployment"]["proxy"]["available"], true);
    assert_eq!(cap_body["deployment"]["signed_urls"]["available"], false);
    let expected_reason = cap_body["deployment"]["signed_urls"]["reason"]
        .as_str()
        .expect("signed_urls unavailable reason");
    assert!(
        expected_reason.contains("[signing]"),
        "the reason names the configuration that fixes it: {expected_reason}"
    );

    let formats = cap_body["formats"].as_array().expect("formats");
    let terraform = formats
        .iter()
        .find(|entry| entry["name"] == "terraform")
        .expect("terraform hosted remains served");
    assert_eq!(terraform["modes"], json!(["hosted"]));
    let terraform_ops = terraform["operations"].as_array().expect("operations");
    let terraform_proxy_op = terraform_ops
        .iter()
        .find(|op| op["mode"] == "proxy")
        .expect("terraform proxy operation");
    assert_eq!(terraform_proxy_op["declarable"], true);
    assert_eq!(terraform_proxy_op["served"], false);
    assert_eq!(
        terraform_proxy_op["requires"],
        json!(["proxy", "signed_urls"])
    );
    assert_eq!(terraform_proxy_op["unavailable_reason"], expected_reason);
    let terraform_hosted_op = terraform_ops
        .iter()
        .find(|op| op["mode"] == "hosted")
        .expect("terraform hosted operation");
    assert_eq!(terraform_hosted_op["served"], true);
    assert!(terraform_hosted_op.get("unavailable_reason").is_none());

    let npm = formats
        .iter()
        .find(|entry| entry["name"] == "npm")
        .expect("npm served");
    assert_eq!(npm["modes"], json!(["hosted", "proxy", "group"]));

    // Creating a terraform proxy repository is explicitly refused with 501 and
    // the exact same unavailability reason advertised by `/api/v1/capabilities`.
    let terraform_proxy_create = app
        .clone()
        .oneshot(request(
            "POST",
            "/api/v1/catalog/repositories",
            "alice",
            Some(json!({
                "name": "blocked-tf-mirror",
                "format": "terraform",
                "mode": "proxy",
                "settings": {
                    "proxy": {
                        "upstream": {
                            "id": "lab",
                            "url": "https://registry.example.org/",
                            "scopes": ["/"]
                        }
                    }
                }
            })),
        ))
        .await
        .expect("terraform proxy create response");
    assert_eq!(terraform_proxy_create.status(), StatusCode::NOT_IMPLEMENTED);
    let terraform_proxy_body: Value = serde_json::from_slice(
        &axum::body::to_bytes(terraform_proxy_create.into_body(), 1024 * 1024)
            .await
            .expect("body"),
    )
    .expect("json");
    assert_eq!(terraform_proxy_body["error"], "unavailable");
    assert_eq!(terraform_proxy_body["message"], expected_reason);

    // The module registry (hosted) does not depend on the signing ring and
    // still succeeds, as does a proxy of another format.
    let terraform_hosted_create = app
        .clone()
        .oneshot(request(
            "POST",
            "/api/v1/catalog/repositories",
            "alice",
            Some(json!({
                "name": "ok-tf-modules",
                "format": "terraform",
                "mode": "hosted"
            })),
        ))
        .await
        .expect("terraform hosted create response");
    assert_eq!(terraform_hosted_create.status(), StatusCode::CREATED);

    let npm_proxy_create = app
        .oneshot(request(
            "POST",
            "/api/v1/catalog/repositories",
            "alice",
            Some(json!({
                "name": "ok-npm-proxy",
                "format": "npm",
                "mode": "proxy",
                "settings": {
                    "proxy": {
                        "upstream": {
                            "id": "central",
                            "url": "https://registry.example.org/",
                            "scopes": ["/"]
                        }
                    }
                }
            })),
        ))
        .await
        .expect("npm proxy create response");
    assert_eq!(npm_proxy_create.status(), StatusCode::CREATED);
}

#[tokio::test]
async fn with_signing_keys_the_terraform_mirror_is_offered_and_creatable() {
    let tmp = Workdir::new();
    let store = Arc::new(tmp.tenant().catalog_store().await);

    let mut config = AppConfig::default();
    config.security.admin_api_enabled = false;
    tmp.apply(&mut config);
    // One key of the ring, its secret read from a file of the deployment: the
    // same `[signing]` shape an operator writes.
    let secret = tmp.path().join("signing-secret");
    std::fs::write(&secret, "hsp-356 console signing secret 0123456789abcdef")
        .expect("the signing secret is written");
    config.signing.keys = vec![hodei_artifacts_api::config::SigningKeyConfig {
        id: "console-k1".to_string(),
        secret_file: Some(secret.to_string_lossy().into_owned()),
        secret_env: None,
    }];

    let state = bootstrap(
        &config,
        BootstrapConfig {
            register_iam_schema: false,
            schema_version: None,
            validate_schemas: false,
        },
    )
    .await
    .expect("bootstrap")
    .with_authorization(cedar())
    .with_repository_auth(
        Arc::new(TestAuthenticator),
        Arc::new(hodei_artifacts_api::repository::InMemoryRepositoryReader::empty()),
    )
    .with_catalog(store.clone(), store.clone())
    .with_catalog_search(store.clone())
    .with_trust_ledger(Arc::new(tmp.tenant().trust_store().await));
    let app = build_router(state, &config);

    // Capabilities announce the mirror as served, without a reason: the
    // deployment can issue the archive URLs.
    let cap_response = app
        .clone()
        .oneshot(request("GET", "/api/v1/capabilities", "alice", None))
        .await
        .expect("capabilities response");
    assert_eq!(cap_response.status(), StatusCode::OK);
    let cap_body: Value = serde_json::from_slice(
        &axum::body::to_bytes(cap_response.into_body(), 1024 * 1024)
            .await
            .expect("capabilities body"),
    )
    .expect("json");
    assert_eq!(cap_body["deployment"]["signed_urls"]["available"], true);
    assert!(cap_body["deployment"]["signed_urls"]["reason"].is_null());

    let formats = cap_body["formats"].as_array().expect("formats");
    let terraform = formats
        .iter()
        .find(|entry| entry["name"] == "terraform")
        .expect("terraform served");
    assert_eq!(
        terraform["modes"],
        json!(["proxy", "hosted"]),
        "the registry serves the mirror first: proxy, then hosted"
    );
    let terraform_proxy_op = terraform["operations"]
        .as_array()
        .expect("operations")
        .iter()
        .find(|op| op["mode"] == "proxy")
        .expect("terraform proxy operation");
    assert_eq!(terraform_proxy_op["served"], true);
    assert!(terraform_proxy_op.get("unavailable_reason").is_none());

    // And the creation of the mirror succeeds: discovery and creation are one
    // voice again.
    let terraform_proxy_create = app
        .oneshot(request(
            "POST",
            "/api/v1/catalog/repositories",
            "alice",
            Some(json!({
                "name": "ok-tf-mirror",
                "format": "terraform",
                "mode": "proxy",
                "settings": {
                    "proxy": {
                        "upstream": {
                            "id": "lab",
                            "url": "https://registry.example.org/",
                            "scopes": ["/"]
                        }
                    }
                }
            })),
        ))
        .await
        .expect("terraform proxy create response");
    assert_eq!(terraform_proxy_create.status(), StatusCode::CREATED);
    let created = store
        .repository(ACCOUNT, "ok-tf-mirror")
        .await
        .expect("the repository is in the catalog");
    assert_eq!(created.format, RepositoryFormat::Terraform);
    assert_eq!(created.mode, RepositoryMode::Proxy);
}

#[tokio::test]
async fn the_capabilities_ask_for_the_credential_of_the_surface() {
    let (app, _store, _tmp) = app().await;

    let response = app
        .oneshot(
            Request::builder()
                .method("GET")
                .uri("/api/v1/capabilities")
                .body(Body::empty())
                .expect("a request"),
        )
        .await
        .expect("the response");
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn a_catalog_that_cannot_be_read_is_not_an_empty_list() {
    let (app, _store, _tmp) = app_with_search(cedar(), Some(Arc::new(CorruptCatalog))).await;

    let response = app
        .oneshot(request(
            "GET",
            "/api/v1/catalog/repositories",
            "alice",
            None,
        ))
        .await
        .expect("the response");
    assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
    let body: Value = serde_json::from_slice(
        &axum::body::to_bytes(response.into_body(), 1024 * 1024)
            .await
            .expect("the body"),
    )
    .expect("json");

    assert_eq!(
        body["error"], "corruption",
        "what cannot be read is corruption and not indeterminacy"
    );
}
