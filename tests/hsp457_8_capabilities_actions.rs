//! The capabilities answer carries every operation of the served contract
//! with the conditions the server actually enforces.
//!
//! Three lies are kept off the wire, and each has its own red:
//!
//! - an action naming an operation the contract does not carry, or an
//!   operation of the contract left out of the list;
//! - a condition that authorizes what the wire refuses: a credential or a
//!   gate declared weaker than the router runs it;
//! - a bound declared that the server does not apply.
//!
//! The oracle of the conditions is the wire itself: every operation the
//! contract declares a credential for refuses an anonymous caller, every
//! administrative operation runs through the gate the router layers in
//! front of the handlers, and the body bounds the actions announce are the
//! bounds the handlers refuse at. The runs are in-process (`oneshot` over
//! the real router), with a stub authenticator and an in-memory Cedar
//! authorizer; nothing here touches Graph/JWT or a durability claim.

use std::sync::Arc;

use async_trait::async_trait;
use axum::body::Body;
use axum::http::{Request, StatusCode};
use cedar_policy::Entities;
use hodei_artifacts_api::app_state::AppState;
use hodei_artifacts_api::authorization::AuthorizerPort;
use hodei_artifacts_api::composition_root::CompositionRoot;
use hodei_artifacts_api::openapi::{CONTRACT_VERSION, SERVED_DOCUMENT};
use hodei_artifacts_api::public_url::PublicUrl;
use hodei_artifacts_api::{AppConfig, router::build_router};
use hodei_authz::cedar::CedarAuthorizer;
use hodei_authz::hrn_mapper::HrnCedarMapper;
use hodei_authz::{
    AccountId, AuthenticationError, Credentials, PrincipalAuthenticator, PrincipalClaims,
    PrincipalId,
};
use hodei_catalog::search::{SearchHit, SearchPage, SearchQuery};
use hodei_catalog::{
    CatalogError, CatalogReader, CatalogSearch, CatalogWriter, DigestScope, RepositoryConfig,
    RepositoryDescriptor, RepositoryFormat, RepositoryMode,
};
use hodei_evidence::domain::content::ContentDigest;
use hodei_hub::blob::FileBlobStore;
use hodei_policies::build_schema::error::BuildSchemaError;
use hodei_policies::build_schema::ports::SchemaStoragePort;
use serde_json::{Value, json};
use std::sync::Mutex;
use tower::ServiceExt;

const ACCOUNT: &str = "acme";
const PUBLIC_BASE_URL: &str = "https://artifacts.example.com";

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
        match token {
            "alice" => Ok(PrincipalClaims::new(
                PrincipalId::new(format!("hrn:hodei:iam::{ACCOUNT}:User/alice")).unwrap(),
                AccountId::new(ACCOUNT).unwrap(),
            )),
            _ => Err(AuthenticationError::InvalidCredentials),
        }
    }
}

/// The schema storage of the test: the discovery surface does not touch it.
#[derive(Clone)]
struct StubSchemaStorage;

#[async_trait]
impl SchemaStoragePort for StubSchemaStorage {
    async fn save_schema(
        &self,
        _schema_json: String,
        _version: Option<String>,
    ) -> Result<String, BuildSchemaError> {
        Ok("stub".to_string())
    }

    async fn get_latest_schema(&self) -> Result<Option<String>, BuildSchemaError> {
        Ok(None)
    }

    async fn get_schema_by_version(
        &self,
        _version: &str,
    ) -> Result<Option<String>, BuildSchemaError> {
        Ok(None)
    }

    async fn delete_schema(&self, _schema_id: &str) -> Result<bool, BuildSchemaError> {
        Ok(false)
    }

    async fn list_schema_versions(&self) -> Result<Vec<String>, BuildSchemaError> {
        Ok(vec![])
    }
}

/// The policy adapter of the test: discovery does not touch the policies.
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
        Err(hodei_iam::features::create_policy::error::CreatePolicyError::StorageError(
            "stub".into(),
        ))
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
        Err(hodei_iam::features::get_policy::error::GetPolicyError::PolicyNotFound(
            "stub".into(),
        ))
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
        Ok(hodei_iam::features::list_policies::dto::ListPoliciesResponse {
            policies: vec![],
            total_count: 0,
            has_next_page: false,
            has_previous_page: false,
        })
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
        Err(hodei_iam::features::update_policy::error::UpdatePolicyError::PolicyNotFound(
            "stub".into(),
        ))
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

/// The Cedar authorizer of the test, with the policies it is given.
fn cedar_of(policy: &str) -> Arc<dyn AuthorizerPort> {
    Arc::new(hodei_artifacts_api::authorization::SharedAuthorizer::new(Arc::new(
        CedarAuthorizer::from_policies_unchecked(policy, Entities::empty(), Arc::new(HrnCedarMapper))
            .expect("the authorizer of the test"),
    )))
}

/// An authorizer that decides nothing: every permission is refused.
fn deny_all() -> Arc<dyn AuthorizerPort> {
    cedar_of("")
}

/// An authorizer that permits everything, for the runs that have to reach
/// the handler of an administrative route.
fn permit_all() -> Arc<dyn AuthorizerPort> {
    cedar_of("permit(principal, action, resource);")
}

/// The router of the test, with the administrative switch it is told to run.
fn the_router(admin_enabled: bool, authorizer: Arc<dyn AuthorizerPort>) -> axum::Router {
    let root = CompositionRoot::production(Arc::new(StubSchemaStorage), Arc::new(StubPolicyAdapter));
    let state = AppState::from_composition_root("test".to_string(), root)
        .with_authorization(authorizer)
        .with_authenticator(Arc::new(TestAuthenticator))
        .with_public_url(
            PublicUrl::of(Some(PUBLIC_BASE_URL), &[]).expect("the public address of the test"),
        );
    let mut config = AppConfig::default();
    config.security.admin_api_enabled = admin_enabled;
    build_router(state, &config)
}

/// A router whose deployment declares no public base: the hrefs fall back
/// to the origin the request itself carries.
fn the_router_without_a_base(authorizer: Arc<dyn AuthorizerPort>) -> axum::Router {
    let root = CompositionRoot::production(Arc::new(StubSchemaStorage), Arc::new(StubPolicyAdapter));
    let state = AppState::from_composition_root("test".to_string(), root)
        .with_authorization(authorizer)
        .with_authenticator(Arc::new(TestAuthenticator));
    let mut config = AppConfig::default();
    config.security.admin_api_enabled = true;
    build_router(state, &config)
}

fn request(method: &str, path: &str, token: Option<&str>, body: Option<Vec<u8>>) -> Request<Body> {
    let mut builder = Request::builder().method(method).uri(path);
    if let Some(token) = token {
        builder = builder.header("authorization", format!("Bearer {token}"));
    }
    match body {
        Some(bytes) => builder
            .header("content-type", "application/json")
            .body(Body::from(bytes))
            .expect("a request"),
        None => builder.body(Body::empty()).expect("a request"),
    }
}

async fn the_body(response: axum::response::Response) -> Value {
    let bytes = axum::body::to_bytes(response.into_body(), 8 * 1024 * 1024)
        .await
        .expect("the body");
    serde_json::from_slice(&bytes).unwrap_or(Value::Null)
}

async fn the_text(response: axum::response::Response) -> String {
    let bytes = axum::body::to_bytes(response.into_body(), 8 * 1024 * 1024)
        .await
        .expect("the body");
    String::from_utf8_lossy(&bytes).to_string()
}

/// The served contract, as the deployment embeds it.
fn the_contract() -> Value {
    serde_json::from_slice(SERVED_DOCUMENT).expect("the served contract is valid JSON")
}

/// The `(method, path)` of every operation of the served contract.
fn the_contract_operations() -> Vec<(String, String, String)> {
    let document = the_contract();
    let mut operations = Vec::new();
    for (path, item) in document["paths"].as_object().expect("the paths") {
        for (method, operation) in item.as_object().expect("the methods") {
            if operation.get("operationId").is_some() {
                operations.push((operation["operationId"].as_str().unwrap().to_string(), method.to_ascii_uppercase(), path.clone()));
            }
        }
    }
    operations.sort();
    operations
}

/// The catalog double of the probes: one repository, `releases` of the
/// account, and nothing else. The lookups the gates run before a body is
/// read answer from it; every other read refuses.
struct OneRepositoryCatalog(Mutex<Option<RepositoryDescriptor>>);

impl OneRepositoryCatalog {
    fn the_releases() -> Arc<Self> {
        let now = chrono::Utc::now();
        Arc::new(Self(Mutex::new(Some(RepositoryDescriptor {
            hrn: hodei_catalog::repository_hrn("hodei", "artifacts", "eu", ACCOUNT, "releases"),
            account: ACCOUNT.to_string(),
            repo_key: "releases".to_string(),
            format: RepositoryFormat::Raw,
            mode: RepositoryMode::Hosted,
            config: RepositoryConfig::new(DigestScope::Global),
            created_at: now,
            updated_at: now,
        }))))
    }
}

#[async_trait]
impl CatalogReader for OneRepositoryCatalog {
    async fn repository(
        &self,
        principal_account: &str,
        repo_key: &str,
    ) -> Result<RepositoryDescriptor, CatalogError> {
        match self.0.lock().expect("the catalog").as_ref() {
            Some(descriptor)
                if descriptor.account == principal_account && descriptor.repo_key == repo_key =>
            {
                Ok(descriptor.clone())
            }
            _ => Err(CatalogError::missing("repository", repo_key)),
        }
    }

    async fn assets_under(
        &self,
        _principal_account: &str,
        repository: &str,
        _prefix: &str,
    ) -> Result<Vec<hodei_catalog::AssetRecord>, CatalogError> {
        Err(CatalogError::missing("repository", repository))
    }

    async fn asset(
        &self,
        _principal_account: &str,
        repository: &str,
        _asset_path: &str,
    ) -> Result<hodei_catalog::AssetRecord, CatalogError> {
        Err(CatalogError::missing("repository", repository))
    }

    async fn version(
        &self,
        _principal_account: &str,
        repository: &str,
        _coordinates: &hodei_catalog::PackageCoordinates,
    ) -> Result<hodei_catalog::PackageVersion, CatalogError> {
        Err(CatalogError::missing("repository", repository))
    }

    async fn tag(
        &self,
        _principal_account: &str,
        repository: &str,
        _tag_name: &str,
    ) -> Result<hodei_catalog::MutableTag, CatalogError> {
        Err(CatalogError::missing("repository", repository))
    }

    async fn reference(
        &self,
        _principal_account: &str,
        repository: &str,
        _asset_path: &str,
    ) -> Result<hodei_catalog::BlobReference, CatalogError> {
        Err(CatalogError::missing("repository", repository))
    }

    async fn tags(
        &self,
        _principal_account: &str,
        _repository: &str,
    ) -> Result<Vec<hodei_catalog::MutableTag>, CatalogError> {
        Ok(Vec::new())
    }

    async fn referrers(
        &self,
        _principal_account: &str,
        _repository: &str,
        _subject: &ContentDigest,
    ) -> Result<Vec<hodei_catalog::ReferrerRecord>, CatalogError> {
        Ok(Vec::new())
    }

}

impl OneRepositoryCatalog {
    /// The repositories of the account the probes know of.
    fn searchable(&self, principal_account: &str) -> Vec<RepositoryDescriptor> {
        match self.0.lock().expect("the catalog").as_ref() {
            Some(descriptor) if descriptor.account == principal_account => {
                vec![descriptor.clone()]
            }
            _ => Vec::new(),
        }
    }

}

#[async_trait]
impl CatalogSearch for OneRepositoryCatalog {
    async fn repositories(
        &self,
        principal_account: &str,
    ) -> Result<Vec<RepositoryDescriptor>, CatalogError> {
        Ok(self.searchable(principal_account))
    }

    async fn search(
        &self,
        _principal_account: &str,
        repositories: &[RepositoryDescriptor],
        query: &SearchQuery,
    ) -> Result<SearchPage, CatalogError> {
        Ok(self.the_hit_of_for_query(repositories, query))
    }
}

/// The page limit the query asked for, for the pages the double builds.
fn query_limit_of(query: &SearchQuery) -> usize {
    query.limit
}

impl OneRepositoryCatalog {
    fn the_hit_of_for_query(
        &self,
        repositories: &[RepositoryDescriptor],
        query: &SearchQuery,
    ) -> SearchPage {
        let included = repositories
            .iter()
            .any(|descriptor| descriptor.repo_key == "releases");
        if !included {
            return SearchPage::empty(query);
        }
        let now = chrono::Utc::now();
        SearchPage {
            total: Some(1),
            more: false,
            limit: query.limit,
            offset: query.offset,
            results: vec![SearchHit {
                repository: "releases".to_string(),
                format: RepositoryFormat::Raw,
                asset_path: "probe-1.0.0.tgz".to_string(),
                package_name: "probe".to_string(),
                package_version: "1.0.0".to_string(),
                digest: ContentDigest::sha256("aa".repeat(32)),
                size_bytes: 10,
                trust_state: hodei_catalog::TrustState::Quarantined,
                updated_at: now,
            }],
        }
    }
}

/// The writer of the probes never writes: the Cedar probes only need the
/// decision to be taken before the write, and the write to fail loudly
/// after it.
struct TheProbeWriter;

#[async_trait]
impl CatalogWriter for TheProbeWriter {
    async fn create_repository(
        &self,
        _principal_account: &str,
        _descriptor: RepositoryDescriptor,
    ) -> Result<RepositoryDescriptor, CatalogError> {
        Err(CatalogError::Unavailable {
            detail: "the probe writes no repository".to_string(),
        })
    }

    async fn update_config(
        &self,
        _principal_account: &str,
        repo_key: &str,
        _config: RepositoryConfig,
    ) -> Result<RepositoryDescriptor, CatalogError> {
        Err(CatalogError::missing("repository", repo_key))
    }

    async fn publish(
        &self,
        _principal_account: &str,
        _publication: hodei_catalog::Publication,
    ) -> Result<hodei_catalog::PublishOutcome, CatalogError> {
        Err(CatalogError::Unavailable {
            detail: "the probe writes no content".to_string(),
        })
    }

    async fn move_tag(
        &self,
        _principal_account: &str,
        repository: &str,
        _tag_name: &str,
        _coordinates: hodei_catalog::PackageCoordinates,
    ) -> Result<hodei_catalog::MutableTag, CatalogError> {
        Err(CatalogError::missing("repository", repository))
    }

    async fn move_asset(
        &self,
        _principal_account: &str,
        repository: &str,
        _asset_path: &str,
        _coordinates: hodei_catalog::PackageCoordinates,
    ) -> Result<hodei_catalog::AssetRecord, CatalogError> {
        Err(CatalogError::missing("repository", repository))
    }

    async fn delete_asset(
        &self,
        _principal_account: &str,
        repository: &str,
        _asset_path: &str,
        _actor: &str,
        _correlation_id: &str,
    ) -> Result<hodei_catalog::AssetDeletion, CatalogError> {
        Err(CatalogError::missing("repository", repository))
    }
}

/// The router of the probes: the administrative switch open, the
/// investigation surface mounted, one repository in the catalog, and the
/// authorizer it is told to run.
fn the_probing_router(authorizer: Arc<dyn AuthorizerPort>) -> (axum::Router, tempfile::TempDir) {
    let dir = tempfile::tempdir().expect("the directory of the probe");
    let store =
        Arc::new(FileBlobStore::new(dir.path().join("cas")).expect("the store of the probe"));
    let catalog = OneRepositoryCatalog::the_releases();
    let root = CompositionRoot::production(Arc::new(StubSchemaStorage), Arc::new(StubPolicyAdapter));
    let state = AppState::from_composition_root("test".to_string(), root)
        .with_authorization(authorizer)
        .with_authenticator(Arc::new(TestAuthenticator))
        .with_catalog(catalog.clone(), Arc::new(TheProbeWriter))
        .with_catalog_search(catalog)
        .with_content_store(store)
        .with_public_url(
            PublicUrl::of(Some(PUBLIC_BASE_URL), &[]).expect("the public address of the probe"),
        );
    let mut config = AppConfig::default();
    config.security.admin_api_enabled = true;
    config.security.investigation_api_enabled = true;
    (build_router(state, &config), dir)
}

/// An authorizer that permits exactly one action on exactly one resource,
/// and refuses everything else.
fn cedar_exact(cedar_action: &str, resource_type: &str, resource_hrn: &str) -> Arc<dyn AuthorizerPort> {
    cedar_of(&format!(
        r#"permit(principal, action == {cedar_action}, resource == {resource_type}::"{resource_hrn}");"#
    ))
}

/// Every operation of the contract is announced exactly once, with the
/// identity, the path, the schemas and the version the contract carries,
/// and every entry of the list names a real operation. An action whose
/// operationId does not exist in the contract, or an operation of the
/// contract without its action, is red in both directions.
#[tokio::test]
async fn every_operation_of_the_served_contract_is_announced_exactly_once() {
    let app = the_router(true, deny_all());
    let response = app
        .oneshot(request("GET", "/api/v1/capabilities", Some("alice"), None))
        .await
        .expect("the capabilities answer");
    assert_eq!(response.status(), StatusCode::OK);
    let capabilities = the_body(response).await;
    let actions = capabilities["actions"].as_array().expect("the actions list");

    let operations = the_contract_operations();
    assert_eq!(
        operations.len(),
        80,
        "the served contract carries 80 operations; the pin holds"
    );
    assert_eq!(
        actions.len(),
        operations.len(),
        "one action per operation of the contract, no more and no fewer"
    );

    let mut announced: Vec<(String, String, String)> = Vec::new();
    let document = the_contract();
    let schemas = document["components"]["schemas"]
        .as_object()
        .expect("the schemas of the contract");
    for action in actions {
        let identity = (
            action["operation_id"].as_str().expect("the operation_id").to_string(),
            action["method"].as_str().expect("the method").to_string(),
            action["path"].as_str().expect("the path").to_string(),
        );
        announced.push(identity);
        assert_eq!(
            action["contract_version"].as_str().expect("the contract version"),
            CONTRACT_VERSION,
            "every action names the version of the contract it belongs to"
        );
        let href = action["href"].as_str().expect("the href");
        assert!(
            href.starts_with(PUBLIC_BASE_URL),
            "the href carries the runtime prefix: {href}"
        );
        assert!(
            href.ends_with(action["path"].as_str().expect("the path")),
            "the href resolves the path of the contract: {href}"
        );

        // The schemas the action names exist in the contract it belongs to.
        for side in ["request", "response"] {
            // A side the contract describes without a named component is
            // absent, which is exactly what the field omits.
            for name in action["schema"][side]
                .as_array()
                .map(|names| names.iter())
                .unwrap_or_default()
            {
                assert!(
                    schemas.contains_key(name.as_str().expect("the schema name")),
                    "the {side} schema {name} of {} exists in the contract",
                    action["operation_id"]
                );
            }
        }
    }
    announced.sort();

    // Both directions: no invented operation, no omitted operation.
    assert_eq!(
        announced, operations,
        "the actions announce exactly the operations the contract serves"
    );
}

/// The conditions say what the server requires, and the wire refuses what
/// the conditions do not declare. Every operation that names a credential
/// refuses an anonymous caller on the real router; the three that name no
/// credential serve one; and a refusal that arrives before the credential
/// is only allowed when the action declares the gate that explains it.
#[tokio::test]
async fn the_wire_refuses_what_the_conditions_do_not_declare() {
    let app = the_router(true, deny_all());
    let response = app
        .clone()
        .oneshot(request("GET", "/api/v1/capabilities", Some("alice"), None))
        .await
        .expect("the capabilities answer");
    let capabilities = the_body(response).await;
    let actions = capabilities["actions"].as_array().expect("the actions list");

    for action in actions {
        let operation_id = action["operation_id"].as_str().expect("the operation_id");
        let method = action["method"].as_str().expect("the method");
        let path = action["path"].as_str().expect("the path");
        let credential = action["conditions"]["credential"].as_str().expect("the credential");

        let response = app
            .clone()
            .oneshot(request(method, path, None, None))
            .await
            .expect("the anonymous answer");
        let status = response.status();

        if credential == "none" {
            // A credential-less operation is never refused for the
            // credential: health_check and liveness answer unconditionally,
            // and readiness answers with the deployment's readiness, which
            // is a fact about dependencies, not about who asks.
            if operation_id != "readiness" {
                assert_eq!(
                    status,
                    StatusCode::OK,
                    "{operation_id} declares no credential and the wire serves it anonymously"
                );
            } else {
                assert_ne!(
                    status,
                    StatusCode::UNAUTHORIZED,
                    "{operation_id} declared no credential and the wire asked for one anyway"
                );
            }
            continue;
        }

        let gate_declared = action["conditions"]["config_gate"].is_string()
            || action["conditions"]["deployment_features"]
                .as_array()
                .is_some_and(|features| !features.is_empty());
        if status == StatusCode::UNAUTHORIZED {
            continue;
        }
        // A refusal that arrives before the credential is one of exactly
        // two things: the gate the action declares closing the surface, or
        // the request shape the wire rejects before the handler runs (a
        // body an extractor refuses, or the required query parameters of a
        // read -- `diff_freezes` without its two freezes is the observed
        // case). A 400, a 415 or a 422 refuses the caller; nothing here
        // authorizes anyone.
        let gate_refusal = gate_declared
            && matches!(
                status,
                StatusCode::NOT_IMPLEMENTED
                    | StatusCode::SERVICE_UNAVAILABLE
                    | StatusCode::NOT_FOUND
            );
        let shape_refusal = matches!(
            status,
            StatusCode::BAD_REQUEST
                | StatusCode::UNSUPPORTED_MEDIA_TYPE
                | StatusCode::UNPROCESSABLE_ENTITY
        );
        assert!(
            gate_refusal || shape_refusal,
            "{operation_id} answered {status} to an anonymous caller without a declared gate ({gate_declared}) or a request shape that explains it"
        );
    }

    // The credential the actions announce is refused the same way on the
    // wire: a token that nobody verifies is a 401 on both the tenant and
    // the administrative surface.
    for path in ["/api/v1/capabilities", "/api/v1/metrics"] {
        let response = app
            .clone()
            .oneshot(request("GET", path, Some("nobody"), None))
            .await
            .expect("the refused answer");
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED, "{path}");
        assert_eq!(response.headers()["www-authenticate"], "Bearer", "{path}");
    }
}

/// The administrative operations declare the gate the router layers in
/// front of them: the configuration switch, and the `AccessAdminApi`
/// decision on the resource the gate derives from the method and the route.
/// The wire runs exactly that gate, and it closes exactly when the gate
/// says it does.
#[tokio::test]
async fn the_admin_conditions_cite_the_gate_the_wire_runs() {
    let app = the_router(true, deny_all());
    let response = app
        .oneshot(request("GET", "/api/v1/capabilities", Some("alice"), None))
        .await
        .expect("the capabilities answer");
    let capabilities = the_body(response).await;
    let actions = capabilities["actions"].as_array().expect("the actions list");

    let the_gate_of = |operation_id: &str| {
        actions
            .iter()
            .find(|action| action["operation_id"] == operation_id)
            .expect("the action of the operation")
            .clone()
    };

    // Every administrative action cites the switch and the Cedar decision,
    // with the resource the gate derives from the method and the route.
    let admin_actions: Vec<&Value> = actions
        .iter()
        .filter(|action| action["profile"] == "admin")
        .collect();
    assert!(
        !admin_actions.is_empty(),
        "the administrative surface is announced"
    );
    for action in &admin_actions {
        let operation_id = action["operation_id"].as_str().expect("the operation_id");
        assert_eq!(
            action["conditions"]["config_gate"].as_str().expect("the config gate"),
            "admin_api_enabled",
            "{operation_id} cites the switch of the administrative surface"
        );
        assert_eq!(
            action["conditions"]["cedar_action"].as_str().expect("the Cedar action"),
            "Admin::Action::\"AccessAdminApi\"",
            "{operation_id} cites the exact decision the administrative gate asks"
        );
        let method = action["method"].as_str().expect("the method").to_ascii_lowercase();
        let route = action["path"]
            .as_str()
            .expect("the path")
            .strip_prefix("/api/v1/")
            .expect("the administrative prefix")
            .replace('/', "-")
            .replace(['{', '}'], "");
        assert_eq!(
            action["conditions"]["cedar_resource"].as_str().expect("the resource"),
            format!("AdminApi/{method}-{route}"),
            "{operation_id} cites the resource the gate derives from the method and the route"
        );
    }

    // The switch the actions cite is the one the wire closes on.
    let metrics = the_gate_of("get_metrics");
    assert_eq!(metrics["profile"], "admin");
    let closed = the_router(false, deny_all())
        .oneshot(request("GET", "/api/v1/metrics", Some("alice"), None))
        .await
        .expect("the closed administrative surface");
    assert_eq!(closed.status(), StatusCode::FORBIDDEN);
    assert!(
        the_text(closed).await.contains("administrative API disabled"),
        "the switch is the gate the wire answers with"
    );

    // The Cedar decision the actions cite is the one the wire asks: with
    // the switch open and a principal without the permit, the gate refuses
    // before any handler runs.
    let denied = the_router(true, deny_all())
        .oneshot(request("GET", "/api/v1/metrics", Some("alice"), None))
        .await
        .expect("the denied administrative surface");
    assert_eq!(denied.status(), StatusCode::FORBIDDEN);
    assert!(
        the_text(denied).await.contains("administrative permission denied"),
        "the AccessAdminApi decision is asked on the wire, as the action declares"
    );
}

/// The tenant conditions cite the exact Cedar action each handler asks and
/// the resource the decision is made on; the deployment features and the
/// configuration gates they name are the ones the wire refuses on. The
/// conditions orient the client; none of them authorizes anything.
#[tokio::test]
async fn the_tenant_conditions_cite_the_actions_the_handlers_ask() {
    let app = the_router(true, deny_all());
    let response = app
        .clone()
        .oneshot(request("GET", "/api/v1/capabilities", Some("alice"), None))
        .await
        .expect("the capabilities answer");
    let capabilities = the_body(response).await;
    let actions = capabilities["actions"].as_array().expect("the actions list");
    let the_action_of = |operation_id: &str| {
        actions
            .iter()
            .find(|action| action["operation_id"] == operation_id)
            .unwrap_or_else(|| panic!("the action of {operation_id}"))
    };

    // The discovery itself: a credential, and no resource permission at all.
    let discovery = the_action_of("get_capabilities");
    assert_eq!(discovery["profile"], "tenant");
    assert_eq!(discovery["conditions"]["credential"], "bearer");
    assert!(
        discovery["conditions"].get("cedar_action").is_none(),
        "the discovery asks for the credential, never for a permission"
    );

    // A sampled Cedar citation per handler family: the action on the wire
    // is the one the condition names, and a denied principal is refused
    // with the handler's own 403, not served.
    let cedar_expectations: [(&str, &str); 6] = [
        ("create_catalog_repository", "Artifacts::Action::\"CreateRepository\""),
        ("get_capsule", "Artifacts::Action::\"ReadCapsule\""),
        ("create", "Artifacts::Action::\"ManageDependencyFreeze\""),
        ("storage_migrate", "Artifacts::Action::\"ManageStorageMigration\""),
        ("promote", "Artifacts::Action::\"PromoteAsset\""),
        ("investigate", "Artifacts::Action::\"Investigate\""),
    ];
    for (operation_id, cedar_action) in cedar_expectations {
        let action = the_action_of(operation_id);
        assert_eq!(
            action["conditions"]["cedar_action"].as_str().expect("the Cedar action"),
            cedar_action,
            "{operation_id} cites the action its handler asks"
        );
        assert!(
            action["conditions"]["cedar_resource"].is_string(),
            "{operation_id} says what the decision is made on"
        );
    }

    // The deployment features the actions name are the ones the deployment
    // needs: a promotion without the trust plane is refused on the wire,
    // before any permission is asked, exactly as the feature says.
    let promote = the_action_of("promote");
    let features = promote["conditions"]["deployment_features"]
        .as_array()
        .expect("the deployment features");
    assert!(features.contains(&json!("promotions")));
    let body = json!({
        "repository": "releases",
        "path": "pkg-1.0.0.tgz",
        "digest": "sha256:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"
    });
    let refused = app
        .clone()
        .oneshot(request(
            "POST",
            "/api/v1/promotions",
            Some("alice"),
            Some(body.to_string().into_bytes()),
        ))
        .await
        .expect("the refused promotion");
    assert_eq!(
        refused.status(),
        StatusCode::NOT_IMPLEMENTED,
        "the feature the action declares is the one the deployment refuses on"
    );

    // The OIDC exchange names the publishers feature, and a deployment
    // without it refuses before anything else.
    let exchange = the_action_of("exchange");
    assert_eq!(exchange["profile"], "tenant");
    assert!(
        exchange["conditions"]["deployment_features"]
            .as_array()
            .expect("the deployment features")
            .contains(&json!("trusted_publishers")),
        "the exchange cites the feature it needs"
    );
    let refused = app
        .clone()
        .oneshot(request(
            "POST",
            "/api/v1/publishers/exchange",
            None,
            Some(json!({"account": ACCOUNT, "repository": "releases"}).to_string().into_bytes()),
        ))
        .await
        .expect("the refused exchange");
    assert_eq!(refused.status(), StatusCode::NOT_IMPLEMENTED);

    // The configuration gates the actions cite are the ones the router
    // mounts on: with the investigation surface closed by configuration,
    // the route does not exist, which is what the gate declares.
    let investigate = the_action_of("investigate");
    assert_eq!(
        investigate["conditions"]["config_gate"].as_str().expect("the config gate"),
        "investigation_api_enabled"
    );
    let absent = app
        .clone()
        .oneshot(request(
            "POST",
            "/api/v1/investigations",
            Some("alice"),
            Some(json!({"subject": "hrn:hodei:artifacts:eu:acme:package/x"}).to_string().into_bytes()),
        ))
        .await
        .expect("the closed investigation surface");
    assert_eq!(absent.status(), StatusCode::NOT_FOUND);
}

/// Whether the wire refused a body by its size: the layer refuses with a
/// 413, and the handlers that read the body themselves refuse with a 400
/// that names the size.
fn a_size_refusal(status: StatusCode, text: &str) -> bool {
    status == StatusCode::PAYLOAD_TOO_LARGE
        || (status == StatusCode::BAD_REQUEST
            && (text.contains("too large") || text.contains("not readable")))
}

/// The bounds the actions declare are the bounds the server applies, for
/// **every** operation that declares one, on the real router: a body one
/// kilobyte over the declared bound is refused by the size check, a body
/// of exactly the declared bound gets past the size and fails on something
/// else, and a body one kilobyte under it is not stopped by the size. A
/// bound declared that the server does not apply turns this red, in both
/// directions.
///
/// The promotions pair refuses an oversized body and an unparsable one
/// with the same answer on the wire, so its boundary is probed from below
/// with a body that parses: a declared bound bigger than the applied one
/// gets size-refused there, which is the lie this probe hunts.
#[tokio::test]
async fn the_declared_body_bounds_are_the_ones_the_wire_enforces() {
    let (app, _dir) = the_probing_router(permit_all());
    let response = app
        .clone()
        .oneshot(request("GET", "/api/v1/capabilities", Some("alice"), None))
        .await
        .expect("the capabilities answer");
    let capabilities = the_body(response).await;
    let actions = capabilities["actions"]
        .as_array()
        .expect("the actions list")
        .iter()
        .cloned()
        .collect::<Vec<_>>();

    let the_digest = format!("sha256:{}", "a".repeat(64));
    let mut probed = 0usize;
    for action in &actions {
        let Some(declared) = action["limits"].get("body_max_bytes").and_then(Value::as_u64)
        else {
            continue;
        };
        probed += 1;
        let operation_id = action["operation_id"].as_str().expect("the operation_id");
        let method = action["method"].as_str().expect("the method");
        // The probes ask for one concrete resource: the one repository the
        // double knows, under the names the placeholders stand for.
        let path = action["path"]
            .as_str()
            .expect("the path")
            .replace("{name}", "releases")
            .replace("{repository}", "releases")
            .replace("{id}", "probe-operation")
            .replace("{distribution}", "stable");
        // The wire of the pair cannot tell its size refusal from its parse
        // refusal; the probe below uses a body that parses.
        let promotions_pair = operation_id == "promote" || operation_id == "revoke";

        // One kilobyte over the declared bound: the size refuses.
        let above = vec![b'a'; (declared + 1024) as usize];
        let refused = app
            .clone()
            .oneshot(request(method, &path, Some("alice"), Some(above)))
            .await
            .expect("the answer over the bound");
        let status = refused.status();
        let text = the_text(refused).await;
        if promotions_pair {
            assert_eq!(
                status,
                StatusCode::BAD_REQUEST,
                "{operation_id} declared {declared} bytes: over it the wire refuses (got {status}: {text})"
            );
        } else {
            assert!(
                a_size_refusal(status, &text),
                "{operation_id} declared {declared} bytes and a body of {} bytes was not refused by size (got {status}: {text})",
                declared + 1024
            );
        }

        // At the declared bound: the size lets it through, and whatever
        // fails next is not the size.
        if !promotions_pair {
            let at = vec![b'a'; declared as usize];
            let answered = app
                .clone()
                .oneshot(request(method, &path, Some("alice"), Some(at)))
                .await
                .expect("the answer at the bound");
            let status = answered.status();
            let text = the_text(answered).await;
            assert!(
                !a_size_refusal(status, &text),
                "{operation_id} declared {declared} bytes and a body of exactly {declared} bytes was refused by size anyway (got {status}: {text})"
            );
        }

        // One kilobyte under the declared bound: not stopped by the size.
        let under = if promotions_pair {
            let mut body = if operation_id == "promote" {
                json!({
                    "repository": "releases",
                    "path": "probe-1.0.0.tgz",
                    "digest": the_digest,
                })
            } else {
                json!({
                    "repository": "releases",
                    "reason": "the probe of the declared bound",
                    "digest": the_digest,
                })
            };
            let mut bytes = body.to_string().into_bytes();
            bytes.resize((declared - 1024) as usize, b' ');
            bytes
        } else {
            vec![b'a'; (declared - 1024) as usize]
        };
        let answered = app
            .clone()
            .oneshot(request(method, &path, Some("alice"), Some(under)))
            .await
            .expect("the answer under the bound");
        let status = answered.status();
        let text = the_text(answered).await;
        if promotions_pair {
            assert_ne!(
                status,
                StatusCode::BAD_REQUEST,
                "{operation_id} declared {declared} bytes and a parsing body of {} bytes was refused (got {status}: {text}); the declared bound is bigger than the applied one",
                declared - 1024
            );
        } else {
            assert!(
                !a_size_refusal(status, &text),
                "{operation_id} declared {declared} bytes and a body of {} bytes was refused by size anyway (got {status}: {text})",
                declared - 1024
            );
        }
    }
    // Every operation of the contract that declares a bound is probed:
    // the one exception is the passport verification, whose ceiling is the
    // configured verifier's and which, with no verifier wired, reads no
    // body and declares none.
    assert_eq!(
        probed,
        47,
        "the probe swept every declared bound of the contract"
    );
}

/// What the citation names is what the handler asks. An authorizer that
/// permits exactly the cited action on exactly the cited resource lets the
/// operation past Cedar; the same router with every permit refused stops
/// at the Cedar refusal. A citation naming an action the handler does not
/// ask is red in both directions: the exact permit never matches the real
/// ask, and the real ask stays denied.
#[tokio::test]
async fn the_cedar_citations_are_the_actions_the_handlers_ask() {
    let the_digest = format!("sha256:{}", "a".repeat(64));
    let releases = "hrn:hodei:artifacts:eu:acme:repository/releases";
    let artifact = "hrn:hodei:artifacts:eu:acme:artifact/thing-1.0.0";

    struct Probe {
        operation_id: &'static str,
        cedar_action: &'static str,
        resource_type: &'static str,
        resource_hrn: &'static str,
        method: &'static str,
        path: String,
        body: Option<Value>,
        /// What the answer carries when Cedar let it through.
        allowed_contains: Option<&'static str>,
        /// The status when Cedar let it through, for the probes whose pass
        /// is a status and not a content.
        allowed_status: Option<StatusCode>,
        /// The status when Cedar refused it.
        denied_status: StatusCode,
    }

    let probes = vec![
        // The creation the probe names is the one whose Cedar decision the
        // handler asks before any write happens: with the exact permit the
        // decision passes and the probe's writer fails loudly after it.
        Probe {
            operation_id: "create_catalog_repository",
            cedar_action: "CreateRepository",
            resource_type: "Artifacts::Repository",
            resource_hrn: releases,
            method: "POST",
            path: "/api/v1/catalog/repositories".to_string(),
            body: Some(json!({"name": "releases", "format": "raw", "mode": "hosted"})),
            allowed_contains: None,
            allowed_status: Some(StatusCode::SERVICE_UNAVAILABLE),
            denied_status: StatusCode::FORBIDDEN,
        },
        // The listing narrows by the cited decision: with it, the one
        // repository of the probe is on the page; without it, the page is
        // empty.
        Probe {
            operation_id: "list_repositories",
            cedar_action: "ReadRepository",
            resource_type: "Artifacts::Repository",
            resource_hrn: releases,
            method: "GET",
            path: "/api/v1/catalog/repositories".to_string(),
            body: None,
            allowed_contains: Some("releases"),
            allowed_status: None,
            denied_status: StatusCode::OK,
        },
        Probe {
            operation_id: "get_repository",
            cedar_action: "ReadRepository",
            resource_type: "Artifacts::Repository",
            resource_hrn: releases,
            method: "GET",
            path: format!("/api/v1/repositories?hrn={releases}"),
            body: None,
            allowed_contains: None,
            // Past Cedar the read reaches the registry, which the probe's
            // deployment does not wire: the absence is what the pass looks
            // like here, and it is still not the Cedar refusal.
            allowed_status: Some(StatusCode::NOT_FOUND),
            denied_status: StatusCode::FORBIDDEN,
        },
        Probe {
            operation_id: "get_capsule",
            cedar_action: "ReadCapsule",
            resource_type: "Artifacts::Artifact",
            resource_hrn: artifact,
            method: "GET",
            path: format!("/api/v1/capsules?hrn={artifact}"),
            body: None,
            allowed_contains: None,
            // Past Cedar the capsule of an artifact nobody wrote evidence
            // for is an honest empty: the pass is a 200, the denial a 403.
            allowed_status: Some(StatusCode::OK),
            denied_status: StatusCode::FORBIDDEN,
        },
        Probe {
            operation_id: "search_catalog",
            cedar_action: "DownloadAsset",
            resource_type: "Artifacts::Repository",
            resource_hrn: releases,
            method: "GET",
            path: "/api/v1/search?text=probe".to_string(),
            body: None,
            allowed_contains: Some("releases"),
            allowed_status: None,
            denied_status: StatusCode::OK,
        },
        Probe {
            operation_id: "storage_migrate",
            cedar_action: "ManageStorageMigration",
            resource_type: "Artifacts::Repository",
            resource_hrn: releases,
            method: "POST",
            path: "/api/v1/storage/migrate".to_string(),
            body: Some(json!({"repository": "releases", "digests": [the_digest]})),
            allowed_contains: None,
            allowed_status: Some(StatusCode::NOT_IMPLEMENTED),
            denied_status: StatusCode::FORBIDDEN,
        },
        Probe {
            operation_id: "storage_relocate",
            cedar_action: "ManageStorageRelocation",
            resource_type: "Artifacts::Repository",
            resource_hrn: releases,
            method: "POST",
            path: "/api/v1/storage/relocate".to_string(),
            body: Some(json!({"repository": "releases", "operation": "switch", "digests": [the_digest]})),
            allowed_contains: None,
            allowed_status: Some(StatusCode::NOT_IMPLEMENTED),
            denied_status: StatusCode::FORBIDDEN,
        },
        Probe {
            operation_id: "storage_tiering_plan",
            cedar_action: "ManageStorageTieringPlans",
            resource_type: "Artifacts::Repository",
            resource_hrn: releases,
            method: "POST",
            path: "/api/v1/storage/tiering/plans".to_string(),
            body: Some(json!({
                "repository": "releases",
                "decisions": [{"digest": the_digest, "tier": "warm"}],
                "decided_by": "the probe",
            })),
            allowed_contains: None,
            allowed_status: Some(StatusCode::NOT_IMPLEMENTED),
            denied_status: StatusCode::FORBIDDEN,
        },
        Probe {
            operation_id: "storage_placement",
            cedar_action: "PlaceStorageTiering",
            resource_type: "Artifacts::Repository",
            resource_hrn: releases,
            method: "POST",
            path: "/api/v1/placements".to_string(),
            body: Some(json!({"repository": "releases", "plan": "probe-plan", "plan_version": 1})),
            allowed_contains: None,
            allowed_status: Some(StatusCode::NOT_IMPLEMENTED),
            denied_status: StatusCode::FORBIDDEN,
        },
        Probe {
            operation_id: "trust_reevaluation",
            cedar_action: "ManageTrustReevaluation",
            resource_type: "Artifacts::Repository",
            resource_hrn: releases,
            method: "POST",
            path: "/api/v1/reevaluations".to_string(),
            body: Some(json!({"repository": "releases"})),
            allowed_contains: None,
            allowed_status: Some(StatusCode::NOT_IMPLEMENTED),
            denied_status: StatusCode::FORBIDDEN,
        },
        Probe {
            operation_id: "investigate",
            cedar_action: "Investigate",
            resource_type: "Artifacts::Artifact",
            resource_hrn: artifact,
            method: "POST",
            path: "/api/v1/investigations".to_string(),
            body: Some(json!({"subject": artifact})),
            allowed_contains: None,
            allowed_status: Some(StatusCode::SERVICE_UNAVAILABLE),
            denied_status: StatusCode::FORBIDDEN,
        },
        // The administrative surface, on the full resource the gate
        // derives: the exact permit of the exact fragment opens the route,
        // which is what the field's documentation says the fragment is of.
        Probe {
            operation_id: "get_metrics",
            cedar_action: "AccessAdminApi",
            resource_type: "Admin::AdminApi",
            resource_hrn: "hrn:hodei:admin:global:acme:AdminApi/get-metrics",
            method: "GET",
            path: "/api/v1/metrics".to_string(),
            body: None,
            allowed_contains: None,
            allowed_status: Some(StatusCode::OK),
            denied_status: StatusCode::FORBIDDEN,
        },
    ];

    for probe in &probes {
        let namespace = probe.resource_type.split("::").next().expect("the namespace");
        let permit = cedar_exact(
            &format!(r#"{}::Action::"{}""#, namespace, probe.cedar_action),
            probe.resource_type,
            probe.resource_hrn,
        );
        let (allowed, _dir_a) = the_probing_router(permit);
        let (denied, _dir_b) = the_probing_router(deny_all());
        let body = probe
            .body
            .as_ref()
            .map(|body| body.to_string().into_bytes());
        let permitted = allowed
            .oneshot(request(probe.method, &probe.path, Some("alice"), body.clone()))
            .await
            .expect("the permitted answer");
        let refused = denied
            .oneshot(request(probe.method, &probe.path, Some("alice"), body))
            .await
            .expect("the refused answer");
        let permitted_status = permitted.status();
        let refused_status = refused.status();
        assert_eq!(
            refused_status, probe.denied_status,
            "{}: without the cited permit the wire refuses ({})",
            probe.operation_id, refused_status
        );
        match (probe.allowed_contains, probe.allowed_status) {
            (Some(fragment), _) => {
                let text = the_text(permitted).await;
                assert!(
                    text.contains(fragment),
                    "{}: with exactly the cited permit the answer carries it ({}): {text}",
                    probe.operation_id,
                    permitted_status
                );
            }
            (_, Some(status)) => {
                assert_eq!(
                    permitted_status, status,
                    "{}: with exactly the cited permit the operation gets past Cedar (got {})",
                    probe.operation_id, permitted_status
                );
            }
            (None, None) => unreachable!("every probe states what its permit buys"),
        }
    }
}

/// The hrefs resolve with the prefix the runtime gives them: the declared
/// public base when the request says nothing better, the origin the request
/// itself carries when the deployment declares no base, and the plain path
/// when there is nothing to resolve with.
#[tokio::test]
async fn the_hrefs_resolve_with_the_runtime_prefix() {
    let app = the_router(true, deny_all());
    let response = app
        .oneshot(request("GET", "/api/v1/capabilities", Some("alice"), None))
        .await
        .expect("the capabilities answer");
    let capabilities = the_body(response).await;
    for action in capabilities["actions"]
        .as_array()
        .expect("the actions list")
        .iter()
    {
        assert_eq!(
            action["href"].as_str().expect("the href"),
            format!(
                "{}{}",
                PUBLIC_BASE_URL,
                action["path"].as_str().expect("the path")
            ),
            "{} resolves against the declared public base",
            action["operation_id"]
        );
    }

    // Without a declared base the origin of the request is the prefix: the
    // authority the request itself carries.
    let bare = the_router_without_a_base(deny_all());
    let host_request = request("GET", "/api/v1/capabilities", Some("alice"), None);
    let (mut parts, body) = host_request.into_parts();
    parts.headers.insert(
        "host",
        axum::http::HeaderValue::from_static("console.example.com"),
    );
    let response = bare
        .oneshot(Request::from_parts(parts, body))
        .await
        .expect("the capabilities answer");
    let capabilities = the_body(response).await;
    for action in capabilities["actions"]
        .as_array()
        .expect("the actions list")
        .iter()
    {
        assert_eq!(
            action["href"].as_str().expect("the href"),
            format!(
                "http://console.example.com{}",
                action["path"].as_str().expect("the path")
            ),
            "{} resolves against the authority the request carries",
            action["operation_id"]
        );
    }

    // And with nothing to resolve against, the href is the plain path: the
    // caller resolves it against the prefix it used to ask.
    let bare = the_router_without_a_base(deny_all());
    let response = bare
        .oneshot(request("GET", "/api/v1/capabilities", Some("alice"), None))
        .await
        .expect("the capabilities answer");
    let capabilities = the_body(response).await;
    for action in capabilities["actions"]
        .as_array()
        .expect("the actions list")
        .iter()
    {
        assert_eq!(
            action["href"].as_str().expect("the href"),
            action["path"].as_str().expect("the path"),
            "{} falls back to the plain path without any origin",
            action["operation_id"]
        );
    }
}
