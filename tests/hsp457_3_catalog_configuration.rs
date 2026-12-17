//! The declared configuration of a catalog repository, and the review queue
//! of the mirror.
//!
//! What is measured here is the **contract** the console reads and edits:
//!
//! - `GET /api/v1/catalog/repositories/{name}/configuration` answers the
//!   **redacted** view of the effective configuration: a key that names a
//!   credential is there — the reader sees that a secret is configured — and
//!   its value never is, wherever in the document the key sits;
//! - `PATCH` of the same path is a **partial** edit over a closed field set:
//!   what the body names changes, what it omits is preserved exactly as it
//!   is, `null` removes, and a body that names anything else is refused;
//! - the edit is **conditional**: it only lands while the stored
//!   configuration still carries the version the editor read (as
//!   `expected_version` in the body or `If-Match` in the headers); a stale
//!   expectation is a `412` that names both versions and writes nothing;
//! - every field the edit names asks for the management action of its
//!   section, and the edit itself asks for the dedicated action;
//! - the read **previews** each action separately —tags, admission
//!   and freeze— with the evaluations its write concatenates, and the
//!   preview grants nothing: it only governs how the console presents
//!   the action before anything is edited;
//! - the **freeze writers that already existed** carry the same expectation:
//!   a `PUT`/`DELETE` of the publication freeze with a stale `If-Match`
//!   writes nothing, and a dependency freeze placed or released with a stale
//!   `expected_version` is refused before anything is pinned or released;
//! - `GET /api/v1/mcp/mirror/descriptors` answers the **pending** queue of
//!   the mirror with the full detail of each descriptor, and a decision of
//!   the revision bound to a digest refuses to land on a record whose
//!   document is not the one inspected.
//!
//! The catalog of the test is in memory with the versioned write the real
//! store decides (the configuration version moves with every accepted edit,
//! and a conditional write refuses a stale one), and the content store is a
//! directory: the suite does not need the graph.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use axum::body::Body;
use axum::http::{Request, StatusCode};
use cedar_policy::Entities;
use hodei_artifacts_api::app_state::AppState;
use hodei_artifacts_api::authorization::AuthorizerPort;
use hodei_artifacts_api::composition_root::CompositionRoot;
use hodei_artifacts_api::gc::GcService;
use hodei_artifacts_api::{AppConfig, router::build_router};
use hodei_authz::cedar::CedarAuthorizer;
use hodei_authz::hrn_mapper::HrnCedarMapper;
use hodei_authz::{
    AccountId, AuthenticationError, Credentials, PrincipalAuthenticator, PrincipalClaims,
    PrincipalId,
};
use hodei_catalog::search::{SearchHit, SearchPage, SearchQuery};
use hodei_catalog::{
    AssetDeletion, AssetRecord, BlobReference, CatalogError, CatalogPage, CatalogReader,
    CatalogSearch, CatalogWriter, ContentHold, ContentLedger, ContentRoot, DigestScope,
    GcDeletion, GcRun, MutableTag, PackageCoordinates, PackageVersion, Publication,
    PublishOutcome, ReferrerRecord, RepositoryConfig, RepositoryDescriptor, RepositoryFormat,
    RepositoryMode, repository_hrn,
};
use hodei_evidence::domain::content::ContentDigest;
use hodei_hub::blob::{BlobStore, FileBlobStore};
use hodei_policies::build_schema::error::BuildSchemaError;
use hodei_policies::build_schema::ports::SchemaStoragePort;
use serde_json::{Value, json};
use tower::ServiceExt;

use support::mcp_mirror_lab as lab;

mod support;

/// The account of the laboratory.
const ACCOUNT: &str = "acme";

/// The public address the laboratory serves.
const PUBLIC_BASE_URL: &str = lab::PUBLIC_BASE_URL;

// ---------------------------------------------------------------------------
// The catalog of the test: the laboratory catalog with the versioned write
// ---------------------------------------------------------------------------

/// The catalog of the test: the catalog of the laboratory, with the write of
/// the configuration the real store decides.
///
/// The version of the configuration is decided by the **store**, never by
/// the caller: an accepted edit carries the next version, and a conditional
/// edit only lands while the stored version is still the one the caller
/// read. A stale expectation is the typed refusal of the real store, and
/// nothing is written.
struct ConfigurationCatalog {
    inner: Arc<lab::MemoryCatalog>,
}

impl ConfigurationCatalog {
    fn shared() -> (Arc<Self>, Arc<lab::MemoryCatalog>) {
        let inner = Arc::new(lab::MemoryCatalog::default());
        (
            Arc::new(Self {
                inner: inner.clone(),
            }),
            inner,
        )
    }

    /// The stored version of one repository, as the durable row carries it.
    fn stored_version(&self, account: &str, repo_key: &str) -> Result<u64, CatalogError> {
        let guard = self.inner.state.lock().expect("the catalog");
        let descriptor = guard
            .repositories
            .get(&(account.to_string(), repo_key.to_string()))
            .ok_or_else(|| CatalogError::missing("repository", repo_key))?;
        Ok(descriptor.config.version)
    }
}

#[async_trait]
impl CatalogReader for ConfigurationCatalog {
    async fn repository(
        &self,
        principal_account: &str,
        repo_key: &str,
    ) -> Result<RepositoryDescriptor, CatalogError> {
        self.inner.repository(principal_account, repo_key).await
    }

    async fn assets_under(
        &self,
        principal_account: &str,
        repository: &str,
        prefix: &str,
    ) -> Result<Vec<AssetRecord>, CatalogError> {
        self.inner
            .assets_under(principal_account, repository, prefix)
            .await
    }

    async fn assets_page(
        &self,
        principal_account: &str,
        repository: &str,
        prefix: &str,
        after: Option<(&str, &str)>,
        limit: usize,
    ) -> Result<CatalogPage, CatalogError> {
        self.inner
            .assets_page(principal_account, repository, prefix, after, limit)
            .await
    }

    async fn assets_of_package(
        &self,
        principal_account: &str,
        repository: &str,
        prefix: &str,
        package_name: &str,
    ) -> Result<Vec<AssetRecord>, CatalogError> {
        self.inner
            .assets_of_package(principal_account, repository, prefix, package_name)
            .await
    }

    async fn asset(
        &self,
        principal_account: &str,
        repository: &str,
        asset_path: &str,
    ) -> Result<AssetRecord, CatalogError> {
        self.inner.asset(principal_account, repository, asset_path).await
    }

    async fn version(
        &self,
        principal_account: &str,
        repository: &str,
        coordinates: &PackageCoordinates,
    ) -> Result<PackageVersion, CatalogError> {
        self.inner
            .version(principal_account, repository, coordinates)
            .await
    }

    async fn tag(
        &self,
        principal_account: &str,
        repository: &str,
        tag_name: &str,
    ) -> Result<MutableTag, CatalogError> {
        self.inner.tag(principal_account, repository, tag_name).await
    }

    async fn reference(
        &self,
        principal_account: &str,
        repository: &str,
        asset_path: &str,
    ) -> Result<BlobReference, CatalogError> {
        self.inner
            .reference(principal_account, repository, asset_path)
            .await
    }

    async fn tags(
        &self,
        principal_account: &str,
        repository: &str,
    ) -> Result<Vec<MutableTag>, CatalogError> {
        self.inner.tags(principal_account, repository).await
    }

    async fn referrers(
        &self,
        principal_account: &str,
        repository: &str,
        subject: &ContentDigest,
    ) -> Result<Vec<ReferrerRecord>, CatalogError> {
        self.inner.referrers(principal_account, repository, subject).await
    }
}

#[async_trait]
impl CatalogSearch for ConfigurationCatalog {
    async fn repositories(
        &self,
        principal_account: &str,
    ) -> Result<Vec<RepositoryDescriptor>, CatalogError> {
        self.inner.repositories(principal_account).await
    }

    async fn search(
        &self,
        principal_account: &str,
        permitted: &[RepositoryDescriptor],
        query: &SearchQuery,
    ) -> Result<SearchPage, CatalogError> {
        // The search of the configuration suite is empty: nothing here is
        // served by it, and the answer it gives is the honest empty page.
        let _ = (principal_account, permitted, query);
        Ok(SearchPage {
            results: Vec::<SearchHit>::new(),
            total: Some(0),
            limit: 0,
            offset: 0,
            more: false,
        })
    }
}

#[async_trait]
impl CatalogWriter for ConfigurationCatalog {
    async fn create_repository(
        &self,
        principal_account: &str,
        descriptor: RepositoryDescriptor,
    ) -> Result<RepositoryDescriptor, CatalogError> {
        self.inner.create_repository(principal_account, descriptor).await
    }

    async fn update_config(
        &self,
        principal_account: &str,
        repo_key: &str,
        mut config: RepositoryConfig,
    ) -> Result<RepositoryDescriptor, CatalogError> {
        let version = self.stored_version(principal_account, repo_key)?;
        config.version = version + 1;
        self.inner
            .update_config(principal_account, repo_key, config)
            .await
    }

    async fn update_config_expected(
        &self,
        principal_account: &str,
        repo_key: &str,
        expected_version: Option<u64>,
        mut config: RepositoryConfig,
    ) -> Result<RepositoryDescriptor, CatalogError> {
        let version = self.stored_version(principal_account, repo_key)?;
        if let Some(expected) = expected_version
            && version != expected
        {
            return Err(CatalogError::PreconditionFailed {
                kind: "repository",
                key: format!("{principal_account}/{repo_key}"),
                detail: format!(
                    "the configuration is at version {version}, not the expected version {expected}"
                ),
            });
        }
        config.version = version + 1;
        self.inner
            .update_config(principal_account, repo_key, config)
            .await
    }

    async fn publish(
        &self,
        principal_account: &str,
        publication: Publication,
    ) -> Result<PublishOutcome, CatalogError> {
        self.inner.publish(principal_account, publication).await
    }

    async fn move_tag(
        &self,
        principal_account: &str,
        repository: &str,
        tag_name: &str,
        coordinates: PackageCoordinates,
    ) -> Result<MutableTag, CatalogError> {
        self.inner
            .move_tag(principal_account, repository, tag_name, coordinates)
            .await
    }

    async fn move_asset(
        &self,
        principal_account: &str,
        repository: &str,
        asset_path: &str,
        coordinates: PackageCoordinates,
    ) -> Result<AssetRecord, CatalogError> {
        self.inner
            .move_asset(principal_account, repository, asset_path, coordinates)
            .await
    }

    async fn delete_asset(
        &self,
        principal_account: &str,
        repository: &str,
        asset_path: &str,
        actor: &str,
        correlation_id: &str,
    ) -> Result<AssetDeletion, CatalogError> {
        self.inner
            .delete_asset(principal_account, repository, asset_path, actor, correlation_id)
            .await
    }
}

// ---------------------------------------------------------------------------
// The application of the test
// ---------------------------------------------------------------------------

/// The schema storage of the test.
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

/// The policy adapter of the test.
///
/// The configuration surface does not touch the policies, and the adapter
/// says so by refusing everything.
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
    async fn delete(&self, _policy_id: &str) -> Result<(), hodei_iam::features::delete_policy::error::DeletePolicyError> {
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

/// The ledger of the test: the holds of the dependency freezes, in memory.
///
/// The dependency freeze places and releases holds through the collection
/// service; the ledger keeps them and answers the reads the release makes.
/// Everything else of the collection (the census, the runs) is not what
/// these cases exercise, and the ledger says so by answering empty.
struct MemoryLedger {
    holds: Mutex<BTreeMap<String, ContentHold>>,
}

#[async_trait]
impl ContentLedger for MemoryLedger {
    async fn content_roots(&self) -> Result<Vec<ContentRoot>, CatalogError> {
        Ok(Vec::new())
    }

    async fn holds(&self) -> Result<Vec<ContentHold>, CatalogError> {
        Ok(self.holds.lock().expect("the holds").values().cloned().collect())
    }

    async fn place_hold(&self, hold: &ContentHold) -> Result<(), CatalogError> {
        self.holds
            .lock()
            .expect("the holds")
            .insert(hold.id.clone(), hold.clone());
        Ok(())
    }

    async fn release_hold(&self, id: &str) -> Result<bool, CatalogError> {
        Ok(self.holds.lock().expect("the holds").remove(id).is_some())
    }

    async fn pending_run(&self) -> Result<Option<GcRun>, CatalogError> {
        Ok(None)
    }

    async fn last_swept_run(&self) -> Result<Option<GcRun>, CatalogError> {
        Ok(None)
    }

    async fn open_run(&self, _run: &GcRun) -> Result<(), CatalogError> {
        Ok(())
    }

    async fn complete_run(
        &self,
        _run_id: &str,
        _deleted: u64,
        _bytes_freed: u64,
        _at: chrono::DateTime<chrono::Utc>,
    ) -> Result<(), CatalogError> {
        Ok(())
    }

    async fn record_deletion(&self, _deletion: &GcDeletion) -> Result<(), CatalogError> {
        Ok(())
    }

    async fn deletion_of(
        &self,
        _digest: &ContentDigest,
    ) -> Result<Option<GcDeletion>, CatalogError> {
        Ok(None)
    }
}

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
        let Credentials::Bearer(token) = credentials else {
            return Err(AuthenticationError::InvalidCredentials);
        };
        let (account, name) = match token.as_str() {
            "alice" => (ACCOUNT, "alice"),
            "bob" => (ACCOUNT, "bob"),
            _ => return Err(AuthenticationError::InvalidCredentials),
        };
        Ok(PrincipalClaims::new(
            PrincipalId::new(format!("hrn:hodei:iam::{account}:User/{name}")).unwrap(),
            AccountId::new(account).unwrap(),
        ))
    }
}

/// The authorizer of a policy.
fn cedar_of(policy: &str) -> Arc<dyn AuthorizerPort> {
    Arc::new(hodei_artifacts_api::authorization::SharedAuthorizer::new(
        Arc::new(
            CedarAuthorizer::from_policies_unchecked(
                policy,
                Entities::empty(),
                Arc::new(HrnCedarMapper),
            )
            .expect("the authorizer of the test"),
        ),
    ))
}

/// Alice edits every section of the configuration of her account; Bob is an
/// ordinary user of the account who reads nothing of it.
fn cedar() -> Arc<dyn AuthorizerPort> {
    cedar_of(
        r#"permit(
        principal == Iam::User::"hrn:hodei:iam::acme:User/alice",
        action in [
            Admin::Action::"AccessAdminApi",
            Artifacts::Action::"ReadRepository",
            Artifacts::Action::"ManageRepositoryConfiguration",
            Artifacts::Action::"ManageRepositoryTags",
            Artifacts::Action::"ManageRepositoryAdmission",
            Artifacts::Action::"ManageRepositoryFreeze",
            Artifacts::Action::"ManageDependencyFreeze"
        ],
        resource
    );"#,
    )
}

/// Alice edits the configuration but not the tags: the tag section of a
/// change refuses, the rest of the same change goes through.
fn cedar_without_tag_management() -> Arc<dyn AuthorizerPort> {
    cedar_of(
        r#"permit(
        principal == Iam::User::"hrn:hodei:iam::acme:User/alice",
        action in [
            Admin::Action::"AccessAdminApi",
            Artifacts::Action::"ReadRepository",
            Artifacts::Action::"ManageRepositoryConfiguration",
            Artifacts::Action::"ManageRepositoryAdmission",
            Artifacts::Action::"ManageRepositoryFreeze"
        ],
        resource
    );"#,
    )
}

/// Alice only reads: the view answers and no action is previewed available.
fn cedar_read_only() -> Arc<dyn AuthorizerPort> {
    cedar_of(
        r#"permit(
        principal == Iam::User::"hrn:hodei:iam::acme:User/alice",
        action == Artifacts::Action::"ReadRepository",
        resource
    );"#,
    )
}

/// Alice only freezes: the freeze action previews available and the
/// edit sections do not.
fn cedar_freeze_only() -> Arc<dyn AuthorizerPort> {
    cedar_of(
        r#"permit(
        principal == Iam::User::"hrn:hodei:iam::acme:User/alice",
        action in [
            Artifacts::Action::"ReadRepository",
            Artifacts::Action::"ManageRepositoryFreeze"
        ],
        resource
    );"#,
    )
}

/// Alice reaches nothing of the configuration: the edit is a `403` and the
/// read is a `403` too.
fn cedar_without_configuration() -> Arc<dyn AuthorizerPort> {
    cedar_of(
        r#"permit(
        principal == Iam::User::"hrn:hodei:iam::acme:User/alice",
        action in [
            Admin::Action::"AccessAdminApi",
            Artifacts::Action::"ManageDependencyFreeze"
        ],
        resource
    );"#,
    )
}

/// The application of the test, with the authorizer it is given.
fn app_with(
    authorizer: Arc<dyn AuthorizerPort>,
    catalog: Arc<ConfigurationCatalog>,
    dir: &tempfile::TempDir,
) -> axum::Router {
    let store = Arc::new(FileBlobStore::new(dir.path().join("cas")).expect("the store"));
    let content: Arc<dyn BlobStore> = store.clone();
    let ledger: Arc<dyn ContentLedger> = Arc::new(MemoryLedger {
        holds: Mutex::new(BTreeMap::new()),
    });
    let gc = Arc::new(
        GcService::new(ledger, content, std::time::Duration::ZERO).expect("the GC service"),
    );
    let root =
        CompositionRoot::production(Arc::new(StubSchemaStorage), Arc::new(StubPolicyAdapter));
    let state = AppState::from_composition_root("test".to_string(), root)
        .with_authorization(authorizer)
        .with_authenticator(Arc::new(TestAuthenticator))
        .with_catalog(catalog.clone(), catalog.clone())
        .with_catalog_search(catalog)
        .with_content_store(store)
        .with_gc(gc)
        .with_public_url(
            hodei_artifacts_api::public_url::PublicUrl::of(Some(PUBLIC_BASE_URL), &[])
                .expect("the public address of the test"),
        );
    let mut config = AppConfig::default();
    config.security.admin_api_enabled = true;
    config.security.raw_api_enabled = true;
    config.public_url.public_base_url = Some(PUBLIC_BASE_URL.to_string());
    build_router(state, &config)
}

/// A request of the test.
async fn the_answer(
    app: axum::Router,
    method: &str,
    path: &str,
    token: Option<&str>,
    body: Option<&str>,
    if_match: Option<&str>,
) -> (StatusCode, String, axum::http::HeaderMap) {
    let mut builder = Request::builder().method(method).uri(path);
    if let Some(token) = token {
        builder = builder.header("authorization", format!("Bearer {token}"));
    }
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
    let response = app.oneshot(request).await.expect("the service answers");
    let status = response.status();
    let headers = response.headers().clone();
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .expect("the body is readable");
    (status, String::from_utf8_lossy(&bytes).to_string(), headers)
}

/// Seeds one hosted raw repository with the settings of the test.
fn seed(
    catalog: &lab::MemoryCatalog,
    account: &str,
    key: &str,
    settings: Value,
) -> RepositoryDescriptor {
    let mut config = RepositoryConfig::new(DigestScope::Global);
    config.config_settings = settings;
    let descriptor = RepositoryDescriptor {
        hrn: repository_hrn("hodei", "artifacts", "eu", account, key),
        account: account.to_string(),
        repo_key: key.to_string(),
        format: RepositoryFormat::Raw,
        mode: RepositoryMode::Hosted,
        config,
        created_at: chrono::Utc::now(),
        updated_at: chrono::Utc::now(),
    };
    catalog
        .state
        .lock()
        .expect("the catalog")
        .repositories
        .insert(
            (account.to_string(), key.to_string()),
            descriptor.clone(),
        );
    descriptor
}

/// The settings of the repository of the redaction test: a proxy-style
/// upstream that names where its credential comes from, and a key that the
/// redaction vocabulary reads as a secret.
fn the_settings_with_secrets() -> Value {
    json!({
        "upstream": {
            "id": "central",
            "base": "https://central.example.com/",
            "scopes": ["release"],
            "credential_ref": "env:CENTRAL_TOKEN"
        },
        "api_key": "sk-0123456789abcdef",
        "apt": { "signed_by": "a-public-armored-key" }
    })
}

// ---------------------------------------------------------------------------
// The redacted view
// ---------------------------------------------------------------------------

/// The view is redacted: a key that names a credential is there, its value
/// never is — not at the top level, not nested.
#[tokio::test]
async fn the_view_shows_the_secret_is_there_and_never_its_value() {
    let dir = tempfile::tempdir().expect("the directory of the test");
    let (catalog, inner) = ConfigurationCatalog::shared();
    let app = app_with(cedar(), catalog.clone(), &dir);
    seed(&inner, ACCOUNT, "release", the_settings_with_secrets());

    let (status, body, headers) = the_answer(
        app,
        "GET",
        "/api/v1/catalog/repositories/release/configuration",
        Some("alice"),
        None,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let view: Value = serde_json::from_str(&body).expect("the view is a JSON document");
    assert_eq!(view["repository"], "release");
    // The keys that name a credential are there.
    assert_eq!(view["settings"]["upstream"]["credential_ref"], "[REDACTED]");
    assert_eq!(view["settings"]["api_key"], "[REDACTED]");
    // The rest of the configuration is what is declared.
    assert_eq!(view["settings"]["upstream"]["id"], "central");
    assert_eq!(
        view["settings"]["apt"]["signed_by"],
        "a-public-armored-key"
    );
    // The secret values are nowhere in the answer, whatever their depth.
    assert!(!body.contains("env:CENTRAL_TOKEN"), "{body}");
    assert!(!body.contains("sk-0123456789abcdef"), "{body}");
    // The version is the token the edit carries back, and the ETag says it.
    assert_eq!(view["version"], 1);
    assert_eq!(headers["etag"], "\"1\"");
}

/// A view without a credential is a `401` with the challenge, and the
/// repository of the account is the only one the view answers with.
#[tokio::test]
async fn the_view_refuses_the_credential_it_cannot_read_and_the_repository_it_cannot_see() {
    let dir = tempfile::tempdir().expect("the directory of the test");
    let (catalog, inner) = ConfigurationCatalog::shared();
    let app = app_with(cedar(), catalog.clone(), &dir);
    seed(&inner, ACCOUNT, "release", json!({}));

    let (status, _body, headers) = the_answer(
        app.clone(),
        "GET",
        "/api/v1/catalog/repositories/release/configuration",
        None,
        None,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    assert_eq!(
        headers["www-authenticate"], "Bearer",
        "the handler authenticates itself, so the challenge is always there"
    );
    let (status, body, _) = the_answer(
        app.clone(),
        "GET",
        "/api/v1/catalog/repositories/elsewhere/configuration",
        Some("alice"),
        None,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
    // The repository of another account does not exist for the caller.
    seed(&inner, "other", "release", json!({}));
    let (status, body, _) = the_answer(
        app,
        "GET",
        "/api/v1/catalog/repositories/release/configuration",
        Some("bob"),
        None,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
}

/// The actions of the view, read back from one answer.
fn the_actions_of(body: &str) -> Value {
    let view: Value = serde_json::from_str(body).expect("the view is a JSON document");
    view["actions"].clone()
}

/// The view previews each action independently, with the evaluations
/// its write concatenates: a full profile sees every action available,
/// a profile without the tag action loses only the tags, a
/// freeze-only profile previews only the freeze, and a read-only
/// profile still reads the view with every action unavailable and
/// its reason —without anyone having provoked a `403`.
#[tokio::test]
async fn the_view_previews_each_configuration_action_independently() {
    let dir = tempfile::tempdir().expect("the directory of the test");
    let (catalog, inner) = ConfigurationCatalog::shared();
    seed(&inner, ACCOUNT, "release", json!({ "tags": ["stable"] }));

    let read = |app: axum::Router| async move {
        let (status, body, _) = the_answer(
            app,
            "GET",
            "/api/v1/catalog/repositories/release/configuration",
            Some("alice"),
            None,
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        the_actions_of(&body)
    };

    let actions = read(app_with(cedar(), catalog.clone(), &dir)).await;
    assert_eq!(actions["tags"]["kind"], "available", "{actions}");
    assert_eq!(actions["admission"]["kind"], "available", "{actions}");
    assert_eq!(actions["freeze"]["kind"], "available", "{actions}");

    let actions = read(app_with(
        cedar_without_tag_management(),
        catalog.clone(),
        &dir,
    ))
    .await;
    assert_eq!(actions["tags"]["kind"], "unavailable", "{actions}");
    assert!(
        actions["tags"]["reason"]
            .as_str()
            .expect("the reason of the tags")
            .contains("may not change the tags"),
        "{actions}"
    );
    assert_eq!(actions["admission"]["kind"], "available", "{actions}");
    assert_eq!(actions["freeze"]["kind"], "available", "{actions}");

    let actions = read(app_with(cedar_freeze_only(), catalog.clone(), &dir)).await;
    assert_eq!(actions["tags"]["kind"], "unavailable", "{actions}");
    assert_eq!(actions["admission"]["kind"], "unavailable", "{actions}");
    assert_eq!(actions["freeze"]["kind"], "available", "{actions}");

    let actions = read(app_with(cedar_read_only(), catalog, &dir)).await;
    for action in ["tags", "admission", "freeze"] {
        assert_eq!(actions[action]["kind"], "unavailable", "{actions}");
        assert!(
            actions[action]["reason"]
                .as_str()
                .expect("the reason of the preview")
                .contains("may not"),
            "{actions}"
        );
    }
}

// ---------------------------------------------------------------------------
// The partial edit and its CAS
// ---------------------------------------------------------------------------

/// The edit changes what it names and preserves what it omits — including
/// the settings this cut does not name.
#[tokio::test]
async fn the_edit_changes_what_it_names_and_preserves_what_it_omits() {
    let dir = tempfile::tempdir().expect("the directory of the test");
    let (catalog, inner) = ConfigurationCatalog::shared();
    let app = app_with(cedar(), catalog.clone(), &dir);
    seed(
        &inner,
        ACCOUNT,
        "release",
        json!({
            "tags": ["team-core"],
            "typosquat": { "protected_patterns": ["*-core"] }
        }),
    );

    let (status, body, headers) = the_answer(
        app,
        "PATCH",
        "/api/v1/catalog/repositories/release/configuration",
        Some("alice"),
        Some(r#"{"tags": ["team-core", "tier-gold"]}"#),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let view: Value = serde_json::from_str(&body).expect("the answer is a JSON document");
    // What it named changed.
    assert_eq!(
        view["settings"]["tags"],
        json!(["team-core", "tier-gold"]),
        "{body}"
    );
    // What it omitted is preserved.
    assert_eq!(
        view["settings"]["typosquat"]["protected_patterns"],
        json!(["*-core"]),
        "{body}"
    );
    // The version moved, and the ETag is the version written.
    assert_eq!(view["version"], 2);
    assert_eq!(headers["etag"], "\"2\"");
}

/// `null` removes, a value declares: the removal and the declaration of the
/// freeze through the edit, with the shape the freeze serves.
#[tokio::test]
async fn null_removes_and_a_value_declares() {
    let dir = tempfile::tempdir().expect("the directory of the test");
    let (catalog, inner) = ConfigurationCatalog::shared();
    let app = app_with(cedar(), catalog.clone(), &dir);
    seed(
        &inner,
        ACCOUNT,
        "release",
        json!({
            "freeze": { "scope": "all", "reason": "audit" }
        }),
    );

    // Replacing the freeze through the edit.
    let (status, body, _) = the_answer(
        app.clone(),
        "PATCH",
        "/api/v1/catalog/repositories/release/configuration",
        Some("alice"),
        Some(
            r#"{"freeze": {"scope": "existing", "reason": "audit continues", "until": "2030-01-01T00:00:00Z"}}"#,
        ),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let view: Value = serde_json::from_str(&body).expect("the answer is a JSON document");
    assert_eq!(view["settings"]["freeze"]["scope"], "existing");
    assert_eq!(view["settings"]["freeze"]["until"], "2030-01-01T00:00:00Z");

    // Removing it with `null`.
    let (status, body, _) = the_answer(
        app,
        "PATCH",
        "/api/v1/catalog/repositories/release/configuration",
        Some("alice"),
        Some(r#"{"freeze": null}"#),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let view: Value = serde_json::from_str(&body).expect("the answer is a JSON document");
    assert!(view["settings"].get("freeze").is_none(), "{body}");
}

/// A declaration the runtime validators cannot read is a `400` that writes
/// nothing, and a body that names an unknown field is a `400`.
#[tokio::test]
async fn an_unreadable_declaration_and_an_unknown_field_are_refused_before_anything_is_written() {
    let dir = tempfile::tempdir().expect("the directory of the test");
    let (catalog, inner) = ConfigurationCatalog::shared();
    let app = app_with(cedar(), catalog.clone(), &dir);
    seed(&inner, ACCOUNT, "release", json!({}));

    let (status, body, _) = the_answer(
        app.clone(),
        "PATCH",
        "/api/v1/catalog/repositories/release/configuration",
        Some("alice"),
        Some(r#"{"freeze": {"scope": "everything", "reason": "audit"}}"#),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    let (status, body, _) = the_answer(
        app.clone(),
        "PATCH",
        "/api/v1/catalog/repositories/release/configuration",
        Some("alice"),
        Some(r#"{"upstream": {"id": "not-a-section-this-edit-names"}}"#),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    // Nothing was written: the version of the configuration is still the
    // first one.
    let (status, body, _) = the_answer(
        app,
        "GET",
        "/api/v1/catalog/repositories/release/configuration",
        Some("alice"),
        None,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let view: Value = serde_json::from_str(&body).expect("the view is a JSON document");
    assert_eq!(view["version"], 1, "{body}");
}

/// The edit is conditional: a stale expectation — in the body or in the
/// `If-Match` header — is a `412` that names both versions and writes
/// nothing; the current one lands.
#[tokio::test]
async fn a_stale_expectation_is_refused_and_writes_nothing() {
    let dir = tempfile::tempdir().expect("the directory of the test");
    let (catalog, inner) = ConfigurationCatalog::shared();
    let app = app_with(cedar(), catalog.clone(), &dir);
    seed(&inner, ACCOUNT, "release", json!({}));

    // The editor reads version 1.
    let (status, body, _) = the_answer(
        app.clone(),
        "GET",
        "/api/v1/catalog/repositories/release/configuration",
        Some("alice"),
        None,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");

    // Another editor moves the configuration first.
    let (status, body, _) = the_answer(
        app.clone(),
        "PATCH",
        "/api/v1/catalog/repositories/release/configuration",
        Some("alice"),
        Some(r#"{"tags": ["team-core"]}"#),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");

    // The first edit carries the version it read, which is stale now. In
    // the body:
    let (status, body, _) = the_answer(
        app.clone(),
        "PATCH",
        "/api/v1/catalog/repositories/release/configuration",
        Some("alice"),
        Some(r#"{"expected_version": 1, "tags": ["team-web"]}"#),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::PRECONDITION_FAILED, "{body}");
    assert!(body.contains("1") && body.contains("2"), "{body}");
    // In the header:
    let (status, body, _) = the_answer(
        app.clone(),
        "PATCH",
        "/api/v1/catalog/repositories/release/configuration",
        Some("alice"),
        Some(r#"{"tags": ["team-web"]}"#),
        Some("\"1\""),
    )
    .await;
    assert_eq!(status, StatusCode::PRECONDITION_FAILED, "{body}");
    // Nothing was written by either.
    let (_status, body, _) = the_answer(
        app.clone(),
        "GET",
        "/api/v1/catalog/repositories/release/configuration",
        Some("alice"),
        None,
        None,
    )
    .await;
    let view: Value = serde_json::from_str(&body).expect("the view is a JSON document");
    assert_eq!(view["version"], 2, "{body}");
    assert_eq!(view["settings"]["tags"], json!(["team-core"]), "{body}");

    // The edit that carries the version that is stored lands.
    let (status, body, _) = the_answer(
        app.clone(),
        "PATCH",
        "/api/v1/catalog/repositories/release/configuration",
        Some("alice"),
        Some(r#"{"expected_version": 2, "tags": ["team-web"]}"#),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let (status, body, _) = the_answer(
        app,
        "PATCH",
        "/api/v1/catalog/repositories/release/configuration",
        Some("alice"),
        Some(r#"{"tags": ["team-web2"]}"#),
        Some("\"3\""),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
}

/// The body and the header naming different versions is a request that does
/// not say what it says.
#[tokio::test]
async fn the_body_and_the_header_name_the_same_version_or_the_request_is_refused() {
    let dir = tempfile::tempdir().expect("the directory of the test");
    let (catalog, inner) = ConfigurationCatalog::shared();
    let app = app_with(cedar(), catalog.clone(), &dir);
    seed(&inner, ACCOUNT, "release", json!({}));

    let (status, body, _) = the_answer(
        app,
        "PATCH",
        "/api/v1/catalog/repositories/release/configuration",
        Some("alice"),
        Some(r#"{"expected_version": 1, "tags": ["team-core"]}"#),
        Some("\"2\""),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
}

/// The edit asks for the dedicated action, and the section it names asks for
/// the management action of that section. Alice without the tag action
/// edits the freeze (it goes through) and not the tags (it refuses).
#[tokio::test]
async fn every_section_the_edit_names_asks_for_its_own_action() {
    let dir = tempfile::tempdir().expect("the directory of the test");
    let (catalog, inner) = ConfigurationCatalog::shared();
    let app = app_with(cedar_without_tag_management(), catalog.clone(), &dir);
    seed(&inner, ACCOUNT, "release", json!({}));

    // The tags refuse: the section names its action and it is not granted.
    let (status, body, _) = the_answer(
        app.clone(),
        "PATCH",
        "/api/v1/catalog/repositories/release/configuration",
        Some("alice"),
        Some(r#"{"tags": ["team-core"]}"#),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");

    // Even clearing the tags is a tag write.
    let (status, body, _) = the_answer(
        app.clone(),
        "PATCH",
        "/api/v1/catalog/repositories/release/configuration",
        Some("alice"),
        Some(r#"{"tags": null}"#),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");

    // The freeze goes through: its action is granted.
    let (status, body, _) = the_answer(
        app.clone(),
        "PATCH",
        "/api/v1/catalog/repositories/release/configuration",
        Some("alice"),
        Some(r#"{"freeze": {"scope": "all", "reason": "audit"}}"#),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");

    // Without the action of the edit itself, nothing of it goes through.
    let app = app_with(cedar_without_configuration(), catalog, &dir);
    let (status, body, _) = the_answer(
        app,
        "PATCH",
        "/api/v1/catalog/repositories/release/configuration",
        Some("alice"),
        Some(r#"{"freeze": null}"#),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
}

// ---------------------------------------------------------------------------
// The writers of the freeze carry the expectation too
// ---------------------------------------------------------------------------

/// The publication freeze with a stale `If-Match` writes nothing; with the
/// version that is stored it does.
#[tokio::test]
async fn the_publication_freeze_carries_the_version_the_caller_read() {
    let dir = tempfile::tempdir().expect("the directory of the test");
    let (catalog, inner) = ConfigurationCatalog::shared();
    let app = app_with(cedar(), catalog.clone(), &dir);
    seed(&inner, ACCOUNT, "release", json!({}));

    // Stale: nothing is written.
    let (status, body, _) = the_answer(
        app.clone(),
        "PUT",
        "/api/v1/catalog/repositories/release/freeze",
        Some("alice"),
        Some(r#"{"scope": "all", "reason": "audit"}"#),
        Some("\"99\""),
    )
    .await;
    assert_eq!(status, StatusCode::PRECONDITION_FAILED, "{body}");
    let (_status, body, _) = the_answer(
        app.clone(),
        "GET",
        "/api/v1/catalog/repositories/release/configuration",
        Some("alice"),
        None,
        None,
    )
    .await;
    let view: Value = serde_json::from_str(&body).expect("the view is a JSON document");
    assert_eq!(view["version"], 1, "{body}");
    assert!(view["settings"].get("freeze").is_none(), "{body}");

    // Current: the freeze is declared.
    let (status, body, _) = the_answer(
        app.clone(),
        "PUT",
        "/api/v1/catalog/repositories/release/freeze",
        Some("alice"),
        Some(r#"{"scope": "all", "reason": "audit"}"#),
        Some("\"1\""),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let (_status, body, _) = the_answer(
        app.clone(),
        "GET",
        "/api/v1/catalog/repositories/release/configuration",
        Some("alice"),
        None,
        None,
    )
    .await;
    let view: Value = serde_json::from_str(&body).expect("the view is a JSON document");
    assert_eq!(view["settings"]["freeze"]["scope"], "all", "{body}");

    // The release with a stale version refuses too.
    let (status, body, _) = the_answer(
        app,
        "DELETE",
        "/api/v1/catalog/repositories/release/freeze",
        Some("alice"),
        None,
        Some("\"1\""),
    )
    .await;
    assert_eq!(status, StatusCode::PRECONDITION_FAILED, "{body}");
}

/// The dependency freeze with a stale `expected_version` places nothing,
/// and its release with a stale version releases nothing.
#[tokio::test]
async fn the_dependency_freeze_carries_the_version_the_caller_read() {
    let dir = tempfile::tempdir().expect("the directory of the test");
    let (catalog, inner) = ConfigurationCatalog::shared();
    let app = app_with(cedar(), catalog.clone(), &dir);
    let descriptor = seed(&inner, ACCOUNT, "release", json!({}));
    // Something under the prefix to freeze.
    let bytes = b"hello".to_vec();
    let digest = ContentDigest::of_bytes(&bytes);
    let _ = descriptor;
    {
        let mut guard = inner.state.lock().expect("the catalog");
        guard.assets.insert(
            (
                ACCOUNT.to_string(),
                "release".to_string(),
                "app/config.txt".to_string(),
            ),
            AssetRecord {
                account: ACCOUNT.to_string(),
                repository: "release".to_string(),
                asset_path: "app/config.txt".to_string(),
                coordinates: PackageCoordinates {
                    package_name: "app".to_string(),
                    package_version: "1.0.0".to_string(),
                },
                digest: digest.clone(),
                size_bytes: bytes.len() as u64,
                subject: None,
                updated_at: chrono::Utc::now(),
            },
        );
    }
    // The bytes are in the store, where the freeze verifies them.
    let store = FileBlobStore::new(dir.path().join("cas")).expect("the store");
    use hodei_hub::blob::BlobStore as _;
    store.put(&bytes).await.expect("the content is stored");

    // Stale: nothing is pinned.
    let (status, body, _) = the_answer(
        app.clone(),
        "POST",
        "/api/v1/freezes",
        Some("alice"),
        Some(
            r#"{"repository": "release", "expected_version": 99}"#,
        ),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::PRECONDITION_FAILED, "{body}");
    assert!(body.contains("E_VERSION_STALE"), "{body}");

    // Current: the freeze is placed.
    let (status, body, _) = the_answer(
        app.clone(),
        "POST",
        "/api/v1/freezes",
        Some("alice"),
        Some(
            r#"{"repository": "release", "expected_version": 1}"#,
        ),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let created: Value = serde_json::from_str(&body).expect("the answer is a JSON document");
    let id = created["id"].as_str().expect("the freeze id").to_string();

    // The release with a stale expectation releases nothing.
    let (status, body, _) = the_answer(
        app.clone(),
        "POST",
        "/api/v1/freezes/unpin",
        Some("alice"),
        Some(&format!(r#"{{"id": "{id}", "expected_version": 99}}"#)),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::PRECONDITION_FAILED, "{body}");
    assert!(body.contains("E_VERSION_STALE"), "{body}");

    // The release with the current version releases it.
    let (status, body, _) = the_answer(
        app,
        "POST",
        "/api/v1/freezes/unpin",
        Some("alice"),
        Some(&format!(r#"{{"id": "{id}", "expected_version": 1}}"#)),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
}

// ---------------------------------------------------------------------------
// The review queue of the mirror
// ---------------------------------------------------------------------------

/// The queue answers the pending descriptors with their document, and a
/// decision bound to a digest refuses to land on another document.
#[tokio::test]
async fn the_queue_shows_the_pending_ones_and_the_decision_is_bound_to_the_digest() {
    // The laboratory of the mirror: a real upstream in process, the records
    // synchronized from it, and nothing approved yet.
    let records = vec![
        lab::UpstreamRecord::of("io.example/weather", "1.0.0", true)
            .with_packages(json!([{ "registryType": "npm", "identifier": "weather-mcp", "version": "1.0.0" }])),
        lab::UpstreamRecord::of("io.example/planner", "2.1.0", true),
    ];
    let upstream = lab::the_upstream(records).await;
    let dir = tempfile::tempdir().expect("the directory of the laboratory");
    let app = lab::the_app(&upstream, Arc::new(lab::MemoryCatalog::default()), &dir);

    // The synchronization leaves everything pending.
    let (status, body, _) = the_answer(
        app.clone(),
        "POST",
        "/api/v1/mcp/mirror/sync",
        Some("alice"),
        Some("{}"),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");

    // The queue is the worklist: both descriptors are pending, and each
    // entry carries the document of the manufacturer with its digest.
    let (status, body, _) = the_answer(
        app.clone(),
        "GET",
        "/api/v1/mcp/mirror/descriptors",
        Some("alice"),
        None,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let queue: Value = serde_json::from_str(&body).expect("the queue is a JSON document");
    assert_eq!(queue["metadata"]["count"], 2, "{body}");
    let entries = queue["descriptors"].as_array().expect("the entries");
    let weather = entries
        .iter()
        .find(|entry| entry["name"] == "io.example/weather")
        .expect("the weather descriptor is in the queue");
    assert_eq!(weather["approval"]["state"], "pending", "{body}");
    assert!(
        weather["document"].is_object(),
        "the document of the manufacturer is there for the inspection"
    );
    let digest = weather["provenance"]["document_digest"]
        .as_str()
        .expect("the digest of the document")
        .to_string();
    assert!(!digest.is_empty());

    // A reviewer that approves what it did not inspect is refused, and the
    // record stays pending.
    let (status, body, _) = the_answer(
        app.clone(),
        "PUT",
        "/api/v1/mcp/mirror/descriptors/io.example%2Fweather/versions/1.0.0",
        Some("alice"),
        Some(&json!({
            "decision": "approve",
            "expected_digest": "sha256:0000000000000000000000000000000000000000000000000000000000000000"
        }).to_string()),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    let (status, body, _) = the_answer(
        app.clone(),
        "GET",
        "/api/v1/mcp/mirror/descriptors",
        Some("alice"),
        None,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert!(body.contains("io.example/weather"), "{body}");

    // The decision bound to the digest that was inspected lands.
    let (status, body, _) = the_answer(
        app.clone(),
        "PUT",
        "/api/v1/mcp/mirror/descriptors/io.example%2Fweather/versions/1.0.0",
        Some("alice"),
        Some(&json!({
            "decision": "approve",
            "expected_digest": digest
        }).to_string()),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");

    // The queue no longer names the approved one; the private listing does.
    let (status, body, _) = the_answer(
        app.clone(),
        "GET",
        "/api/v1/mcp/mirror/descriptors",
        Some("alice"),
        None,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert!(!body.contains("io.example/weather"), "{body}");
    let (status, body, _) = the_answer(
        app,
        "GET",
        "/api/v1/mcp/mirror/servers",
        Some("alice"),
        None,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(body.contains("io.example/weather"), "{body}");
}

/// A caller without the administrative permission does not read the queue.
#[tokio::test]
async fn the_queue_is_administrative() {
    let records = vec![lab::UpstreamRecord::of("io.example/weather", "1.0.0", true)];
    let upstream = lab::the_upstream(records).await;
    let dir = tempfile::tempdir().expect("the directory of the laboratory");
    let app = lab::the_app(&upstream, Arc::new(lab::MemoryCatalog::default()), &dir);
    let (status, _, _) = the_answer(
        app,
        "GET",
        "/api/v1/mcp/mirror/descriptors",
        Some("bob"),
        None,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
}
