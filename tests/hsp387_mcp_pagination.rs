//! HSP-387 (REV-02): the listings of the MCP surfaces walk **pages** of the
//! catalog, not the world.
//!
//! What is measured here is the walk, and the walk is measured with a
//! **probe**: a catalog that counts the rows it hands to the handler, so
//! "the handler asked for one page" is a number and not a hope. The suite
//! is self-contained: a catalog in memory, a directory of blobs, and no
//! graph.
//!
//! The catalog of the laboratory is **faithful to the contract of the real
//! store**: a prefix that holds more assets than the catalog is willing to
//! list fails with the same refusal the graph makes
//! (`hodei_catalog::MAX_ASSETS_UNDER`), instead of quietly listing a prefix
//! that big. A laboratory without that refusal would let a listing of a
//! 20k catalog look fine here and fail on the real store.
//!
//! The four provocations:
//!
//! 1. a catalog beyond the cap: the listing stays operative and pulls one
//!    page, not the world;
//! 2. the mirror listing names a cursor of continuation and a walk made of
//!    pages loses nothing and repeats nothing;
//! 3. the group listing walks by identity across its members and the
//!    collisions of HSP-383 land on the coordinates they belong to, once;
//! 4. the versions of one server are an exact read of one name, not a walk
//!    of the catalog.

mod support;

use std::sync::{
    Arc,
    atomic::{AtomicUsize, Ordering},
};

use async_trait::async_trait;
use axum::body::Body;
use axum::http::{Request, StatusCode};
use cedar_policy::Entities;
use chrono::{TimeZone, Utc};
use hodei_artifacts_api::app_state::AppState;
use hodei_artifacts_api::authorization::AuthorizerPort;
use hodei_artifacts_api::composition_root::CompositionRoot;
use hodei_artifacts_api::{AppConfig, router::build_router};
use hodei_authz::cedar::CedarAuthorizer;
use hodei_authz::hrn_mapper::HrnCedarMapper;
use hodei_authz::{
    AccountId, AuthenticationError, Credentials, PrincipalAuthenticator, PrincipalClaims,
    PrincipalId,
};
use hodei_catalog::mcp::mirror::{
    Approval, MIRROR_REPOSITORY_KEY, MirrorRecord, Provenance, UpstreamStatus,
};
use hodei_catalog::search::{SearchPage, SearchQuery};
use hodei_catalog::{
    AssetDeletion, AssetRecord, BlobReference, CatalogError, CatalogReader, CatalogSearch,
    CatalogWriter, MAX_ASSETS_UNDER, MutableTag, PackageCoordinates, PackageVersion, Publication,
    PublishOutcome, ReferrerRecord, RepositoryConfig, RepositoryDescriptor, RepositoryFormat, mcp,
};
use hodei_evidence::domain::content::ContentDigest;
use hodei_hub::blob::{BlobStore, FileBlobStore};
use hodei_policies::build_schema::error::BuildSchemaError;
use hodei_policies::build_schema::ports::SchemaStoragePort;
use serde_json::{Value, json};
use support::mcp_mirror_lab::MemoryCatalog;
use tower::ServiceExt;

/// The account of the principal of the laboratory.
const ACCOUNT: &str = "acme";
/// The address the deployment is published at.
const PUBLIC_BASE_URL: &str = "https://artifacts.example.com";
/// The key of the group of the laboratory.
const GROUP: &str = "mcp-group";

/// The moment every record of the laboratory is published at, unless the
/// seed says another one.
fn the_moment() -> chrono::DateTime<Utc> {
    Utc.with_ymd_and_hms(2026, 12, 1, 12, 0, 0).unwrap()
}

// ---------------------------------------------------------------------------
// The probe: a catalog that counts what it hands to the handler
// ---------------------------------------------------------------------------

/// A catalog that counts the rows of the listing reads it serves.
///
/// The count is the number the provocations assert on: "the handler asked
/// for one page" is this counter staying under a bound that a **window**
/// satisfies and a **whole corpus** does not. The bound of every case is
/// written next to its assertion, with the slack of its filters.
#[derive(Default)]
struct ListingProbe {
    /// The catalog of the laboratory, as the other suites know it.
    inner: MemoryCatalog,
    /// The rows handed out by the listing reads, since the last mark.
    rows_served: AtomicUsize,
    /// The listing reads that happened, since the last mark.
    listing_reads: AtomicUsize,
}

impl ListingProbe {
    fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }

    /// Marks the counters, before a request.
    fn mark(&self) {
        self.rows_served.store(0, Ordering::SeqCst);
        self.listing_reads.store(0, Ordering::SeqCst);
    }

    /// The rows the catalog handed to the handler since the mark.
    fn rows_served(&self) -> usize {
        self.rows_served.load(Ordering::SeqCst)
    }

    /// The count of a listing read, recorded.
    fn count(&self, rows: usize) {
        self.rows_served.fetch_add(rows, Ordering::SeqCst);
        self.listing_reads.fetch_add(1, Ordering::SeqCst);
    }

    /// The repository of the account is declared.
    fn add_repository(&self, account: &str, repo_key: &str, format: RepositoryFormat) {
        self.inner.add_repository(account, repo_key, format);
    }

    /// The digest of a document that is **not** stored.
    ///
    /// The listing only reads the documents of the records it serves, and
    /// the seeds that are never served carry a digest without bytes: a walk
    /// that read them would fail out loud, which is exactly what the
    /// laboratory wants a needless read to do.
    fn an_unstored_digest(name: &str, version: &str) -> ContentDigest {
        ContentDigest::sha256(format!("hsp387-not-stored:{name}@{version}"))
    }
}

#[async_trait]
impl CatalogReader for ListingProbe {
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
        let assets = self
            .inner
            .assets_under(principal_account, repository, prefix)
            .await?;
        // The refusal of the real store: a prefix that holds more assets
        // than the catalog is willing to list fails instead of returning a
        // list that looks complete and is not.
        if assets.len() > MAX_ASSETS_UNDER {
            return Err(CatalogError::invalid(
                "the prefix holds more assets than the catalog is willing to list",
            ));
        }
        self.count(assets.len());
        Ok(assets)
    }

    async fn assets_page(
        &self,
        principal_account: &str,
        repository: &str,
        prefix: &str,
        after: Option<(&str, &str)>,
        limit: usize,
    ) -> Result<hodei_catalog::CatalogPage, CatalogError> {
        let page = self
            .inner
            .assets_page(principal_account, repository, prefix, after, limit)
            .await?;
        self.count(page.items.len());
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
        self.count(assets.len());
        Ok(assets)
    }

    async fn asset(
        &self,
        principal_account: &str,
        repository: &str,
        asset_path: &str,
    ) -> Result<AssetRecord, CatalogError> {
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
        descriptor: RepositoryDescriptor,
    ) -> Result<RepositoryDescriptor, CatalogError> {
        self.inner
            .create_repository(principal_account, descriptor)
            .await
    }

    async fn update_config(
        &self,
        principal_account: &str,
        repo_key: &str,
        config: RepositoryConfig,
    ) -> Result<RepositoryDescriptor, CatalogError> {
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
    ) -> Result<Vec<RepositoryDescriptor>, CatalogError> {
        self.inner.repositories(principal_account).await
    }

    async fn search(
        &self,
        principal_account: &str,
        repositories: &[RepositoryDescriptor],
        query: &SearchQuery,
    ) -> Result<SearchPage, CatalogError> {
        self.inner
            .search(principal_account, repositories, query)
            .await
    }
}

// ---------------------------------------------------------------------------
// The application of the laboratory
// ---------------------------------------------------------------------------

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
            _ => return Err(AuthenticationError::InvalidCredentials),
        };
        Ok(PrincipalClaims::new(
            PrincipalId::new(format!("hrn:hodei:iam::{account}:User/{name}")).unwrap(),
            AccountId::new(account).unwrap(),
        ))
    }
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

/// Alice reaches the administrative surface, reads every repository of her
/// account, and may declare repositories and groups.
fn cedar() -> Arc<dyn AuthorizerPort> {
    cedar_of(
        r#"permit(
        principal == Iam::User::"hrn:hodei:iam::acme:User/alice",
        action in [Admin::Action::"AccessAdminApi", Artifacts::Action::"CreateRepository", Artifacts::Action::"DownloadAsset", Artifacts::Action::"UploadAsset"],
        resource
    );"#,
    )
}

fn cedar_of(policy: &str) -> Arc<dyn AuthorizerPort> {
    Arc::new(hodei_artifacts_api::authorization::SharedAuthorizer::new(
        Arc::new(
            CedarAuthorizer::from_policies_unchecked(
                policy,
                Entities::empty(),
                Arc::new(HrnCedarMapper),
            )
            .expect("the authorizer of the laboratory"),
        ),
    ))
}

/// The application of the laboratory: the probe as the catalog, a directory
/// of blobs as the content store.
fn the_app(probe: Arc<ListingProbe>, store: Arc<FileBlobStore>) -> axum::Router {
    let root =
        CompositionRoot::production(Arc::new(StubSchemaStorage), Arc::new(StubPolicyAdapter));
    let state = AppState::from_composition_root("test".to_string(), root)
        .with_authorization(cedar())
        .with_authenticator(Arc::new(TestAuthenticator))
        .with_catalog(probe.clone(), probe.clone())
        .with_catalog_search(probe)
        .with_content_store(store)
        .with_public_url(
            hodei_artifacts_api::public_url::PublicUrl::of(Some(PUBLIC_BASE_URL), &[])
                .expect("the public address of the laboratory"),
        );
    let mut config = AppConfig::default();
    config.security.admin_api_enabled = true;
    config.security.raw_api_enabled = true;
    config.public_url.public_base_url = Some(PUBLIC_BASE_URL.to_string());
    build_router(state, &config)
}

// ---------------------------------------------------------------------------
// The requests
// ---------------------------------------------------------------------------

async fn the_answer(app: axum::Router, request: Request<Body>) -> (StatusCode, Value) {
    let response = app.oneshot(request).await.expect("the response");
    let status = response.status();
    let bytes = axum::body::to_bytes(response.into_body(), 16 * 1024 * 1024)
        .await
        .expect("the body");
    let document = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
    (status, document)
}

fn request(method: &str, path: &str, token: Option<&str>, body: Option<String>) -> Request<Body> {
    let mut builder = Request::builder().method(method).uri(path);
    if let Some(token) = token {
        builder = builder.header("authorization", format!("Bearer {token}"));
    }
    match body {
        Some(body) => builder
            .header("content-type", "application/json")
            .body(Body::from(body))
            .expect("a request"),
        None => builder.body(Body::empty()).expect("a request"),
    }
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

/// The listing of the mirror.
async fn the_mirror_listing(app: &axum::Router, query: &str) -> (StatusCode, Value) {
    the_answer(
        app.clone(),
        request(
            "GET",
            &format!("/api/v1/mcp/mirror/servers?{query}"),
            Some("alice"),
            None,
        ),
    )
    .await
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

/// The cursor the metadata names, if it names one.
fn the_next_cursor(listing: &Value) -> Option<String> {
    listing["metadata"]["nextCursor"]
        .as_str()
        .map(str::to_string)
}

/// The names of the records of a mirror listing, in the order they came.
///
/// The mirror serves its own view of a record: the name is at the top of
/// the item, not under a document of the registry.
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

// ---------------------------------------------------------------------------
// The seeds
// ---------------------------------------------------------------------------

/// The name of the i-th server of a big corpus: three digits, so the text
/// order and the number order are the same order.
fn a_big_name(index: usize) -> String {
    format!("acme/big-{index:05}")
}

/// A laboratory with its application: the two repositories declared and
/// nothing published yet.
async fn the_lab() -> (
    axum::Router,
    Arc<ListingProbe>,
    Arc<FileBlobStore>,
    tempfile::TempDir,
) {
    let dir = tempfile::tempdir().expect("the directory of the laboratory");
    let store = Arc::new(FileBlobStore::new(dir.path().join("cas")).expect("the store"));
    let probe = ListingProbe::new();
    probe.add_repository(ACCOUNT, mcp::REGISTRY_REPOSITORY_KEY, RepositoryFormat::Raw);
    probe.add_repository(ACCOUNT, MIRROR_REPOSITORY_KEY, RepositoryFormat::Raw);
    let app = the_app(probe.clone(), store.clone());
    (app, probe, store, dir)
}

/// Publishes one descriptor of the private registry, straight into the
/// catalog.
///
/// The document is stored when `with_document` says so: the seeds that the
/// walk never serves carry a digest without bytes, and a needless read of
/// them fails out loud.
async fn seed_a_descriptor(
    probe: &ListingProbe,
    store: &FileBlobStore,
    name: &str,
    version: &str,
    with_document: bool,
) {
    let parsed = mcp::ServerName::parse(name).expect("the name of the seed");
    let document = json!({
        "$schema": "https://static.modelcontextprotocol.io/schemas/2025-12-11/server.schema.json",
        "name": name,
        "description": format!("the server {name} of the seed"),
        "version": version,
    });
    let bytes = serde_json::to_vec(&document).expect("the document is written");
    let digest = if with_document {
        store.put(&bytes).await.expect("the document is stored")
    } else {
        ListingProbe::an_unstored_digest(name, version)
    };
    let path = mcp::asset_path(parsed.namespace(), parsed.name(), version);
    probe
        .publish(
            ACCOUNT,
            Publication {
                repository: mcp::REGISTRY_REPOSITORY_KEY.to_string(),
                asset_path: path,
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

/// Publishes one record of the mirror, straight into the catalog.
///
/// The record is approved, active and fresh: the state of a record the
/// listing serves. The record travels under its **companion coordinates**
/// (`{name}#record` addressed by the digest of the record), the same shape
/// the synchronization writes, because the coordinates of a published
/// version do not change and a record is mutable. The document of the
/// manufacturer is stored with it, because the group serves it from the
/// content store.
async fn seed_a_mirror_record(
    probe: &ListingProbe,
    store: &FileBlobStore,
    name: &str,
    version: &str,
    document_digest: ContentDigest,
) {
    let parsed = mcp::ServerName::parse(name).expect("the name of the seed");
    let record = MirrorRecord {
        name: name.to_string(),
        version: version.to_string(),
        provenance: Provenance {
            upstream_id: "official".to_string(),
            upstream_base: "https://registry.modelcontextprotocol.io/".to_string(),
            status: UpstreamStatus::Active,
            status_message: None,
            published_at: Some(the_moment()),
            is_latest: true,
            upstream_updated_at: Some(the_moment()),
            retrieved_at: the_moment(),
            document_digest: document_digest.value.clone(),
        },
        approval: Approval::Approved {
            by: "alice".to_string(),
            at: the_moment(),
        },
        packages: Vec::new(),
        valid_until: None,
    };
    let bytes = serde_json::to_vec(&record).expect("the record is written");
    let digest = store.put(&bytes).await.expect("the record is stored");
    let path = mcp::mirror::record_path(parsed.namespace(), parsed.name(), version);
    probe
        .publish(
            ACCOUNT,
            Publication {
                repository: MIRROR_REPOSITORY_KEY.to_string(),
                asset_path: path,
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

/// Publishes the document of the manufacturer of a mirrored descriptor.
async fn seed_a_mirror_document(
    probe: &ListingProbe,
    store: &FileBlobStore,
    name: &str,
    version: &str,
) -> ContentDigest {
    let document = json!({
        "$schema": "https://static.modelcontextprotocol.io/schemas/2025-12-11/server.schema.json",
        "name": name,
        "description": format!("the mirrored server {name} of the seed"),
        "version": version,
    });
    let bytes = serde_json::to_vec(&document).expect("the document is written");
    let digest = store.put(&bytes).await.expect("the document is stored");
    let parsed = mcp::ServerName::parse(name).expect("the name of the seed");
    let path = mcp::mirror::document_path(parsed.namespace(), parsed.name(), version);
    probe
        .publish(
            ACCOUNT,
            Publication {
                repository: MIRROR_REPOSITORY_KEY.to_string(),
                asset_path: path,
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

/// Declares the group of the laboratory: the private registry first, the
/// mirror second.
async fn seed_the_group(app: &axum::Router) {
    let (status, _) = the_answer(
        app.clone(),
        request(
            "POST",
            "/api/v1/catalog/repositories",
            Some("alice"),
            Some(
                json!({
                    "name": GROUP,
                    "format": "raw",
                    "mode": "group",
                    "settings": { "group": { "members": [mcp::REGISTRY_REPOSITORY_KEY, MIRROR_REPOSITORY_KEY] } }
                })
                .to_string(),
            ),
        ),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::CREATED,
        "the group of the catalogs is declared"
    );
}

// ---------------------------------------------------------------------------
// Provocation 1: a catalog beyond the cap stays operative
// ---------------------------------------------------------------------------

/// The listing of a catalog of `MAX_ASSETS_UNDER + 1` descriptors serves a
/// page and names a cursor, pulling a bounded number of rows.
///
/// Today the whole prefix is materialized before the page is cut, and a
/// prefix that big is past the cap of the catalog itself: the listing
/// refuses a catalog it should keep listing. This case is the red of both
/// facts: the refusal, and the materialization.
#[tokio::test]
async fn the_listing_of_a_catalog_beyond_the_cap_stays_operative() {
    let (app, probe, store, _dir) = the_lab().await;
    let corpus = MAX_ASSETS_UNDER + 1;
    // The documents of the first seeds are stored: they are the ones the
    // first pages serve. The rest are never served by this walk, and a
    // needless read of them would fail out loud.
    for index in 0..corpus {
        seed_a_descriptor(&probe, &store, &a_big_name(index), "1.0.0", index < 200).await;
    }

    probe.mark();
    let (status, listing) = the_private_listing(&app, "limit=50").await;
    assert_eq!(
        status,
        StatusCode::OK,
        "a catalog beyond the cap is still listed: {listing}"
    );
    assert_eq!(
        the_names(&listing).len(),
        50,
        "the page brings what the limit asks: {}",
        the_names(&listing).len()
    );
    let cursor = the_next_cursor(&listing)
        .expect("the listing of a bigger catalog names the cursor of the next page");
    // One page of 50: the catalog handed the handler a window, not the
    // corpus. The slack is the window of the walk plus the rows a filter
    // could skip; no filter is in this request.
    let bound = 4 * 50 + 100;
    assert!(
        probe.rows_served() <= bound,
        "one page pulls one window, not the world: the catalog handed {} rows (bound {bound})",
        probe.rows_served()
    );

    // The walk continues from the cursor and does not repeat what the
    // first page served.
    let (status, following) = the_private_listing(&app, &format!("limit=50&cursor={cursor}")).await;
    assert_eq!(status, StatusCode::OK, "the next page answers: {following}");
    let first = the_names(&listing);
    let second = the_names(&following);
    assert!(
        !second.is_empty(),
        "the next page brings the records that follow"
    );
    assert!(
        second.iter().all(|name| !first.contains(name)),
        "the next page does not repeat the page before: {second:?}"
    );
}

// ---------------------------------------------------------------------------
// Provocation 2: the mirror names a cursor and walks without loss
// ---------------------------------------------------------------------------

/// The listing of the mirror serves pages of the servable records and names
/// the cursor of continuation; a walk made of pages brings every servable
/// record once, in the order of the contract.
///
/// Today the mirror cuts by `limit` without a cursor: asking for 20 of 120
/// records processes the whole catalog and leaves the client without a
/// continuation.
#[tokio::test]
async fn the_mirror_listing_names_a_cursor_and_walks_without_loss() {
    let (app, probe, store, _dir) = the_lab().await;
    let corpus = 120;
    for index in 0..corpus {
        let name = a_big_name(index);
        let digest = seed_a_mirror_document(&probe, &store, &name, "1.0.0").await;
        seed_a_mirror_record(&probe, &store, &name, "1.0.0", digest).await;
    }

    let expected: Vec<String> = (0..corpus).map(a_big_name).collect();
    let mut walked: Vec<String> = Vec::new();
    let mut query = "limit=20".to_string();
    let mut requests = 0;
    loop {
        probe.mark();
        let (status, listing) = the_mirror_listing(&app, &query).await;
        assert_eq!(
            status,
            StatusCode::OK,
            "the page of the mirror answers: {listing}"
        );
        requests += 1;
        // One page of 20 servable records: the window the handler pulled
        // from the catalog is bounded, and a request that processes the
        // whole catalog to cut 20 names is the bug this case exists for.
        let bound = 4 * 20 + 100;
        assert!(
            probe.rows_served() <= bound,
            "one page of the mirror pulls one window: the catalog handed {} rows (bound {bound})",
            probe.rows_served()
        );
        let names = the_mirror_names(&listing);
        assert!(
            names.iter().all(|name| !walked.contains(name)),
            "the page repeats nothing the walk already served: {names:?}"
        );
        walked.extend(names);
        let Some(cursor) = the_next_cursor(&listing) else {
            break;
        };
        query = format!("limit=20&cursor={cursor}");
        assert!(requests < 20, "the walk of {corpus} records ends");
    }
    assert_eq!(
        walked, expected,
        "the walk brings every servable record once, in the order of the contract"
    );
}

// ---------------------------------------------------------------------------
// Provocation 3: the group walks by identity and keeps the collisions
// ---------------------------------------------------------------------------

/// The listing of the group walks its members by identity, and the walk of
/// pages brings the composition whole: nothing repeated, nothing missing,
/// every collision on the coordinates it belongs to, exactly once.
///
/// Today the group materializes both members for every page; the bound of
/// the rows of one request is what turns that into a number.
#[tokio::test]
async fn the_group_listing_walks_by_identity_and_keeps_the_collisions() {
    let (app, probe, store, _dir) = the_lab().await;
    // The private registry contributes a big body and one collision.
    let private_corpus = 400;
    for index in 0..private_corpus {
        seed_a_descriptor(&probe, &store, &a_big_name(index), "1.0.0", true).await;
    }
    seed_a_descriptor(&probe, &store, "acme/shared", "1.0.0", true).await;
    seed_a_descriptor(&probe, &store, "acme/zelda", "1.0.0", true).await;
    seed_a_descriptor(&probe, &store, "acme/zelda", "2.0.0", true).await;
    // The mirror contributes its own body and the **same** coordinates of
    // the collision with another content: the collision of HSP-383.
    let mirror_corpus = 300;
    for index in 0..mirror_corpus {
        let name = format!("io.mirror/small-{index:04}");
        let digest = seed_a_mirror_document(&probe, &store, &name, "1.0.0").await;
        seed_a_mirror_record(&probe, &store, &name, "1.0.0", digest).await;
    }
    let mirrored_digest = seed_a_mirror_document(&probe, &store, "acme/shared", "1.0.0").await;
    seed_a_mirror_record(&probe, &store, "acme/shared", "1.0.0", mirrored_digest).await;
    let extra_digest = seed_a_mirror_document(&probe, &store, "io.mirror/extra", "1.0.0").await;
    seed_a_mirror_record(&probe, &store, "io.mirror/extra", "1.0.0", extra_digest).await;
    seed_the_group(&app).await;

    // The composed corpus, in the order of the contract: the private names
    // (big-* then shared then zelda), then the mirror ones.
    let mut expected: Vec<(String, String)> = Vec::new();
    for index in 0..private_corpus {
        expected.push((a_big_name(index), "1.0.0".to_string()));
    }
    expected.push(("acme/shared".to_string(), "1.0.0".to_string()));
    expected.push(("acme/zelda".to_string(), "1.0.0".to_string()));
    expected.push(("acme/zelda".to_string(), "2.0.0".to_string()));
    expected.push(("io.mirror/extra".to_string(), "1.0.0".to_string()));
    for index in 0..mirror_corpus {
        expected.push((format!("io.mirror/small-{index:04}"), "1.0.0".to_string()));
    }

    let mut walked: Vec<(String, String)> = Vec::new();
    let mut collision_pages = 0;
    let mut query = "catalog=mcp-group&limit=20".to_string();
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
        // One page of the group: the window of each member, not the two
        // corpora whole. Today both members are materialized for every
        // page, and 700 rows is what one page of 20 costs.
        let bound = 4 * 20 + 150;
        assert!(
            probe.rows_served() <= bound,
            "one page of the group pulls the window of each member: the catalog handed {} rows (bound {bound})",
            probe.rows_served()
        );
        let items = listing["servers"]
            .as_array()
            .expect("the group listing carries the servers")
            .to_vec();
        for item in &items {
            let name = item["server"]["name"].as_str().expect("the name");
            let version = item["server"]["version"].as_str().expect("the version");
            let coordinates = (name.to_string(), version.to_string());
            assert!(
                !walked.contains(&coordinates),
                "the group page repeats nothing the walk already served: {coordinates:?}"
            );
            walked.push(coordinates);
            if item.get("collision").is_some() {
                collision_pages += 1;
                assert_eq!(
                    (name, version),
                    ("acme/shared", "1.0.0"),
                    "the collision lands on the coordinates it belongs to: {item}"
                );
            }
        }
        let Some(cursor) = the_next_cursor(&listing) else {
            break;
        };
        query = format!("catalog=mcp-group&limit=20&cursor={cursor}");
        assert!(requests < 50, "the walk of the group ends");
    }
    assert_eq!(
        walked, expected,
        "the walk of the group brings the composition whole, in the order of the contract"
    );
    assert_eq!(
        collision_pages, 1,
        "the collision of the composed coordinates is named once, on its page"
    );
}

// ---------------------------------------------------------------------------
// Provocation 4: the versions of one server are an exact read
// ---------------------------------------------------------------------------

/// The versions of one server are read by the identity of the name, and the
/// catalog is not walked to answer them.
///
/// Today the surface materializes every descriptor of the account to serve
/// the versions of one name.
#[tokio::test]
async fn the_versions_of_one_server_do_not_walk_the_catalog() {
    let (app, probe, store, _dir) = the_lab().await;
    let corpus = 5_000;
    for index in 0..corpus {
        seed_a_descriptor(&probe, &store, &a_big_name(index), "1.0.0", false).await;
    }
    for version in ["1.0.0", "1.1.0", "2.0.0", "2026-12-01"] {
        seed_a_descriptor(&probe, &store, "acme/many", version, true).await;
    }

    probe.mark();
    let response = the_answer(
        app.clone(),
        request(
            "GET",
            "/v0.1/servers/acme%2Fmany/versions",
            Some("alice"),
            None,
        ),
    )
    .await;
    assert_eq!(
        response.0,
        StatusCode::OK,
        "the versions of one server answer: {}",
        response.1
    );
    let versions = the_names(&response.1);
    assert_eq!(
        versions,
        vec!["acme/many"; 4],
        "the versions of the one server come"
    );
    // The exact read of one name: the rows of that name, not the corpus.
    let bound = 200;
    assert!(
        probe.rows_served() <= bound,
        "the versions of one server are an exact read: the catalog handed {} rows (bound {bound})",
        probe.rows_served()
    );
}
