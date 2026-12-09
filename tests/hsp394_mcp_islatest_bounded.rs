//! HSP-394 (FIX-02): the `isLatest` of the listings speaks of the names
//! the page serves, and the work of one request is bounded.
//!
//! The rule the suite guards: `isLatest` is a statement about **the names
//! the answer serves**, not about the filter — a listing that does not ask
//! for the latest still says which of its rows is the latest one. And the
//! work of one request is bounded: a filter that matches nothing must not
//! walk the whole catalog; the walk of one request stops at a declared
//! budget of examined rows, and the cursor stays coherent when the budget
//! cuts the walk.
//!
//! The laboratory is the mirror lab's in-memory catalog, a directory of
//! blobs and no graph: the same wiring the pagination suite of HSP-387
//! measures its walk with.

mod support;

use std::collections::BTreeMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use async_trait::async_trait;
use axum::body::Body;
use axum::http::{Request, StatusCode};
use cedar_policy::Entities;
use hodei_artifacts_api::authorization::AuthorizerPort;
use hodei_authz::cedar::CedarAuthorizer;
use hodei_authz::hrn_mapper::HrnCedarMapper;
use hodei_authz::{
    AccountId, AuthenticationError, Credentials, PrincipalAuthenticator, PrincipalClaims,
    PrincipalId,
};
use hodei_catalog::mcp;
use hodei_catalog::mcp::mirror::MIRROR_REPOSITORY_KEY as MIRROR_KEY;
use hodei_catalog::{
    AssetDeletion, AssetRecord, BlobReference, CatalogError, CatalogPage, CatalogReader,
    CatalogSearch, CatalogWriter, MutableTag, PackageCoordinates, PackageVersion, Publication,
    PublishOutcome, ReferrerRecord, RepositoryConfig, RepositoryFormat,
};
use hodei_evidence::domain::content::ContentDigest;
use hodei_hub::blob::{BlobStore, FileBlobStore};
use hodei_policies::build_schema::error::BuildSchemaError;
use hodei_policies::build_schema::ports::SchemaStoragePort;
use serde_json::Value;
use support::mcp_mirror_lab::{
    ACCOUNT, MemoryCatalog, PUBLIC_BASE_URL, cedar, request, the_app_with_option,
};
use tower::ServiceExt;

/// The key of the metadata of the contract, where `isLatest` lives.
const REGISTRY_META: &str = "io.modelcontextprotocol.registry/official";

/// The answer of a request of the laboratory, as JSON.
async fn the_answer(app: axum::Router, request: Request<Body>) -> (StatusCode, Value) {
    let response = app.oneshot(request).await.expect("the response");
    let status = response.status();
    let bytes = axum::body::to_bytes(response.into_body(), 16 * 1024 * 1024)
        .await
        .expect("the body");
    let document = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
    (status, document)
}

/// The listing of the private registry.
async fn the_private_listing(app: &axum::Router, query: &str) -> (StatusCode, Value) {
    the_answer(
        app.clone(),
        request(
            "GET",
            &format!("/v0.1/servers?{query}"),
            Some("alice"),
            None,
        ),
    )
    .await
}

/// The `isLatest` of every server of a listing, by `name@version`.
fn the_is_latest_map(listing: &Value) -> Vec<(String, bool)> {
    listing["servers"]
        .as_array()
        .expect("the listing carries the servers")
        .iter()
        .map(|item| {
            let name = item["server"]["name"].as_str().expect("the name");
            let version = item["server"]["version"].as_str().expect("the version");
            let is_latest = item["_meta"][REGISTRY_META]["isLatest"]
                .as_bool()
                .expect("the isLatest mark of the contract");
            (format!("{name}@{version}"), is_latest)
        })
        .collect()
}

/// The laboratory: the registry of the account declared and the three
/// descriptors of the provocation published, with their documents stored
/// (the listing reads the documents of the records it serves).
///
/// The corpus is the trap of the dialect: `acme/alpha` holds **two**
/// versions, and `2.0.0` sorts **after** `1.0.0` as text, so the first row
/// of the name is not its latest one.
async fn the_lab() -> (axum::Router, Arc<MemoryCatalog>, tempfile::TempDir) {
    let dir = tempfile::tempdir().expect("the directory of the laboratory");
    let store =
        Arc::new(hodei_hub::blob::FileBlobStore::new(dir.path().join("cas")).expect("the store"));
    let catalog = Arc::new(MemoryCatalog::default());
    catalog.add_repository(ACCOUNT, mcp::REGISTRY_REPOSITORY_KEY, RepositoryFormat::Raw);
    for (name, version) in [
        ("acme/alpha", "1.0.0"),
        ("acme/alpha", "2.0.0"),
        ("acme/beta", "1.0.0"),
    ] {
        let parsed = mcp::ServerName::parse(name).expect("the name of the seed");
        let document = serde_json::json!({
            "$schema": "https://static.modelcontextprotocol.io/schemas/2025-12-11/server.schema.json",
            "name": name,
            "description": format!("the server {name} of the seed"),
            "version": version,
        });
        let bytes = serde_json::to_vec(&document).expect("the document is written");
        let digest = store.put(&bytes).await.expect("the document is stored");
        catalog
            .publish(
                ACCOUNT,
                Publication {
                    repository: mcp::REGISTRY_REPOSITORY_KEY.to_string(),
                    asset_path: mcp::asset_path(parsed.namespace(), parsed.name(), version),
                    coordinates: PackageCoordinates {
                        package_name: name.to_string(),
                        package_version: version.to_string(),
                    },
                    digest,
                    size_bytes: bytes.len() as u64,
                    tags: Vec::new(),
                    actor: "the laboratory".to_string(),
                    correlation_id: String::new(),
                    overwrite: false,
                    precondition: None,
                    subject: None,
                },
            )
            .await
            .expect("the descriptor is seeded");
    }
    let app = the_app_with_option(None, catalog.clone(), &dir, cedar());
    (app, catalog, dir)
}

/// The ordinary listing — no `version` filter — marks `isLatest` over the
/// **names the page serves**: `alpha@2.0.0` is the latest of its name even
/// though the filter of the request never asked for it, and `alpha@1.0.0`
/// is not, though it is the first row of its name.
///
/// HSP-394 (F03): the walk only filled the latest map when the query asked
/// `version=latest`, so the ordinary listing answered `isLatest: false`
/// for **every** row, whatever it served.
#[tokio::test]
async fn the_ordinary_listing_marks_is_latest_over_the_names_it_serves() {
    let (app, _catalog, _dir) = the_lab().await;
    let (status, listing) = the_private_listing(&app, "limit=50").await;
    assert_eq!(
        status,
        StatusCode::OK,
        "the ordinary listing answers: {listing}"
    );
    assert_eq!(
        the_is_latest_map(&listing),
        vec![
            ("acme/alpha@1.0.0".to_string(), false),
            ("acme/alpha@2.0.0".to_string(), true),
            ("acme/beta@1.0.0".to_string(), true),
        ],
        "isLatest speaks of the names the page serves: {listing}"
    );
}

/// An exact `version` filter keeps the mark honest: the row it serves says
/// whether it is the latest of **its name**, not whether it matched the
/// filter.
///
/// HSP-394 (F03): with `version=2.0.0` the map stayed empty and the row
/// that is the latest of its name answered `isLatest: false`.
#[tokio::test]
async fn the_exact_version_filter_keeps_is_latest_honest() {
    let (app, _catalog, _dir) = the_lab().await;
    let (status, listing) = the_private_listing(&app, "version=2.0.0").await;
    assert_eq!(
        status,
        StatusCode::OK,
        "the filtered listing answers: {listing}"
    );
    assert_eq!(
        the_is_latest_map(&listing),
        vec![("acme/alpha@2.0.0".to_string(), true)],
        "the exact version filter does not silence the mark: {listing}"
    );
}

/// The `version=latest` filter and the endpoint of versions keep the
/// dialect they had: the guard of the contract the fix must not disturb
/// (HSP-394 AC #2).
#[tokio::test]
async fn the_latest_filter_and_the_versions_endpoint_keep_their_dialect() {
    let (app, _catalog, _dir) = the_lab().await;
    let (status, listing) = the_private_listing(&app, "version=latest").await;
    assert_eq!(
        status,
        StatusCode::OK,
        "the latest listing answers: {listing}"
    );
    assert_eq!(
        the_is_latest_map(&listing),
        vec![
            ("acme/alpha@2.0.0".to_string(), true),
            ("acme/beta@1.0.0".to_string(), true),
        ],
        "the latest filter serves the latest of every name: {listing}"
    );
    let (status, versions) = the_answer(
        app.clone(),
        request(
            "GET",
            "/v0.1/servers/acme%2Falpha/versions",
            Some("alice"),
            None,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "the versions answer: {versions}");
    let versions_list = versions["servers"]
        .as_array()
        .expect("the versions carry the servers");
    let ordered: Vec<&str> = versions_list
        .iter()
        .map(|item| item["server"]["version"].as_str().expect("the version"))
        .collect();
    assert_eq!(
        ordered,
        vec!["2.0.0", "1.0.0"],
        "the versions of one server, by the moment of the publication: {versions}"
    );
    let marks = the_is_latest_map(&versions);
    assert_eq!(
        marks,
        vec![
            ("acme/alpha@2.0.0".to_string(), true),
            ("acme/alpha@1.0.0".to_string(), false),
        ],
        "the endpoint of versions keeps its own mark: {versions}"
    );
}

// ---------------------------------------------------------------------------
// The bounded walk: the budget of one request, and the cursor that keeps
// the rest reachable
// ---------------------------------------------------------------------------

use hodei_catalog::mcp as catalog_mcp;

/// The factor the walk's budget is declared with: the rows one request may
/// examine, as a multiple of the page it serves. It is the number the
/// assertions of this suite hold the handler to; the production constant
/// lives in the handler (`THE_WALK_FACTOR`), and a change to one is a
/// change to the other.
const THE_WALK_FACTOR: usize = 50;

/// The budget of the walk of one request, in rows examined.
fn the_walk_budget(limit: usize) -> usize {
    THE_WALK_FACTOR * limit.max(1)
}

/// A catalog that counts the rows of the listing reads it serves.
///
/// The count is the number the assertions hold the handler to: "one
/// request examined at most its budget" is a number and not a hope. The
/// bound of every case is written next to its assertion, with the slack of
/// its window frictions.
struct ListingProbe {
    /// The catalog of the laboratory, as the other suites know it.
    inner: Arc<MemoryCatalog>,
    /// The rows handed out by the listing reads, since the last mark.
    rows_served: AtomicUsize,
    /// The reads of one exact asset (the read of a path), since the last
    /// mark.
    asset_reads: AtomicUsize,
    /// The reads of one package by its canonical key, since the last mark.
    package_reads: AtomicUsize,
    /// The rows handed out by the listing reads, by repository, since the
    /// last mark: the budget of a request is split among the members of
    /// a group, and the share of every member is a number of rows.
    rows_by_repository: std::sync::Mutex<BTreeMap<String, usize>>,
}

impl ListingProbe {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            inner: Arc::new(MemoryCatalog::default()),
            rows_served: AtomicUsize::new(0),
            asset_reads: AtomicUsize::new(0),
            package_reads: AtomicUsize::new(0),
            rows_by_repository: std::sync::Mutex::new(BTreeMap::new()),
        })
    }

    /// Marks the counter, before a request.
    fn mark(&self) {
        self.rows_served.store(0, Ordering::SeqCst);
        self.asset_reads.store(0, Ordering::SeqCst);
        self.package_reads.store(0, Ordering::SeqCst);
        self.rows_by_repository
            .lock()
            .expect("the lock of the rows")
            .clear();
    }

    /// The rows the catalog handed to the handler since the mark.
    fn rows_served(&self) -> usize {
        self.rows_served.load(Ordering::SeqCst)
    }

    /// The rows the catalog handed to the handler for one repository since
    /// the mark.
    fn rows_of(&self, repository: &str) -> usize {
        self.rows_by_repository
            .lock()
            .expect("the lock of the rows")
            .get(repository)
            .copied()
            .unwrap_or(0)
    }

    /// The reads of one exact asset since the mark.
    fn asset_reads(&self) -> usize {
        self.asset_reads.load(Ordering::SeqCst)
    }

    /// The reads of one package by its canonical key since the mark.
    fn package_reads(&self) -> usize {
        self.package_reads.load(Ordering::SeqCst)
    }

    /// The count of a listing read, recorded.
    fn count(&self, repository: &str, rows: usize) {
        self.rows_served.fetch_add(rows, Ordering::SeqCst);
        *self
            .rows_by_repository
            .lock()
            .expect("the lock of the rows")
            .entry(repository.to_string())
            .or_default() += rows;
    }
}

#[async_trait]
impl CatalogReader for ListingProbe {
    async fn repository(
        &self,
        principal_account: &str,
        repo_key: &str,
    ) -> Result<hodei_catalog::RepositoryDescriptor, CatalogError> {
        self.inner.repository(principal_account, repo_key).await
    }

    async fn assets_under(
        &self,
        principal_account: &str,
        repository: &str,
        prefix: &str,
    ) -> Result<Vec<AssetRecord>, CatalogError> {
        let assets = self
            .inner
            .assets_under(principal_account, repository, prefix)
            .await?;
        self.count(repository, assets.len());
        Ok(assets)
    }

    async fn assets_page(
        &self,
        principal_account: &str,
        repository: &str,
        prefix: &str,
        after: Option<(&str, &str)>,
        limit: usize,
    ) -> Result<CatalogPage, CatalogError> {
        let page = self
            .inner
            .assets_page(principal_account, repository, prefix, after, limit)
            .await?;
        self.count(repository, page.items.len());
        Ok(page)
    }

    async fn assets_of_package(
        &self,
        principal_account: &str,
        repository: &str,
        prefix: &str,
        package_name: &str,
    ) -> Result<Vec<AssetRecord>, CatalogError> {
        let assets = self
            .inner
            .assets_of_package(principal_account, repository, prefix, package_name)
            .await?;
        self.count(repository, assets.len());
        self.package_reads.fetch_add(1, Ordering::SeqCst);
        Ok(assets)
    }

    async fn asset(
        &self,
        principal_account: &str,
        repository: &str,
        asset_path: &str,
    ) -> Result<AssetRecord, CatalogError> {
        self.asset_reads.fetch_add(1, Ordering::SeqCst);
        self.inner
            .asset(principal_account, repository, asset_path)
            .await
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
        self.inner
            .tag(principal_account, repository, tag_name)
            .await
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
        self.inner
            .referrers(principal_account, repository, subject)
            .await
    }
}

#[async_trait]
impl CatalogWriter for ListingProbe {
    async fn create_repository(
        &self,
        principal_account: &str,
        descriptor: hodei_catalog::RepositoryDescriptor,
    ) -> Result<hodei_catalog::RepositoryDescriptor, CatalogError> {
        self.inner
            .create_repository(principal_account, descriptor)
            .await
    }

    async fn update_config(
        &self,
        principal_account: &str,
        repo_key: &str,
        config: RepositoryConfig,
    ) -> Result<hodei_catalog::RepositoryDescriptor, CatalogError> {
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
            .delete_asset(
                principal_account,
                repository,
                asset_path,
                actor,
                correlation_id,
            )
            .await
    }
}

#[async_trait]
impl CatalogSearch for ListingProbe {
    async fn repositories(
        &self,
        principal_account: &str,
    ) -> Result<Vec<hodei_catalog::RepositoryDescriptor>, CatalogError> {
        self.inner.repositories(principal_account).await
    }

    async fn search(
        &self,
        principal_account: &str,
        repositories: &[hodei_catalog::RepositoryDescriptor],
        query: &hodei_catalog::SearchQuery,
    ) -> Result<hodei_catalog::SearchPage, CatalogError> {
        self.inner
            .search(principal_account, repositories, query)
            .await
    }
}

/// Alice reaches the administrative surface and reads every repository of
/// her account.
fn cedar_of_the_probe() -> Arc<dyn AuthorizerPort> {
    Arc::new(hodei_artifacts_api::authorization::SharedAuthorizer::new(
        Arc::new(
            CedarAuthorizer::from_policies_unchecked(
                r#"permit(
                principal == Iam::User::"hrn:hodei:iam::acme:User/alice",
                action in [Admin::Action::"AccessAdminApi", Artifacts::Action::"CreateRepository", Artifacts::Action::"DownloadAsset"],
                resource
            );"#,
                Entities::empty(),
                Arc::new(HrnCedarMapper),
            )
            .expect("the authorizer of the laboratory"),
        ),
    ))
}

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
        _schema_id: &str,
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

/// The policy adapter the composition does not use in this suite.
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
    async fn delete(
        &self,
        _policy_id: &str,
    ) -> Result<(), hodei_iam::features::delete_policy::error::DeletePolicyError> {
        Err(
            hodei_iam::features::delete_policy::error::DeletePolicyError::PolicyNotFound(
                "stub".into(),
            ),
        )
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

/// Alice, the one principal of the laboratory.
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
        if token != "alice" {
            return Err(AuthenticationError::InvalidCredentials);
        }
        Ok(PrincipalClaims::new(
            PrincipalId::new(format!("hrn:hodei:iam::{ACCOUNT}:User/alice")).unwrap(),
            AccountId::new(ACCOUNT).unwrap(),
        ))
    }
}

/// The application of the laboratory with the probe as the catalog.
fn the_probed_app(probe: Arc<ListingProbe>, store: Arc<FileBlobStore>) -> axum::Router {
    let root = hodei_artifacts_api::composition_root::CompositionRoot::production(
        Arc::new(StubSchemaStorage),
        Arc::new(StubPolicyAdapter),
    );
    let state =
        hodei_artifacts_api::app_state::AppState::from_composition_root("test".to_string(), root)
            .with_authorization(cedar_of_the_probe())
            .with_authenticator(Arc::new(TestAuthenticator))
            .with_catalog(probe.clone(), probe.clone())
            .with_catalog_search(probe)
            .with_content_store(store)
            .with_public_url(
                hodei_artifacts_api::public_url::PublicUrl::of(Some(PUBLIC_BASE_URL), &[])
                    .expect("the public address of the laboratory"),
            );
    let mut config = hodei_artifacts_api::AppConfig::default();
    config.security.admin_api_enabled = true;
    config.security.raw_api_enabled = true;
    config.public_url.public_base_url = Some(PUBLIC_BASE_URL.to_string());
    hodei_artifacts_api::router::build_router(state, &config)
}

/// The name of the i-th server of a big corpus: three digits, so the text
/// order and the number order are the same order.
fn a_big_name(index: usize) -> String {
    format!("acme/big-{index:05}")
}

/// Publishes one descriptor of the private registry, straight into the
/// catalog. The document is stored when `stored` says so: the seeds the
/// walk never serves carry a digest without bytes.
async fn seed_a_descriptor(
    catalog: &MemoryCatalog,
    store: Option<&FileBlobStore>,
    name: &str,
    version: &str,
) {
    let parsed = mcp::ServerName::parse(name).expect("the name of the seed");
    let document = serde_json::json!({
        "$schema": "https://static.modelcontextprotocol.io/schemas/2025-12-11/server.schema.json",
        "name": name,
        "description": format!("the server {name} of the seed"),
        "version": version,
    });
    let bytes = serde_json::to_vec(&document).expect("the document is written");
    let digest = match store {
        Some(store) => store.put(&bytes).await.expect("the document is stored"),
        None => ContentDigest::sha256(format!("hsp394-not-stored:{name}@{version}")),
    };
    catalog
        .publish(
            ACCOUNT,
            Publication {
                repository: mcp::REGISTRY_REPOSITORY_KEY.to_string(),
                asset_path: mcp::asset_path(parsed.namespace(), parsed.name(), version),
                coordinates: PackageCoordinates {
                    package_name: name.to_string(),
                    package_version: version.to_string(),
                },
                digest,
                size_bytes: bytes.len() as u64,
                tags: Vec::new(),
                actor: "the laboratory".to_string(),
                correlation_id: String::new(),
                overwrite: false,
                precondition: None,
                subject: None,
            },
        )
        .await
        .expect("the descriptor is seeded");
}

/// Publishes the document of the manufacturer of a mirrored descriptor.
/// The bytes are stored when the store is given: a document whose record is
/// missing is the flood the budget exists for, and its bytes are never
/// read.
async fn seed_a_mirror_document(
    catalog: &MemoryCatalog,
    store: Option<&FileBlobStore>,
    name: &str,
    version: &str,
) -> ContentDigest {
    let parsed = mcp::ServerName::parse(name).expect("the name of the seed");
    let document = serde_json::json!({
        "$schema": "https://static.modelcontextprotocol.io/schemas/2025-12-11/server.schema.json",
        "name": name,
        "description": format!("the mirrored server {name} of the seed"),
        "version": version,
    });
    let bytes = serde_json::to_vec(&document).expect("the document is written");
    let digest = match store {
        Some(store) => store.put(&bytes).await.expect("the document is stored"),
        None => ContentDigest::sha256(format!("hsp394-unstored-document:{}@{}", name, version)),
    };
    catalog
        .publish(
            ACCOUNT,
            Publication {
                repository: MIRROR_KEY.to_string(),
                asset_path: catalog_mcp::mirror::document_path(
                    parsed.namespace(),
                    parsed.name(),
                    version,
                ),
                coordinates: PackageCoordinates {
                    package_name: name.to_string(),
                    package_version: version.to_string(),
                },
                digest: digest.clone(),
                size_bytes: bytes.len() as u64,
                tags: Vec::new(),
                actor: "the laboratory".to_string(),
                correlation_id: String::new(),
                overwrite: false,
                precondition: None,
                subject: None,
            },
        )
        .await
        .expect("the mirror document is seeded");
    digest
}

/// Publishes one record of the mirror, straight into the catalog: approved,
/// active and fresh, the state of a record the listing serves.
async fn seed_a_mirror_record(
    catalog: &MemoryCatalog,
    store: &FileBlobStore,
    name: &str,
    version: &str,
    document_digest: ContentDigest,
) {
    use catalog_mcp::mirror::{Approval, MirrorRecord, Provenance, UpstreamStatus};
    let parsed = mcp::ServerName::parse(name).expect("the name of the seed");
    let moment = chrono::TimeZone::with_ymd_and_hms(&chrono::Utc, 2026, 12, 1, 12, 0, 0).unwrap();
    let record = MirrorRecord {
        name: name.to_string(),
        version: version.to_string(),
        provenance: Provenance {
            upstream_id: "official".to_string(),
            upstream_base: "https://registry.modelcontextprotocol.io/".to_string(),
            status: UpstreamStatus::Active,
            status_message: None,
            published_at: Some(moment),
            is_latest: true,
            upstream_updated_at: Some(moment),
            retrieved_at: moment,
            document_digest: document_digest.value.clone(),
        },
        approval: Approval::Approved {
            by: "alice".to_string(),
            at: moment,
        },
        packages: Vec::new(),
        valid_until: None,
    };
    let bytes = serde_json::to_vec(&record).expect("the record is written");
    let digest = store.put(&bytes).await.expect("the record is stored");
    catalog
        .publish(
            ACCOUNT,
            Publication {
                repository: MIRROR_KEY.to_string(),
                asset_path: catalog_mcp::mirror::record_path(
                    parsed.namespace(),
                    parsed.name(),
                    version,
                ),
                coordinates: PackageCoordinates {
                    package_name: format!("{name}#record"),
                    package_version: digest.value.clone(),
                },
                digest,
                size_bytes: bytes.len() as u64,
                tags: Vec::new(),
                actor: "the laboratory".to_string(),
                correlation_id: String::new(),
                overwrite: false,
                precondition: None,
                subject: None,
            },
        )
        .await
        .expect("the mirror record is seeded");
}

/// The cursor the metadata names, if it names one.
fn the_next_cursor(listing: &Value) -> Option<String> {
    listing["metadata"]["nextCursor"]
        .as_str()
        .map(str::to_string)
}

/// The names of the servers of a listing, in the order they came.
fn the_names(listing: &Value) -> Vec<String> {
    listing["servers"]
        .as_array()
        .expect("the listing carries the servers")
        .iter()
        .map(|item| {
            item["server"]["name"]
                .as_str()
                .expect("the name of the server")
                .to_string()
        })
        .collect()
}

/// The names of the records of a mirror listing, in the order they came.
fn the_mirror_names(listing: &Value) -> Vec<String> {
    listing["servers"]
        .as_array()
        .expect("the listing carries the records")
        .iter()
        .map(|item| {
            item["name"]
                .as_str()
                .expect("the name of the record")
                .to_string()
        })
        .collect()
}

/// A search that matches nothing stops at the budget of the request: the
/// catalog hands the handler a bounded number of rows — not the whole
/// corpus — and the answer names the cursor that follows the last row the
/// walk examined, so the rest of the catalog stays reachable, request by
/// request.
///
/// HSP-394 (F04): the walk examined every row of the catalog to answer an
/// empty page, and the answer named no continuation for it.
#[tokio::test]
async fn a_search_that_matches_nothing_stops_at_the_budget_and_names_the_frontier() {
    let dir = tempfile::tempdir().expect("the directory of the laboratory");
    let store = Arc::new(FileBlobStore::new(dir.path().join("cas")).expect("the store"));
    let probe = ListingProbe::new();
    probe
        .inner
        .add_repository(ACCOUNT, mcp::REGISTRY_REPOSITORY_KEY, RepositoryFormat::Raw);
    let corpus = 2_000usize;
    for index in 0..corpus {
        seed_a_descriptor(&probe.inner, None, &a_big_name(index), "1.0.0").await;
    }
    let app = the_probed_app(probe.clone(), store);

    let budget = the_walk_budget(20);
    // The first request: an empty page, the frontier named, and a bounded
    // number of rows examined. The slack is the friction of the windows
    // (the rows of the boundary a window may hold when the budget lands
    // inside it).
    probe.mark();
    let (status, listing) = the_private_listing(&app, "search=zzz-nothing&limit=20").await;
    assert_eq!(
        status,
        StatusCode::OK,
        "the empty search answers: {listing}"
    );
    assert!(
        the_names(&listing).is_empty(),
        "the search matches nothing: {listing}"
    );
    assert_eq!(
        listing["metadata"]["count"], 0,
        "the page is empty: {listing}"
    );
    let cursor = the_next_cursor(&listing)
        .expect("the budget cut the walk before the catalog ended: the frontier is named");
    let bound = budget + 200;
    assert!(
        probe.rows_served() <= bound,
        "one request examines its budget, not the corpus: the catalog handed {} rows (bound {bound})",
        probe.rows_served()
    );

    // The walk follows the frontier and ends: the cursor is coherent, so
    // every request advances and the whole catalog is amortized over a
    // handful of requests.
    let mut requests = 1;
    let mut query = format!("search=zzz-nothing&limit=20&cursor={cursor}");
    loop {
        probe.mark();
        let (status, following) = the_private_listing(&app, &query).await;
        assert_eq!(status, StatusCode::OK, "the page answers: {following}");
        requests += 1;
        assert!(
            probe.rows_served() <= bound,
            "every request examines its budget: the catalog handed {} rows (bound {bound})",
            probe.rows_served()
        );
        let Some(cursor) = the_next_cursor(&following) else {
            break;
        };
        query = format!("search=zzz-nothing&limit=20&cursor={cursor}");
        assert!(
            requests < 10,
            "the walk of {corpus} rows ends within the budget per request"
        );
    }
    assert!(
        requests <= corpus / budget + 4,
        "the catalog is amortized over {requests} requests, one budget at a time"
    );
}

/// A walk cut by the budget finds every row that matches exactly once: the
/// cursor names the identity of the last row examined, so the page that
/// follows it starts strictly behind it and no row is repeated or skipped,
/// whatever the cut landed on.
#[tokio::test]
async fn a_walk_cut_by_the_budget_finds_every_match_exactly_once() {
    let dir = tempfile::tempdir().expect("the directory of the laboratory");
    let store = Arc::new(FileBlobStore::new(dir.path().join("cas")).expect("the store"));
    let probe = ListingProbe::new();
    probe
        .inner
        .add_repository(ACCOUNT, mcp::REGISTRY_REPOSITORY_KEY, RepositoryFormat::Raw);
    let corpus = 2_000usize;
    for index in 0..corpus {
        seed_a_descriptor(&probe.inner, None, &a_big_name(index), "1.0.0").await;
    }
    // The one row the search matches, at the **end** of the identity
    // order (every `big-*` name sorts before `middle-*`), with its
    // document stored: the page that serves it reads it. The walk reaches
    // it on the last pages, after the budget has cut several times; a
    // lost or a repeated match shows in the walked list.
    seed_a_descriptor(
        &probe.inner,
        Some(store.as_ref()),
        "acme/middle-01000",
        "1.0.0",
    )
    .await;
    let app = the_probed_app(probe.clone(), store);

    let budget = the_walk_budget(20);
    let bound = budget + 200;
    let mut walked: Vec<String> = Vec::new();
    let mut query = "search=middle-01000&limit=20".to_string();
    let mut requests = 0;
    loop {
        probe.mark();
        let (status, listing) = the_private_listing(&app, &query).await;
        assert_eq!(status, StatusCode::OK, "the page answers: {listing}");
        requests += 1;
        assert!(
            probe.rows_served() <= bound,
            "every request examines its budget: the catalog handed {} rows (bound {bound})",
            probe.rows_served()
        );
        walked.extend(the_names(&listing));
        let Some(cursor) = the_next_cursor(&listing) else {
            break;
        };
        query = format!("search=middle-01000&limit=20&cursor={cursor}");
        assert!(requests < 12, "the walk of {corpus} rows ends");
    }
    assert_eq!(
        walked,
        vec!["acme/middle-01000".to_string()],
        "the matched row comes exactly once, wherever the budget cut: {walked:?}"
    );
    assert!(
        requests <= corpus / budget + 4,
        "the walk ended in {requests} requests"
    );
}

/// The listing of the mirror stops at the budget of the request: a mirror
/// flooded with documents whose record is missing cannot make one request
/// read the whole mirror, and the cursor it names keeps the rest reachable.
///
/// HSP-394 (F04): one window walked the whole mirror when the rows behind
/// it were not servable, whatever the page asked for.
#[tokio::test]
async fn the_mirror_listing_stops_at_the_budget_and_names_the_frontier() {
    let dir = tempfile::tempdir().expect("the directory of the laboratory");
    let store = Arc::new(FileBlobStore::new(dir.path().join("cas")).expect("the store"));
    let probe = ListingProbe::new();
    probe
        .inner
        .add_repository(ACCOUNT, MIRROR_KEY, RepositoryFormat::Raw);
    // The flood: documents of the manufacturer whose record is missing.
    // The walk examines them and leaves them behind; the budget exists so
    // that the examination of one request is bounded.
    let flood = 1_500usize;
    for index in 0..flood {
        seed_a_mirror_document(&probe.inner, None, &a_big_name(index), "1.0.0").await;
    }
    // The five descriptors the mirror really promises, at the end of the
    // identity order, with their documents and their records.
    let promised = 5usize;
    for index in 0..promised {
        let name = format!("acme/promised-{index:05}");
        let digest =
            seed_a_mirror_document(&probe.inner, Some(store.as_ref()), &name, "1.0.0").await;
        seed_a_mirror_record(&probe.inner, &store, &name, "1.0.0", digest).await;
    }
    let app = the_probed_app(probe.clone(), store);

    let budget = the_walk_budget(20);
    let bound = budget + 200;
    let mut walked: Vec<String> = Vec::new();
    let mut query = "limit=20".to_string();
    let mut requests = 0;
    loop {
        probe.mark();
        let (status, listing) = the_answer(
            app.clone(),
            request(
                "GET",
                &format!("/api/v1/mcp/mirror/servers?{query}"),
                Some("alice"),
                None,
            ),
        )
        .await;
        assert_eq!(
            status,
            StatusCode::OK,
            "the page of the mirror answers: {listing}"
        );
        requests += 1;
        assert!(
            probe.rows_served() <= bound,
            "every request examines its budget: the catalog handed {} rows (bound {bound})",
            probe.rows_served()
        );
        walked.extend(the_mirror_names(&listing));
        let Some(cursor) = the_next_cursor(&listing) else {
            break;
        };
        query = format!("limit=20&cursor={cursor}");
        assert!(requests < 10, "the walk of the mirror ends");
    }
    let expected: Vec<String> = (0..promised)
        .map(|index| format!("acme/promised-{index:05}"))
        .collect();
    assert_eq!(
        walked, expected,
        "the walk serves the descriptors the mirror promises, exactly once, whatever the cut: {walked:?}"
    );
}

/// The page of the group stops at the budget of the request, and the
/// collisions of every coordinate the walk composed are recorded before
/// the cut: the walk stops on the boundary of an identity, never in the
/// middle of one.
#[tokio::test]
async fn the_group_page_stops_at_the_budget_and_keeps_the_walk_coherent() {
    let dir = tempfile::tempdir().expect("the directory of the laboratory");
    let store = Arc::new(FileBlobStore::new(dir.path().join("cas")).expect("the store"));
    let probe = ListingProbe::new();
    probe
        .inner
        .add_repository(ACCOUNT, mcp::REGISTRY_REPOSITORY_KEY, RepositoryFormat::Raw);
    probe
        .inner
        .add_repository(ACCOUNT, MIRROR_KEY, RepositoryFormat::Raw);
    let private_corpus = 2_000usize;
    for index in 0..private_corpus {
        seed_a_descriptor(&probe.inner, None, &a_big_name(index), "1.0.0").await;
    }
    let mirror_corpus = 2_000usize;
    for index in 0..mirror_corpus {
        let name = format!("io.mirror/small-{index:04}");
        let digest =
            seed_a_mirror_document(&probe.inner, Some(store.as_ref()), &name, "1.0.0").await;
        seed_a_mirror_record(&probe.inner, &store, &name, "1.0.0", digest).await;
    }
    let app = the_probed_app(probe.clone(), store);
    let group_body = serde_json::json!({
        "name": "mcp-group",
        "format": "raw",
        "mode": "group",
        "settings": { "group": { "members": [mcp::REGISTRY_REPOSITORY_KEY, MIRROR_KEY] } }
    })
    .to_string();
    let (status, _) = the_answer(
        app.clone(),
        request(
            "POST",
            "/api/v1/catalog/repositories",
            Some("alice"),
            Some(&group_body),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "the group is declared");

    let budget = the_walk_budget(20);
    // The rows one request may hand: the budget of the request, plus the
    // **small declared slack of the frontier** — the window that was
    // walking when the budget was spent, and the rows its members held
    // behind the cut. The refills of the members pay the same budget, so
    // there is no extra allowance for them.
    let bound = budget + 150;
    let mut query = "catalog=mcp-group&search=zzz-nothing&limit=20".to_string();
    let mut requests = 0;
    loop {
        probe.mark();
        let (status, listing) = the_private_listing(&app, &query).await;
        assert_eq!(
            status,
            StatusCode::OK,
            "the page of the group answers: {listing}"
        );
        requests += 1;
        assert!(
            probe.rows_served() <= bound,
            "every request of the group examines its budget: the catalog handed {} rows (bound {bound})",
            probe.rows_served()
        );
        let Some(cursor) = the_next_cursor(&listing) else {
            break;
        };
        query = format!("catalog=mcp-group&search=zzz-nothing&limit=20&cursor={cursor}");
        assert!(requests < 12, "the walk of the group ends");
    }
    assert!(
        requests <= (private_corpus + mirror_corpus) / budget + 6,
        "the group is amortized over {requests} requests, one budget at a time"
    );
}

/// The **refills** of the group's member windows pay the budget of the
/// request: without allowance there is no pull. A member flooded with rows
/// that yield no records cannot make one request read its whole catalog,
/// pull by pull — the pull that finds the budget spent is the last one,
/// and the cursor names the frontier the walk stands at.
///
/// HSP-394 (P3): the refill loop re-armed its own allowance on every
/// pull, so a flooded member was walked to its end in bounded chunks —
/// the request examined its whole member catalog whatever the declared
/// budget said.
#[tokio::test]
async fn the_group_refill_pays_the_budget_of_the_request() {
    let dir = tempfile::tempdir().expect("the directory of the laboratory");
    let store = Arc::new(FileBlobStore::new(dir.path().join("cas")).expect("the store"));
    let probe = ListingProbe::new();
    probe
        .inner
        .add_repository(ACCOUNT, mcp::REGISTRY_REPOSITORY_KEY, RepositoryFormat::Raw);
    probe
        .inner
        .add_repository(ACCOUNT, MIRROR_KEY, RepositoryFormat::Raw);
    // The private member: a small servable corpus the walk composes, one
    // page of it per request while the flooded member keeps the budget
    // spent.
    let private_corpus = 100usize;
    for index in 0..private_corpus {
        seed_a_descriptor(&probe.inner, None, &a_big_name(index), "1.0.0").await;
    }
    // The mirror member: a flood of documents whose record is missing.
    // Every pull examines rows and hands no record; the flood is bigger
    // than the budget, so the pre-fix refill walked it member-whole.
    let flood = 1_500usize;
    for index in 0..flood {
        seed_a_mirror_document(
            &probe.inner,
            None,
            &format!("io.mirror/flood-{index:05}"),
            "1.0.0",
        )
        .await;
    }
    let app = the_probed_app(probe.clone(), store);
    let group_body = serde_json::json!({
        "name": "mcp-group",
        "format": "raw",
        "mode": "group",
        "settings": { "group": { "members": [mcp::REGISTRY_REPOSITORY_KEY, MIRROR_KEY] } }
    })
    .to_string();
    let (status, _) = the_answer(
        app.clone(),
        request(
            "POST",
            "/api/v1/catalog/repositories",
            Some("alice"),
            Some(&group_body),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "the group is declared");

    let budget = the_walk_budget(20);
    // The budget of the request, plus the small declared slack of the
    // frontier (the window that was walking when the budget was spent).
    let bound = budget + 150;
    let mut query = "catalog=mcp-group&search=zzz-nothing&limit=20".to_string();
    let mut requests = 0;
    loop {
        probe.mark();
        let (status, listing) = the_private_listing(&app, &query).await;
        assert_eq!(
            status,
            StatusCode::OK,
            "the page of the group answers: {listing}"
        );
        requests += 1;
        assert!(
            probe.rows_served() <= bound,
            "every request of the group pays its budget, refills included: the catalog handed {} rows (bound {bound})",
            probe.rows_served()
        );
        let Some(cursor) = the_next_cursor(&listing) else {
            break;
        };
        query = format!("catalog=mcp-group&search=zzz-nothing&limit=20&cursor={cursor}");
        assert!(requests < 10, "the walk of the flooded group ends");
    }
    // The shape of the walk: while the cursor crosses the private member,
    // every request composes one page of it and re-pays one budget for
    // the flooded member's pull (private_corpus / limit requests); once
    // the cursor stands on the flood, every request advances one budget
    // of it (flood / budget requests), and the last page ends the walk.
    let expected_requests = private_corpus / 20 + flood / budget + 2;
    assert!(
        requests <= expected_requests,
        "the flooded member is amortized over {requests} requests (expected at most {expected_requests})"
    );
}

/// The companion records of one name are read **grouped**: the documents of
/// one name that land in one window share their records, and the records
/// of the name are one read by the canonical key of the package — not one
/// read of a path per version. The queries the listing pays are the ones
/// the grouping reduces.
///
/// HSP-394 (F04): the walk read the companion record of every document
/// row at its exact path, one read of a path per version of the name.
#[tokio::test]
async fn the_companion_records_of_one_name_are_read_grouped() {
    let dir = tempfile::tempdir().expect("the directory of the laboratory");
    let store = Arc::new(FileBlobStore::new(dir.path().join("cas")).expect("the store"));
    let probe = ListingProbe::new();
    probe
        .inner
        .add_repository(ACCOUNT, MIRROR_KEY, RepositoryFormat::Raw);
    // Two names with three versions each: the six documents land in one
    // window, and every name holds more than one row of it.
    for name in ["io.mirror/first", "io.mirror/second"] {
        for version in ["1.0.0", "1.1.0", "2.0.0"] {
            let digest =
                seed_a_mirror_document(&probe.inner, Some(store.as_ref()), name, version).await;
            seed_a_mirror_record(&probe.inner, &store, name, version, digest).await;
        }
    }
    let app = the_probed_app(probe.clone(), store);

    probe.mark();
    let (status, listing) = the_answer(
        app.clone(),
        request(
            "GET",
            "/api/v1/mcp/mirror/servers?limit=20",
            Some("alice"),
            None,
        ),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::OK,
        "the page of the mirror answers: {listing}"
    );
    let served = the_mirror_names(&listing);
    let expected_versions = ["1.0.0", "1.1.0", "2.0.0"];
    let expected: Vec<String> = ["io.mirror/first", "io.mirror/second"]
        .iter()
        .flat_map(|name| {
            expected_versions
                .iter()
                .map(move |version| format!("{name}@{version}"))
        })
        .collect();
    let served_pairs: Vec<String> = listing["servers"]
        .as_array()
        .expect("the listing carries the records")
        .iter()
        .map(|item| {
            format!(
                "{}@{}",
                item["name"].as_str().expect("the name"),
                item["version"].as_str().expect("the version")
            )
        })
        .collect();
    assert_eq!(
        served_pairs, expected,
        "the walk serves every servable record once, in the order of the contract: {listing}"
    );
    assert_eq!(served.len(), 6, "every version of every name is served");
    // The reads the walk paid: one read of the package per name, and no
    // read of a path at all.
    assert_eq!(
        probe.package_reads(),
        2,
        "the companions of each name are one read by the canonical key"
    );
    assert_eq!(
        probe.asset_reads(),
        0,
        "no companion is read at its exact path when the name shares the window"
    );
}

// ---------------------------------------------------------------------------
// The group of the catalogs: the frontier of a member that was not examined
// ---------------------------------------------------------------------------

/// The group of the laboratory, with its members in the order of the
/// precedence.
async fn the_group(app: &axum::Router, members: &[&str]) {
    let body = serde_json::json!({
        "name": "mcp-group",
        "format": "raw",
        "mode": "group",
        "settings": { "group": { "members": members } }
    })
    .to_string();
    let (status, answer) = the_answer(
        app.clone(),
        request(
            "POST",
            "/api/v1/catalog/repositories",
            Some("alice"),
            Some(&body),
        ),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::CREATED,
        "the group is declared: {answer}"
    );
}

/// What the walk of the group served, and how it advanced.
#[derive(Debug)]
struct TheWalk {
    /// The names the walk served, in the order they came.
    served: Vec<String>,
    /// The identity every cursor of the walk named, in the order they
    /// came.
    cursors: Vec<(String, String)>,
    /// The number of requests the walk took.
    requests: usize,
}

/// The walk of the group, page by page, until the walk ends.
///
/// The walk is **bounded**: it takes a finite number of requests, and
/// every cursor it names advances the walk: a cursor that stands where
/// the last one stood is a walk that never ends.
async fn the_walk_of_the_group(app: &axum::Router, limit: usize) -> TheWalk {
    let mut walk = TheWalk {
        served: Vec::new(),
        cursors: Vec::new(),
        requests: 0,
    };
    let mut query = format!("catalog=mcp-group&limit={limit}");
    loop {
        walk.requests += 1;
        assert!(walk.requests <= 30, "the walk of the group ends");
        let (status, listing) = the_private_listing(app, &query).await;
        assert_eq!(
            status,
            StatusCode::OK,
            "the page of the group answers: {listing}"
        );
        walk.served.extend(the_names(&listing));
        let Some(cursor) = the_next_cursor(&listing) else {
            break;
        };
        let parsed = mcp::Cursor::parse(&cursor).expect("the cursor of the group is a cursor");
        if let Some(previous) = walk.cursors.last() {
            assert!(
                (previous.0.as_str(), previous.1.as_str())
                    < (parsed.name.as_str(), parsed.version.as_str()),
                "the cursor of the walk advances: {previous:?} and then {:?}",
                (parsed.name, parsed.version)
            );
        }
        walk.cursors.push((parsed.name, parsed.version));
        query = format!("catalog=mcp-group&limit={limit}&cursor={cursor}");
    }
    walk
}

/// The flood of the mirror: documents whose record is missing. Every pull
/// of the mirror examines rows and hands none, and the flood is bigger
/// than the budget of one request.
async fn the_flood(probe: &ListingProbe, rows: usize) {
    for index in 0..rows {
        seed_a_mirror_document(
            &probe.inner,
            None,
            &format!("io.mirror/flood-{index:05}"),
            "1.0.0",
        )
        .await;
    }
}

/// The frontier of a member that was **not examined** is unknown, not
/// exhausted: the walk does not read it as a member that has no more
/// rows, and the cursor the answer names does not pass behind the
/// results the member may hold.
///
/// The laboratory: a mirror flooded with documents whose record is
/// missing — every pull of the mirror examines rows and hands none — and
/// a private registry with a descriptor **before** the flood and another
/// **after** it. A budget that is one for the whole group is spent by the
/// flood, and the descriptor that comes before it is lost with it: the
/// cursor of the request jumps to the frontier of the flood, which is
/// behind the descriptor, and the walk never brings it back.
#[tokio::test]
async fn the_group_reads_the_member_the_flood_left_behind() {
    let dir = tempfile::tempdir().expect("the directory of the laboratory");
    let store = Arc::new(FileBlobStore::new(dir.path().join("cas")).expect("the store"));
    let probe = ListingProbe::new();
    probe
        .inner
        .add_repository(ACCOUNT, mcp::REGISTRY_REPOSITORY_KEY, RepositoryFormat::Raw);
    probe
        .inner
        .add_repository(ACCOUNT, MIRROR_KEY, RepositoryFormat::Raw);
    the_flood(&probe, 1_200).await;
    // The private registry: a descriptor before the flood and another
    // after it.
    seed_a_descriptor(&probe.inner, Some(store.as_ref()), "io.mirror/aaa", "1.0.0").await;
    seed_a_descriptor(&probe.inner, Some(store.as_ref()), "io.mirror/zzz", "1.0.0").await;
    let app = the_probed_app(probe.clone(), store);
    // The mirror first: the member that floods the budget is read before
    // the member the budget must not silence.
    the_group(&app, &[MIRROR_KEY, mcp::REGISTRY_REPOSITORY_KEY]).await;

    let walk = the_walk_of_the_group(&app, 20).await;
    assert_eq!(
        walk.served,
        vec!["io.mirror/aaa".to_string(), "io.mirror/zzz".to_string()],
        "the walk serves the descriptors of the member the flood left behind, once each: {walk:?}"
    );
    assert!(
        walk.requests <= 6,
        "the flood is amortized over the requests of the walk: {walk:?}"
    );
}

/// The pagination of a group whose first member is **saturated** and whose
/// second member holds records **before** and **after** the records of the
/// first one brings every result exactly once: the cursor is finite, and
/// the walk has no empty page that never ends.
#[tokio::test]
async fn the_group_walks_a_saturated_mirror_and_the_member_behind_it() {
    let dir = tempfile::tempdir().expect("the directory of the laboratory");
    let store = Arc::new(FileBlobStore::new(dir.path().join("cas")).expect("the store"));
    let probe = ListingProbe::new();
    probe
        .inner
        .add_repository(ACCOUNT, mcp::REGISTRY_REPOSITORY_KEY, RepositoryFormat::Raw);
    probe
        .inner
        .add_repository(ACCOUNT, MIRROR_KEY, RepositoryFormat::Raw);
    the_flood(&probe, 1_200).await;
    // The mirror holds three records behind the flood.
    for index in 0..3 {
        let name = format!("io.mirror/mid-{index}");
        let digest =
            seed_a_mirror_document(&probe.inner, Some(store.as_ref()), &name, "1.0.0").await;
        seed_a_mirror_record(&probe.inner, &store, &name, "1.0.0", digest).await;
    }
    // The private registry: a descriptor before the flood and another
    // after the records of the mirror.
    seed_a_descriptor(&probe.inner, Some(store.as_ref()), "io.mirror/aaa", "1.0.0").await;
    seed_a_descriptor(&probe.inner, Some(store.as_ref()), "io.mirror/zzz", "1.0.0").await;
    let app = the_probed_app(probe.clone(), store);
    the_group(&app, &[MIRROR_KEY, mcp::REGISTRY_REPOSITORY_KEY]).await;

    let walk = the_walk_of_the_group(&app, 20).await;
    assert_eq!(
        walk.served,
        vec![
            "io.mirror/aaa".to_string(),
            "io.mirror/mid-0".to_string(),
            "io.mirror/mid-1".to_string(),
            "io.mirror/mid-2".to_string(),
            "io.mirror/zzz".to_string(),
        ],
        "the walk serves the composition whole, once each: {walk:?}"
    );
    assert!(
        walk.requests <= 8,
        "the saturated mirror is amortized over the requests of the walk: {walk:?}"
    );
}

/// The budget of the request is **split among the members**: a member
/// flooded with rows that yield no record does not spend the budget of
/// the others, and the answer keeps the collisions and the marks of the
/// composition.
#[tokio::test]
async fn the_budget_of_the_group_is_split_among_its_members() {
    let dir = tempfile::tempdir().expect("the directory of the laboratory");
    let store = Arc::new(FileBlobStore::new(dir.path().join("cas")).expect("the store"));
    let probe = ListingProbe::new();
    probe
        .inner
        .add_repository(ACCOUNT, mcp::REGISTRY_REPOSITORY_KEY, RepositoryFormat::Raw);
    probe
        .inner
        .add_repository(ACCOUNT, MIRROR_KEY, RepositoryFormat::Raw);
    the_flood(&probe, 1_200).await;
    // The mirror holds the coordinates of the collision with another
    // content: the private registry is the one the precedence serves.
    let mirrored =
        seed_a_mirror_document(&probe.inner, Some(store.as_ref()), "acme/shared", "1.0.0").await;
    seed_a_mirror_record(&probe.inner, &store, "acme/shared", "1.0.0", mirrored).await;
    // The private registry: two versions of a name, and the coordinates
    // of the collision.
    seed_a_descriptor(&probe.inner, Some(store.as_ref()), "acme/alpha", "1.0.0").await;
    seed_a_descriptor(&probe.inner, Some(store.as_ref()), "acme/alpha", "2.0.0").await;
    seed_a_descriptor(&probe.inner, Some(store.as_ref()), "acme/shared", "1.0.0").await;
    let app = the_probed_app(probe.clone(), store);
    // The flooded member first: the budget it spends is the budget of
    // the request, and the member behind it is the one the split of the
    // budget keeps alive.
    the_group(&app, &[MIRROR_KEY, mcp::REGISTRY_REPOSITORY_KEY]).await;

    probe.mark();
    let (status, listing) = the_private_listing(&app, "catalog=mcp-group&limit=20").await;
    assert_eq!(
        status,
        StatusCode::OK,
        "the page of the group answers: {listing}"
    );
    // The budget is split: every member of the group was read in the
    // same request, and the flood of the mirror did not spend the budget
    // of the private registry.
    assert!(
        probe.rows_of(mcp::REGISTRY_REPOSITORY_KEY) > 0,
        "the private registry is read in the same request as the flood: the catalog handed {} rows of it",
        probe.rows_of(mcp::REGISTRY_REPOSITORY_KEY)
    );
    assert!(
        probe.rows_of(MIRROR_KEY) > 0,
        "the mirror is read in the same request as the private registry: the catalog handed {} rows of it",
        probe.rows_of(MIRROR_KEY)
    );
    // The collision is named, and the precedence serves the private
    // registry.
    let shared = listing["servers"]
        .as_array()
        .expect("the listing carries the servers")
        .iter()
        .find(|item| item["server"]["name"] == "acme/shared")
        .expect("the composition serves the coordinates of the collision");
    assert_eq!(
        shared["origin"],
        serde_json::json!({ "catalog": "mirrored", "upstream_id": "official" }),
        "the precedence serves the first member that holds the coordinates: {shared}"
    );
    assert_eq!(
        shared["collision"]["kept_out"],
        serde_json::json!([{ "catalog": "private" }]),
        "the collision is named: {shared}"
    );
    // The mark of the latest is the one of the names the page serves.
    assert_eq!(
        the_is_latest_map(&listing),
        vec![
            ("acme/alpha@1.0.0".to_string(), false),
            ("acme/alpha@2.0.0".to_string(), true),
            ("acme/shared@1.0.0".to_string(), true),
        ],
        "the marks of the answer are the ones of the names it serves: {listing}"
    );
}

/// The cursor of a group carries the key of the group: the continuation
/// of a walk of one group is never read as the continuation of a walk of
/// another one, and the key travels encoded, so the cursor keeps the
/// shape of an opaque token.
#[tokio::test]
async fn the_cursor_of_the_group_carries_the_key_of_the_group() {
    let (app, _catalog, _dir) = the_lab().await;
    the_group(&app, &[mcp::REGISTRY_REPOSITORY_KEY]).await;

    let (status, listing) = the_private_listing(&app, "catalog=mcp-group&limit=2").await;
    assert_eq!(
        status,
        StatusCode::OK,
        "the page of the group answers: {listing}"
    );
    let cursor = the_next_cursor(&listing).expect("the page says there is more");
    let parsed = mcp::Cursor::parse(&cursor).expect("the cursor of the group is a cursor");
    assert_eq!(
        parsed.scope.as_deref(),
        Some("mcp-group"),
        "the cursor of the group carries the key of the group: {cursor}"
    );
    assert!(
        !cursor.contains("mcp-group"),
        "the key of the group travels encoded: {cursor}"
    );
    // The continuation of a walk of another group is not the continuation
    // of this one.
    let foreign = mcp::Cursor::of_scope("other-group", &parsed.name, &parsed.version).as_str();
    let (status, answer) =
        the_private_listing(&app, &format!("catalog=mcp-group&limit=2&cursor={foreign}")).await;
    assert_eq!(
        status,
        StatusCode::BAD_REQUEST,
        "the cursor of another group is refused: {answer}"
    );
}
