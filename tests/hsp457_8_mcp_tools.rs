//! The MCP tools endpoint: one JSON-RPC 2.0 operation that lists and
//! calls the read, investigation and simulation operations of the served
//! contract.
//!
//! Four lies are kept off the wire, and each has its own red:
//!
//! - a tool naming an operation the contract does not carry, or a
//!   `tools/list` answer with anything the catalog does not bind;
//! - a mutation bound into the catalog of a cut that serves none;
//! - a call that executes without the credential the whole tenant surface
//!   asks for, or a call that bypasses the Cedar gate of the handler it
//!   runs;
//! - a success fabricated over a refusal of the house.
//!
//! The oracle is the wire itself: the runs are in-process (`oneshot` over
//! the real router), with a stub authenticator, an in-memory Cedar
//! authorizer and a catalog double that counts the reads and the writes
//! it is asked for. The delegation is checked against the plain route:
//! the same query answered by `GET /api/v1/search` and by
//! `tools/call search_catalog` has to be the same page. Nothing here
//! touches Graph/JWT or a durability claim.

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use async_trait::async_trait;
use axum::body::Body;
use axum::http::{Request, StatusCode};
use cedar_policy::Entities;
use hodei_artifacts_api::app_state::AppState;
use hodei_artifacts_api::authorization::AuthorizerPort;
use hodei_artifacts_api::composition_root::CompositionRoot;
use hodei_artifacts_api::openapi::SERVED_DOCUMENT;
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
    AssetDeletion, AssetRecord, BlobReference, CatalogError, CatalogReader, CatalogSearch,
    CatalogWriter, DigestScope, MutableTag, PackageCoordinates, PackageVersion, Publication,
    PublishOutcome, RepositoryConfig, RepositoryDescriptor, RepositoryFormat, RepositoryMode,
};
use hodei_evidence::domain::content::ContentDigest;
use hodei_hub::blob::FileBlobStore;
use hodei_investigator::claim::{AIClaim, ClaimKind, InvestigationTrace};
use hodei_investigator::freshness::Freshness;
use hodei_investigator::investigator::InvestigationError;
use hodei_investigator::report::InvestigationReport;
use hodei_investigator::scope::Coverage;
use hodei_investigator::{Investigation, ReadSet};
use hodei_policies::build_schema::error::BuildSchemaError;
use hodei_policies::build_schema::ports::SchemaStoragePort;
use serde_json::{Value, json};
use tower::ServiceExt;

const ACCOUNT: &str = "acme";
const PUBLIC_BASE_URL: &str = "https://artifacts.example.com";
const THE_TOOLS_PATH: &str = "/api/v1/mcp/tools";

/// The credential verifier of the probes: the token is the name of the
/// person.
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

/// The schema storage of the probes: the tools never touch it.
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

    async fn get_schema_by_version(&self, _version: &str) -> Result<Option<String>, BuildSchemaError> {
        Ok(None)
    }

    async fn delete_schema(&self, _schema_id: &str) -> Result<bool, BuildSchemaError> {
        Ok(false)
    }

    async fn list_schema_versions(&self) -> Result<Vec<String>, BuildSchemaError> {
        Ok(vec![])
    }
}

/// The policy adapter of the probes: nothing here reads policies.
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

/// The catalog double of the probes: one repository, `releases` of the
/// account, and a pair of counters. The read counter proves that a
/// refused call never reached the handler; the write counter proves that
/// the calls of this cut write nothing.
struct OneRepositoryCatalog {
    descriptor: RepositoryDescriptor,
    reads: AtomicUsize,
    writes: AtomicUsize,
}

impl OneRepositoryCatalog {
    fn the_releases() -> Arc<Self> {
        let now = chrono::Utc::now();
        Arc::new(Self {
            descriptor: RepositoryDescriptor {
                hrn: hodei_catalog::repository_hrn("hodei", "artifacts", "eu", ACCOUNT, "releases"),
                account: ACCOUNT.to_string(),
                repo_key: "releases".to_string(),
                format: RepositoryFormat::Raw,
                mode: RepositoryMode::Hosted,
                config: RepositoryConfig::new(DigestScope::Global),
                created_at: now,
                updated_at: now,
            },
            reads: AtomicUsize::new(0),
            writes: AtomicUsize::new(0),
        })
    }

    fn the_reads(&self) -> usize {
        self.reads.load(Ordering::SeqCst)
    }

    fn the_writes(&self) -> usize {
        self.writes.load(Ordering::SeqCst)
    }
}

#[async_trait]
impl CatalogReader for OneRepositoryCatalog {
    async fn repository(
        &self,
        principal_account: &str,
        repo_key: &str,
    ) -> Result<RepositoryDescriptor, CatalogError> {
        self.reads.fetch_add(1, Ordering::SeqCst);
        if self.descriptor.account == principal_account && self.descriptor.repo_key == repo_key {
            Ok(self.descriptor.clone())
        } else {
            Err(CatalogError::missing("repository", repo_key))
        }
    }

    async fn assets_under(
        &self,
        _principal_account: &str,
        repository: &str,
        _prefix: &str,
    ) -> Result<Vec<AssetRecord>, CatalogError> {
        Err(CatalogError::missing("repository", repository))
    }

    async fn asset(
        &self,
        _principal_account: &str,
        repository: &str,
        _asset_path: &str,
    ) -> Result<AssetRecord, CatalogError> {
        Err(CatalogError::missing("repository", repository))
    }

    async fn version(
        &self,
        _principal_account: &str,
        repository: &str,
        _coordinates: &PackageCoordinates,
    ) -> Result<PackageVersion, CatalogError> {
        Err(CatalogError::missing("repository", repository))
    }

    async fn tag(
        &self,
        _principal_account: &str,
        repository: &str,
        _tag_name: &str,
    ) -> Result<MutableTag, CatalogError> {
        Err(CatalogError::missing("repository", repository))
    }

    async fn reference(
        &self,
        _principal_account: &str,
        repository: &str,
        _asset_path: &str,
    ) -> Result<BlobReference, CatalogError> {
        Err(CatalogError::missing("repository", repository))
    }

    async fn tags(
        &self,
        _principal_account: &str,
        _repository: &str,
    ) -> Result<Vec<MutableTag>, CatalogError> {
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

#[async_trait]
impl CatalogSearch for OneRepositoryCatalog {
    async fn repositories(
        &self,
        principal_account: &str,
    ) -> Result<Vec<RepositoryDescriptor>, CatalogError> {
        self.reads.fetch_add(1, Ordering::SeqCst);
        if self.descriptor.account == principal_account {
            Ok(vec![self.descriptor.clone()])
        } else {
            Ok(Vec::new())
        }
    }

    async fn search(
        &self,
        _principal_account: &str,
        repositories: &[RepositoryDescriptor],
        query: &SearchQuery,
    ) -> Result<SearchPage, CatalogError> {
        self.reads.fetch_add(1, Ordering::SeqCst);
        let included = repositories
            .iter()
            .any(|descriptor| descriptor.repo_key == "releases");
        if !included {
            return Ok(SearchPage::empty(query));
        }
        let now = chrono::Utc::now();
        Ok(SearchPage {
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
        })
    }
}

/// The writer of the probes never writes: the catalog of this cut reads,
/// and the counter is the proof a tool call never turned into one.
struct TheProbeWriter(Arc<OneRepositoryCatalog>);

#[async_trait]
impl CatalogWriter for TheProbeWriter {
    async fn create_repository(
        &self,
        _principal_account: &str,
        _descriptor: RepositoryDescriptor,
    ) -> Result<RepositoryDescriptor, CatalogError> {
        self.0.writes.fetch_add(1, Ordering::SeqCst);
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
        self.0.writes.fetch_add(1, Ordering::SeqCst);
        Err(CatalogError::missing("repository", repo_key))
    }

    async fn publish(
        &self,
        _principal_account: &str,
        _publication: Publication,
    ) -> Result<PublishOutcome, CatalogError> {
        self.0.writes.fetch_add(1, Ordering::SeqCst);
        Err(CatalogError::Unavailable {
            detail: "the probe writes no content".to_string(),
        })
    }

    async fn move_tag(
        &self,
        _principal_account: &str,
        repository: &str,
        _tag_name: &str,
        _coordinates: PackageCoordinates,
    ) -> Result<MutableTag, CatalogError> {
        self.0.writes.fetch_add(1, Ordering::SeqCst);
        Err(CatalogError::missing("repository", repository))
    }

    async fn move_asset(
        &self,
        _principal_account: &str,
        repository: &str,
        _asset_path: &str,
        _coordinates: PackageCoordinates,
    ) -> Result<AssetRecord, CatalogError> {
        self.0.writes.fetch_add(1, Ordering::SeqCst);
        Err(CatalogError::missing("repository", repository))
    }

    async fn delete_asset(
        &self,
        _principal_account: &str,
        repository: &str,
        _asset_path: &str,
        _actor: &str,
        _correlation_id: &str,
    ) -> Result<AssetDeletion, CatalogError> {
        self.0.writes.fetch_add(1, Ordering::SeqCst);
        Err(CatalogError::missing("repository", repository))
    }
}

/// The authorizer of a policy.
fn cedar_of(policy: &str) -> Arc<dyn AuthorizerPort> {
    Arc::new(hodei_artifacts_api::authorization::SharedAuthorizer::new(Arc::new(
        CedarAuthorizer::from_policies_unchecked(policy, Entities::empty(), Arc::new(HrnCedarMapper))
            .expect("the authorizer of the probes"),
    )))
}

/// An authorizer that decides nothing: every permission is refused.
fn deny_all() -> Arc<dyn AuthorizerPort> {
    cedar_of("")
}

/// The investigation port of the probes: it counts its calls and serves
/// one empty-but-complete report, so a probe can tell a delegated run
/// from a refusal that never reached the port.
struct CountingInvestigation {
    calls: Arc<AtomicUsize>,
}

#[async_trait]
impl hodei_artifacts_api::investigation::InvestigationPort for CountingInvestigation {
    async fn resolve_citation(
        &self,
        _context: &hodei_authz::VerifiedContext,
        _scope: &hodei_investigator::scope::RetrievalScope,
        _request: &hodei_artifacts_api::investigation::CitationRequest,
    ) -> Result<Option<hodei_artifacts_api::investigation::CitationView>, InvestigationError> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        Err(InvestigationError::NoAnswer(
            "the stub resolves no citation".to_string(),
        ))
    }

    async fn investigate(
        &self,
        _investigation: &str,
        _context: &hodei_authz::VerifiedContext,
        scope: &hodei_investigator::scope::RetrievalScope,
        _question: &str,
        now: chrono::DateTime<chrono::Utc>,
    ) -> Result<Investigation, InvestigationError> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        let trace = InvestigationTrace::new(
            "inv-1",
            "deterministic",
            "none",
            None,
            "none",
            Vec::new(),
            Coverage::Complete,
            ReadSet::empty(),
            Vec::new(),
            Vec::new(),
            now,
        );
        Ok(Investigation {
            claims: vec![AIClaim::new(
                "nothing was read",
                ClaimKind::Unknown,
                Vec::new(),
            )],
            trace,
            report: InvestigationReport {
                schema_version: "1".to_string(),
                subject: scope.subject.to_string(),
                findings: Vec::new(),
                coverage: Coverage::Complete,
                read_set: ReadSet::empty(),
            },
        })
    }

    async fn freshness_of(
        &self,
        _scope: &hodei_investigator::scope::RetrievalScope,
        _report: &ReadSet,
    ) -> Result<Freshness, InvestigationError> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        Ok(Freshness::Current)
    }
}

/// The router of the probes: the investigation surface mounted, one
/// repository in the catalog, and the authorizer it is told to run.
fn the_router(authorizer: Arc<dyn AuthorizerPort>) -> (axum::Router, Arc<OneRepositoryCatalog>, tempfile::TempDir) {
    the_router_with_investigation(authorizer, true, None)
}

/// The router of the probes with the mount flag and the investigation
/// port it is told to run: the gate probes mount the surface closed
/// with the port wired, which is the deployment that used to leak.
fn the_router_with_investigation(
    authorizer: Arc<dyn AuthorizerPort>,
    investigation_enabled: bool,
    investigation: Option<Arc<dyn hodei_artifacts_api::investigation::InvestigationPort>>,
) -> (axum::Router, Arc<OneRepositoryCatalog>, tempfile::TempDir) {
    let dir = tempfile::tempdir().expect("the directory of the probes");
    let store =
        Arc::new(FileBlobStore::new(dir.path().join("cas")).expect("the store of the probes"));
    let catalog = OneRepositoryCatalog::the_releases();
    let root = CompositionRoot::production(Arc::new(StubSchemaStorage), Arc::new(StubPolicyAdapter));
    let state = AppState::from_composition_root("test".to_string(), root)
        .with_authorization(authorizer)
        .with_authenticator(Arc::new(TestAuthenticator))
        .with_catalog(catalog.clone(), Arc::new(TheProbeWriter(catalog.clone())))
        .with_catalog_search(catalog.clone())
        .with_content_store(store)
        .with_public_url(
            PublicUrl::of(Some(PUBLIC_BASE_URL), &[]).expect("the public address of the probes"),
        );
    let state = match investigation {
        Some(investigation) => state.with_investigation(investigation),
        None => state,
    };
    let mut config = AppConfig::default();
    config.security.admin_api_enabled = true;
    config.security.investigation_api_enabled = investigation_enabled;
    (build_router(state, &config), catalog, dir)
}

fn request(method: &str, path: &str, token: Option<&str>, body: Option<Value>) -> Request<Body> {
    let mut builder = Request::builder().method(method).uri(path);
    if let Some(token) = token {
        builder = builder.header("authorization", format!("Bearer {token}"));
    }
    match body {
        Some(body) => builder
            .header("content-type", "application/json")
            .body(Body::from(body.to_string()))
            .expect("a request"),
        None => builder.body(Body::empty()).expect("a request"),
    }
}

/// A JSON-RPC request over the tools endpoint, with the content type the
/// endpoint speaks.
fn the_rpc(id: Value, method: &str, params: Value) -> Value {
    serde_json::json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params })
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

/// The `(method, path)` of one operation of the served contract.
fn the_contract_operation(operation_id: &str) -> (String, String) {
    let document = the_contract();
    for (path, item) in document["paths"].as_object().expect("the paths") {
        for (method, operation) in item.as_object().expect("the methods") {
            if operation.get("operationId").and_then(Value::as_str) == Some(operation_id) {
                return (method.to_ascii_uppercase(), path.clone());
            }
        }
    }
    panic!("the operation {operation_id} is not in the served contract")
}

/// The JSON-RPC result of an answer, when the answer is a result.
fn the_result(answer: &Value) -> Value {
    answer
        .get("result")
        .unwrap_or_else(|| panic!("the answer carries no result: {answer}"))
        .clone()
}

/// The JSON-RPC error of an answer, when the answer is an error.
fn the_error(answer: &Value) -> (i64, String) {
    let error = answer
        .get("error")
        .unwrap_or_else(|| panic!("the answer carries no error: {answer}"));
    (
        error["code"].as_i64().expect("the code of the error"),
        error["message"]
            .as_str()
            .expect("the message of the error")
            .to_string(),
    )
}

/// A search page without the timestamp of its hits: the moment of the
/// read is the read's, and the equivalence of two runs is about the page.
fn the_page_without_its_timestamp(page: &Value) -> Value {
    let mut page = page.clone();
    if let Some(results) = page["results"].as_array_mut() {
        for hit in results {
            if let Some(hit) = hit.as_object_mut() {
                hit.remove("updated_at");
            }
        }
    }
    page
}

/// The catalog the tools bind, as the code declares it. The list is the
/// first cut: reading, investigation and simulation, and nothing else.
fn the_bound_catalog() -> Vec<(&'static str, &'static str)> {
    vec![
        ("get_capabilities", "read"),
        ("list_repositories", "read"),
        ("get_repository", "read"),
        ("get_capsule", "read"),
        ("search_catalog", "read"),
        ("evidence_detail", "investigation"),
        ("investigate", "investigation"),
        ("resolve_citation", "investigation"),
        ("freshness", "investigation"),
        ("knowledge_query", "investigation"),
        ("create_simulation", "simulation"),
        ("create_counterfactual", "simulation"),
    ]
}

// ---------------------------------------------------------------------------
// The contract of the catalog
// ---------------------------------------------------------------------------

/// The tools answer derives from the served contract, in both directions:
/// every tool names an operation the contract carries (with the method
/// and the path the document announces, and the input schema the contract
/// declares), and the answer carries exactly the catalog the endpoint
/// binds -- no invented tool, no hidden one.
#[tokio::test]
async fn tools_list_derives_from_the_served_contract_in_both_directions() {
    let (app, _catalog, _dir) = the_router(cedar_of(
        r#"permit(principal, action, resource);"#,
    ));
    let response = app
        .clone()
        .oneshot(request(
            "POST",
            THE_TOOLS_PATH,
            Some("alice"),
            Some(the_rpc(json!(1), "tools/list", json!({}))),
        ))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(response.headers()["content-type"], "application/json");
    let answer = the_body(response).await;
    assert_eq!(answer["jsonrpc"], "2.0");
    assert_eq!(answer["id"], 1);
    let tools = the_result(&answer)["tools"]
        .as_array()
        .expect("the tools of the list")
        .clone();

    let bound = the_bound_catalog();
    assert_eq!(
        tools.len(),
        bound.len(),
        "the list serves exactly the catalog the endpoint binds"
    );

    let document = the_contract();
    for (descriptor, (operation_id, kind)) in tools.iter().zip(&bound) {
        assert_eq!(
            descriptor["name"].as_str().expect("the tool name"),
            *operation_id,
            "a tool is named exactly by the operationId it runs"
        );
        let meta = &descriptor["_meta"];
        assert_eq!(meta["hodei/operationId"], *operation_id);
        let (method, path) = the_contract_operation(operation_id);
        assert_eq!(meta["hodei/method"], method);
        assert_eq!(meta["hodei/path"], path);
        assert_eq!(meta["hodei/kind"], *kind);
        assert_eq!(descriptor["annotations"]["readOnlyHint"], true);

        // The descriptor says what the contract says: the summary is the
        // contract's own, the schema is the one the contract declares.
        let operation = &document["paths"][path.as_str()][method.to_lowercase()];
        if operation.get("summary").is_some() {
            assert_eq!(descriptor["description"], operation["summary"]);
        }

        // The input schema of a read with parameters is the object of the
        // parameters the contract declares, admitting nothing else.
        if operation.get("requestBody").is_none() {
            let schema = &descriptor["inputSchema"];
            assert_eq!(schema["type"], "object");
            assert_eq!(schema["additionalProperties"], false);
            let declared: Vec<&str> = operation["parameters"]
                .as_array()
                .map(|parameters| {
                    parameters
                        .iter()
                        .map(|parameter| parameter["name"].as_str().expect("the parameter name"))
                        .collect()
                })
                .unwrap_or_default();
            let properties = schema["properties"]
                .as_object()
                .expect("the properties of the schema");
            let mut named: Vec<&str> = properties.keys().map(String::as_str).collect();
            named.sort();
            let mut sorted = declared.clone();
            sorted.sort();
            assert_eq!(named, sorted, "the schema names exactly the parameters of {operation_id}");
            let required: Vec<&str> = operation["parameters"]
                .as_array()
                .map(|parameters| {
                    parameters
                        .iter()
                        .filter(|parameter| parameter["required"] == true)
                        .map(|parameter| parameter["name"].as_str().expect("the parameter name"))
                        .collect()
                })
                .unwrap_or_default();
            let schema_required: Vec<&str> = schema["required"]
                .as_array()
                .map(|values| {
                    values
                        .iter()
                        .map(|value| value.as_str().expect("a required name"))
                        .collect()
                })
                .unwrap_or_default();
            assert_eq!(
                schema_required, required,
                "the schema requires exactly what the contract requires for {operation_id}"
            );
        }
    }

    // The names of the list are exactly the names of the catalog: a
    // descriptor the binding does not carry is an invention, whatever its
    // name.
    let listed: Vec<&str> = tools
        .iter()
        .map(|descriptor| descriptor["name"].as_str().expect("the tool name"))
        .collect();
    let expected: Vec<&str> = bound.iter().map(|(name, _)| *name).collect();
    assert_eq!(listed, expected);
}

/// Every tool of the contract's discovery: the tools the endpoint binds
/// appear in the actions[] the capabilities answer carries, with the
/// credential the tenant surface asks and a Cedar action of the read
/// family. A mutation bound into this cut is red: the actions of the
/// mutations (create, manage, place, promote, revoke, ingest, upload,
/// delete, verify) are not among the reads the catalog serves.
#[tokio::test]
async fn the_catalog_serves_no_mutation_and_names_its_gate() {
    let (app, _catalog, _dir) = the_router(permit_reads_only());
    let response = app
        .clone()
        .oneshot(request(
            "POST",
            THE_TOOLS_PATH,
            Some("alice"),
            Some(the_rpc(json!(1), "tools/list", json!({}))),
        ))
        .await
        .unwrap();
    let tools = the_result(&the_body(response).await)["tools"]
        .as_array()
        .expect("the tools of the list")
        .clone();

    let actions = the_actions_of_the_capabilities(&app).await;
    let allowed_actions = [
        "ReadRepository",
        "ReadCapsule",
        "DownloadAsset",
        "Investigate",
    ];
    for descriptor in &tools {
        let name = descriptor["name"].as_str().expect("the tool name");
        let meta = &descriptor["_meta"];
        let operation_id = meta["hodei/operationId"].as_str().expect("the operationId");
        let action = actions
            .get(operation_id)
            .unwrap_or_else(|| panic!("the capabilities answer carries no action for {operation_id}"));
        // The catalog runs behind the credential of the tenant surface,
        // never anonymous.
        assert_eq!(
            action["conditions"]["credential"], "bearer",
            "the tool {name} runs behind the bearer credential"
        );
        // The Cedar action, when the operation asks one, is one of the
        // reads: a mutation action here would bind a mutation into a
        // catalog that serves none. The wire carries the action in the
        // exact form the authorizer evaluates, so the name is the quoted
        // last piece of it.
        if let Some(cedar_action) = action["conditions"]["cedar_action"].as_str() {
            let asked = cedar_action
                .rsplit('"')
                .nth(1)
                .unwrap_or(cedar_action);
            assert!(
                allowed_actions.contains(&asked),
                "the tool {name} asks the action {cedar_action}, which is not a read of the first catalog"
            );
        }
        // A mutating HTTP verb has no place in this catalog: the reads of
        // the plane travel by GET, and the POSTs of the catalog are the
        // question-in-a-body operations the contract itself describes as
        // reads (the investigations and the simulation fork).
        let method = meta["hodei/method"].as_str().expect("the method");
        assert!(
            method == "GET" || method == "POST",
            "the tool {name} binds the verb {method}, which the first catalog does not serve"
        );
    }
}

/// The actions[] of the real capabilities answer, indexed by operationId.
async fn the_actions_of_the_capabilities(app: &axum::Router) -> Value {
    let response = app
        .clone()
        .oneshot(request("GET", "/api/v1/capabilities", Some("alice"), None))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let capabilities = the_body(response).await;
    let mut actions = serde_json::Map::new();
    for action in capabilities["actions"].as_array().expect("the actions") {
        actions.insert(
            action["operation_id"].as_str().expect("the operationId").to_string(),
            action.clone(),
        );
    }
    Value::Object(actions)
}

/// An authorizer that permits exactly the reads the first catalog asks
/// for, and nothing else: no create, no manage, no place, no promote.
fn permit_reads_only() -> Arc<dyn AuthorizerPort> {
    cedar_of(
        r#"permit(
            principal == Iam::User::"hrn:hodei:iam::acme:User/alice",
            action in [
                Artifacts::Action::"ReadRepository",
                Artifacts::Action::"ReadCapsule",
                Artifacts::Action::"DownloadAsset",
                Artifacts::Action::"Investigate",
            ],
            resource
        );"#,
    )
}

// ---------------------------------------------------------------------------
// The call behind the credential and the gate
// ---------------------------------------------------------------------------

/// A call with a valid credential and a permit runs the very handler the
/// plain route runs: the page the tools return is the page the route
/// returns, byte for byte, and the reads went through the same catalog.
#[tokio::test]
async fn tools_call_runs_the_plain_route_with_the_callers_credential() {
    let (app, catalog, _dir) = the_router(permit_reads_only());
    let arguments = json!({ "text": "probe", "limit": 10 });
    let response = app
        .clone()
        .oneshot(request(
            "POST",
            THE_TOOLS_PATH,
            Some("alice"),
            Some(the_rpc(json!("call-1"), "tools/call", json!({
                "name": "search_catalog",
                "arguments": arguments,
            }))),
        ))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(response.headers()["content-type"], "application/json");
    let answer = the_body(response).await;
    assert_eq!(answer["id"], "call-1");
    let result = the_result(&answer);
    assert!(
        result.get("isError").is_none(),
        "a search with a permit is not an error: {result}"
    );
    let structured = &result["structuredContent"];
    assert_eq!(structured["results"][0]["repository"], "releases");
    assert_eq!(structured["results"][0]["package_name"], "probe");
    // The text block carries the same page as JSON.
    let text = result["content"][0]["text"].as_str().expect("the text block");
    let parsed: Value = serde_json::from_str(text).expect("the text block is the page as JSON");
    assert_eq!(parsed, *structured);

    // The same query over the plain route answers the same page: the
    // tools are a door into the same handler, not a second engine. The
    // timestamp of the read is the read's, so it is compared without it:
    // every other field of the page has to be the same field.
    let response = app
        .clone()
        .oneshot(request(
            "GET",
            "/api/v1/search?text=probe&limit=10",
            Some("alice"),
            None,
        ))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let plain = the_body(response).await;
    assert_eq!(
        the_page_without_its_timestamp(&plain),
        the_page_without_its_timestamp(structured),
    );
    assert!(catalog.the_reads() > 0);
    assert_eq!(catalog.the_writes(), 0, "a search writes nothing");
}

/// A call without a credential, or with one the verifier refuses, never
/// reaches the handler: the refusal is the house's own, with its
/// challenge header, and the read counter stays where it was. A call
/// that executed anonymously would move the counter, and that is red.
#[tokio::test]
async fn tools_call_without_a_credential_executes_nothing() {
    let (app, catalog, _dir) = the_router(permit_reads_only());
    let before = catalog.the_reads();
    for token in [None, Some("invalid")] {
        let response = app
            .clone()
            .oneshot(request(
                "POST",
                THE_TOOLS_PATH,
                token,
                Some(the_rpc(json!(1), "tools/call", json!({
                    "name": "search_catalog",
                    "arguments": { "text": "probe" },
                }))),
            ))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
        assert_eq!(response.headers()["www-authenticate"], "Bearer");
        assert_eq!(
            response.headers()["content-type"],
            "text/plain; charset=utf-8"
        );
        let body: Value = serde_json::from_str(&the_text(response).await).expect("the house body");
        assert_eq!(body["error"], "unauthenticated");
        assert!(!body["message"].as_str().unwrap_or_default().is_empty());
    }
    assert_eq!(
        catalog.the_reads(),
        before,
        "a refused call read nothing: the envelope of an anonymous caller is never acted on"
    );
}

/// A call whose credential the verifier cannot check is a `503` of the
/// house, not a `401`: the credential was not refused, the verifier did
/// not answer.
#[tokio::test]
async fn tools_call_with_an_unavailable_verifier_is_the_house_503() {
    let (app_with, catalog, _dir) = the_router(permit_reads_only());
    let before = catalog.the_reads();
    drop(app_with);

    // The same router, with a verifier that cannot answer.
    let dir = tempfile::tempdir().expect("the directory of the probes");
    let store =
        Arc::new(FileBlobStore::new(dir.path().join("cas")).expect("the store of the probes"));
    let catalog = OneRepositoryCatalog::the_releases();
    let root = CompositionRoot::production(Arc::new(StubSchemaStorage), Arc::new(StubPolicyAdapter));
    struct UnavailableAuthenticator;
    #[async_trait]
    impl PrincipalAuthenticator for UnavailableAuthenticator {
        async fn authenticate(
            &self,
            _credentials: &Credentials,
        ) -> Result<PrincipalClaims, AuthenticationError> {
            Err(AuthenticationError::ProviderUnavailable("down".into()))
        }
    }
    let state = AppState::from_composition_root("test".to_string(), root)
        .with_authorization(permit_reads_only())
        .with_authenticator(Arc::new(UnavailableAuthenticator))
        .with_catalog(catalog.clone(), Arc::new(TheProbeWriter(catalog.clone())))
        .with_catalog_search(catalog.clone())
        .with_content_store(store)
        .with_public_url(
            PublicUrl::of(Some(PUBLIC_BASE_URL), &[]).expect("the public address of the probes"),
        );
    let mut config = AppConfig::default();
    config.security.investigation_api_enabled = true;
    let app = build_router(state, &config);

    let response = app
        .oneshot(request(
            "POST",
            THE_TOOLS_PATH,
            Some("alice"),
            Some(the_rpc(json!(1), "tools/list", json!({}))),
        ))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(
        response.headers()["content-type"],
        "text/plain; charset=utf-8"
    );
    assert!(!the_text(response).await.is_empty());
    assert_eq!(catalog.the_reads(), before);
}

/// The permission is decided where it always was: a tool whose operation
/// asks Cedar on the resource gets the handler's own refusal, carried as
/// an error result with the real status, the real body and the
/// correlation the handler used. No annotation of the catalog substitutes
/// the decision.
#[tokio::test]
async fn tools_call_hands_the_decision_to_the_gate_of_the_handler() {
    let (app, catalog, _dir) = the_router(deny_all());
    let response = app
        .clone()
        .oneshot(request(
            "POST",
            THE_TOOLS_PATH,
            Some("alice"),
            Some(the_rpc(json!(7), "tools/call", json!({
                "name": "get_capsule",
                "arguments": { "hrn": "hrn:hodei:artifacts:eu:acme:artifact/probe-1.0.0" },
            }))),
        ))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let answer = the_body(response).await;
    let result = the_result(&answer);
    assert_eq!(result["isError"], true, "a Cedar denial is an error result");
    let status = result["_meta"]["hodei/status"].as_u64().expect("the status");
    assert_eq!(status, 403, "the gate of the handler refused, and the tools say so");
    let text = result["content"][0]["text"].as_str().expect("the body of the house");
    assert!(!text.is_empty(), "the refusal carries the body of the house: {text}");
    assert!(
        result["_meta"]["hodei/correlationId"].as_str().expect("the correlation").len() > 0,
        "the error result carries the correlation of the delegated run"
    );
    assert_eq!(catalog.the_writes(), 0);
}

/// A tool whose surface is not wired in the deployment carries the
/// refusal of the handler itself: the delegated operation answered what
/// it answers on the plain route, and nothing is fabricated around it.
/// The status is one the contract declares for the operation.
#[tokio::test]
async fn tools_call_carries_the_refusal_of_an_unwired_surface() {
    let (app, _catalog, _dir) = the_router(permit_reads_only());
    let response = app
        .clone()
        .oneshot(request(
            "POST",
            THE_TOOLS_PATH,
            Some("alice"),
            Some(the_rpc(json!(9), "tools/call", json!({
                "name": "investigate",
                "arguments": { "subject": "hrn:hodei:artifacts:eu:acme:artifact/probe-1.0.0" },
            }))),
        ))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let result = the_result(&the_body(response).await);
    assert_eq!(result["isError"], true);
    let status = result["_meta"]["hodei/status"].as_u64().expect("the status");
    // The statuses the contract declares for the operation, minus the
    // success: a refusal of this surface is one of them.
    let document = the_contract();
    let declared: Vec<u64> = document["paths"]["/api/v1/investigations"]["post"]["responses"]
        .as_object()
        .expect("the declared responses")
        .keys()
        .filter_map(|key| key.parse::<u64>().ok())
        .filter(|code| *code >= 400)
        .collect();
    assert!(
        declared.contains(&status),
        "the status {status} the handler answered is one the contract declares: {declared:?}"
    );
}

/// A simulation call never mutates the world: the answer carries
/// `applied` false when the fork is served, and the write counter of the
/// catalog stays at zero either way. The refusal of an unwired fork is
/// the house's own, still with nothing written.
#[tokio::test]
async fn a_simulation_call_writes_nothing() {
    let (app, catalog, _dir) = the_router(permit_reads_only());
    let response = app
        .clone()
        .oneshot(request(
            "POST",
            THE_TOOLS_PATH,
            Some("alice"),
            Some(the_rpc(json!(11), "tools/call", json!({
                "name": "create_simulation",
                "arguments": {
                    "subject": "hrn:hodei:artifacts:eu:acme:artifact/probe-1.0.0",
                },
            }))),
        ))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let result = the_result(&the_body(response).await);
    if result.get("isError") == Some(&Value::Bool(true)) {
        // The fork is not wired in this deployment: the refusal is the
        // handler's own, and the world is untouched.
        assert_ne!(result["_meta"]["hodei/status"], 200);
    } else {
        assert_eq!(result["structuredContent"]["applied"], false);
    }
    assert_eq!(catalog.the_writes(), 0, "the simulation wrote nothing");
}

/// The listing itself is read-only on the deployment: it answers from the
/// contract it embeds, and it never reaches the catalog.
#[tokio::test]
async fn tools_list_reads_the_contract_and_not_the_catalog() {
    let (app, catalog, _dir) = the_router(permit_reads_only());
    let before = catalog.the_reads();
    let response = app
        .clone()
        .oneshot(request(
            "POST",
            THE_TOOLS_PATH,
            Some("alice"),
            Some(the_rpc(json!(2), "tools/list", json!({}))),
        ))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert!(!the_result(&the_body(response).await)["tools"]
        .as_array()
        .expect("the tools")
        .is_empty());
    assert_eq!(catalog.the_reads(), before, "the listing read no catalog");
}

// ---------------------------------------------------------------------------
// The protocol
// ---------------------------------------------------------------------------

/// The protocol answers by its own codes: an unreadable body, a request
/// that is not of this protocol, an unknown method, an unknown tool, and
/// arguments that do not say what the contract declares.
#[tokio::test]
async fn the_protocol_refuses_what_it_cannot_read() {
    let (app, _catalog, _dir) = the_router(permit_reads_only());

    // An empty body announced as JSON cannot be parsed: a parse error,
    // with the null identifier of an envelope that never said who asked.
    // (A body without the JSON media type is refused earlier, by the
    // 415 the transport test below pins.)
    let raw = Request::builder()
        .method("POST")
        .uri(THE_TOOLS_PATH)
        .header("authorization", "Bearer alice")
        .header("content-type", "application/json")
        .body(Body::empty())
        .unwrap();
    let response = app.clone().oneshot(raw).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let (code, _message) = the_error(&the_body(response).await);
    assert_eq!(code, -32700);

    // A body that is not JSON: the same parse error.
    let raw = Request::builder()
        .method("POST")
        .uri(THE_TOOLS_PATH)
        .header("authorization", "Bearer alice")
        .header("content-type", "application/json")
        .body(Body::from("{not json"))
        .unwrap();
    let response = app.clone().oneshot(raw).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let (code, _message) = the_error(&the_body(response).await);
    assert_eq!(code, -32700);

    // A batch is a dialect this surface does not speak.
    let response = app
        .clone()
        .oneshot(request(
            "POST",
            THE_TOOLS_PATH,
            Some("alice"),
            Some(json!([{ "jsonrpc": "2.0", "id": 1, "method": "tools/list" }])),
        ))
        .await
        .unwrap();
    let (code, message) = the_error(&the_body(response).await);
    assert_eq!(code, -32600);
    assert!(message.contains("batch"));

    // A request that does not declare the protocol.
    let response = app
        .clone()
        .oneshot(request(
            "POST",
            THE_TOOLS_PATH,
            Some("alice"),
            Some(json!({ "jsonrpc": "1.0", "id": 1, "method": "tools/list" })),
        ))
        .await
        .unwrap();
    let (code, _message) = the_error(&the_body(response).await);
    assert_eq!(code, -32600);

    // An unknown method is a method not found, not a success.
    let response = app
        .clone()
        .oneshot(request(
            "POST",
            THE_TOOLS_PATH,
            Some("alice"),
            Some(the_rpc(json!(3), "resources/list", json!({}))),
        ))
        .await
        .unwrap();
    let (code, message) = the_error(&the_body(response).await);
    assert_eq!(code, -32601);
    assert!(message.contains("resources/list"));

    // A tool the catalog does not bind is an invalid request, not a
    // fabricated execution.
    let response = app
        .clone()
        .oneshot(request(
            "POST",
            THE_TOOLS_PATH,
            Some("alice"),
            Some(the_rpc(json!(4), "tools/call", json!({ "name": "no_such_tool" }))),
        ))
        .await
        .unwrap();
    let (code, message) = the_error(&the_body(response).await);
    assert_eq!(code, -32602);
    assert!(message.contains("no_such_tool"));

    // A call without a name.
    let response = app
        .clone()
        .oneshot(request(
            "POST",
            THE_TOOLS_PATH,
            Some("alice"),
            Some(the_rpc(json!(5), "tools/call", json!({}))),
        ))
        .await
        .unwrap();
    let (code, _message) = the_error(&the_body(response).await);
    assert_eq!(code, -32602);
}

/// The arguments of a call say what the contract declares, or the call
/// does not happen: a parameter the operation does not declare, a
/// required one that is missing, and a value of a type the contract does
/// not announce are refused before the handler runs.
#[tokio::test]
async fn the_arguments_say_what_the_contract_declares() {
    let (app, catalog, _dir) = the_router(permit_reads_only());
    let before = catalog.the_reads();

    // A filter the search does not declare.
    let response = app
        .clone()
        .oneshot(request(
            "POST",
            THE_TOOLS_PATH,
            Some("alice"),
            Some(the_rpc(json!(1), "tools/call", json!({
                "name": "search_catalog",
                "arguments": { "filter": "nope" },
            }))),
        ))
        .await
        .unwrap();
    let (code, message) = the_error(&the_body(response).await);
    assert_eq!(code, -32602);
    assert!(message.contains("filter"));

    // A required parameter that is missing.
    let response = app
        .clone()
        .oneshot(request(
            "POST",
            THE_TOOLS_PATH,
            Some("alice"),
            Some(the_rpc(json!(2), "tools/call", json!({
                "name": "investigate",
                "arguments": { "question": "why" },
            }))),
        ))
        .await
        .unwrap();
    let (code, message) = the_error(&the_body(response).await);
    assert_eq!(code, -32602);
    assert!(message.contains("subject"));

    // A value that is not of the type the contract announces.
    let response = app
        .clone()
        .oneshot(request(
            "POST",
            THE_TOOLS_PATH,
            Some("alice"),
            Some(the_rpc(json!(3), "tools/call", json!({
                "name": "search_catalog",
                "arguments": { "limit": "ten" },
            }))),
        ))
        .await
        .unwrap();
    let (code, message) = the_error(&the_body(response).await);
    assert_eq!(code, -32602);
    assert!(message.contains("limit"));

    // Arguments that are not an object.
    let response = app
        .clone()
        .oneshot(request(
            "POST",
            THE_TOOLS_PATH,
            Some("alice"),
            Some(the_rpc(json!(4), "tools/call", json!({
                "name": "search_catalog",
                "arguments": "probe",
            }))),
        ))
        .await
        .unwrap();
    let (code, _message) = the_error(&the_body(response).await);
    assert_eq!(code, -32602);

    // Arguments that do not deserialize as the request the contract
    // declares: the read_set of the freshness is a typed thing.
    let response = app
        .clone()
        .oneshot(request(
            "POST",
            THE_TOOLS_PATH,
            Some("alice"),
            Some(the_rpc(json!(5), "tools/call", json!({
                "name": "freshness",
                "arguments": { "subject": "hrn:hodei:artifacts:eu:acme:artifact/probe-1.0.0" },
            }))),
        ))
        .await
        .unwrap();
    let (code, message) = the_error(&the_body(response).await);
    assert_eq!(code, -32602);
    assert!(message.contains("read_set") || message.contains("missing field"));

    assert_eq!(
        catalog.the_reads(),
        before,
        "a call refused by its arguments never reached the handler"
    );
}

/// The transport details of the JSON-RPC surface: the media type is the
/// JSON one, a notification expects no answer, the identifier is echoed
/// as it came, and a `tools/list` with parameters still lists.
#[tokio::test]
async fn the_transport_keeps_the_json_rpc_manners() {
    let (app, _catalog, _dir) = the_router(permit_reads_only());

    // A body that is not announced as JSON: the refusal of the JSON plane.
    let raw = Request::builder()
        .method("POST")
        .uri(THE_TOOLS_PATH)
        .header("authorization", "Bearer alice")
        .header("content-type", "text/plain")
        .body(Body::from("{}"))
        .unwrap();
    let response = app.clone().oneshot(raw).await.unwrap();
    assert_eq!(response.status(), StatusCode::UNSUPPORTED_MEDIA_TYPE);

    // A notification expects no answer: acknowledged, empty.
    let response = app
        .clone()
        .oneshot(request(
            "POST",
            THE_TOOLS_PATH,
            Some("alice"),
            Some(json!({ "jsonrpc": "2.0", "method": "tools/list" })),
        ))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::ACCEPTED);

    // The identifier is echoed as it came.
    for id in [json!("abc"), json!(42), json!(null)] {
        let response = app
            .clone()
            .oneshot(request(
                "POST",
                THE_TOOLS_PATH,
                Some("alice"),
                Some(the_rpc(id.clone(), "tools/list", json!({}))),
            ))
            .await
            .unwrap();
        assert_eq!(the_body(response).await["id"], id);
    }

    // A method with no params at all still lists: params are not required.
    let response = app
        .clone()
        .oneshot(request(
            "POST",
            THE_TOOLS_PATH,
            Some("alice"),
            Some(json!({ "jsonrpc": "2.0", "id": 6, "method": "tools/list" })),
        ))
        .await
        .unwrap();
    assert!(!the_result(&the_body(response).await)["tools"]
        .as_array()
        .expect("the tools")
        .is_empty());
}

/// The endpoint is the operation the contract declares: the served
/// document announces `POST /api/v1/mcp/tools` with its operationId, the
/// bearer security and the media types the handler speaks, and the
/// declarable surface stays at the pin this cut grew it to.
#[test]
fn the_contract_declares_the_tools_operation() {
    let document = the_contract();
    let operation = &document["paths"]["/api/v1/mcp/tools"]["post"];
    assert_eq!(operation["operationId"], "mcp_tools");
    assert_eq!(
        operation["summary"],
        "Las herramientas MCP del contrato servido: tools/list y tools/call por JSON-RPC 2.0"
    );
    assert_eq!(operation["security"], json!([{ "bearer_auth": [] }]));
    let request = &operation["requestBody"]["content"];
    assert!(request.get("application/json").is_some());
    let answer = &operation["responses"]["200"]["content"];
    assert!(answer.get("application/json").is_some());
    for status in ["401", "413", "415", "503"] {
        assert!(
            operation["responses"].get(status).is_some(),
            "the contract declares the {status} of the tools endpoint"
        );
    }

    // The pin arithmetic: the served surface grew by exactly this one
    // operation, and the document says its own count out loud.
    let methods = ["get", "post", "put", "delete", "patch"];
    let count = document["paths"]
        .as_object()
        .unwrap()
        .values()
        .map(|path| {
            path.as_object()
                .unwrap()
                .keys()
                .filter(|method| methods.contains(&method.as_str()))
                .count()
        })
        .sum::<usize>();
    assert_eq!(count, 82, "the served surface is at the pin this cut set");
    let description = document["info"]["description"].as_str().unwrap();
    assert!(description.contains("the 82 operations"));
}

// ---------------------------------------------------------------------------
// The mount gate of the investigation surface
// ---------------------------------------------------------------------------

/// The subject the gate probes investigate.
const THE_ARTIFACT: &str = "hrn:hodei:artifacts:eu:acme:artifact/probe-1.0.0";

/// The gated tools, one valid argument set each: with the surface
/// mounted every one reaches its handler, so a refusal of any of them
/// under a closed flag can only be the gate.
fn the_gated_calls() -> Vec<(&'static str, Value)> {
    vec![
        ("evidence_detail", json!({ "id": "probe-evidence" })),
        ("investigate", json!({ "subject": THE_ARTIFACT })),
        (
            "resolve_citation",
            json!({ "subject": THE_ARTIFACT, "evidence_id": "probe-evidence" }),
        ),
        (
            "freshness",
            json!({ "subject": THE_ARTIFACT, "read_set": { "generations": [], "stamps": [] } }),
        ),
        ("knowledge_query", json!({ "subject": THE_ARTIFACT })),
        ("create_simulation", json!({ "subject": THE_ARTIFACT })),
        (
            "create_counterfactual",
            json!({ "subject": THE_ARTIFACT, "question": "why is this blocked?" }),
        ),
    ]
}

/// A request with the caller's credential and one correlation both runs
/// of an oracle share: the answers are compared, and the correlation a
/// handler stamps into its answer must not be the difference.
fn the_correlated_request(method: &str, path: &str, body: Option<Value>) -> Request<Body> {
    let builder = Request::builder()
        .method(method)
        .uri(path)
        .header("authorization", "Bearer alice")
        .header("x-request-id", "oracle-correlation");
    match body {
        Some(body) => builder
            .header("content-type", "application/json")
            .body(Body::from(body.to_string()))
            .expect("a request"),
        None => builder.body(Body::empty()).expect("a request"),
    }
}

/// With the flag off and the port wired, the deployment that used to
/// leak: the flat route is a 404, the list announces only the reads,
/// every gated call is refused before its handler with the 404 of its
/// flat route, and the wired port is never consulted. A read still
/// runs: the gate closes the investigation surface, not the endpoint.
#[tokio::test]
async fn the_mount_gate_closes_the_investigation_tools_when_the_surface_is_not_mounted() {
    let calls = Arc::new(AtomicUsize::new(0));
    let investigation: Arc<dyn hodei_artifacts_api::investigation::InvestigationPort> =
        Arc::new(CountingInvestigation {
            calls: calls.clone(),
        });
    let (app, _catalog, _dir) =
        the_router_with_investigation(permit_reads_only(), false, Some(investigation));

    let response = app
        .clone()
        .oneshot(request(
            "POST",
            "/api/v1/investigations",
            Some("alice"),
            Some(json!({ "subject": THE_ARTIFACT })),
        ))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::NOT_FOUND);

    let response = app
        .clone()
        .oneshot(request(
            "POST",
            THE_TOOLS_PATH,
            Some("alice"),
            Some(the_rpc(json!(1), "tools/list", json!({}))),
        ))
        .await
        .unwrap();
    let listed: Vec<String> = the_result(&the_body(response).await)["tools"]
        .as_array()
        .expect("the tools")
        .iter()
        .map(|tool| tool["name"].as_str().expect("the tool name").to_string())
        .collect();
    assert_eq!(
        listed,
        vec![
            "get_capabilities",
            "list_repositories",
            "get_repository",
            "get_capsule",
            "search_catalog",
        ],
        "with the surface closed the list announces only the reads it serves"
    );

    for (name, arguments) in the_gated_calls() {
        let response = app
            .clone()
            .oneshot(request(
                "POST",
                THE_TOOLS_PATH,
                Some("alice"),
                Some(the_rpc(
                    json!(2),
                    "tools/call",
                    json!({ "name": name, "arguments": arguments }),
                )),
            ))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK, "{name}");
        let result = the_result(&the_body(response).await);
        assert_eq!(result["isError"], true, "the gated tool {name} is refused: {result}");
        assert_eq!(
            result["_meta"]["hodei/status"].as_u64(),
            Some(404),
            "the gated tool {name} answers the absence of its flat route"
        );
        let text = result["content"][0]["text"].as_str().expect("the refusal body");
        assert!(
            text.contains("investigation_api_enabled"),
            "the refusal of {name} names the gate: {text}"
        );
        assert!(
            !result["_meta"]["hodei/correlationId"]
                .as_str()
                .unwrap_or_default()
                .is_empty(),
            "the refusal of {name} carries its correlation"
        );
    }
    assert_eq!(
        calls.load(Ordering::SeqCst),
        0,
        "no gated call reached the wired investigation port"
    );

    let response = app
        .clone()
        .oneshot(request(
            "POST",
            THE_TOOLS_PATH,
            Some("alice"),
            Some(the_rpc(
                json!(3),
                "tools/call",
                json!({ "name": "search_catalog", "arguments": { "text": "probe", "limit": 10 } }),
            )),
        ))
        .await
        .unwrap();
    let result = the_result(&the_body(response).await);
    assert!(
        result.get("isError").is_none(),
        "a read still runs with the surface closed: {result}"
    );
    assert_eq!(result["structuredContent"]["results"][0]["repository"], "releases");
}

/// The control: with the flag on, the same wired port runs the call --
/// flat route and tool answer the same report, and the counter moved.
/// A gate that refused everything would pass the closed probe and fail
/// this one.
#[tokio::test]
async fn the_mount_gate_open_lets_the_investigation_tools_run() {
    let calls = Arc::new(AtomicUsize::new(0));
    let investigation: Arc<dyn hodei_artifacts_api::investigation::InvestigationPort> =
        Arc::new(CountingInvestigation {
            calls: calls.clone(),
        });
    let (app, _catalog, _dir) =
        the_router_with_investigation(permit_reads_only(), true, Some(investigation));

    let response = app
        .clone()
        .oneshot(request(
            "POST",
            THE_TOOLS_PATH,
            Some("alice"),
            Some(the_rpc(
                json!(1),
                "tools/call",
                json!({ "name": "investigate", "arguments": { "subject": THE_ARTIFACT } }),
            )),
        ))
        .await
        .unwrap();
    let result = the_result(&the_body(response).await);
    assert!(
        result.get("isError").is_none(),
        "with the surface mounted the call runs: {result}"
    );
    assert_eq!(result["structuredContent"]["subject"], THE_ARTIFACT);
    assert_eq!(
        calls.load(Ordering::SeqCst),
        1,
        "the call reached the wired investigation port"
    );

    let response = app
        .clone()
        .oneshot(request(
            "POST",
            "/api/v1/investigations",
            Some("alice"),
            Some(json!({ "subject": THE_ARTIFACT })),
        ))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(the_body(response).await["subject"], THE_ARTIFACT);
}

// ---------------------------------------------------------------------------
// Every delegation against its flat route
// ---------------------------------------------------------------------------

/// The eight delegations the search oracle did not already cover, one
/// case per tool, with the pattern of that oracle: the same credential,
/// and the tool answers what the flat route answers -- the same
/// document on a success, the same status and body on a refusal. Both
/// runs in a case carry one correlation, so an answer that stamps its
/// correlation compares equal by the stamp it was handed.
#[tokio::test]
async fn every_tool_matches_its_plain_route() {
    let (app, catalog, _dir) = the_router(permit_reads_only());
    let repo_hrn =
        hodei_catalog::repository_hrn("hodei", "artifacts", "eu", ACCOUNT, "releases").to_string();
    let freshness = json!({
        "subject": THE_ARTIFACT,
        "read_set": { "generations": [], "stamps": [] },
    });
    let citation = json!({ "subject": THE_ARTIFACT, "evidence_id": "probe-evidence" });
    let counterfactual =
        json!({ "subject": THE_ARTIFACT, "question": "why is this blocked?" });
    // (tool, arguments, flat method, flat path, flat body)
    let cases: Vec<(&str, Value, &str, String, Option<Value>)> = vec![
        (
            "get_capabilities",
            json!({}),
            "GET",
            "/api/v1/capabilities".to_string(),
            None,
        ),
        (
            "list_repositories",
            json!({}),
            "GET",
            "/api/v1/catalog/repositories".to_string(),
            None,
        ),
        (
            "get_repository",
            json!({ "hrn": repo_hrn }),
            "GET",
            format!("/api/v1/repositories?hrn={repo_hrn}"),
            None,
        ),
        (
            "evidence_detail",
            json!({ "id": "probe-evidence" }),
            "GET",
            "/api/v1/evidence/probe-evidence".to_string(),
            None,
        ),
        (
            "resolve_citation",
            citation.clone(),
            "POST",
            "/api/v1/investigations/citations".to_string(),
            Some(citation),
        ),
        (
            "freshness",
            freshness.clone(),
            "POST",
            "/api/v1/investigations/freshness".to_string(),
            Some(freshness),
        ),
        (
            "knowledge_query",
            json!({ "subject": THE_ARTIFACT }),
            "POST",
            "/api/v1/knowledge/query".to_string(),
            Some(json!({ "subject": THE_ARTIFACT })),
        ),
        (
            "create_counterfactual",
            counterfactual.clone(),
            "POST",
            "/api/v1/counterfactuals".to_string(),
            Some(counterfactual),
        ),
    ];
    for (name, arguments, method, path, flat_body) in cases {
        let flat = app
            .clone()
            .oneshot(the_correlated_request(method, &path, flat_body))
            .await
            .unwrap();
        let flat_status = flat.status();
        let flat_text = the_text(flat).await;

        let tool = app
            .clone()
            .oneshot(the_correlated_request(
                "POST",
                THE_TOOLS_PATH,
                Some(the_rpc(
                    json!(1),
                    "tools/call",
                    json!({ "name": name, "arguments": arguments }),
                )),
            ))
            .await
            .unwrap();
        assert_eq!(tool.status(), StatusCode::OK, "{name}");
        let result = the_result(&the_body(tool).await);
        if flat_status == StatusCode::OK {
            assert!(
                result.get("isError").is_none(),
                "the tool {name} answers the success of its flat route: {result}"
            );
            let flat_value: Value =
                serde_json::from_str(&flat_text).expect("the flat answer is JSON");
            assert_eq!(
                result["structuredContent"], flat_value,
                "the tool {name} answers the document its flat route answers"
            );
        } else {
            assert_eq!(
                result["isError"], true,
                "the tool {name} carries the refusal of its flat route: {result}"
            );
            assert_eq!(
                result["_meta"]["hodei/status"].as_u64(),
                Some(flat_status.as_u16() as u64),
                "the tool {name} carries the status of its flat route"
            );
            assert_eq!(
                result["content"][0]["text"].as_str().expect("the refusal body"),
                flat_text,
                "the tool {name} carries the body its flat route answers"
            );
        }
    }
    assert_eq!(catalog.the_writes(), 0, "no tool of the twelve wrote");
}
