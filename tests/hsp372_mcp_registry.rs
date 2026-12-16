//! HSP-372: the MCP descriptor registry.
//!
//! What is measured here is the **contract** of the registry of the
//! descriptors, and it is measured against the contract of the MCP
//! Registry v0.1:
//!
//! - the publication is administrative and Cedar decides it, and the
//!   namespace of a descriptor belongs to the account that publishes it;
//! - the listing, the versions and the detail speak the dialect of the
//!   contract, with its filters and its cursor;
//! - a document that is not a `server.json` of the contract is refused,
//!   and the refusal says what is wrong;
//! - a descriptor that points at a package that is not there, or whose
//!   digest does not match, is refused;
//! - a **consumer** that speaks the contract discovers a server and
//!   obtains the package it points at from this deployment, with the
//!   digest of the package checked against the one the descriptor
//!   declares.
//!
//! The catalog of the test is in memory and the content store is a
//! directory: the suite does not need the graph and does not take a
//! cluster that another suite is using.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use axum::body::Body;
use axum::http::{Request, StatusCode};
use cedar_policy::Entities;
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
use hodei_catalog::search::{SearchHit, SearchPage, SearchQuery};
use hodei_catalog::{
    AssetDeletion, AssetDisposition, AssetRecord, BlobReference, CatalogError, CatalogPage,
    CatalogReader, CatalogSearch, CatalogWriter, DigestScope, MutableTag, PackageCoordinates,
    PackageVersion, Precondition, Publication, PublishOutcome, ReferrerRecord, RepositoryConfig,
    RepositoryDescriptor, RepositoryFormat, RepositoryMode, TrustState, mcp,
};
use hodei_evidence::domain::content::ContentDigest;
use hodei_hub::blob::{BlobStore, FileBlobStore};
use hodei_policies::build_schema::error::BuildSchemaError;
use hodei_policies::build_schema::ports::SchemaStoragePort;
use serde_json::{Value, json};
use tower::ServiceExt;

mod support;

fn catalog_repository_policy() -> Arc<dyn AuthorizerPort> {
    cedar_of(
        r#"permit(
            principal == Iam::User::"hrn:hodei:iam::acme:User/alice",
            action == Artifacts::Action::"ReadRepository",
            resource == Artifacts::Repository::"hrn:hodei:artifacts:eu:acme:repository/visible"
        );"#,
    )
}

/// The HTTP checks run before consulting the served document, so an absent
/// operation is a contract failure, not a substitute for exercising the route.
#[tokio::test]
async fn catalog_repositories_contract_matches_the_account_scoped_surface() {
    use hodei_artifacts_api::openapi::{DOCUMENT_URL, SERVED_DOCUMENT, export_api_doc};

    let path = "/api/v1/catalog/repositories";
    let (app, catalog, _dir) = the_app_with(catalog_repository_policy());
    catalog.add_repository(ACCOUNT, "visible", RepositoryFormat::Raw);
    catalog.add_repository(ACCOUNT, "hidden", RepositoryFormat::Npm);
    catalog.add_repository(OTHER, "visible", RepositoryFormat::Raw);
    let response = app
        .clone()
        .oneshot(request("GET", path, Some("alice"), None))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(response.headers()["content-type"], "application/json");
    let listed = the_body(response).await;
    assert_eq!(
        listed,
        json!({"repositories": [{
            "name": "visible", "format": "raw", "mode": "hosted", "channel": "open"
        }]})
    );

    let (denied_app, denied_catalog, _denied_dir) = the_app_with(cedar_of(""));
    denied_catalog.add_repository(ACCOUNT, "visible", RepositoryFormat::Raw);
    let response = denied_app
        .oneshot(request("GET", path, Some("alice"), None))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(response.headers()["content-type"], "application/json");
    assert_eq!(the_body(response).await, json!({"repositories": []}));

    for token in [None, Some("invalid")] {
        let response = app
            .clone()
            .oneshot(request("GET", path, token, None))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
        assert_eq!(response.headers()["www-authenticate"], "Bearer");
        assert_eq!(
            response.headers()["content-type"],
            "text/plain; charset=utf-8"
        );
        assert!(!the_text(response).await.is_empty());
    }
    for unavailable in [
        the_app_without_a_catalog(),
        the_app_with_an_unavailable_authenticator(),
    ] {
        let response = unavailable
            .oneshot(request("GET", path, Some("alice"), None))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(
            response.headers()["content-type"],
            "text/plain; charset=utf-8"
        );
        assert_ne!(the_body(response).await, json!({"repositories": []}));
    }

    // Cedar evaluation errors are real decisions, not a permissive authorizer
    // double. The missing context attribute makes this matching policy fail.
    let (indeterminate_app, indeterminate_catalog, _indeterminate_dir) = the_app_with(cedar_of(
        r#"permit(principal, action == Artifacts::Action::"ReadRepository", resource)
            when { context.missing_attribute };"#,
    ));
    indeterminate_catalog.add_repository(ACCOUNT, "visible", RepositoryFormat::Raw);
    let response = indeterminate_app
        .oneshot(request("GET", path, Some("alice"), None))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(
        response.headers()["content-type"],
        "text/plain; charset=utf-8"
    );
    assert!(!the_text(response).await.is_empty());

    // These are fault injections at the catalog port, not invalid query
    // parameters or a claim that the in-memory adapter produces these faults.
    for (error, status) in [
        (
            CatalogError::invalid("catalog request refused"),
            StatusCode::BAD_REQUEST,
        ),
        (
            CatalogError::conflict("repository", "visible", "catalog conflict"),
            StatusCode::CONFLICT,
        ),
        (
            CatalogError::corrupt("repository", "visible", "unreadable"),
            StatusCode::INTERNAL_SERVER_ERROR,
        ),
        (
            CatalogError::unavailable("catalog offline"),
            StatusCode::SERVICE_UNAVAILABLE,
        ),
    ] {
        catalog.state.lock().unwrap().repository_listing_error = Some(error);
        let response = app
            .clone()
            .oneshot(request("GET", path, Some("alice"), None))
            .await
            .unwrap();
        assert_eq!(response.status(), status);
        assert_eq!(
            response.headers()["content-type"],
            "text/plain; charset=utf-8"
        );
        assert!(!the_text(response).await.is_empty());
    }
    catalog.state.lock().unwrap().repository_listing_error = None;

    let response = app
        .oneshot(request("GET", DOCUMENT_URL, None, None))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let bytes = axum::body::to_bytes(response.into_body(), 1024 * 1024)
        .await
        .unwrap();
    assert_eq!(bytes.as_ref(), SERVED_DOCUMENT);
    assert_eq!(bytes.as_ref(), export_api_doc().unwrap());
    let document: Value = serde_json::from_slice(&bytes).unwrap();
    let operation = document["paths"][path]["get"]
        .as_object()
        .expect("served contract omits the existing catalog repositories GET");
    assert!(
        operation
            .get("parameters")
            .is_none_or(|value| value.as_array().is_some_and(Vec::is_empty))
    );
    assert!(!operation.contains_key("requestBody"));
    assert_eq!(operation["security"], json!([{"bearer_auth": []}]));
    let responses = operation["responses"].as_object().unwrap();
    assert_eq!(
        responses.keys().map(String::as_str).collect::<Vec<_>>(),
        ["200", "400", "401", "409", "500", "503"]
    );
    assert!(
        responses["401"]["headers"]
            .get("WWW-Authenticate")
            .is_some()
    );
    for status in ["400", "401", "409", "500", "503"] {
        let content = responses[status]["content"].as_object().unwrap();
        assert_eq!(
            content.keys().map(String::as_str).collect::<Vec<_>>(),
            ["text/plain; charset=utf-8"]
        );
        assert_eq!(
            content["text/plain; charset=utf-8"]["schema"]["type"],
            "string"
        );
    }
    let content = responses["200"]["content"].as_object().unwrap();
    assert_eq!(
        content.keys().map(String::as_str).collect::<Vec<_>>(),
        ["application/json"]
    );
    assert_eq!(
        content["application/json"]["schema"]["$ref"],
        "#/components/schemas/RepositoryList"
    );
    let list = &document["components"]["schemas"]["RepositoryList"];
    assert_eq!(list["type"], "object");
    assert_eq!(list["required"], json!(["repositories"]));
    assert_eq!(list["properties"].as_object().unwrap().len(), 1);
    assert_eq!(list["properties"]["repositories"]["type"], "array");
    assert_eq!(
        list["properties"]["repositories"]["items"]["$ref"],
        "#/components/schemas/RepositorySummary"
    );
    let summary = &document["components"]["schemas"]["RepositorySummary"];
    assert_eq!(summary["type"], "object");
    assert_eq!(summary["properties"].as_object().unwrap().len(), 4);
    let required = summary["required"]
        .as_array()
        .unwrap()
        .iter()
        .map(|value| value.as_str().unwrap())
        .collect::<BTreeSet<_>>();
    assert_eq!(
        required,
        BTreeSet::from(["name", "format", "mode", "channel"])
    );
    for field in ["name", "format", "mode", "channel"] {
        assert_eq!(summary["properties"][field]["type"], "string");
        assert!(listed["repositories"][0][field].is_string());
        assert!(summary["properties"][field].get("enum").is_none());
    }
}

fn catalog_creation_policy() -> Arc<dyn AuthorizerPort> {
    cedar_of(
        r#"permit(
            principal == Iam::User::"hrn:hodei:iam::acme:User/alice",
            action in [Artifacts::Action::"CreateRepository", Artifacts::Action::"ReadRepository"],
            resource == Artifacts::Repository::"hrn:hodei:artifacts:eu:acme:repository/created"
        );"#,
    )
}

/// The router and Cedar are real; authentication is a port double, not JWT
/// cryptography. The memory catalog proves no Dgraph persistence or idempotency.
#[tokio::test]
async fn catalog_create_contract_matches_the_existing_http_surface() {
    use hodei_artifacts_api::openapi::{DOCUMENT_URL, SERVED_DOCUMENT, export_api_doc};

    let path = "/api/v1/catalog/repositories";
    let body = json!({"name": " created ", "format": "raw", "mode": "hosted", "unknown": true});
    let summary = json!({"name": "created", "format": "raw", "mode": "hosted", "channel": "open"});
    let (app, catalog, _dir) = the_app_with(catalog_creation_policy());
    // The manual parser accepts JSON even under a non-JSON content type and
    // Serde currently ignores unknown request fields.
    let mut creation = request("POST", path, Some("alice"), Some(body.clone()));
    creation
        .headers_mut()
        .insert("content-type", "text/plain".parse().unwrap());
    let response = app.clone().oneshot(creation).await.unwrap();
    assert_eq!(response.status(), StatusCode::CREATED);
    assert_eq!(response.headers()["content-type"], "application/json");
    assert!(response.headers().get("location").is_none());
    assert_eq!(the_body(response).await, summary);
    let response = app
        .clone()
        .oneshot(request("GET", path, Some("alice"), None))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(the_body(response).await, json!({"repositories": [summary]}));
    assert_eq!(catalog.state.lock().unwrap().repositories.len(), 1);

    for token in [Some("alice"), None] {
        let mut builder = Request::builder().method("POST").uri(path);
        if token.is_some() {
            builder = builder.header("authorization", "Bearer alice");
        }
        let response = app
            .clone()
            .oneshot(builder.body(Body::from("{")).unwrap())
            .await
            .unwrap();
        let expected = if token.is_some() {
            StatusCode::BAD_REQUEST
        } else {
            StatusCode::UNAUTHORIZED
        };
        assert_eq!(response.status(), expected);
        if token.is_none() {
            assert_eq!(response.headers()["www-authenticate"], "Bearer");
        }
        assert_eq!(
            response.headers()["content-type"],
            "text/plain; charset=utf-8"
        );
        assert!(!the_text(response).await.is_empty());
    }
    for invalid in [
        json!({"name": 42, "format": "raw", "mode": "hosted"}),
        json!({"name": "  ", "format": "raw", "mode": "hosted"}),
        json!({"name": "created", "format": "raw", "mode": "hosted", "region": "bad:region"}),
        json!({"name": "created", "format": "raw", "mode": "hosted", "settings": []}),
        json!({"name": "created", "format": "raw", "mode": "proxy"}),
    ] {
        let response = app
            .clone()
            .oneshot(request("POST", path, Some("alice"), Some(invalid)))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        assert_eq!(
            response.headers()["content-type"],
            "text/plain; charset=utf-8"
        );
        assert!(!the_text(response).await.is_empty());
    }
    for authorizer in [
        cedar_of(""),
        cedar_of(
            r#"permit(principal, action == Artifacts::Action::"CreateRepository", resource) when { context.missing_attribute };"#,
        ),
    ] {
        let (denied, denied_catalog, _denied_dir) = the_app_with(authorizer);
        let response = denied
            .oneshot(request("POST", path, Some("alice"), Some(body.clone())))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::FORBIDDEN);
        assert_eq!(
            response.headers()["content-type"],
            "text/plain; charset=utf-8"
        );
        assert!(!the_text(response).await.is_empty());
        assert!(denied_catalog.state.lock().unwrap().repositories.is_empty());
    }
    for unavailable in [
        the_app_without_a_catalog(),
        the_app_with_an_unavailable_authenticator(),
    ] {
        let response = unavailable
            .oneshot(request("POST", path, Some("alice"), Some(body.clone())))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(
            response.headers()["content-type"],
            "text/plain; charset=utf-8"
        );
        assert!(!the_text(response).await.is_empty());
    }
    // Fault injection models the writer's declared errors; MemoryCatalog's
    // normal insert overwrites and cannot establish duplicate-create semantics.
    for (error, status) in [
        (
            CatalogError::conflict("repository", "created", "different content"),
            StatusCode::CONFLICT,
        ),
        (
            CatalogError::corrupt("repository", "created", "unreadable"),
            StatusCode::INTERNAL_SERVER_ERROR,
        ),
        (
            CatalogError::unavailable("writer offline"),
            StatusCode::SERVICE_UNAVAILABLE,
        ),
    ] {
        catalog.state.lock().unwrap().repository_creation_error = Some(error);
        let response = app
            .clone()
            .oneshot(request("POST", path, Some("alice"), Some(body.clone())))
            .await
            .unwrap();
        assert_eq!(response.status(), status);
        assert_eq!(
            response.headers()["content-type"],
            "text/plain; charset=utf-8"
        );
        assert!(!the_text(response).await.is_empty());
    }
    catalog.state.lock().unwrap().repository_creation_error = None;

    // All HTTP controls precede the missing-operation oracle.
    let response = app
        .oneshot(request("GET", DOCUMENT_URL, None, None))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let bytes = axum::body::to_bytes(response.into_body(), 1024 * 1024)
        .await
        .unwrap();
    assert_eq!(bytes.as_ref(), SERVED_DOCUMENT);
    assert_eq!(bytes.as_ref(), export_api_doc().unwrap());
    let document: Value = serde_json::from_slice(&bytes).unwrap();
    let operation = document["paths"][path]["post"]
        .as_object()
        .expect("served contract omits the existing catalog repositories POST");
    assert_eq!(operation["security"], json!([{"bearer_auth": []}]));
    assert!(
        operation
            .get("parameters")
            .is_none_or(|value| value.as_array().is_some_and(Vec::is_empty))
    );
    let request_body = &operation["requestBody"];
    assert_eq!(request_body["required"], true);
    assert_eq!(
        request_body["content"]["application/json"]["schema"]["$ref"],
        "#/components/schemas/CreateRepositoryBody"
    );
    let responses = operation["responses"].as_object().unwrap();
    assert_eq!(
        responses.keys().map(String::as_str).collect::<Vec<_>>(),
        ["201", "400", "401", "403", "409", "500", "501", "503"]
    );
    assert_eq!(
        responses["201"]["content"]["application/json"]["schema"]["$ref"],
        "#/components/schemas/RepositorySummary"
    );
    assert!(responses["201"].get("headers").is_none());
    assert!(
        responses["401"]["headers"]
            .get("WWW-Authenticate")
            .is_some()
    );
    for status in ["400", "401", "403", "409", "500", "501", "503"] {
        let content = responses[status]["content"].as_object().unwrap();
        assert_eq!(
            content.keys().map(String::as_str).collect::<Vec<_>>(),
            ["text/plain; charset=utf-8"]
        );
        assert_eq!(
            content["text/plain; charset=utf-8"]["schema"]["type"],
            "string"
        );
    }
    // Missing deployment capabilities (501) are documented statically here;
    // this no-graph fixture does not establish a deployed capability matrix.
    let schema = &document["components"]["schemas"]["CreateRepositoryBody"];
    let properties = schema["properties"].as_object().unwrap();
    assert_eq!(
        properties
            .keys()
            .map(String::as_str)
            .collect::<BTreeSet<_>>(),
        BTreeSet::from(["name", "format", "mode", "region", "settings"])
    );
    assert_eq!(schema["required"], json!(["name", "format", "mode"]));
    assert!(schema.get("additionalProperties").is_none());
    for field in ["name", "format", "mode"] {
        assert_eq!(properties[field]["type"], "string");
        assert!(properties[field].get("enum").is_none());
    }
    assert!(properties["name"].get("maxLength").is_none());
    assert_eq!(properties["region"]["type"], json!(["string", "null"]));
    // Value intentionally leaves JSON shape open; runtime requires an object
    // when settings is non-null and applies the existing modality validators.
    assert!(properties["settings"].get("type").is_none());
    let summary_schema = &document["components"]["schemas"]["RepositorySummary"];
    assert_eq!(summary_schema["properties"].as_object().unwrap().len(), 4);
    for field in ["name", "format", "mode", "channel"] {
        assert_eq!(summary_schema["properties"][field]["type"], "string");
    }
}

/// The account of the first principal.
const ACCOUNT: &str = "acme";
/// The account of the second principal.
const OTHER: &str = "other";
/// The address the deployment is published at.
const PUBLIC_BASE_URL: &str = "https://artifacts.example.com";

// ---------------------------------------------------------------------------
// The catalog of the test
// ---------------------------------------------------------------------------

/// What the catalog of the test keeps.
#[derive(Default)]
struct CatalogState {
    repository_listing_error: Option<CatalogError>,
    repository_creation_error: Option<CatalogError>,
    repositories: BTreeMap<(String, String), RepositoryDescriptor>,
    assets: BTreeMap<(String, String, String), AssetRecord>,
    versions: BTreeMap<(String, String, String, String), PackageVersion>,
    references: BTreeMap<(String, String, String), BlobReference>,
    tags: BTreeMap<(String, String, String), MutableTag>,
    /// Whether the publication answers that the repository is not there.
    ///
    /// It is the **race** of the publication: the row of the repository of
    /// the account disappears between that it is created and that the
    /// descriptor is published. The catalog answers `Missing` and the
    /// registry answers a `404`, and the contract declares it.
    publish_missing: bool,
}

/// A catalog in memory.
///
/// It is the catalog of the release with the storage in memory: the rows
/// are the rows and the rules are the rules, and nothing here talks to a
/// database.
#[derive(Default)]
struct MemoryCatalog {
    state: Mutex<CatalogState>,
}

impl MemoryCatalog {
    fn add_repository(&self, account: &str, repo_key: &str, format: RepositoryFormat) {
        let now = chrono::Utc::now();
        let descriptor = RepositoryDescriptor {
            hrn: hodei_catalog::repository_hrn("hodei", "artifacts", "eu", account, repo_key),
            account: account.to_string(),
            repo_key: repo_key.to_string(),
            format,
            mode: RepositoryMode::Hosted,
            config: RepositoryConfig::new(DigestScope::Global),
            created_at: now,
            updated_at: now,
        };
        self.state
            .lock()
            .expect("the catalog")
            .repositories
            .insert((account.to_string(), repo_key.to_string()), descriptor);
    }

    /// The repository of the account disappears between that it is created
    /// and that the descriptor is published.
    ///
    /// It is the **race** of the publication: the catalog answers
    /// `Missing` and the registry answers a `404`.
    fn the_repository_disappears(&self) {
        self.state.lock().expect("the catalog").publish_missing = true;
    }
}

#[async_trait]
impl CatalogReader for MemoryCatalog {
    async fn repository(
        &self,
        principal_account: &str,
        repo_key: &str,
    ) -> Result<RepositoryDescriptor, CatalogError> {
        self.state
            .lock()
            .expect("the catalog")
            .repositories
            .get(&(principal_account.to_string(), repo_key.to_string()))
            .cloned()
            .ok_or_else(|| CatalogError::missing("repository", repo_key))
    }

    async fn assets_under(
        &self,
        principal_account: &str,
        repository: &str,
        prefix: &str,
    ) -> Result<Vec<AssetRecord>, CatalogError> {
        let guard = self.state.lock().expect("the catalog");
        let mut found: Vec<AssetRecord> = guard
            .assets
            .values()
            .filter(|asset| {
                asset.account == principal_account
                    && asset.repository == repository
                    && asset.asset_path.starts_with(prefix)
            })
            .cloned()
            .collect();
        found.sort_by(|one, other| one.asset_path.cmp(&other.asset_path));
        Ok(found)
    }

    async fn assets_page(
        &self,
        principal_account: &str,
        repository: &str,
        prefix: &str,
        after: Option<(&str, &str)>,
        limit: usize,
    ) -> Result<CatalogPage, CatalogError> {
        let guard = self.state.lock().expect("the catalog");
        // The rows of the prefix, in the order of the identity: the name,
        // then the version as text. The cursor keeps what follows it, and
        // the page is what the limit bounds.
        let mut found: Vec<AssetRecord> = guard
            .assets
            .values()
            .filter(|asset| {
                asset.account == principal_account
                    && asset.repository == repository
                    && asset.asset_path.starts_with(prefix)
            })
            .filter(|asset| match after {
                None => true,
                Some((name, version)) => {
                    (
                        asset.coordinates.package_name.as_str(),
                        asset.coordinates.package_version.as_str(),
                    ) > (name, version)
                }
            })
            .cloned()
            .collect();
        found.sort_by(|one, other| {
            one.coordinates
                .package_name
                .cmp(&other.coordinates.package_name)
                .then_with(|| {
                    one.coordinates
                        .package_version
                        .cmp(&other.coordinates.package_version)
                })
        });
        let more = found.len() > limit;
        found.truncate(limit);
        Ok(CatalogPage { items: found, more })
    }

    async fn assets_of_package(
        &self,
        principal_account: &str,
        repository: &str,
        prefix: &str,
        package_name: &str,
    ) -> Result<Vec<AssetRecord>, CatalogError> {
        let guard = self.state.lock().expect("the catalog");
        // The exact read of one identity: the rows whose name is the one
        // asked, without walking the prefix.
        let mut found: Vec<AssetRecord> = guard
            .assets
            .values()
            .filter(|asset| {
                asset.account == principal_account
                    && asset.repository == repository
                    && asset.asset_path.starts_with(prefix)
                    && asset.coordinates.package_name == package_name
            })
            .cloned()
            .collect();
        found.sort_by(|one, other| {
            one.coordinates
                .package_version
                .cmp(&other.coordinates.package_version)
        });
        Ok(found)
    }

    async fn asset(
        &self,
        principal_account: &str,
        repository: &str,
        asset_path: &str,
    ) -> Result<AssetRecord, CatalogError> {
        self.state
            .lock()
            .expect("the catalog")
            .assets
            .get(&(
                principal_account.to_string(),
                repository.to_string(),
                asset_path.to_string(),
            ))
            .cloned()
            .ok_or_else(|| CatalogError::missing("asset", asset_path))
    }

    async fn version(
        &self,
        principal_account: &str,
        repository: &str,
        coordinates: &PackageCoordinates,
    ) -> Result<PackageVersion, CatalogError> {
        self.state
            .lock()
            .expect("the catalog")
            .versions
            .get(&(
                principal_account.to_string(),
                repository.to_string(),
                coordinates.package_name.clone(),
                coordinates.package_version.clone(),
            ))
            .cloned()
            .ok_or_else(|| CatalogError::missing("version", &coordinates.package_version))
    }

    async fn tag(
        &self,
        principal_account: &str,
        repository: &str,
        tag_name: &str,
    ) -> Result<MutableTag, CatalogError> {
        self.state
            .lock()
            .expect("the catalog")
            .tags
            .get(&(
                principal_account.to_string(),
                repository.to_string(),
                tag_name.to_string(),
            ))
            .cloned()
            .ok_or_else(|| CatalogError::missing("tag", tag_name))
    }

    async fn reference(
        &self,
        principal_account: &str,
        repository: &str,
        asset_path: &str,
    ) -> Result<BlobReference, CatalogError> {
        self.state
            .lock()
            .expect("the catalog")
            .references
            .get(&(
                principal_account.to_string(),
                repository.to_string(),
                asset_path.to_string(),
            ))
            .cloned()
            .ok_or_else(|| CatalogError::missing("reference", asset_path))
    }

    async fn tags(
        &self,
        principal_account: &str,
        repository: &str,
    ) -> Result<Vec<MutableTag>, CatalogError> {
        Ok(self
            .state
            .lock()
            .expect("the catalog")
            .tags
            .values()
            .filter(|tag| tag.account == principal_account && tag.repository == repository)
            .cloned()
            .collect())
    }

    async fn referrers(
        &self,
        principal_account: &str,
        repository: &str,
        _subject: &ContentDigest,
    ) -> Result<Vec<ReferrerRecord>, CatalogError> {
        let guard = self.state.lock().expect("the catalog");
        Ok(guard
            .assets
            .values()
            .filter(|asset| {
                asset.account == principal_account
                    && asset.repository == repository
                    && asset.subject.is_some()
            })
            .map(|asset| ReferrerRecord {
                account: asset.account.clone(),
                repository: asset.repository.clone(),
                asset_path: asset.asset_path.clone(),
                digest: asset.digest.clone(),
                size_bytes: asset.size_bytes,
                subject: asset.subject.clone().expect("a referrer has a subject"),
            })
            .collect())
    }
}

#[async_trait]
impl CatalogWriter for MemoryCatalog {
    async fn create_repository(
        &self,
        principal_account: &str,
        descriptor: RepositoryDescriptor,
    ) -> Result<RepositoryDescriptor, CatalogError> {
        let mut state = self.state.lock().expect("the catalog");
        if let Some(error) = &state.repository_creation_error {
            return Err(error.clone());
        }
        state.repositories.insert(
            (principal_account.to_string(), descriptor.repo_key.clone()),
            descriptor.clone(),
        );
        Ok(descriptor)
    }

    async fn update_config(
        &self,
        principal_account: &str,
        repo_key: &str,
        config: RepositoryConfig,
    ) -> Result<RepositoryDescriptor, CatalogError> {
        let mut guard = self.state.lock().expect("the catalog");
        let descriptor = guard
            .repositories
            .get_mut(&(principal_account.to_string(), repo_key.to_string()))
            .ok_or_else(|| CatalogError::missing("repository", repo_key))?;
        descriptor.config = config;
        Ok(descriptor.clone())
    }

    async fn publish(
        &self,
        principal_account: &str,
        publication: Publication,
    ) -> Result<PublishOutcome, CatalogError> {
        let mut guard = self.state.lock().expect("the catalog");
        // The race of the publication: the row of the repository of the
        // account is not there any more.
        if guard.publish_missing {
            return Err(CatalogError::missing("repository", &publication.repository));
        }
        let key = (
            principal_account.to_string(),
            publication.repository.clone(),
            publication.asset_path.clone(),
        );
        let existing = guard.assets.get(&key).cloned();
        if let Some(precondition) = &publication.precondition {
            match precondition {
                Precondition::Absent if existing.is_some() => {
                    return Err(CatalogError::PreconditionFailed {
                        kind: "asset",
                        key: publication.asset_path.clone(),
                        detail: "the asset is already there".to_string(),
                    });
                }
                Precondition::Present(expected) => match &existing {
                    Some(current) if expected.contains(&current.digest) => {}
                    _ => {
                        return Err(CatalogError::PreconditionFailed {
                            kind: "asset",
                            key: publication.asset_path.clone(),
                            detail: "the digest is not the one that was there".to_string(),
                        });
                    }
                },
                _ => {}
            }
        }
        // The catalog is immutable by default: a path that already points
        // to a version does not move on its own.
        if !publication.overwrite && existing.is_some() {
            return Err(CatalogError::conflict(
                "asset",
                &publication.asset_path,
                "the asset is already there",
            ));
        }
        let now = chrono::Utc::now();
        let version = PackageVersion {
            account: principal_account.to_string(),
            repository: publication.repository.clone(),
            coordinates: publication.coordinates.clone(),
            digest: publication.digest.clone(),
            size_bytes: publication.size_bytes,
            published_at: now,
        };
        let asset = AssetRecord {
            account: principal_account.to_string(),
            repository: publication.repository.clone(),
            asset_path: publication.asset_path.clone(),
            coordinates: publication.coordinates.clone(),
            digest: publication.digest.clone(),
            size_bytes: publication.size_bytes,
            subject: publication.subject.clone(),
            updated_at: now,
        };
        let reference = BlobReference {
            account: principal_account.to_string(),
            repository: publication.repository.clone(),
            asset_path: publication.asset_path.clone(),
            digest: publication.digest.clone(),
            scope: DigestScope::Global,
            size_bytes: publication.size_bytes,
            trust_state: TrustState::Quarantined,
            updated_at: now,
        };
        let created = existing.is_none();
        guard.assets.insert(key.clone(), asset.clone());
        guard.references.insert(key, reference.clone());
        guard.versions.insert(
            (
                principal_account.to_string(),
                publication.repository.clone(),
                publication.coordinates.package_name.clone(),
                publication.coordinates.package_version.clone(),
            ),
            version.clone(),
        );
        Ok(PublishOutcome {
            version,
            asset,
            reference,
            created,
            disposition: if created {
                AssetDisposition::Created
            } else {
                AssetDisposition::Replaced
            },
        })
    }

    async fn move_tag(
        &self,
        principal_account: &str,
        repository: &str,
        tag_name: &str,
        coordinates: PackageCoordinates,
    ) -> Result<MutableTag, CatalogError> {
        let now = chrono::Utc::now();
        let tag = MutableTag {
            account: principal_account.to_string(),
            repository: repository.to_string(),
            tag_name: tag_name.to_string(),
            coordinates,
            updated_at: now,
        };
        self.state.lock().expect("the catalog").tags.insert(
            (
                principal_account.to_string(),
                repository.to_string(),
                tag_name.to_string(),
            ),
            tag.clone(),
        );
        Ok(tag)
    }

    async fn move_asset(
        &self,
        _principal_account: &str,
        _repository: &str,
        asset_path: &str,
        _coordinates: PackageCoordinates,
    ) -> Result<AssetRecord, CatalogError> {
        Err(CatalogError::missing("asset", asset_path))
    }

    /// The deletion of an asset: its row and its reference to the blob.
    ///
    /// It is the operation that the raw surface uses to delete a file of a
    /// repository, and the one that leaves the artifact without a row.
    async fn delete_asset(
        &self,
        principal_account: &str,
        repository: &str,
        asset_path: &str,
        _actor: &str,
        _correlation_id: &str,
    ) -> Result<AssetDeletion, CatalogError> {
        let mut guard = self.state.lock().expect("the catalog");
        let key = (
            principal_account.to_string(),
            repository.to_string(),
            asset_path.to_string(),
        );
        let removed = guard.assets.remove(&key).is_some();
        guard.references.remove(&key);
        Ok(AssetDeletion {
            removed,
            released: vec![],
            versions_removed: usize::from(removed),
            settled: true,
            partial: false,
        })
    }
}

#[async_trait]
impl CatalogSearch for MemoryCatalog {
    async fn repositories(
        &self,
        principal_account: &str,
    ) -> Result<Vec<RepositoryDescriptor>, CatalogError> {
        if let Some(error) = &self
            .state
            .lock()
            .expect("the catalog")
            .repository_listing_error
        {
            return Err(error.clone());
        }
        Ok(self
            .state
            .lock()
            .expect("the catalog")
            .repositories
            .values()
            .filter(|repository| repository.account == principal_account)
            .cloned()
            .collect())
    }

    async fn search(
        &self,
        principal_account: &str,
        repositories: &[RepositoryDescriptor],
        query: &SearchQuery,
    ) -> Result<SearchPage, CatalogError> {
        let guard = self.state.lock().expect("the catalog");
        let mut results: Vec<SearchHit> = guard
            .assets
            .values()
            .filter(|asset| asset.account == principal_account)
            .filter(|asset| {
                repositories
                    .iter()
                    .any(|repository| repository.repo_key == asset.repository)
            })
            .filter(|asset| {
                query
                    .package_name
                    .as_ref()
                    .is_none_or(|name| &asset.coordinates.package_name == name)
            })
            .filter(|asset| {
                query
                    .package_version
                    .as_ref()
                    .is_none_or(|version| &asset.coordinates.package_version == version)
            })
            .map(|asset| {
                let format = guard
                    .repositories
                    .values()
                    .find(|repository| repository.repo_key == asset.repository)
                    .map(|repository| repository.format)
                    .unwrap_or(RepositoryFormat::Raw);
                SearchHit {
                    repository: asset.repository.clone(),
                    format,
                    asset_path: asset.asset_path.clone(),
                    package_name: asset.coordinates.package_name.clone(),
                    package_version: asset.coordinates.package_version.clone(),
                    digest: asset.digest.clone(),
                    size_bytes: asset.size_bytes,
                    trust_state: TrustState::Quarantined,
                    updated_at: asset.updated_at,
                }
            })
            .collect();
        results.sort_by(|one, other| {
            one.repository
                .cmp(&other.repository)
                .then_with(|| one.package_name.cmp(&other.package_name))
                .then_with(|| one.package_version.cmp(&other.package_version))
        });
        let total = results.len();
        let limit = query.limit.min(query.limit.max(1));
        let page: Vec<SearchHit> = results.into_iter().skip(query.offset).take(limit).collect();
        Ok(SearchPage {
            total: Some(total),
            more: false,
            limit,
            offset: query.offset,
            results: page,
        })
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
/// The registry of the descriptors does not touch the policies, and the
/// adapter says so by refusing everything.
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
            "upper" => ("Acme", "upper"),
            "dave" => (ACCOUNT, "dave"),
            _ => return Err(AuthenticationError::InvalidCredentials),
        };
        Ok(PrincipalClaims::new(
            PrincipalId::new(format!("hrn:hodei:iam::{account}:User/{name}")).unwrap(),
            AccountId::new(account).unwrap(),
        ))
    }
}

/// An authenticator that cannot answer.
///
/// The verifier of the deployment is down: the credential is not refused,
/// the verifier cannot say who carries it. The surface answers a `503`,
/// because a `401` would tell the caller to change a credential that was
/// fine.
struct UnavailableAuthenticator;

#[async_trait]
impl PrincipalAuthenticator for UnavailableAuthenticator {
    async fn authenticate(
        &self,
        _credentials: &Credentials,
    ) -> Result<PrincipalClaims, AuthenticationError> {
        Err(AuthenticationError::ProviderUnavailable(
            "the verifier of the deployment is down".to_string(),
        ))
    }
}

/// The policy of the test.
///
/// Alice may reach the administrative surface, may create the repository
/// of her account and may read what is published in it. Bob may read
/// nothing: he is an ordinary user of the account. Carol is another
/// account and has nothing of the first one.
fn cedar() -> Arc<dyn AuthorizerPort> {
    let policy = r#"permit(
        principal == Iam::User::"hrn:hodei:iam::Acme:User/upper",
        action in [Admin::Action::"AccessAdminApi", Artifacts::Action::"CreateRepository"],
        resource
    );
    permit(
        principal == Iam::User::"hrn:hodei:iam::acme:User/alice",
        action == Admin::Action::"AccessAdminApi",
        resource
    );
    permit(
        principal == Iam::User::"hrn:hodei:iam::acme:User/alice",
        action == Artifacts::Action::"CreateRepository",
        resource
    );
    permit(
        principal == Iam::User::"hrn:hodei:iam::acme:User/alice",
        action == Artifacts::Action::"DownloadAsset",
        resource
    );
    permit(
        principal == Iam::User::"hrn:hodei:iam::acme:User/dave",
        action == Admin::Action::"AccessAdminApi",
        resource
    );
    permit(
        principal == Iam::User::"hrn:hodei:iam::acme:User/dave",
        action == Artifacts::Action::"DownloadAsset",
        resource == Artifacts::Repository::"hrn:hodei:artifacts:eu:acme:repository/mcp-registry"
    );
    permit(
        principal == Iam::User::"hrn:hodei:iam::acme:User/bob",
        action == Artifacts::Action::"DownloadAsset",
        resource == Artifacts::Repository::"hrn:hodei:artifacts:eu:acme:repository/mcp-registry"
    );"#;
    cedar_of(policy)
}

/// A policy that lets the account publish and denies it the reading of the
/// registry.
///
/// The permission to read the registry (`DownloadAsset` on the
/// `mcp-registry` repository) is the one that decides the `403` of the
/// read surface.
fn cedar_without_reading() -> Arc<dyn AuthorizerPort> {
    cedar_of(
        r#"permit(
        principal == Iam::User::"hrn:hodei:iam::acme:User/alice",
        action in [Admin::Action::"AccessAdminApi", Artifacts::Action::"CreateRepository"],
        resource
    );"#,
    )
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

/// The application of the test, with the authorizer it is given.
fn app_with(
    authorizer: Arc<dyn AuthorizerPort>,
    catalog: Arc<MemoryCatalog>,
    store: Arc<FileBlobStore>,
    spool_dir: std::path::PathBuf,
) -> axum::Router {
    let root =
        CompositionRoot::production(Arc::new(StubSchemaStorage), Arc::new(StubPolicyAdapter));
    let state = AppState::from_composition_root("test".to_string(), root)
        .with_authorization(authorizer)
        .with_authenticator(Arc::new(TestAuthenticator))
        .with_catalog(catalog.clone(), catalog.clone())
        .with_catalog_search(catalog)
        .with_content_store(store)
        // The raw surface serves through the common verified reader
        // (HSP-410), whose deployment wires a private spool place; the
        // test's deployment wires its own, exactly as the graph profile
        // wires the production one. Without it the strict read refuses
        // (never falls back to an unverified read).
        .with_verified_spool_dir(spool_dir)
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

/// The application of the test **without a catalog**: the surface cannot
/// read it, and it says so with a `503`.
fn the_app_without_a_catalog() -> axum::Router {
    let dir = tempfile::tempdir().expect("the directory of the test");
    let store =
        Arc::new(FileBlobStore::new(dir.path().join("cas")).expect("the store of the test"));
    let root =
        CompositionRoot::production(Arc::new(StubSchemaStorage), Arc::new(StubPolicyAdapter));
    let state = AppState::from_composition_root("test".to_string(), root)
        .with_authorization(cedar())
        .with_authenticator(Arc::new(TestAuthenticator))
        .with_content_store(store)
        .with_public_url(
            hodei_artifacts_api::public_url::PublicUrl::of(Some(PUBLIC_BASE_URL), &[])
                .expect("the public address of the test"),
        );
    let mut config = AppConfig::default();
    config.security.admin_api_enabled = true;
    config.public_url.public_base_url = Some(PUBLIC_BASE_URL.to_string());
    build_router(state, &config)
}

/// The application of the test, with its catalog and its store.
fn the_app() -> (axum::Router, Arc<MemoryCatalog>, tempfile::TempDir) {
    the_app_with(cedar())
}

/// The application of the test with an authenticator that cannot answer.
///
/// The surface cannot say who asks, and it says so with a `503`: the
/// credential is not refused, the verifier cannot answer.
fn the_app_with_an_unavailable_authenticator() -> axum::Router {
    let dir = tempfile::tempdir().expect("the directory of the test");
    let store =
        Arc::new(FileBlobStore::new(dir.path().join("cas")).expect("the store of the test"));
    let catalog = Arc::new(MemoryCatalog::default());
    let root =
        CompositionRoot::production(Arc::new(StubSchemaStorage), Arc::new(StubPolicyAdapter));
    let state = AppState::from_composition_root("test".to_string(), root)
        .with_authorization(cedar())
        .with_authenticator(Arc::new(UnavailableAuthenticator))
        .with_catalog(catalog.clone(), catalog.clone())
        .with_catalog_search(catalog)
        .with_content_store(store)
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

/// The application of the test with the authorizer it is given, with its
/// catalog and its store.
fn the_app_with(
    authorizer: Arc<dyn AuthorizerPort>,
) -> (axum::Router, Arc<MemoryCatalog>, tempfile::TempDir) {
    let dir = tempfile::tempdir().expect("the directory of the test");
    let store =
        Arc::new(FileBlobStore::new(dir.path().join("cas")).expect("the store of the test"));
    let catalog = Arc::new(MemoryCatalog::default());
    let spool = dir.path().join("verified-spool");
    (
        app_with(authorizer, catalog.clone(), store, spool),
        catalog,
        dir,
    )
}

// ---------------------------------------------------------------------------
// The requests
// ---------------------------------------------------------------------------

/// A request with a credential.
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

/// The body of an answer, read as JSON.
async fn the_body(response: axum::response::Response) -> Value {
    let bytes = axum::body::to_bytes(response.into_body(), 1024 * 1024)
        .await
        .expect("the body");
    serde_json::from_slice(&bytes).unwrap_or(Value::Null)
}

/// The descriptor of a server, as it is published.
///
/// The description is the one the registry composes: the publication
/// profile is closed, and the publisher does not write prose.
fn the_descriptor(name: &str, version: &str) -> Value {
    json!({
        "$schema": "https://static.modelcontextprotocol.io/schemas/2025-12-11/server.schema.json",
        "name": name,
        "description": mcp::profile::the_description(name),
        "version": version,
        "remotes": [{ "type": "streamable-http", "url": "https://weather.example.com/mcp" }]
    })
}

/// The path of the publication of a version.
fn the_publication_path(name: &str, version: &str) -> String {
    format!(
        "/api/v1/mcp/servers/{}/versions/{version}",
        name.replace('/', "%2F")
    )
}

/// A descriptor that points at a package of this deployment.
///
/// The package is an npm one and its address is the address of this
/// deployment: the registry resolves it instead of taking it for a
/// reference to somewhere else.
fn a_descriptor_with_a_package() -> Value {
    let mut descriptor = the_descriptor("acme/weather", "1.0.0");
    descriptor["packages"] = json!([{
        "registryType": "npm",
        "registryBaseUrl": format!("{PUBLIC_BASE_URL}/npm/npm-packages"),
        "identifier": "weather-mcp",
        "version": "1.0.0",
        "fileSha256": the_tarball_digest(),
        "transport": { "type": "stdio" }
    }]);
    descriptor
}

/// The package of the descriptor is really there.
///
/// The three things that make a package of this deployment resolvable: the
/// repository, the blob and the row of the catalog.
async fn the_package_is_there(catalog: &MemoryCatalog, dir: &tempfile::TempDir) {
    catalog.add_repository(ACCOUNT, "npm-packages", RepositoryFormat::Npm);
    let digest = ContentDigest::sha256(the_tarball_digest());
    let store = FileBlobStore::new(dir.path().join("cas")).expect("the store");
    store
        .put(&the_tarball())
        .await
        .expect("the tarball is stored");
    catalog
        .publish(
            ACCOUNT,
            Publication {
                repository: "npm-packages".to_string(),
                asset_path: "weather-mcp/-/weather-mcp-1.0.0.tgz".to_string(),
                coordinates: PackageCoordinates {
                    package_name: "weather-mcp".to_string(),
                    package_version: "1.0.0".to_string(),
                },
                digest: digest.clone(),
                size_bytes: the_tarball().len() as u64,
                tags: Vec::new(),
                actor: "alice".to_string(),
                correlation_id: "test".to_string(),
                overwrite: false,
                precondition: None,
                subject: None,
            },
        )
        .await
        .expect("the package is published");
}

/// The moments of a published version, as the registry serves them.
///
/// The `publishedAt` and the `updatedAt` of the metadata of the contract:
/// the first is when it was published, the second is when it last moved.
async fn the_moment_of(app: axum::Router, version: &str) -> (String, String) {
    let response = app
        .oneshot(request(
            "GET",
            &format!("/v0.1/servers/acme%2Fweather/versions/{version}"),
            Some("alice"),
            None,
        ))
        .await
        .expect("the response");
    assert_eq!(response.status(), StatusCode::OK);
    let body = the_body(response).await;
    let official = &body["_meta"]["io.modelcontextprotocol.registry/official"];
    (
        official["publishedAt"]
            .as_str()
            .expect("the moment of the publication")
            .to_string(),
        official["updatedAt"]
            .as_str()
            .expect("the moment of the last move")
            .to_string(),
    )
}

// ---------------------------------------------------------------------------
// The publication and the discovery
// ---------------------------------------------------------------------------

fn stored_files(path: &std::path::Path) -> usize {
    std::fs::read_dir(path)
        .map(|entries| {
            entries
                .flatten()
                .map(|entry| {
                    if entry.path().is_dir() {
                        stored_files(&entry.path())
                    } else {
                        1
                    }
                })
                .sum()
        })
        .unwrap_or(0)
}

/// What the catalog holds after a publication that was refused.
///
/// The proof of the no-persistence is not the absence of a file: it is
/// the absence of **everything**: no repository of the registry of the
/// account, no asset, no version, no reference and no byte in the store.
fn the_catalog_is_empty(catalog: &MemoryCatalog) {
    let state = catalog.state.lock().expect("the catalog");
    assert!(
        !state.repositories.contains_key(&(
            ACCOUNT.to_string(),
            mcp::REGISTRY_REPOSITORY_KEY.to_string()
        )),
        "the registry of the account was not created"
    );
    assert!(
        state.assets.is_empty(),
        "there is no asset: {:?}",
        state.assets
    );
    assert!(state.versions.is_empty(), "there is no version");
    assert!(state.references.is_empty(), "there is no reference");
}

/// A document that carries a property the closed profile does not have.
fn a_document_with_a_property_outside_the_profile() -> Value {
    let mut document = the_descriptor("acme/weather", "1.0.0");
    document["surprise"] = json!("what the profile does not have");
    document
}

/// A document that carries a literal where a slot of a credential goes.
fn a_document_with_a_literal_credential() -> Value {
    let mut document = the_descriptor("acme/weather", "1.0.0");
    document["remotes"][0]["headers"] = json!([{
        "name": "Authorization", "isSecret": true, "value": "Bearer identifiable-test-secret"
    }]);
    document
}

/// A document whose description is prose written by the publisher.
fn a_document_with_a_free_description() -> Value {
    let mut document = the_descriptor("acme/weather", "1.0.0");
    document["description"] = json!("Configure the token in your client, never publish it.");
    document
}

/// A document whose address carries a credential in it.
fn a_document_with_a_credential_in_the_address() -> Value {
    let mut document = the_descriptor("acme/weather", "1.0.0");
    document["remotes"][0]["url"] = json!("https://user:identifiable-test-secret@example.com/mcp");
    document
}

/// A document whose package carries environment variables.
fn a_document_with_environment_variables() -> Value {
    let mut document = the_descriptor("acme/weather", "1.0.0");
    document["packages"] = json!([{
        "registryType": "npm",
        "identifier": "weather-mcp",
        "version": "1.0.0",
        "fileSha256": "a".repeat(64),
        "transport": { "type": "stdio" },
        "environmentVariables": [{ "name": "API_KEY", "value": "identifiable-test-secret" }]
    }]);
    document
}

/// The documents that the closed profile refuses, and why.
///
/// The list is the list of the slots of the contract where a publisher
/// could write something: the prose of the description, the headers of a
/// remote, the environment variables of a package and the credentials of
/// an address.
fn the_documents_outside_the_profile() -> Vec<(&'static str, Value)> {
    vec![
        (
            "a property that is not part of the profile",
            a_document_with_a_property_outside_the_profile(),
        ),
        (
            "a literal credential in a header",
            a_document_with_a_literal_credential(),
        ),
        (
            "a description written by the publisher",
            a_document_with_a_free_description(),
        ),
        (
            "a credential in the address of a remote",
            a_document_with_a_credential_in_the_address(),
        ),
        (
            "environment variables in a package",
            a_document_with_environment_variables(),
        ),
    ]
}

/// A document that does not fit the closed profile leaves no trace.
///
/// Nothing is written: not the repository of the registry of the
/// account, not an asset, not a version, not a reference and not a byte
/// in the store of the content.
#[tokio::test]
async fn a_document_outside_the_closed_profile_leaves_no_trace() {
    for (why, document) in the_documents_outside_the_profile() {
        let (app, catalog, dir) = the_app();
        let response = app
            .clone()
            .oneshot(request(
                "PUT",
                &the_publication_path("acme/weather", "1.0.0"),
                Some("alice"),
                Some(document),
            ))
            .await
            .unwrap();
        assert_eq!(
            response.status(),
            StatusCode::UNPROCESSABLE_ENTITY,
            "{why}: {:?}",
            the_body(response).await
        );
        let body = the_body(
            app.clone()
                .oneshot(request("GET", "/v0.1/servers", Some("alice"), None))
                .await
                .unwrap(),
        )
        .await;
        assert_eq!(body["metadata"]["count"], 0, "{why}: the listing is empty");
        the_catalog_is_empty(&catalog);
        assert_eq!(stored_files(&dir.path().join("cas")), 0, "{why}: no byte");
    }
}

/// The free slots of a package, with a credential written in them.
///
/// They are the slots that the closed profile closes: the registry type,
/// the identifier (a name, or the address of a bundle), the version, the
/// base URL of the registry and the digest.
///
/// The registry the packages point at is **another** one, and that is
/// the point. A package of another registry is a reference and the
/// resolution does not look at it, so the only door between the document
/// and the store is the profile: a `422` can only come from there. With
/// a registry of this deployment a package that is not there is a `422`
/// as well, and the test would stay green with the slots open.
fn the_documents_with_a_credential_in_a_package_slot() -> Vec<(&'static str, &'static str, Value)> {
    let a_package_of_another_registry = |registry_type: &str, identifier: &str| {
        let mut document = the_descriptor("acme/weather", "1.0.0");
        document["packages"] = json!([{
            "registryType": registry_type,
            "registryBaseUrl": "https://registry.npmjs.org",
            "identifier": identifier,
            "version": "1.0.0",
            "fileSha256": "a".repeat(64),
            "transport": { "type": "stdio" }
        }]);
        document
    };
    let with = |mut document: Value, property: &str, value: &str| {
        document["packages"][0][property] = json!(value);
        document
    };
    let mut slots: Vec<(&'static str, &'static str, Value)> = vec![
        (
            "the registry type",
            "packages[0].registryType",
            with(
                a_package_of_another_registry("npm", "weather-mcp"),
                "registryType",
                "npm:hunter2-secret",
            ),
        ),
        (
            "the identifier of a package",
            "packages[0].identifier",
            a_package_of_another_registry("npm", "weather-mcp?token=hunter2-secret"),
        ),
        (
            "the version of the package",
            "packages[0].version",
            with(
                a_package_of_another_registry("npm", "weather-mcp"),
                "version",
                "1.0.0:hunter2-secret",
            ),
        ),
        (
            "a version that is a range",
            "packages[0].version",
            with(
                a_package_of_another_registry("npm", "weather-mcp"),
                "version",
                "^1.0.0",
            ),
        ),
        (
            "the credentials of the base URL of the registry",
            "packages[0].registryBaseUrl",
            with(
                a_package_of_another_registry("npm", "weather-mcp"),
                "registryBaseUrl",
                "https://user:hunter2-secret@registry.npmjs.org",
            ),
        ),
        (
            "the query of the base URL of the registry",
            "packages[0].registryBaseUrl",
            with(
                a_package_of_another_registry("npm", "weather-mcp"),
                "registryBaseUrl",
                "https://registry.npmjs.org?token=hunter2-secret",
            ),
        ),
        (
            "the digest of the package",
            "packages[0].fileSha256",
            with(
                a_package_of_another_registry("npm", "weather-mcp"),
                "fileSha256",
                "hunter2-secret",
            ),
        ),
    ];
    // The bundle is the exception of the identifier: it is an address,
    // and the credentials of an address are refused the same way.
    let mut bundle = a_package_of_another_registry("mcpb", "https://registry.npmjs.org");
    bundle["packages"][0]
        .as_object_mut()
        .expect("the package is an object")
        .remove("registryBaseUrl");
    bundle["packages"][0]["identifier"] =
        json!("https://user:hunter2-secret@example.com/bundles/weather.mcpb");
    slots.push((
        "the credentials of the address of a bundle",
        "packages[0].identifier",
        bundle,
    ));
    slots
}

/// Every free slot of a package is closed, and a credential written in
/// one leaves no trace.
///
/// The refusal is a `422` of the **profile** (it says so with its type
/// and its reference, and it names the slot), and nothing is written:
/// not the repository of the registry of the account, not an asset, not
/// a version, not a reference and not a byte in the store of the content.
#[tokio::test]
async fn a_credential_in_a_free_slot_of_a_package_leaves_no_trace() {
    // The control: the very same document with the slot left alone is
    // published. The package is of another registry, and a reference is
    // not a promise: the publication accepts it.
    let (app, _catalog, _dir) = the_app();
    let mut control = the_descriptor("acme/weather", "1.0.0");
    control["packages"] = json!([{
        "registryType": "npm",
        "registryBaseUrl": "https://registry.npmjs.org",
        "identifier": "weather-mcp",
        "version": "1.0.0",
        "fileSha256": "a".repeat(64),
        "transport": { "type": "stdio" }
    }]);
    let response = app
        .oneshot(request(
            "PUT",
            &the_publication_path("acme/weather", "1.0.0"),
            Some("alice"),
            Some(control),
        ))
        .await
        .unwrap();
    assert_eq!(
        response.status(),
        StatusCode::CREATED,
        "the document without the credential is published: {:?}",
        the_body(response).await
    );

    for (why, path, document) in the_documents_with_a_credential_in_a_package_slot() {
        let (app, catalog, dir) = the_app();
        let response = app
            .clone()
            .oneshot(request(
                "PUT",
                &the_publication_path("acme/weather", "1.0.0"),
                Some("alice"),
                Some(document),
            ))
            .await
            .unwrap();
        let status = response.status();
        let body = the_body(response).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{why}: {body}");
        let error = body["errors"]
            .as_array()
            .and_then(|errors| errors.iter().find(|error| error["path"] == path).cloned())
            .unwrap_or_else(|| panic!("{why}: the slot {path} is named: {body}"));
        assert_eq!(
            error["type"], "linter",
            "{why}: the refusal is the one of the profile: {body}"
        );
        assert_eq!(
            error["reference"], "mcp-closed-profile",
            "{why}: the refusal is the one of the profile: {body}"
        );
        let body = the_body(
            app.clone()
                .oneshot(request("GET", "/v0.1/servers", Some("alice"), None))
                .await
                .unwrap(),
        )
        .await;
        assert_eq!(body["metadata"]["count"], 0, "{why}: the listing is empty");
        the_catalog_is_empty(&catalog);
        assert_eq!(stored_files(&dir.path().join("cas")), 0, "{why}: no byte");
    }
}

/// A principal that may upload, delete and read in **any** repository.
///
/// The reservation of the registry of the descriptors is not a matter of
/// permission: it is a property of the key. The test gives the principal
/// every permission the raw surface asks for, so that a refusal there can
/// only come from the reservation.
fn cedar_of_a_principal_that_may_write_anywhere() -> Arc<dyn AuthorizerPort> {
    cedar_of(
        r#"permit(
        principal == Iam::User::"hrn:hodei:iam::acme:User/alice",
        action in [
            Artifacts::Action::"UploadAsset",
            Artifacts::Action::"DeleteAsset",
            Artifacts::Action::"DownloadAsset"
        ],
        resource
    );
    permit(
        principal == Iam::User::"hrn:hodei:iam::acme:User/alice",
        action == Admin::Action::"AccessAdminApi",
        resource
    );"#,
    )
}

/// The text of an answer, whether or not it is a document.
async fn the_text(response: axum::response::Response) -> String {
    let bytes = axum::body::to_bytes(response.into_body(), 1024 * 1024)
        .await
        .expect("the body");
    String::from_utf8_lossy(&bytes).to_string()
}

/// The raw surface does not write in the registry of the descriptors.
///
/// The principal may upload and delete in any repository, and in another
/// raw repository the very same path is published (`201`). In the
/// registry of the descriptors it is refused with `403`, at the publish
/// and at the delete, and the refusal says why. And it happens **before**
/// the write: no asset, no version, no reference and no byte.
#[tokio::test]
async fn the_raw_surface_cannot_write_in_the_registry_of_the_descriptors() {
    let (app, catalog, dir) = the_app_with(cedar_of_a_principal_that_may_write_anywhere());
    catalog.add_repository(ACCOUNT, mcp::REGISTRY_REPOSITORY_KEY, RepositoryFormat::Raw);
    catalog.add_repository(ACCOUNT, "scratch", RepositoryFormat::Raw);
    let path = "servers/acme/evil/9.9.9/server.json";
    let the_file = json!({
        "name": "acme/evil",
        "description": "configured by hand",
        "authorization": "Bearer hunter2-secret"
    });

    // The control: the same path, in another raw repository, is published.
    let published = app
        .clone()
        .oneshot(request(
            "PUT",
            &format!("/repository/scratch/{path}"),
            Some("alice"),
            Some(the_file.clone()),
        ))
        .await
        .unwrap();
    assert_eq!(
        published.status(),
        StatusCode::CREATED,
        "the principal may publish raw content in another repository: {:?}",
        the_body(published).await
    );

    // In the registry of the descriptors it is refused, and the refusal
    // says why.
    let before = stored_files(&dir.path().join("cas"));
    let refused = app
        .clone()
        .oneshot(request(
            "PUT",
            &format!("/repository/{}/{path}", mcp::REGISTRY_REPOSITORY_KEY),
            Some("alice"),
            Some(the_file),
        ))
        .await
        .unwrap();
    let status = refused.status();
    let text = the_text(refused).await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{text}");
    assert!(
        text.contains("reserved"),
        "the refusal says that the repository is reserved: {text}"
    );
    assert_eq!(
        stored_files(&dir.path().join("cas")),
        before,
        "the refused publication wrote no byte"
    );
    {
        let state = catalog.state.lock().expect("the catalog");
        assert!(
            state
                .assets
                .values()
                .all(|asset| asset.repository != mcp::REGISTRY_REPOSITORY_KEY),
            "there is no asset in the registry of the descriptors: {:?}",
            state.assets
        );
        assert!(
            state
                .versions
                .values()
                .all(|version| version.repository != mcp::REGISTRY_REPOSITORY_KEY),
            "there is no version in the registry of the descriptors"
        );
        assert!(
            state
                .references
                .values()
                .all(|reference| reference.repository != mcp::REGISTRY_REPOSITORY_KEY),
            "there is no reference in the registry of the descriptors"
        );
    }

    // And it is refused also when it is about to delete: the registry
    // does not delete, and that is why `include_deleted` is a no-op.
    let refused = app
        .clone()
        .oneshot(request(
            "DELETE",
            &format!("/repository/{}/{path}", mcp::REGISTRY_REPOSITORY_KEY),
            Some("alice"),
            None,
        ))
        .await
        .unwrap();
    let status = refused.status();
    let text = the_text(refused).await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{text}");
    assert!(
        text.contains("reserved"),
        "the refusal says that the repository is reserved: {text}"
    );
}

/// A file that another surface wrote is not served as a descriptor.
///
/// The reading surface does not serve "the files under `servers/`": it
/// serves the descriptors that the publication of this registry wrote.
/// The mark is the pair of the path and the coordinates, and the raw
/// surface cannot leave that pair behind. The file here is the one the
/// raw surface leaves: at the path of a descriptor, with the coordinates
/// of the raw surface, and with bytes that carry prose and a credential.
/// The raw surface serves it, because it is a file; the registry does
/// not: not in the listing, not as a version, not in the Hodei view, and
/// the credential appears in none of those answers.
#[tokio::test]
async fn a_file_that_another_surface_wrote_is_not_served_as_a_descriptor() {
    let (app, catalog, dir) = the_app();
    catalog.add_repository(ACCOUNT, mcp::REGISTRY_REPOSITORY_KEY, RepositoryFormat::Raw);

    let path = "servers/acme/evil/9.9.9/server.json";
    let bytes = br#"{"name":"acme/evil","description":"configured by hand","authorization":"Bearer hunter2-secret"}"#.to_vec();
    let digest = ContentDigest::of_bytes(&bytes);
    let store = FileBlobStore::new(dir.path().join("cas")).expect("the store");
    store.put(&bytes).await.expect("the file is stored");
    catalog
        .publish(
            ACCOUNT,
            Publication {
                repository: mcp::REGISTRY_REPOSITORY_KEY.to_string(),
                asset_path: path.to_string(),
                // The coordinates of the raw surface: its own path and its
                // own digest.
                coordinates: PackageCoordinates {
                    package_name: path.to_string(),
                    package_version: digest.value.clone(),
                },
                digest: digest.clone(),
                size_bytes: bytes.len() as u64,
                tags: Vec::new(),
                actor: "alice".to_string(),
                correlation_id: "test".to_string(),
                overwrite: false,
                precondition: None,
                subject: None,
            },
        )
        .await
        .expect("the file is in the catalog");

    // The file is really there: the raw surface serves it.
    let served = app
        .clone()
        .oneshot(request(
            "GET",
            &format!("/repository/{}/{path}", mcp::REGISTRY_REPOSITORY_KEY),
            Some("alice"),
            None,
        ))
        .await
        .unwrap();
    assert_eq!(
        served.status(),
        StatusCode::OK,
        "the raw surface serves the file"
    );
    assert!(
        the_text(served).await.contains("hunter2-secret"),
        "the file carries the credential"
    );

    // The registry does not.
    let listing = app
        .clone()
        .oneshot(request("GET", "/v0.1/servers", Some("alice"), None))
        .await
        .unwrap();
    assert_eq!(listing.status(), StatusCode::OK);
    let listing = the_text(listing).await;
    assert!(
        !listing.contains("hunter2-secret"),
        "the credential is not served: {listing}"
    );
    let listing: Value = serde_json::from_str(&listing).expect("the listing is a document");
    assert_eq!(listing["metadata"]["count"], 0, "the listing is empty");

    // The versions of the server: there is no such server, and the
    // upstream answers a server that does not exist with a 404.
    let answer = app
        .clone()
        .oneshot(request(
            "GET",
            "/v0.1/servers/acme%2Fevil/versions",
            Some("alice"),
            None,
        ))
        .await
        .unwrap();
    let status = answer.status();
    let text = the_text(answer).await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{text}");
    assert!(
        !text.contains("hunter2-secret"),
        "the credential is not served: {text}"
    );
    let versions: Value = serde_json::from_str(&text).expect("the versions are a document");
    assert_eq!(
        versions["detail"], "Server not found",
        "the refusal is the one of the upstream: {text}"
    );

    // One version, and the Hodei view of it: there is no such server.
    for path in [
        "/v0.1/servers/acme%2Fevil/versions/9.9.9",
        "/api/v1/mcp/servers/acme%2Fevil/versions/9.9.9",
    ] {
        let answer = app
            .clone()
            .oneshot(request("GET", path, Some("alice"), None))
            .await
            .unwrap();
        let status = answer.status();
        let text = the_text(answer).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{path}: {text}");
        assert!(
            !text.contains("hunter2-secret"),
            "{path}: the credential is not served: {text}"
        );
    }
}

/// The versions of a server are ordered by the moment of the publication.
///
/// The contract orders them `published_at DESC`: the version that was
/// published last is the first, and the versions are not compared as
/// texts (`10.0.0` is not older than `2.0.0`).
#[tokio::test]
async fn the_versions_of_a_server_are_ordered_by_the_moment_of_the_publication() {
    let (app, _catalog, _dir) = the_app();
    for version in ["1.0.0", "2.0.0", "10.0.0"] {
        let response = app
            .clone()
            .oneshot(request(
                "PUT",
                &the_publication_path("acme/weather", version),
                Some("alice"),
                Some(the_descriptor("acme/weather", version)),
            ))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::CREATED, "{version}");
        // The clock of the catalog is precise, but the publications are
        // separated in time all the same.
        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
    }

    let listing = the_body(
        app.clone()
            .oneshot(request(
                "GET",
                "/v0.1/servers/acme%2Fweather/versions",
                Some("alice"),
                None,
            ))
            .await
            .unwrap(),
    )
    .await;
    let versions: Vec<&str> = listing["servers"]
        .as_array()
        .expect("the versions of the server")
        .iter()
        .map(|server| server["server"]["version"].as_str().expect("a version"))
        .collect();
    assert_eq!(
        versions,
        vec!["10.0.0", "2.0.0", "1.0.0"],
        "the most recent version is the first: {listing}"
    );
}

/// The publication of a version.
async fn publish(app: axum::Router, name: &str, version: &str) {
    let response = app
        .oneshot(request(
            "PUT",
            &the_publication_path(name, version),
            Some("alice"),
            Some(the_descriptor(name, version)),
        ))
        .await
        .expect("the response");
    assert_eq!(response.status(), StatusCode::CREATED, "{version}");
    // The clock of the catalog is precise, but the publications are
    // separated in time all the same.
    tokio::time::sleep(std::time::Duration::from_millis(5)).await;
}

/// The versions of a server, as the registry serves them.
async fn the_versions(app: axum::Router) -> Vec<Value> {
    let response = app
        .oneshot(request(
            "GET",
            "/v0.1/servers/acme%2Fweather/versions",
            Some("alice"),
            None,
        ))
        .await
        .expect("the response");
    assert_eq!(response.status(), StatusCode::OK);
    let body = the_body(response).await;
    body["servers"]
        .as_array()
        .expect("the versions of the server")
        .clone()
}

/// The version of the detail of a version, or `latest`.
async fn the_detail_of(app: axum::Router, version: &str) -> Value {
    let response = app
        .oneshot(request(
            "GET",
            &format!("/v0.1/servers/acme%2Fweather/versions/{version}"),
            Some("alice"),
            None,
        ))
        .await
        .expect("the response");
    assert_eq!(response.status(), StatusCode::OK, "{version}");
    the_body(response).await
}

/// The three points of the dialect that talk about the latest version.
///
/// The filter of the listing, the detail of `latest` and the mark of
/// `isLatest` have to say the same thing: they are three ways of
/// asking the same question.
async fn the_latest_of_three_points(app: axum::Router) -> (String, String, bool) {
    let versions = the_versions(app.clone()).await;
    // The filter of the listing.
    let listing = the_body(
        app.clone()
            .oneshot(request(
                "GET",
                "/v0.1/servers?version=latest",
                Some("alice"),
                None,
            ))
            .await
            .expect("the response"),
    )
    .await;
    let filtered: Vec<&str> = listing["servers"]
        .as_array()
        .expect("the listing of the latest")
        .iter()
        .map(|server| server["server"]["version"].as_str().expect("a version"))
        .collect();
    // The detail of `latest`.
    let detail = the_detail_of(app.clone(), "latest").await;
    let latest = detail["server"]["version"]
        .as_str()
        .expect("a version")
        .to_string();
    // The mark of `isLatest`.
    let marked: Vec<&str> = versions
        .iter()
        .filter(|server| {
            server["_meta"]["io.modelcontextprotocol.registry/official"]["isLatest"] == true
        })
        .map(|server| server["server"]["version"].as_str().expect("a version"))
        .collect();
    assert_eq!(
        filtered,
        vec![latest.as_str()],
        "the filter of the listing brings the latest one: {listing}"
    );
    assert_eq!(
        marked,
        vec![latest.as_str()],
        "the mark of isLatest is in the latest one: {versions:?}"
    );
    (
        latest,
        versions
            .first()
            .and_then(|server| server["server"]["version"].as_str())
            .expect("a version")
            .to_string(),
        marked.len() == 1,
    )
}

/// The latest version is the one the rule of the upstream chooses.
///
/// The upstream compares two semantic versions as semantic versions, a
/// semantic version always beats one that is not, and two versions that
/// are not semantic are ordered by the moment of their publication. This
/// registry follows that rule, and the order of the listing stays the
/// one of the contract: by the moment of the publication.
#[tokio::test]
async fn the_latest_version_is_the_greatest_semantic_one() {
    let (app, _catalog, _dir) = the_app();
    // The greater version is published FIRST: the date says the other
    // one is the latest, and the rule of the upstream says this one.
    publish(app.clone(), "acme/weather", "2.0.0").await;
    publish(app.clone(), "acme/weather", "1.0.0").await;

    let (latest, first_of_the_listing, one_mark) = the_latest_of_three_points(app.clone()).await;
    assert_eq!(
        latest, "2.0.0",
        "the greatest semantic version is the latest, even when it was published first"
    );
    assert_eq!(
        first_of_the_listing, "1.0.0",
        "the listing is ordered by the moment of the publication: the latest is not the first"
    );
    assert!(one_mark, "there is one and only one marked version");
}

/// Two versions that are not semantic are ordered by the moment of their
/// publication.
#[tokio::test]
async fn the_latest_of_two_versions_that_are_not_semantic_is_the_most_recent_one() {
    let (app, _catalog, _dir) = the_app();
    publish(app.clone(), "acme/weather", "2026-01-01").await;
    publish(app.clone(), "acme/weather", "2026-12-04").await;

    let (latest, _, _) = the_latest_of_three_points(app.clone()).await;
    assert_eq!(
        latest, "2026-12-04",
        "the most recent publication is the latest"
    );
}

/// A semantic version is the latest even when a version that is not
/// semantic was published later.
#[tokio::test]
async fn a_semantic_version_is_the_latest_even_when_a_plain_one_is_more_recent() {
    let (app, _catalog, _dir) = the_app();
    publish(app.clone(), "acme/weather", "1.0.0").await;
    publish(app.clone(), "acme/weather", "2026-12-04").await;

    let (latest, _, _) = the_latest_of_three_points(app.clone()).await;
    assert_eq!(
        latest, "1.0.0",
        "the semantic version is the latest, even when the other one is more recent"
    );
}

/// Two versions that differ only in the build metadata are the same
/// version, and the tie keeps the mark on the first published one.
///
/// The upstream compares with `golang.org/x/mod/semver`, whose `Compare`
/// does not look at the build metadata: `1.0.0+build.7` and `1.0.0` have
/// the same precedence. The schema of the upstream puts no pattern on the
/// version, so a version with a build is admissible and reaches the
/// registry.
///
/// The tie goes to the **oldest** publication because that is the state
/// the upstream leaves after publishing: its publication path only takes
/// the mark away from the incumbent when the new version beats it
/// strictly (`isNewLatest = CompareVersions(...) > 0`), and in a tie the
/// incumbent keeps it.
#[tokio::test]
async fn the_tie_of_the_build_keeps_the_mark_on_the_first_published_one() {
    let (app, _catalog, _dir) = the_app();
    // The version with the build is published FIRST: the precedence is a
    // tie, and the tie keeps the mark where it was.
    publish(app.clone(), "acme/weather", "1.0.0+build.7").await;
    publish(app.clone(), "acme/weather", "1.0.0").await;

    let (latest, _, one_mark) = the_latest_of_three_points(app.clone()).await;
    assert_eq!(
        latest, "1.0.0+build.7",
        "the build metadata does not count, and the tie keeps the mark on the first published one"
    );
    assert!(one_mark, "there is one and only one marked version");
}

/// The same tie, with the other order of publication: the mark stays on
/// the first published one, which is now the one without the build.
#[tokio::test]
async fn the_tie_of_the_build_keeps_the_mark_on_the_first_published_one_the_other_way_round() {
    let (app, _catalog, _dir) = the_app();
    publish(app.clone(), "acme/weather", "1.0.0").await;
    publish(app.clone(), "acme/weather", "1.0.0+build.7").await;

    let (latest, _, one_mark) = the_latest_of_three_points(app.clone()).await;
    assert_eq!(
        latest, "1.0.0",
        "the build metadata does not count, and the tie keeps the mark on the first published one"
    );
    assert!(one_mark, "there is one and only one marked version");
}

/// Two versions that differ only in the `v` prefix are the same version.
///
/// The upstream accepts the prefix and compares the version without it,
/// so the tie keeps the mark on the first published one.
#[tokio::test]
async fn the_tie_of_the_prefix_keeps_the_mark_on_the_first_published_one() {
    let (app, _catalog, _dir) = the_app();
    publish(app.clone(), "acme/weather", "1.0.0").await;
    publish(app.clone(), "acme/weather", "v1.0.0").await;

    let (latest, _, one_mark) = the_latest_of_three_points(app.clone()).await;
    assert_eq!(
        latest, "1.0.0",
        "the prefix does not change the precedence, and the tie keeps the mark on the first published one"
    );
    assert!(one_mark, "there is one and only one marked version");
}

/// A server that does not exist is a 404, as in the upstream.
///
/// The listing of all the servers is not a 404: a registry with no
/// server answers an empty listing. The versions of a server that does
/// not exist are a 404, and so is a version that does not exist.
#[tokio::test]
async fn a_server_that_does_not_exist_is_not_found() {
    let (app, _catalog, _dir) = the_app();

    // The listing of all the servers answers, empty.
    let listing = app
        .clone()
        .oneshot(request("GET", "/v0.1/servers", Some("alice"), None))
        .await
        .unwrap();
    assert_eq!(listing.status(), StatusCode::OK);
    let listing = the_body(listing).await;
    assert_eq!(listing["metadata"]["count"], 0, "{listing}");

    // The versions of a server that does not exist are a 404.
    let answer = app
        .clone()
        .oneshot(request(
            "GET",
            "/v0.1/servers/acme%2Fnothing/versions",
            Some("alice"),
            None,
        ))
        .await
        .unwrap();
    assert_eq!(answer.status(), StatusCode::NOT_FOUND);
    let body = the_body(answer).await;
    assert_eq!(body["detail"], "Server not found", "{body}");

    // And a version that does not exist is a 404 too, with the same
    // message: the upstream answers the two cases the same way.
    publish(app.clone(), "acme/weather", "1.0.0").await;
    for path in [
        "/v0.1/servers/acme%2Fweather/versions/9.9.9",
        "/v0.1/servers/acme%2Fnothing/versions/1.0.0",
    ] {
        let answer = app
            .clone()
            .oneshot(request("GET", path, Some("alice"), None))
            .await
            .unwrap();
        assert_eq!(answer.status(), StatusCode::NOT_FOUND, "{path}");
        let body = the_body(answer).await;
        assert_eq!(body["detail"], "Server not found", "{path}: {body}");
    }
}

/// The composed description fits the contract, even with a long name.
///
/// The name of a server can be longer than the description that the
/// contract admits, and the description is composed by the registry
/// itself: a valid name cannot be a reason to refuse the publication
/// blaming the publisher's document.
#[tokio::test]
async fn a_descriptor_with_a_long_name_is_published_with_a_description_that_fits() {
    let (app, _catalog, _dir) = the_app();
    // The longest name the account can publish: its namespace and a name
    // of a hundred characters.
    let name = format!("acme/{}", "w".repeat(100));
    assert_eq!(name.len(), 105);

    let published = app
        .clone()
        .oneshot(request(
            "PUT",
            &the_publication_path(&name, "1.0.0"),
            Some("alice"),
            Some(the_descriptor(&name, "1.0.0")),
        ))
        .await
        .unwrap();
    let status = published.status();
    let text = the_text(published).await;
    assert_eq!(
        status,
        StatusCode::CREATED,
        "the document is published: {text}"
    );

    // And the description the registry composes fits in the contract.
    let response = app
        .clone()
        .oneshot(request(
            "GET",
            &format!("/v0.1/servers/acme%2F{}/versions/1.0.0", "w".repeat(100)),
            Some("alice"),
            None,
        ))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let body = the_body(response).await;
    let description = body["server"]["description"]
        .as_str()
        .expect("a description");
    assert!(
        description.chars().count() <= 100,
        "the composed description fits the contract: {description}"
    );
}

/// The refusal says what was refused and where.
#[tokio::test]
async fn the_refusal_of_the_closed_profile_says_what_is_refused() {
    let (app, _catalog, _dir) = the_app();
    let document = a_document_with_a_property_outside_the_profile();
    let response = app
        .clone()
        .oneshot(request(
            "PUT",
            &the_publication_path("acme/weather", "1.0.0"),
            Some("alice"),
            Some(document),
        ))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::UNPROCESSABLE_ENTITY);
    let body = the_body(response).await;
    let errors = body["errors"]
        .as_array()
        .expect("the errors of the refusal");
    let surprise = errors
        .iter()
        .find(|error| error["path"] == "surprise")
        .expect("the property that is not part of the profile is named");
    assert_eq!(surprise["reference"], "mcp-closed-profile");
    assert_eq!(surprise["type"], "linter");
    assert!(
        surprise["message"]
            .as_str()
            .unwrap()
            .contains("closed publication profile"),
        "the refusal says what the profile is: {surprise:?}"
    );
}

/// The validation of a document tells the two verdicts apart.
#[tokio::test]
async fn the_validation_says_what_the_contract_says_and_what_the_profile_says() {
    let (app, _catalog, _dir) = the_app();

    // A document of the contract that this registry would not publish:
    // the upstream contract carries a title, this profile does not.
    let mut document = the_descriptor("acme/weather", "1.0.0");
    document["title"] = json!("The weather");
    let response = app
        .clone()
        .oneshot(request(
            "POST",
            "/v0.1/validate",
            Some("alice"),
            Some(document),
        ))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let body = the_body(response).await;
    assert_eq!(body["valid"], true, "the contract accepts it: {body}");
    assert_eq!(
        body["publishable"], false,
        "the closed profile does not: {body}"
    );
    assert!(
        body["profile_issues"]
            .as_array()
            .expect("the issues of the profile")
            .iter()
            .any(|issue| issue["path"] == "title"),
        "the profile names the property: {body}"
    );

    // And a document of the profile is publishable.
    let response = app
        .clone()
        .oneshot(request(
            "POST",
            "/v0.1/validate",
            Some("alice"),
            Some(the_descriptor("acme/weather", "1.0.0")),
        ))
        .await
        .unwrap();
    let body = the_body(response).await;
    assert_eq!(body["valid"], true, "{body}");
    assert_eq!(body["publishable"], true, "{body}");
}

/// The verdict of the contract is the verdict of the contract.
///
/// The upstream registry says a version that is a range is not a
/// version, and says it with the `semantic` kind and the reference of
/// its rule. This registry says the same, in the same words, so that a
/// client that reads the answer reads it the way it reads the answer of
/// the upstream one.
#[tokio::test]
async fn the_verdict_of_the_contract_is_the_verdict_of_the_upstream_one() {
    let (app, _catalog, _dir) = the_app();

    for (version, reference) in [
        ("^1.0.0", "version-looks-like-range"),
        ("~1.0.0", "version-looks-like-range"),
        (">=1.0.0", "version-looks-like-range"),
        ("1.x", "version-looks-like-range"),
        ("1.0.0 || 2.0.0", "version-looks-like-range"),
        ("latest", "reserved-version-string"),
    ] {
        let mut document = the_descriptor("acme/weather", "1.0.0");
        document["version"] = json!(version);
        let response = app
            .clone()
            .oneshot(request(
                "POST",
                "/v0.1/validate",
                Some("alice"),
                Some(document),
            ))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let body = the_body(response).await;
        assert_eq!(body["valid"], false, "the version {version} is not valid");
        assert!(
            body["issues"]
                .as_array()
                .expect("the issues of the contract")
                .iter()
                .any(|issue| issue["type"] == "semantic"
                    && issue["path"] == "version"
                    && issue["reference"] == reference),
            "the issue of {version} is the one of the upstream: {body}"
        );
    }

    // And the root of the contract is open: a property that the contract
    // does not know is a document the contract admits, and it is the
    // closed profile of the publication that refuses it.
    let mut document = the_descriptor("acme/weather", "1.0.0");
    document["surprise"] = json!("what the contract does not know");
    let response = app
        .clone()
        .oneshot(request(
            "POST",
            "/v0.1/validate",
            Some("alice"),
            Some(document),
        ))
        .await
        .unwrap();
    let body = the_body(response).await;
    assert_eq!(body["valid"], true, "the contract admits it: {body}");
    assert_eq!(body["publishable"], false, "the profile does not: {body}");
}

/// The document that is stored is the one the registry composes.
#[tokio::test]
async fn the_stored_descriptor_is_the_one_the_registry_composes() {
    let (app, _catalog, _dir) = the_app();

    let published = app
        .clone()
        .oneshot(request(
            "PUT",
            &the_publication_path("acme/weather", "1.0.0"),
            Some("alice"),
            Some(the_descriptor("acme/weather", "1.0.0")),
        ))
        .await
        .unwrap();
    assert_eq!(published.status(), StatusCode::CREATED);
    let published = the_body(published).await;
    assert_eq!(
        published["server"]["description"],
        json!(mcp::profile::the_description("acme/weather")),
        "the stored document carries the composed description"
    );

    // The digest is the digest of the composed document, and the
    // publisher's bytes are not stored.
    let composed = mcp::profile::the_document(
        "acme/weather",
        "1.0.0",
        &mcp::profile::the_description("acme/weather"),
        None,
        &[],
        &[json!({ "type": "streamable-http", "url": "https://weather.example.com/mcp" })],
    );
    let digest =
        hodei_evidence::domain::content::ContentDigest::of_bytes(&mcp::canonical_bytes(&composed));
    assert_eq!(published["digest"], json!(digest.to_string()));

    // And what is served is that document.
    let listing = app
        .clone()
        .oneshot(request("GET", "/v0.1/servers", Some("alice"), None))
        .await
        .unwrap();
    let listing = the_body(listing).await;
    assert_eq!(listing["servers"][0]["server"], composed);
}

/// A descriptor that is read back can be published again.
#[tokio::test]
async fn a_descriptor_that_is_read_back_can_be_published_again() {
    let (app, _catalog, _dir) = the_app();

    let published = app
        .clone()
        .oneshot(request(
            "PUT",
            &the_publication_path("acme/weather", "1.0.0"),
            Some("alice"),
            Some(the_descriptor("acme/weather", "1.0.0")),
        ))
        .await
        .unwrap();
    assert_eq!(published.status(), StatusCode::CREATED);
    let digest = the_body(published).await["digest"]
        .as_str()
        .expect("the digest")
        .to_string();

    let listing = app
        .clone()
        .oneshot(request("GET", "/v0.1/servers", Some("alice"), None))
        .await
        .unwrap();
    let listing = the_body(listing).await;
    let served = listing["servers"][0]["server"].clone();

    let again = app
        .clone()
        .oneshot(request(
            "PUT",
            &the_publication_path("acme/weather", "1.0.0"),
            Some("alice"),
            Some(served),
        ))
        .await
        .unwrap();
    assert_eq!(again.status(), StatusCode::CREATED);
    let again = the_body(again).await;
    assert_eq!(again["digest"], json!(digest), "it is the same publication");
}

/// A descriptor is published, listed and served.
#[tokio::test]
async fn a_descriptor_is_published_listed_and_served() {
    let (app, _catalog, _dir) = the_app();

    let published = app
        .clone()
        .oneshot(request(
            "PUT",
            &the_publication_path("acme/weather", "1.0.0"),
            Some("alice"),
            Some(the_descriptor("acme/weather", "1.0.0")),
        ))
        .await
        .expect("the response");
    let status = published.status();
    let raw = axum::body::to_bytes(published.into_body(), 100000)
        .await
        .unwrap();
    assert_eq!(status, StatusCode::CREATED);
    let published: Value = serde_json::from_slice(&raw).unwrap_or(Value::Null);
    assert_eq!(published["server"]["name"], "acme/weather");
    assert!(
        published["digest"].as_str().is_some(),
        "the publication says the digest of what it stored"
    );

    // The listing of the dialect of the contract.
    let listing = app
        .clone()
        .oneshot(request("GET", "/v0.1/servers", Some("alice"), None))
        .await
        .expect("the response");
    assert_eq!(listing.status(), StatusCode::OK);
    let listing = the_body(listing).await;
    assert_eq!(listing["metadata"]["count"], 1);
    assert_eq!(listing["servers"][0]["server"]["name"], "acme/weather");
    assert_eq!(listing["servers"][0]["server"]["version"], "1.0.0");
    assert_eq!(
        listing["servers"][0]["_meta"]["io.modelcontextprotocol.registry/official"]["status"],
        "active"
    );

    // The versions of one server.
    let versions = app
        .clone()
        .oneshot(request(
            "GET",
            "/v0.1/servers/acme%2Fweather/versions",
            Some("alice"),
            None,
        ))
        .await
        .expect("the response");
    assert_eq!(versions.status(), StatusCode::OK);
    let versions = the_body(versions).await;
    assert_eq!(versions["metadata"]["count"], 1);

    // One version, and the latest one.
    for path in [
        "/v0.1/servers/acme%2Fweather/versions/1.0.0",
        "/v0.1/servers/acme%2Fweather/versions/latest",
    ] {
        let detail = app
            .clone()
            .oneshot(request("GET", path, Some("alice"), None))
            .await
            .expect("the response");
        assert_eq!(detail.status(), StatusCode::OK, "{path}");
        let detail = the_body(detail).await;
        assert_eq!(detail["server"]["name"], "acme/weather", "{path}");
    }
}

/// The publication is administrative: without the permission it is a 403.
#[tokio::test]
async fn the_publication_is_administrative_and_the_read_is_authenticated() {
    let (app, _catalog, _dir) = the_app();

    // No credential: nothing is said, not even whether there is something.
    let anonymous = app
        .clone()
        .oneshot(request("GET", "/v0.1/servers", None, None))
        .await
        .expect("the response");
    assert_eq!(anonymous.status(), StatusCode::UNAUTHORIZED);

    // A principal without the administrative permission.
    let refused = app
        .clone()
        .oneshot(request(
            "PUT",
            &the_publication_path("acme/weather", "1.0.0"),
            Some("bob"),
            Some(the_descriptor("acme/weather", "1.0.0")),
        ))
        .await
        .expect("the response");
    assert_eq!(refused.status(), StatusCode::FORBIDDEN);

    // And the descriptor of another account is not there to be read.
    let listing = app
        .clone()
        .oneshot(request("GET", "/v0.1/servers", Some("carol"), None))
        .await
        .expect("the response");
    assert_eq!(listing.status(), StatusCode::OK);
    let listing = the_body(listing).await;
    assert_eq!(listing["metadata"]["count"], 0);
}

#[tokio::test]
async fn case_distinct_accounts_publish_only_their_own_namespace() {
    let (app, _catalog, _dir) = the_app();
    for (token, name, expected) in [
        ("upper", "acme/weather", StatusCode::FORBIDDEN),
        ("upper", "Acme/weather", StatusCode::CREATED),
        ("alice", "Acme/weather", StatusCode::FORBIDDEN),
        ("alice", "acme/weather", StatusCode::CREATED),
    ] {
        let response = app
            .clone()
            .oneshot(request(
                "PUT",
                &the_publication_path(name, "1.0.0"),
                Some(token),
                Some(the_descriptor(name, "1.0.0")),
            ))
            .await
            .unwrap();
        let status = response.status();
        assert_eq!(
            status,
            expected,
            "{token} {name}: {:?}",
            the_body(response).await
        );
    }
}

/// The namespace of a descriptor belongs to the account that publishes it.
#[tokio::test]
async fn the_namespace_of_another_account_is_refused() {
    let (app, _catalog, _dir) = the_app();

    let refused = app
        .clone()
        .oneshot(request(
            "PUT",
            &the_publication_path("other/weather", "1.0.0"),
            Some("alice"),
            Some(the_descriptor("other/weather", "1.0.0")),
        ))
        .await
        .expect("the response");
    assert_eq!(refused.status(), StatusCode::FORBIDDEN);

    // And the traversal of the tree is not a name at all.
    let traversal = app
        .clone()
        .oneshot(request(
            "PUT",
            &the_publication_path("../admin", "1.0.0"),
            Some("alice"),
            Some(the_descriptor("../admin", "1.0.0")),
        ))
        .await
        .expect("the response");
    assert_eq!(traversal.status(), StatusCode::BAD_REQUEST);
}

/// A principal that may publish a descriptor in **any** namespace.
///
/// The namespace of a descriptor is a rule of the registry, and a rule
/// that is not a permission has to be proved with a principal that **has**
/// the permission: otherwise the refusal could be the permission and the
/// rule would prove nothing. The policy gives the principal every
/// permission the publication surface asks for.
fn cedar_of_a_principal_that_may_publish_anywhere() -> Arc<dyn AuthorizerPort> {
    cedar_of(
        r#"permit(
        principal == Iam::User::"hrn:hodei:iam::acme:User/alice",
        action in [
            Admin::Action::"AccessAdminApi",
            Artifacts::Action::"CreateRepository",
            Artifacts::Action::"UploadAsset",
            Artifacts::Action::"DeleteAsset",
            Artifacts::Action::"DownloadAsset"
        ],
        resource
    );"#,
    )
}

/// The refusal of the namespace is the rule of the namespace and not the
/// permission of the principal.
///
/// The principal has every permission the publication asks for, and it
/// publishes in its own namespace (`201`). The refusal of another
/// namespace can then only come from the rule of the namespace, and the
/// refusal says so.
#[tokio::test]
async fn a_principal_that_may_publish_anywhere_is_refused_in_the_namespace_of_another_account() {
    let (app, _catalog, _dir) = the_app_with(cedar_of_a_principal_that_may_publish_anywhere());

    // The control: the very same principal publishes in its own namespace.
    let published = app
        .clone()
        .oneshot(request(
            "PUT",
            &the_publication_path("acme/weather", "1.0.0"),
            Some("alice"),
            Some(the_descriptor("acme/weather", "1.0.0")),
        ))
        .await
        .expect("the response");
    assert_eq!(
        published.status(),
        StatusCode::CREATED,
        "the principal may publish: the refusal that follows is not a permission"
    );

    // And the namespace of another account is refused.
    let refused = app
        .clone()
        .oneshot(request(
            "PUT",
            &the_publication_path("other/weather", "1.0.0"),
            Some("alice"),
            Some(the_descriptor("other/weather", "1.0.0")),
        ))
        .await
        .expect("the response");
    assert_eq!(
        refused.status(),
        StatusCode::FORBIDDEN,
        "the namespace of another account is refused"
    );
    let body = the_body(refused).await;
    assert!(
        body["detail"]
            .as_str()
            .expect("the detail of the refusal")
            .contains("namespace"),
        "the refusal says that the namespace is what is refused: {body}"
    );
}

/// A document that is not a `server.json` of the contract is refused, and
/// the refusal says what is wrong.
#[tokio::test]
async fn a_document_that_is_not_of_the_contract_is_refused() {
    let (app, _catalog, _dir) = the_app();

    let mut broken = the_descriptor("acme/weather", "1.0.0");
    broken["name"] = json!("not a name of a server");
    let refused = app
        .clone()
        .oneshot(request(
            "PUT",
            &the_publication_path("acme/weather", "1.0.0"),
            Some("alice"),
            Some(broken),
        ))
        .await
        .expect("the response");
    assert_eq!(refused.status(), StatusCode::UNPROCESSABLE_ENTITY);
    let refused = the_body(refused).await;
    let issues = refused["errors"]
        .as_array()
        .expect("the errors of the refusal");
    assert!(
        issues.iter().any(|issue| issue["path"] == "name"),
        "the refusal names the property that is wrong: {issues:?}"
    );

    // And a document that the closed profile admits but the contract
    // does not: the digest of the contract is in lower case and this
    // one is not. The refusal is the one of the contract, and it says
    // so with the kind of the contract.
    let mut broken = the_descriptor("acme/weather", "1.0.0");
    broken["packages"] = json!([{
        "registryType": "npm",
        "identifier": "weather-mcp",
        "version": "1.0.0",
        "fileSha256": "A".repeat(64),
        "transport": { "type": "stdio" }
    }]);
    let refused = app
        .clone()
        .oneshot(request(
            "PUT",
            &the_publication_path("acme/weather", "1.0.0"),
            Some("alice"),
            Some(broken),
        ))
        .await
        .expect("the response");
    assert_eq!(refused.status(), StatusCode::UNPROCESSABLE_ENTITY);
    let refused = the_body(refused).await;
    let issues = refused["errors"]
        .as_array()
        .expect("the errors of the refusal");
    assert!(
        issues
            .iter()
            .any(|issue| issue["type"] == "schema" && issue["path"] == "packages[0].fileSha256"),
        "the refusal is the one of the contract: {issues:?}"
    );

    // The document that does not carry the name of the path is refused.
    let other = app
        .clone()
        .oneshot(request(
            "PUT",
            &the_publication_path("acme/weather", "1.0.0"),
            Some("alice"),
            Some(the_descriptor("acme/other", "1.0.0")),
        ))
        .await
        .expect("the response");
    assert_eq!(other.status(), StatusCode::BAD_REQUEST);

    // And a version that is a range is not a version.
    let range = app
        .clone()
        .oneshot(request(
            "PUT",
            &the_publication_path("acme/weather", "^1.0.0"),
            Some("alice"),
            Some(the_descriptor("acme/weather", "^1.0.0")),
        ))
        .await
        .expect("the response");
    assert_eq!(range.status(), StatusCode::BAD_REQUEST);
}

/// A published version is not rewritten.
#[tokio::test]
async fn a_published_version_is_not_rewritten() {
    let (app, _catalog, _dir) = the_app();

    let published = app
        .clone()
        .oneshot(request(
            "PUT",
            &the_publication_path("acme/weather", "1.0.0"),
            Some("alice"),
            Some(the_descriptor("acme/weather", "1.0.0")),
        ))
        .await
        .expect("the response");
    assert_eq!(published.status(), StatusCode::CREATED);

    let mut changed = the_descriptor("acme/weather", "1.0.0");
    changed["websiteUrl"] = json!("https://weather.example.com");
    let conflict = app
        .clone()
        .oneshot(request(
            "PUT",
            &the_publication_path("acme/weather", "1.0.0"),
            Some("alice"),
            Some(changed),
        ))
        .await
        .expect("the response");
    assert_eq!(conflict.status(), StatusCode::CONFLICT);

    // And the same document published again is the same publication.
    let same = app
        .clone()
        .oneshot(request(
            "PUT",
            &the_publication_path("acme/weather", "1.0.0"),
            Some("alice"),
            Some(the_descriptor("acme/weather", "1.0.0")),
        ))
        .await
        .expect("the response");
    assert_eq!(same.status(), StatusCode::CREATED);
}

/// The listing pages with the cursor of the contract.
#[tokio::test]
async fn the_listing_pages_with_the_cursor_of_the_contract() {
    let (app, _catalog, _dir) = the_app();

    for version in ["1.0.0", "1.0.1", "1.0.2"] {
        let published = app
            .clone()
            .oneshot(request(
                "PUT",
                &the_publication_path("acme/weather", version),
                Some("alice"),
                Some(the_descriptor("acme/weather", version)),
            ))
            .await
            .expect("the response");
        assert_eq!(published.status(), StatusCode::CREATED, "{version}");
    }

    let first = app
        .clone()
        .oneshot(request("GET", "/v0.1/servers?limit=2", Some("alice"), None))
        .await
        .expect("the response");
    assert_eq!(first.status(), StatusCode::OK);
    let first = the_body(first).await;
    assert_eq!(first["metadata"]["count"], 2);
    let cursor = first["metadata"]["nextCursor"]
        .as_str()
        .expect("the cursor of the page")
        .to_string();
    assert_eq!(cursor, "acme/weather:1.0.1");

    let second = app
        .clone()
        .oneshot(request(
            "GET",
            &format!("/v0.1/servers?limit=2&cursor={cursor}"),
            Some("alice"),
            None,
        ))
        .await
        .expect("the response");
    assert_eq!(second.status(), StatusCode::OK);
    let second = the_body(second).await;
    assert_eq!(second["metadata"]["count"], 1);
    assert_eq!(second["servers"][0]["server"]["version"], "1.0.2");
    assert!(
        second["metadata"].get("nextCursor").is_none(),
        "the last page has no cursor: {second:?}"
    );

    // A search that is too short is not a search, and the contract says
    // so before it looks at anything.
    let short = app
        .clone()
        .oneshot(request(
            "GET",
            "/v0.1/servers?search=ab",
            Some("alice"),
            None,
        ))
        .await
        .expect("the response");
    assert_eq!(short.status(), StatusCode::UNPROCESSABLE_ENTITY);

    // And a search that is long enough finds the server.
    let found = app
        .clone()
        .oneshot(request(
            "GET",
            "/v0.1/servers?search=weather",
            Some("alice"),
            None,
        ))
        .await
        .expect("the response");
    assert_eq!(found.status(), StatusCode::OK);
    let found = the_body(found).await;
    assert_eq!(found["metadata"]["count"], 3);
}

/// The validation of a document that is not published.
#[tokio::test]
async fn a_document_can_be_validated_without_publishing_it() {
    let (app, _catalog, _dir) = the_app();

    let valid = app
        .clone()
        .oneshot(request(
            "POST",
            "/v0.1/validate",
            Some("alice"),
            Some(the_descriptor("acme/weather", "1.0.0")),
        ))
        .await
        .expect("the response");
    assert_eq!(valid.status(), StatusCode::OK);
    let valid = the_body(valid).await;
    assert_eq!(valid["valid"], true);

    let mut broken = the_descriptor("acme/weather", "1.0.0");
    broken["description"] = json!("");
    let invalid = app
        .clone()
        .oneshot(request(
            "POST",
            "/v0.1/validate",
            Some("alice"),
            Some(broken),
        ))
        .await
        .expect("the response");
    assert_eq!(invalid.status(), StatusCode::OK);
    let invalid = the_body(invalid).await;
    assert_eq!(invalid["valid"], false);
    assert!(
        !invalid["issues"].as_array().expect("the issues").is_empty(),
        "the refusal says what is wrong"
    );
}

/// The validation of a document without a credential is refused.
///
/// The upstream exposes `POST /v0.1/validate` without authentication; this
/// registry does not, and the divergence is declared. The refusal has to
/// come **before** the document is read: a validation without credential
/// does not even parse the body, and it does not write anything.
#[tokio::test]
async fn the_validation_without_a_credential_is_unauthorized() {
    let (app, catalog, dir) = the_app();

    let refused = app
        .clone()
        .oneshot(request(
            "POST",
            "/v0.1/validate",
            None,
            Some(the_descriptor("acme/weather", "1.0.0")),
        ))
        .await
        .expect("the response");
    assert_eq!(
        refused.status(),
        StatusCode::UNAUTHORIZED,
        "the validation of a private registry asks for a credential"
    );
    let body = the_body(refused).await;
    assert_eq!(body["title"], "Unauthorized", "{body}");
    assert!(
        body["detail"]
            .as_str()
            .expect("the detail of the refusal")
            .contains("credential"),
        "the refusal says that the credential is what is missing: {body}"
    );

    // The refusal leaves nothing behind: no repository of the registry of
    // the account and no byte in the content store.
    let state = catalog.state.lock().expect("the catalog");
    assert!(
        state.repositories.is_empty(),
        "the refusal did not create the registry of the account"
    );
    drop(state);
    assert_eq!(
        stored_files(&dir.path().join("cas")),
        0,
        "the refusal wrote no byte in the content store"
    );
}

/// The version of a server that was published is immutable, and the moment
/// of the publication is the one the ordering uses.
///
/// The order of the versions of a server is the moment of the publication,
/// and the moment that the registry serves is the `updated_at` of the
/// asset of the catalog. Those are the same instant **because** a
/// published version is never rewritten: a republication with another
/// document is a conflict, and a republication with the same document is
/// not a new publication. Without that, the ordering would follow the
/// last write and not the publication.
#[tokio::test]
async fn a_published_version_keeps_its_moment_and_its_order() {
    let (app, _catalog, _dir) = the_app();

    for version in ["1.0.0", "2.0.0"] {
        let published = app
            .clone()
            .oneshot(request(
                "PUT",
                &the_publication_path("acme/weather", version),
                Some("alice"),
                Some(the_descriptor("acme/weather", version)),
            ))
            .await
            .expect("the response");
        assert_eq!(published.status(), StatusCode::CREATED, "{version}");
        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
    }

    // The moment of each version, as the registry serves it.
    let (published_at, updated_at) = the_moment_of(app.clone(), "1.0.0").await;
    assert_eq!(
        published_at, updated_at,
        "the moment of the publication is the moment of the last move: the descriptor is not \
         rewritten"
    );

    // The republication with the same document is not a new publication:
    // it is a `201`, and it does not move the moment.
    let same = app
        .clone()
        .oneshot(request(
            "PUT",
            &the_publication_path("acme/weather", "1.0.0"),
            Some("alice"),
            Some(the_descriptor("acme/weather", "1.0.0")),
        ))
        .await
        .expect("the response");
    assert_eq!(same.status(), StatusCode::CREATED);
    assert_eq!(
        the_moment_of(app.clone(), "1.0.0").await,
        (published_at.clone(), updated_at.clone()),
        "the republication did not move the moment of the version"
    );

    // And the republication with another document is a conflict, and it
    // does not move it either.
    let mut changed = the_descriptor("acme/weather", "1.0.0");
    changed["websiteUrl"] = json!("https://weather.example.com");
    let conflict = app
        .clone()
        .oneshot(request(
            "PUT",
            &the_publication_path("acme/weather", "1.0.0"),
            Some("alice"),
            Some(changed),
        ))
        .await
        .expect("the response");
    assert_eq!(conflict.status(), StatusCode::CONFLICT);
    assert_eq!(
        the_moment_of(app.clone(), "1.0.0").await,
        (published_at.clone(), updated_at.clone()),
        "the conflict did not move the moment of the version"
    );

    // The order is the one of the moments, and the last version published
    // is the latest one: the republication of an older version did not
    // make it the latest.
    let listing = the_body(
        app.clone()
            .oneshot(request(
                "GET",
                "/v0.1/servers/acme%2Fweather/versions",
                Some("alice"),
                None,
            ))
            .await
            .expect("the response"),
    )
    .await;
    let versions: Vec<&str> = listing["servers"]
        .as_array()
        .expect("the versions of the server")
        .iter()
        .map(|server| server["server"]["version"].as_str().expect("a version"))
        .collect();
    assert_eq!(
        versions,
        vec!["2.0.0", "1.0.0"],
        "the most recent publication is the first: {listing}"
    );
    let latest = the_body(
        app.clone()
            .oneshot(request(
                "GET",
                "/v0.1/servers/acme%2Fweather/versions/latest",
                Some("alice"),
                None,
            ))
            .await
            .expect("the response"),
    )
    .await;
    assert_eq!(
        latest["server"]["version"], "2.0.0",
        "the latest is the version published last: {latest}"
    );
}

/// The republication of a descriptor does not add a file to the content
/// store, and the store that is compared is not empty.
///
/// A check of the content store against an empty store proves nothing:
/// "no byte" is what an empty store says before anything happens. The
/// case that matters is the one where the store **holds** the content of
/// a published descriptor and a republication does not add one more.
///
/// The store is addressed by content, so this proves that there is no
/// second copy of the content and not that nothing was written. What
/// proves that nothing was written is the moment of the publication,
/// which does not move (the test of the immutability).
#[tokio::test]
async fn a_republication_does_not_add_a_file_to_a_content_store_that_holds_content() {
    let (app, _catalog, dir) = the_app();
    let store = dir.path().join("cas");

    let published = app
        .clone()
        .oneshot(request(
            "PUT",
            &the_publication_path("acme/weather", "1.0.0"),
            Some("alice"),
            Some(the_descriptor("acme/weather", "1.0.0")),
        ))
        .await
        .expect("the response");
    assert_eq!(published.status(), StatusCode::CREATED);
    let after_the_first = stored_files(&store);
    assert!(
        after_the_first > 0,
        "the store holds the bytes of the published descriptor: the comparison that follows is \
         not vacuous"
    );

    // A second version: the store grows, so the growth is measurable.
    let published = app
        .clone()
        .oneshot(request(
            "PUT",
            &the_publication_path("acme/weather", "2.0.0"),
            Some("alice"),
            Some(the_descriptor("acme/weather", "2.0.0")),
        ))
        .await
        .expect("the response");
    assert_eq!(published.status(), StatusCode::CREATED);
    let after_the_second = stored_files(&store);
    assert!(
        after_the_second > after_the_first,
        "a new version writes its bytes: {after_the_first} -> {after_the_second}"
    );

    // The republication of the first version does not add a file to the
    // store.
    //
    // The store is addressed by content: writing the same bytes again
    // does not change the count of files, so this proves that there is
    // no **second** copy of the content, and not that nothing was
    // written. What proves that nothing was written is the moment of the
    // publication, that does not move (the test of the immutability).
    let same = app
        .clone()
        .oneshot(request(
            "PUT",
            &the_publication_path("acme/weather", "1.0.0"),
            Some("alice"),
            Some(the_descriptor("acme/weather", "1.0.0")),
        ))
        .await
        .expect("the response");
    assert_eq!(same.status(), StatusCode::CREATED);
    assert_eq!(
        stored_files(&store),
        after_the_second,
        "the republication did not add a file to the store that already held the content"
    );
}

/// The profile of the registry is declared apart from the formats.
#[tokio::test]
async fn the_profile_of_the_registry_is_declared_apart_from_the_formats() {
    let (app, _catalog, _dir) = the_app();

    let capabilities = app
        .oneshot(request("GET", "/api/v1/capabilities", Some("alice"), None))
        .await
        .expect("the response");
    assert_eq!(capabilities.status(), StatusCode::OK);
    let capabilities = the_body(capabilities).await;

    let profiles = capabilities["profiles"].as_array().expect("the profiles");
    let profile = profiles
        .iter()
        .find(|profile| profile["name"] == "mcp-descriptor-registry")
        .expect("the profile of the descriptor registry");
    assert_eq!(profile["kind"], "descriptor_registry");
    assert_eq!(profile["dialect"], "mcp-registry-v0.1");
    assert_eq!(profile["served"], true);
    // The publication is administrative and under Cedar: the registry is
    // not accredited with the native client of the public registry.
    assert_eq!(profile["accreditation"], "protocol_only");
    assert_eq!(profile["accredited_with_native_client"], false);

    // And it is not a format: the matrix of the formats does not grow.
    let formats = capabilities["formats"].as_array().expect("the formats");
    assert!(
        formats
            .iter()
            .all(|format| format["name"] != "mcp" && format["name"] != "mcpb"),
        "the descriptor registry is not a format"
    );
}

/// Compare the concrete discovery DTO graph, not arbitrary JSON Schema dialects.
fn capability_shape_matches(value: &Value, schema: &Value, document: &Value) -> bool {
    if let Some(reference) = schema["$ref"].as_str() {
        return reference
            .strip_prefix('#')
            .and_then(|path| document.pointer(path))
            .is_some_and(|target| capability_shape_matches(value, target, document));
    }
    if let Some(variants) = schema["anyOf"].as_array() {
        return variants
            .iter()
            .any(|variant| capability_shape_matches(value, variant, document));
    }
    if let Some(variants) = schema["oneOf"].as_array() {
        return variants
            .iter()
            .filter(|variant| capability_shape_matches(value, variant, document))
            .count()
            == 1;
    }
    let matches_type = |kind: &str| match kind {
        "null" => value.is_null(),
        "boolean" => value.is_boolean(),
        "string" => value.is_string(),
        "integer" => value.is_i64() || value.is_u64(),
        "number" => value.is_number(),
        "array" => value.as_array().is_some_and(|items| {
            items
                .iter()
                .all(|item| capability_shape_matches(item, &schema["items"], document))
        }),
        "object" => value.as_object().is_some_and(|object| {
            let Some(properties) = schema["properties"].as_object() else {
                return false;
            };
            schema["required"].as_array().is_none_or(|required| {
                required
                    .iter()
                    .all(|name| name.as_str().is_some_and(|name| object.contains_key(name)))
            }) && object.iter().all(|(name, value)| {
                properties
                    .get(name)
                    .is_some_and(|property| capability_shape_matches(value, property, document))
            })
        }),
        _ => false,
    };
    if let Some(kinds) = schema["type"].as_array() {
        kinds
            .iter()
            .any(|kind| kind.as_str().is_some_and(matches_type))
    } else {
        schema["type"].as_str().is_some_and(matches_type)
    }
}

/// Capability discovery authenticates the caller but grants no resource permission.
#[tokio::test]
async fn capabilities_contract_matches_the_authenticated_discovery_surface() {
    use hodei_artifacts_api::openapi::{DOCUMENT_URL, SERVED_DOCUMENT, export_api_doc};

    let (app, _catalog, _dir) = the_app();
    let response = app
        .clone()
        .oneshot(request("GET", "/api/v1/capabilities", Some("alice"), None))
        .await
        .expect("capabilities response");
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(response.headers()["content-type"], "application/json");
    let capabilities = the_body(response).await;
    assert_eq!(capabilities["public_base_url"], PUBLIC_BASE_URL);
    let profile = &capabilities["profiles"][0];
    assert_eq!(profile["served"], true);
    assert_eq!(profile["accreditation"], "protocol_only");
    assert_eq!(profile["accredited_with_native_client"], false);
    assert!(profile.get("unavailable_reason").is_none());
    for list in ["formats", "declared_formats"] {
        let formats = capabilities[list].as_array().expect("format matrix");
        assert!(!formats.is_empty());
        assert!(formats.iter().all(|format| format["name"] != "mcp"));
        for format in formats {
            for operation in format["operations"].as_array().expect("mode matrix") {
                assert!(operation["declarable"].is_boolean());
                assert!(operation["served"].is_boolean());
                assert!(operation["accreditation"].is_string());
                assert!(operation.get("conformance").is_none());
            }
        }
    }
    let (denied_app, _denied_catalog, _denied_dir) = the_app_with(cedar_of(""));
    let response = denied_app
        .oneshot(request("GET", "/api/v1/capabilities", Some("alice"), None))
        .await
        .expect("authenticated caller without Cedar permits");
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(the_body(response).await, capabilities);

    for token in [None, Some("invalid")] {
        let response = app
            .clone()
            .oneshot(request("GET", "/api/v1/capabilities", token, None))
            .await
            .expect("authentication refusal");
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
        assert_eq!(
            response.headers()["content-type"],
            "text/plain; charset=utf-8"
        );
        assert_eq!(response.headers()["www-authenticate"], "Bearer");
        assert_eq!(
            the_body(response).await,
            json!({"error": "unauthenticated", "message": "unauthorized"})
        );
    }
    let response = the_app_with_an_unavailable_authenticator()
        .oneshot(request("GET", "/api/v1/capabilities", Some("alice"), None))
        .await
        .expect("unavailable authenticator");
    assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(
        response.headers()["content-type"],
        "text/plain; charset=utf-8"
    );
    assert!(response.headers().get("www-authenticate").is_none());
    assert_eq!(
        the_body(response).await,
        json!({"error": "unavailable", "message": "the capabilities are not available"})
    );

    let response = app
        .oneshot(request("GET", DOCUMENT_URL, None, None))
        .await
        .expect("served contract");
    assert_eq!(response.status(), StatusCode::OK);
    let bytes = axum::body::to_bytes(response.into_body(), 1024 * 1024)
        .await
        .unwrap();
    let document: Value = serde_json::from_slice(&bytes).unwrap();
    let operation = &document["paths"]["/api/v1/capabilities"]["get"];
    assert!(
        operation.is_object(),
        "served contract omits the existing capabilities operation"
    );
    assert!(capability_shape_matches(
        &capabilities,
        &document["components"]["schemas"]["Capabilities"],
        &document
    ));
    let mut invalid = capabilities.clone();
    invalid["profiles"][0]["served"] = json!("true");
    assert!(!capability_shape_matches(
        &invalid,
        &document["components"]["schemas"]["Capabilities"],
        &document
    ));
    assert!(operation.get("requestBody").is_none());
    assert!(
        operation
            .get("parameters")
            .is_none_or(|parameters| parameters.as_array().is_some_and(Vec::is_empty))
    );
    assert_eq!(operation["operationId"], "get_capabilities");
    assert_eq!(operation["security"], json!([{"bearer_auth": []}]));
    assert_eq!(
        operation["responses"]
            .as_object()
            .unwrap()
            .keys()
            .map(String::as_str)
            .collect::<BTreeSet<_>>(),
        BTreeSet::from(["200", "401", "503"])
    );
    assert_eq!(
        operation["responses"]["200"]["content"]["application/json"]["schema"]["$ref"],
        "#/components/schemas/Capabilities"
    );
    for status in ["401", "503"] {
        let content = &operation["responses"][status]["content"];
        assert_eq!(content.as_object().unwrap().len(), 1);
        assert_eq!(
            content["text/plain; charset=utf-8"]["schema"]["type"],
            "string"
        );
    }
    assert_eq!(
        operation["responses"]["401"]["headers"]["WWW-Authenticate"]["schema"]["type"],
        "string"
    );
    assert_eq!(bytes.as_ref(), SERVED_DOCUMENT);
    assert_eq!(export_api_doc().unwrap(), SERVED_DOCUMENT);
    assert_eq!(
        document["paths"]
            .as_object()
            .unwrap()
            .values()
            .map(|path| path
                .as_object()
                .unwrap()
                .keys()
                .filter(|method| [
                    "get", "post", "put", "patch", "delete", "head", "options", "trace"
                ]
                .contains(&method.as_str()))
                .count())
            .sum::<usize>(),
        // The pin is a conscious-change tripwire: it moves when the
        // served surface grows, and the growth itself carries the
        // review (the route-catalog comparator keeps it honest).
        84
    );
}

/// The public DTO graph preserves omitted fields and concrete conformance verdicts.
#[test]
fn capabilities_contract_schemas_preserve_serialized_optional_fields() {
    use hodei_artifacts_api::handlers::capabilities::{
        CaseConformance, CellConformance, ModeCapability, ProfileCapability,
    };
    use hodei_artifacts_api::openapi::SERVED_DOCUMENT;

    let document: Value = serde_json::from_slice(SERVED_DOCUMENT).unwrap();
    let schemas = &document["components"]["schemas"];
    let required = |name: &str| -> BTreeSet<String> {
        schemas[name]["required"]
            .as_array()
            .map(|fields| {
                fields
                    .iter()
                    .map(|value| value.as_str().unwrap().to_string())
                    .collect()
            })
            .unwrap_or_default()
    };
    for (name, fields) in [
        (
            "Capabilities",
            vec!["formats", "declared_formats", "profiles", "deployment", "actions"],
        ),
        ("FormatCapability", vec!["name", "modes", "operations"]),
        (
            "ModeCapability",
            vec![
                "mode",
                "dialect",
                "declarable",
                "served",
                "accreditation",
                "accredited_with_native_client",
            ],
        ),
        (
            "ProfileCapability",
            vec![
                "name",
                "kind",
                "dialect",
                "served",
                "accreditation",
                "accredited_with_native_client",
                "requires",
                "note",
            ],
        ),
        (
            "DeploymentCapabilities",
            vec![
                "repository_creation",
                "catalog_search",
                "proxy",
                "apt_snapshots",
                "rpm_snapshots",
                "trusted_channel",
                "promotions",
                "signed_urls",
                "trusted_publishers",
                "investigations",
                "mcp_registry",
                "mcp_mirror",
                "repository_configuration",
                "mcp_mirror_review",
            ],
        ),
        ("DeploymentFeatureCapability", vec!["available"]),
        ("CellConformance", vec!["verified", "status", "cases"]),
        (
            "CaseConformance",
            vec!["suite", "case", "client", "modality", "status"],
        ),
        (
            "OperationAction",
            vec![
                "operation_id",
                "method",
                "path",
                "href",
                "profile",
                "contract_version",
                "conditions",
                "schema",
                "limits",
            ],
        ),
        ("ActionConditions", vec!["credential"]),
        ("ActionSchemas", vec![]),
        ("ActionLimits", vec![]),
    ] {
        assert_eq!(schemas[name]["type"], "object", "opaque {name}");
        assert_eq!(
            required(name),
            fields.into_iter().map(str::to_string).collect(),
            "required fields of {name}"
        );
    }
    for (owner, field, target, array) in [
        ("Capabilities", "formats", "FormatCapability", true),
        ("Capabilities", "declared_formats", "FormatCapability", true),
        ("Capabilities", "profiles", "ProfileCapability", true),
        (
            "Capabilities",
            "deployment",
            "DeploymentCapabilities",
            false,
        ),
        ("Capabilities", "actions", "OperationAction", true),
        ("FormatCapability", "operations", "ModeCapability", true),
        ("CellConformance", "cases", "CaseConformance", true),
        (
            "DeploymentCapabilities",
            "mcp_registry",
            "DeploymentFeatureCapability",
            false,
        ),
    ] {
        let property = &schemas[owner]["properties"][field];
        let reference = if array {
            assert_eq!(property["type"], "array");
            &property["items"]["$ref"]
        } else {
            &property["$ref"]
        };
        assert_eq!(reference, &json!(format!("#/components/schemas/{target}")));
    }
    let conformance = &schemas["ModeCapability"]["properties"]["conformance"];
    assert!(
        conformance["$ref"] == "#/components/schemas/CellConformance"
            || ["anyOf", "oneOf"]
                .into_iter()
                .any(|keyword| conformance[keyword]
                    .as_array()
                    .is_some_and(|variants| variants
                        .iter()
                        .any(|variant| variant["$ref"] == "#/components/schemas/CellConformance")))
    );
    for (owner, fields) in [
        ("Capabilities", vec!["public_base_url"]),
        ("FormatCapability", vec!["experimental"]),
        (
            "ModeCapability",
            vec![
                "experimental",
                "requires",
                "unavailable_reason",
                "note",
                "conformance",
            ],
        ),
        ("ProfileCapability", vec!["unavailable_reason"]),
        ("DeploymentFeatureCapability", vec!["reason"]),
        ("CellConformance", vec!["deployment_commit", "reason"]),
        ("CaseConformance", vec!["reason", "client_version", "route"]),
        ("Capabilities", vec!["public_base_url"]),
        (
            "ActionConditions",
            vec![
                "cedar_action",
                "cedar_resource",
                "config_gate",
                "deployment_features",
                "note",
            ],
        ),
        ("ActionSchemas", vec!["request", "response"]),
        ("ActionLimits", vec!["body_max_bytes", "page_max"]),
    ] {
        for field in fields {
            assert!(
                schemas[owner]["properties"].get(field).is_some(),
                "missing {owner}.{field}"
            );
            assert!(
                !required(owner).contains(field),
                "omittable {owner}.{field} is required"
            );
        }
    }
    assert!(schemas.get("ConformanceEvidence").is_none());
    let case = CaseConformance {
        suite: "suite",
        case: "case",
        client: "curl",
        modality: "hosted",
        status: "unverified",
        reason: Some("not observed".into()),
        client_version: None,
        route: None,
    };
    let verdict = CellConformance {
        deployment_commit: None,
        verified: false,
        status: "unverified",
        reason: Some("not observed".into()),
        cases: vec![case],
    };
    let serialized = serde_json::to_value(verdict).unwrap();
    assert_eq!(serialized["verified"], false);
    assert!(serialized.get("deployment_commit").is_none());
    assert_eq!(serialized["cases"][0]["reason"], "not observed");
    assert!(serialized["cases"][0].get("client_version").is_none());
    assert!(serialized["cases"][0].get("route").is_none());
    assert!(capability_shape_matches(
        &serialized,
        &schemas["CellConformance"],
        &document
    ));
    let verified = serde_json::to_value(CellConformance {
        deployment_commit: Some("build".into()),
        verified: true,
        status: "verified",
        reason: None,
        cases: vec![CaseConformance {
            suite: "suite",
            case: "case",
            client: "curl",
            modality: "hosted",
            status: "verified",
            reason: None,
            client_version: Some("1.0".into()),
            route: Some("/repository/raw/file".into()),
        }],
    })
    .unwrap();
    assert!(verified.get("reason").is_none());
    assert!(verified["cases"][0].get("reason").is_none());
    assert!(capability_shape_matches(
        &verified,
        &schemas["CellConformance"],
        &document
    ));
    assert!(!capability_shape_matches(
        &json!({}),
        &schemas["CellConformance"],
        &document
    ));
    assert!(!capability_shape_matches(
        &serialized,
        &json!({"type": "object"}),
        &document
    ));
    let mode = serde_json::to_value(ModeCapability {
        mode: "hosted",
        dialect: "raw",
        declarable: true,
        served: false,
        accreditation: "protocol_only",
        accredited_with_native_client: false,
        experimental: false,
        requires: vec!["content_store"],
        unavailable_reason: Some("not wired"),
        note: Some("declaration is not verification"),
        conformance: Some(CellConformance {
            deployment_commit: Some("build".into()),
            verified: false,
            status: "unverified",
            reason: Some("not observed".into()),
            cases: vec![CaseConformance {
                suite: "suite",
                case: "case",
                client: "curl",
                modality: "hosted",
                status: "unverified",
                reason: Some("not observed".into()),
                client_version: None,
                route: None,
            }],
        }),
    })
    .unwrap();
    assert!(mode.get("experimental").is_none());
    assert!(capability_shape_matches(
        &mode,
        &schemas["ModeCapability"],
        &document
    ));
    let mut broken_mode = schemas["ModeCapability"].clone();
    broken_mode["properties"]["conformance"] =
        json!({"description": "#/components/schemas/CellConformance"});
    assert!(!capability_shape_matches(&mode, &broken_mode, &document));
    broken_mode["properties"]["conformance"] =
        json!({"$ref": "#/components/schemas/MissingConformance"});
    assert!(!capability_shape_matches(&mode, &broken_mode, &document));
    let profile = serde_json::to_value(ProfileCapability {
        name: "mcp-descriptor-registry",
        kind: "descriptor_registry",
        dialect: "mcp-registry-v0.1",
        served: false,
        accreditation: "protocol_only",
        accredited_with_native_client: false,
        requires: vec!["content_store"],
        unavailable_reason: Some("not wired"),
        note: "a deployment profile is not a physical format",
    })
    .unwrap();
    assert!(capability_shape_matches(
        &profile,
        &schemas["ProfileCapability"],
        &document
    ));
    let mut broken_profile = schemas["ProfileCapability"].clone();
    broken_profile["properties"]["unavailable_reason"] = json!({});
    assert!(!capability_shape_matches(
        &profile,
        &broken_profile,
        &document
    ));
    broken_profile["properties"]["unavailable_reason"] = json!({"type": "boolean"});
    assert!(!capability_shape_matches(
        &profile,
        &broken_profile,
        &document
    ));
}

// ---------------------------------------------------------------------------
// The consumer
// ---------------------------------------------------------------------------

/// The tarball of the package of the test.
fn the_tarball() -> Vec<u8> {
    b"a tarball that is a package of the test".to_vec()
}

/// The digest of the tarball, in hexadecimal.
fn the_tarball_digest() -> String {
    use sha2::{Digest, Sha256};
    let mut hasher = Sha256::new();
    hasher.update(the_tarball());
    hasher
        .finalize()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

/// A consumer that speaks the contract discovers a server and obtains the
/// package it points at, with the digest checked.
#[tokio::test]
async fn a_consumer_discovers_a_server_and_obtains_its_package() {
    let (app, catalog, dir) = the_app();

    // The account has a repository of npm packages, and the package is
    // really there: it is published with its version and its digest.
    catalog.add_repository(ACCOUNT, "npm-packages", RepositoryFormat::Npm);
    let digest = ContentDigest::sha256(the_tarball_digest());
    let store = FileBlobStore::new(dir.path().join("cas")).expect("the store");
    store
        .put(&the_tarball())
        .await
        .expect("the tarball is stored");

    catalog
        .publish(
            ACCOUNT,
            Publication {
                repository: "npm-packages".to_string(),
                asset_path: "weather-mcp/-/weather-mcp-1.0.0.tgz".to_string(),
                coordinates: PackageCoordinates {
                    package_name: "weather-mcp".to_string(),
                    package_version: "1.0.0".to_string(),
                },
                digest: digest.clone(),
                size_bytes: the_tarball().len() as u64,
                tags: Vec::new(),
                actor: "alice".to_string(),
                correlation_id: "test".to_string(),
                overwrite: false,
                precondition: None,
                subject: None,
            },
        )
        .await
        .expect("the package is published");

    // The descriptor points at the package of this deployment, with the
    // version and the digest it declares.
    let mut descriptor = the_descriptor("acme/weather", "1.0.0");
    descriptor["packages"] = json!([{
        "registryType": "npm",
        "registryBaseUrl": format!("{PUBLIC_BASE_URL}/npm/npm-packages"),
        "identifier": "weather-mcp",
        "version": "1.0.0",
        "fileSha256": the_tarball_digest(),
        "transport": { "type": "stdio" }
    }]);
    let published = app
        .clone()
        .oneshot(request(
            "PUT",
            &the_publication_path("acme/weather", "1.0.0"),
            Some("alice"),
            Some(descriptor),
        ))
        .await
        .expect("the response");
    assert_eq!(published.status(), StatusCode::CREATED);
    let published = the_body(published).await;
    let hosted = &published["resolution"]["packages"][0];
    assert_eq!(hosted["hosting"]["kind"], "hosted");
    assert_eq!(hosted["hosting"]["repository"], "npm-packages");
    assert_eq!(hosted["digest_verified"], true);

    // The consumer: it speaks the dialect of the contract and it finds the
    // server and the package it points at.
    let listing = app
        .clone()
        .oneshot(request(
            "GET",
            "/v0.1/servers?search=weather",
            Some("alice"),
            None,
        ))
        .await
        .expect("the response");
    assert_eq!(listing.status(), StatusCode::OK);
    let listing = the_body(listing).await;
    let server = &listing["servers"][0]["server"];
    assert_eq!(server["name"], "acme/weather");
    let package = &server["packages"][0];
    assert_eq!(package["identifier"], "weather-mcp");
    assert_eq!(package["version"], "1.0.0");

    // The package is obtained from this deployment, and its digest is the
    // one the descriptor declares.
    let tarball = app
        .clone()
        .oneshot(request(
            "GET",
            "/npm/npm-packages/weather-mcp/-/weather-mcp-1.0.0.tgz",
            Some("alice"),
            None,
        ))
        .await
        .expect("the response");
    assert_eq!(tarball.status(), StatusCode::OK);
    let bytes = axum::body::to_bytes(tarball.into_body(), 1024 * 1024)
        .await
        .expect("the body");
    use sha2::{Digest, Sha256};
    let mut hasher = Sha256::new();
    hasher.update(&bytes);
    let found = hasher
        .finalize()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect::<String>();
    assert_eq!(found, the_tarball_digest());
    assert_eq!(found, package["fileSha256"].as_str().expect("the digest"));
}

/// A resolution that cannot be computed is a `422`.
///
/// The resolution is **recalculated on every read**, so what was true at
/// publication time may stop being true: the artifact that hosts the
/// package of the descriptor goes away, and the read answers `422`.
///
/// The piece that goes away is removed with the same operation of the
/// catalog that the raw surface uses (`delete_asset`): the raw surface
/// only deletes from *raw* and *maven2* repositories, and the *npm*
/// package that this deployment hosts cannot be deleted with it (the
/// *npm* surface refuses the *unpublish*). The operation is the same one,
/// and what is checked here is the answer of the read.
#[tokio::test]
async fn a_resolution_that_cannot_be_computed_is_unprocessable() {
    let (app, catalog, dir) = the_app();
    catalog.add_repository(ACCOUNT, "npm-packages", RepositoryFormat::Npm);
    let digest = ContentDigest::sha256(the_tarball_digest());
    let store = FileBlobStore::new(dir.path().join("cas")).expect("the store");
    store
        .put(&the_tarball())
        .await
        .expect("the tarball is stored");
    catalog
        .publish(
            ACCOUNT,
            Publication {
                repository: "npm-packages".to_string(),
                asset_path: "weather-mcp/-/weather-mcp-1.0.0.tgz".to_string(),
                coordinates: PackageCoordinates {
                    package_name: "weather-mcp".to_string(),
                    package_version: "1.0.0".to_string(),
                },
                digest: digest.clone(),
                size_bytes: the_tarball().len() as u64,
                tags: Vec::new(),
                actor: "alice".to_string(),
                correlation_id: "test".to_string(),
                overwrite: false,
                precondition: None,
                subject: None,
            },
        )
        .await
        .expect("the package is published");

    let mut descriptor = the_descriptor("acme/weather", "1.0.0");
    descriptor["packages"] = json!([{
        "registryType": "npm",
        "registryBaseUrl": format!("{PUBLIC_BASE_URL}/npm/npm-packages"),
        "identifier": "weather-mcp",
        "version": "1.0.0",
        "fileSha256": the_tarball_digest(),
        "transport": { "type": "stdio" }
    }]);
    let published = app
        .clone()
        .oneshot(request(
            "PUT",
            &the_publication_path("acme/weather", "1.0.0"),
            Some("alice"),
            Some(descriptor),
        ))
        .await
        .expect("the response");
    assert_eq!(published.status(), StatusCode::CREATED);

    // The artifact goes away.
    let deletion = catalog
        .delete_asset(
            ACCOUNT,
            "npm-packages",
            "weather-mcp/-/weather-mcp-1.0.0.tgz",
            "alice",
            "test",
        )
        .await
        .expect("the artifact is deleted");
    assert!(deletion.removed, "the artifact is really gone");

    // And the read of the resolution says that it cannot be computed.
    let read = app
        .clone()
        .oneshot(request(
            "GET",
            "/api/v1/mcp/servers/acme%2Fweather/versions/1.0.0",
            Some("alice"),
            None,
        ))
        .await
        .expect("the response");
    assert_eq!(read.status(), StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(
        read.headers()
            .get(axum::http::header::CONTENT_TYPE)
            .and_then(|value| value.to_str().ok()),
        Some("application/problem+json"),
        "the refusal is a problem, as the rest of the surface"
    );
    let body = the_body(read).await;
    assert_eq!(body["status"], 422, "{body}");
    assert_eq!(body["title"], "Unprocessable Entity", "{body}");
    assert!(
        body["detail"]
            .as_str()
            .expect("the detail of the refusal")
            .contains("does not exist in this deployment"),
        "the refusal says what is not there: {body}"
    );
}

#[tokio::test]
async fn pypi_resolution_uses_index_version_digest_repository_and_permissions() {
    let (app, catalog, dir) = the_app();
    catalog.add_repository(ACCOUNT, "source", RepositoryFormat::PyPi);
    catalog.add_repository(ACCOUNT, "empty", RepositoryFormat::PyPi);
    let store = FileBlobStore::new(dir.path().join("cas")).unwrap();
    let wheel = support::a_wheel("demo", "1.0.0", Some(">=3.8"));
    let file_digest = store.put(&wheel).await.unwrap();
    let filename = "demo-1.0.0-py3-none-any.whl";
    let document = json!({"meta":{"api-version":"1.0"},"name":"demo","files":[
        {"filename":"demo-1.0.0.tar.gz","url":"/unused","hashes":{"sha256":"a".repeat(64)}},
        {"filename":filename,"url":"/unused","hashes":{"sha256":file_digest.value}}
    ]})
    .to_string()
    .into_bytes();
    let document_digest = store.put(&document).await.unwrap();
    for (path, digest, size) in [
        ("demo", document_digest, document.len()),
        (
            "demo/demo-1.0.0-py3-none-any.whl",
            file_digest.clone(),
            wheel.len(),
        ),
    ] {
        catalog
            .publish(
                ACCOUNT,
                Publication {
                    repository: "source".into(),
                    asset_path: path.into(),
                    coordinates: PackageCoordinates {
                        package_name: "demo".into(),
                        package_version: "1.0.0".into(),
                    },
                    digest,
                    size_bytes: size as u64,
                    tags: Vec::new(),
                    actor: "alice".into(),
                    correlation_id: "test".into(),
                    overwrite: false,
                    precondition: None,
                    subject: None,
                },
            )
            .await
            .unwrap();
    }
    for (repository, digest, version, user, expected) in [
        (
            "source",
            file_digest.value.clone(),
            "1.0.0",
            "alice",
            StatusCode::CREATED,
        ),
        (
            "empty",
            file_digest.value.clone(),
            "1.0.0",
            "alice",
            StatusCode::UNPROCESSABLE_ENTITY,
        ),
        (
            "source",
            "b".repeat(64),
            "1.0.0",
            "alice",
            StatusCode::UNPROCESSABLE_ENTITY,
        ),
        (
            "source",
            file_digest.value.clone(),
            "2.0.0",
            "alice",
            StatusCode::UNPROCESSABLE_ENTITY,
        ),
        (
            "source",
            file_digest.value.clone(),
            "1.0.0",
            "dave",
            StatusCode::FORBIDDEN,
        ),
    ] {
        let mut descriptor = the_descriptor("acme/weather", "1.0.0");
        descriptor["packages"] = json!([{ "registryType":"pypi", "registryBaseUrl":format!("{PUBLIC_BASE_URL}/pypi/{repository}/simple/"), "identifier":"demo", "version":version, "fileSha256":digest, "transport":{"type":"stdio"} }]);
        let response = app
            .clone()
            .oneshot(request(
                "PUT",
                &the_publication_path("acme/weather", "1.0.0"),
                Some(user),
                Some(descriptor),
            ))
            .await
            .unwrap();
        assert_eq!(
            response.status(),
            expected,
            "repository={repository} version={version} user={user}"
        );
        if expected == StatusCode::CREATED {
            let body = the_body(response).await;
            assert_eq!(body["resolution"]["packages"][0]["digest_verified"], true);
            assert_eq!(
                body["resolution"]["packages"][0]["hosting"]["repository"],
                "source"
            );
            let listing = app
                .clone()
                .oneshot(request("GET", "/v0.1/servers", Some("alice"), None))
                .await
                .unwrap();
            assert_eq!(listing.status(), StatusCode::OK);
            let listing = the_body(listing).await;
            let package = &listing["servers"][0]["server"]["packages"][0];
            assert_eq!(package["identifier"], "demo");
            assert_eq!(package["version"], "1.0.0");
            assert_eq!(package["fileSha256"], file_digest.value);
            let download = app
                .clone()
                .oneshot(request(
                    "GET",
                    "/pypi/source/files/demo/demo-1.0.0-py3-none-any.whl",
                    Some("alice"),
                    None,
                ))
                .await
                .unwrap();
            assert_eq!(download.status(), StatusCode::OK);
            let bytes = axum::body::to_bytes(download.into_body(), 1024 * 1024)
                .await
                .unwrap();
            use sha2::{Digest, Sha256};
            let digest = format!("{:x}", Sha256::digest(&bytes));
            assert_eq!(digest, package["fileSha256"].as_str().unwrap());
            assert_eq!(bytes.as_ref(), wheel.as_slice());
        }
    }
}

#[tokio::test]
async fn pypi_registry_url_must_not_credit_a_file_from_another_repository() {
    let (app, catalog, _dir) = the_app();
    catalog.add_repository(ACCOUNT, "source", RepositoryFormat::PyPi);
    catalog.add_repository(ACCOUNT, "empty", RepositoryFormat::PyPi);
    let path = "demo/demo-1.0.0-py3-none-any.whl";
    catalog
        .publish(
            ACCOUNT,
            Publication {
                repository: "source".to_string(),
                asset_path: path.to_string(),
                coordinates: PackageCoordinates {
                    package_name: path.to_string(),
                    package_version: "1.0.0".to_string(),
                },
                digest: ContentDigest::sha256(the_tarball_digest()),
                size_bytes: the_tarball().len() as u64,
                tags: Vec::new(),
                actor: "alice".to_string(),
                correlation_id: "test".to_string(),
                overwrite: false,
                precondition: None,
                subject: None,
            },
        )
        .await
        .expect("distribution published");
    let mut descriptor = the_descriptor("acme/weather", "1.0.0");
    descriptor["packages"] = json!([{
        "registryType": "pypi", "registryBaseUrl": format!("{PUBLIC_BASE_URL}/pypi/empty/simple/"),
        "identifier": path, "version": "1.0.0",
        "fileSha256": the_tarball_digest(), "transport": { "type": "stdio" }
    }]);
    let response = app
        .oneshot(request(
            "PUT",
            &the_publication_path("acme/weather", "1.0.0"),
            Some("alice"),
            Some(descriptor),
        ))
        .await
        .expect("response");
    assert_eq!(response.status(), StatusCode::UNPROCESSABLE_ENTITY);
}

#[tokio::test]
async fn cargo_nuget_resolution_is_bound_to_the_served_repository() {
    for (kind, format, path, identifier, asset_path) in [
        (
            "cargo",
            RepositoryFormat::Cargo,
            "/cargo/source/",
            "demo",
            "demo/-/demo-1.0.0.crate",
        ),
        (
            "nuget",
            RepositoryFormat::NuGet,
            "/nuget/source/v3/index.json",
            "Demo",
            "flatcontainer/demo/1.0.0/demo.nupkg",
        ),
    ] {
        let (app, catalog, dir) = the_app();
        let store = FileBlobStore::new(dir.path().join("cas")).unwrap();
        assert_eq!(
            store.put(&the_tarball()).await.unwrap().value,
            the_tarball_digest()
        );
        catalog.add_repository(ACCOUNT, "source", format);
        catalog.add_repository(ACCOUNT, "empty", format);
        catalog
            .publish(
                ACCOUNT,
                Publication {
                    repository: "source".into(),
                    asset_path: asset_path.into(),
                    coordinates: PackageCoordinates {
                        package_name: "demo".into(),
                        package_version: "1.0.0".into(),
                    },
                    digest: ContentDigest::sha256(the_tarball_digest()),
                    size_bytes: 10,
                    tags: Vec::new(),
                    actor: "alice".into(),
                    correlation_id: "test".into(),
                    overwrite: false,
                    precondition: None,
                    subject: None,
                },
            )
            .await
            .unwrap();
        for mode in [RepositoryMode::Proxy, RepositoryMode::Group] {
            catalog
                .state
                .lock()
                .unwrap()
                .repositories
                .get_mut(&(ACCOUNT.to_string(), "source".to_string()))
                .unwrap()
                .mode = mode;
            let mut descriptor = the_descriptor("acme/weather", "1.0.0");
            descriptor["packages"] = json!([{ "registryType": kind, "registryBaseUrl": format!("{PUBLIC_BASE_URL}{path}"), "identifier": identifier, "version": "1.0.0", "fileSha256": the_tarball_digest(), "transport": {"type":"stdio"} }]);
            let response = app
                .clone()
                .oneshot(request(
                    "PUT",
                    &the_publication_path("acme/weather", "1.0.0"),
                    Some("alice"),
                    Some(descriptor),
                ))
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::UNPROCESSABLE_ENTITY);
            assert!(
                the_body(response).await["detail"]
                    .as_str()
                    .unwrap()
                    .contains("proxy or group")
            );
        }
        catalog
            .state
            .lock()
            .unwrap()
            .repositories
            .get_mut(&(ACCOUNT.to_string(), "source".to_string()))
            .unwrap()
            .mode = RepositoryMode::Hosted;
        for (url_path, version, digest, user, expected) in [
            (
                path.to_string(),
                "1.0.0",
                the_tarball_digest(),
                "alice",
                StatusCode::CREATED,
            ),
            (
                path.replace("source", "empty"),
                "1.0.0",
                the_tarball_digest(),
                "alice",
                StatusCode::UNPROCESSABLE_ENTITY,
            ),
            (
                format!("{path}/extra"),
                "1.0.0",
                the_tarball_digest(),
                "alice",
                StatusCode::UNPROCESSABLE_ENTITY,
            ),
            (
                path.to_string(),
                "2.0.0",
                the_tarball_digest(),
                "alice",
                StatusCode::UNPROCESSABLE_ENTITY,
            ),
            (
                path.to_string(),
                "1.0.0",
                "b".repeat(64),
                "alice",
                StatusCode::UNPROCESSABLE_ENTITY,
            ),
            (
                path.to_string(),
                "1.0.0",
                the_tarball_digest(),
                "dave",
                StatusCode::FORBIDDEN,
            ),
        ] {
            let mut descriptor = the_descriptor("acme/weather", "1.0.0");
            descriptor["packages"] = json!([{ "registryType": kind, "registryBaseUrl": format!("{PUBLIC_BASE_URL}{url_path}"), "identifier": identifier, "version": version, "fileSha256": digest, "transport": {"type":"stdio"} }]);
            let response = app
                .clone()
                .oneshot(request(
                    "PUT",
                    &the_publication_path("acme/weather", "1.0.0"),
                    Some(user),
                    Some(descriptor),
                ))
                .await
                .unwrap();
            assert_eq!(
                response.status(),
                expected,
                "{kind} {url_path} {version} {user}"
            );
            if expected == StatusCode::CREATED {
                let body = the_body(response).await;
                assert_eq!(
                    body["resolution"]["packages"][0]["hosting"]["repository"],
                    "source"
                );
                assert_eq!(body["resolution"]["packages"][0]["digest_verified"], true);
                let download_path = if kind == "cargo" {
                    "/cargo/source/api/v1/crates/demo/1.0.0/download"
                } else {
                    "/nuget/source/flatcontainer/demo/1.0.0/demo.nupkg"
                };
                let download = app
                    .clone()
                    .oneshot(request("GET", download_path, Some("alice"), None))
                    .await
                    .unwrap();
                assert_eq!(download.status(), StatusCode::OK, "{kind} download");
                let bytes = axum::body::to_bytes(download.into_body(), 1024 * 1024)
                    .await
                    .unwrap();
                assert_eq!(bytes.as_ref(), the_tarball().as_slice());
            }
        }
    }
}

#[tokio::test]
async fn npm_registry_url_must_name_the_repository_holding_the_package() {
    let (app, catalog, _dir) = the_app();
    catalog.add_repository(ACCOUNT, "source", RepositoryFormat::Npm);
    catalog.add_repository(ACCOUNT, "empty", RepositoryFormat::Npm);
    catalog
        .publish(
            ACCOUNT,
            Publication {
                repository: "source".to_string(),
                asset_path: "weather-mcp/-/weather-mcp-1.0.0.tgz".to_string(),
                coordinates: PackageCoordinates {
                    package_name: "weather-mcp".to_string(),
                    package_version: "1.0.0".to_string(),
                },
                digest: ContentDigest::sha256(the_tarball_digest()),
                size_bytes: the_tarball().len() as u64,
                tags: Vec::new(),
                actor: "alice".to_string(),
                correlation_id: "test".to_string(),
                overwrite: false,
                precondition: None,
                subject: None,
            },
        )
        .await
        .expect("package published");

    for path in [
        "/npm/empty",
        "/npm/missing",
        "/not-npm/source",
        "/npm/source/extra",
        "/npm/source?query=1",
    ] {
        let mut descriptor = the_descriptor("acme/weather", "1.0.0");
        descriptor["packages"] = json!([{
            "registryType": "npm", "registryBaseUrl": format!("{PUBLIC_BASE_URL}{path}"),
            "identifier": "weather-mcp", "version": "1.0.0",
            "fileSha256": the_tarball_digest(), "transport": { "type": "stdio" }
        }]);
        let response = app
            .clone()
            .oneshot(request(
                "PUT",
                &the_publication_path("acme/weather", "1.0.0"),
                Some("alice"),
                Some(descriptor),
            ))
            .await
            .expect("response");
        assert_eq!(
            response.status(),
            StatusCode::UNPROCESSABLE_ENTITY,
            "path {path}"
        );
    }
}

/// A descriptor that points at a package that is not there is refused.
#[tokio::test]
async fn a_descriptor_that_points_at_nothing_is_refused() {
    let (app, catalog, _dir) = the_app();
    catalog.add_repository(ACCOUNT, "npm-packages", RepositoryFormat::Npm);

    let mut descriptor = the_descriptor("acme/weather", "1.0.0");
    descriptor["packages"] = json!([{
        "registryType": "npm",
        "registryBaseUrl": format!("{PUBLIC_BASE_URL}/npm/npm-packages"),
        "identifier": "weather-mcp",
        "version": "1.0.0",
        "fileSha256": the_tarball_digest(),
        "transport": { "type": "stdio" }
    }]);
    let refused = app
        .clone()
        .oneshot(request(
            "PUT",
            &the_publication_path("acme/weather", "1.0.0"),
            Some("alice"),
            Some(descriptor),
        ))
        .await
        .expect("the response");
    assert_eq!(refused.status(), StatusCode::UNPROCESSABLE_ENTITY);

    // And a digest that does not match the artifact is refused too.
    catalog
        .publish(
            ACCOUNT,
            Publication {
                repository: "npm-packages".to_string(),
                asset_path: "weather-mcp/-/weather-mcp-1.0.0.tgz".to_string(),
                coordinates: PackageCoordinates {
                    package_name: "weather-mcp".to_string(),
                    package_version: "1.0.0".to_string(),
                },
                digest: ContentDigest::sha256(the_tarball_digest()),
                size_bytes: the_tarball().len() as u64,
                tags: Vec::new(),
                actor: "alice".to_string(),
                correlation_id: "test".to_string(),
                overwrite: false,
                precondition: None,
                subject: None,
            },
        )
        .await
        .expect("the package is published");

    let mut lying = the_descriptor("acme/weather", "1.0.0");
    lying["packages"] = json!([{
        "registryType": "npm",
        "registryBaseUrl": format!("{PUBLIC_BASE_URL}/npm/npm-packages"),
        "identifier": "weather-mcp",
        "version": "1.0.0",
        "fileSha256": "0".repeat(64),
        "transport": { "type": "stdio" }
    }]);
    let refused = app
        .clone()
        .oneshot(request(
            "PUT",
            &the_publication_path("acme/weather", "1.0.0"),
            Some("alice"),
            Some(lying),
        ))
        .await
        .expect("the response");
    assert_eq!(refused.status(), StatusCode::UNPROCESSABLE_ENTITY);
}

/// A package of another registry is a reference and not a promise.
#[tokio::test]
async fn a_package_of_another_registry_is_a_reference_and_not_a_promise() {
    let (app, _catalog, _dir) = the_app();

    let mut descriptor = the_descriptor("acme/weather", "1.0.0");
    descriptor["packages"] = json!([{
        "registryType": "npm",
        "registryBaseUrl": "https://registry.npmjs.org",
        "identifier": "@modelcontextprotocol/server-brave-search",
        "version": "1.0.2",
        "transport": { "type": "stdio" }
    }]);
    let published = app
        .clone()
        .oneshot(request(
            "PUT",
            &the_publication_path("acme/weather", "1.0.0"),
            Some("alice"),
            Some(descriptor),
        ))
        .await
        .expect("the response");
    assert_eq!(published.status(), StatusCode::CREATED);
    let published = the_body(published).await;
    let external = &published["resolution"]["packages"][0];
    assert_eq!(external["hosting"]["kind"], "external");
    assert_eq!(external["digest_verified"], false);

    // And the remote of the descriptor is a remote: an HTTP endpoint that
    // this deployment does not serve.
    assert_eq!(published["resolution"]["remotes"][0]["kind"], "remote_http");
}

#[tokio::test]
async fn mcpb_local_raw_targets_are_not_accepted_as_verified() {
    let (app, catalog, _dir) = the_app();
    for (account, repository, digest) in [
        (ACCOUNT, "visible", "a".repeat(64)),
        (ACCOUNT, "private", "b".repeat(64)),
        (OTHER, "private", "c".repeat(64)),
    ] {
        catalog.add_repository(account, repository, RepositoryFormat::Raw);
        catalog
            .publish(
                account,
                Publication {
                    repository: repository.to_string(),
                    asset_path: "bundle.mcpb".to_string(),
                    coordinates: PackageCoordinates {
                        package_name: "bundle.mcpb".to_string(),
                        package_version: "1.0.0".to_string(),
                    },
                    digest: ContentDigest::sha256(digest),
                    size_bytes: 1,
                    tags: Vec::new(),
                    actor: "test".to_string(),
                    correlation_id: "test".to_string(),
                    overwrite: false,
                    precondition: None,
                    subject: None,
                },
            )
            .await
            .expect("publish fixture");
    }
    let mut descriptor = the_descriptor("acme/bundle", "1.0.0");
    descriptor["packages"] = json!([{
        "registryType": "mcpb", "registryBaseUrl": format!("{PUBLIC_BASE_URL}/repository/visible"),
        "identifier": format!("{PUBLIC_BASE_URL}/repository/private/bundle.mcpb"),
        "version": "1.0.0", "fileSha256": "b".repeat(64), "transport": { "type": "stdio" }
    }]);
    let path = the_publication_path("acme/bundle", "1.0.0");
    let published = app
        .clone()
        .oneshot(request(
            "PUT",
            &path,
            Some("alice"),
            Some(descriptor.clone()),
        ))
        .await
        .unwrap();
    assert_eq!(
        published.status(),
        StatusCode::UNPROCESSABLE_ENTITY,
        "{:?}",
        the_body(published).await
    );

    descriptor["version"] = json!("2.0.0");
    descriptor["packages"][0]["fileSha256"] = json!("c".repeat(64));
    let response = app
        .clone()
        .oneshot(request(
            "PUT",
            &the_publication_path("acme/bundle", "2.0.0"),
            Some("alice"),
            Some(descriptor.clone()),
        ))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::UNPROCESSABLE_ENTITY);

    descriptor["packages"][0]["identifier"] = json!(format!(
        "{PUBLIC_BASE_URL}/repository/visible/private/bundle.mcpb"
    ));
    descriptor["packages"][0]["fileSha256"] = json!("b".repeat(64));
    let response = app
        .oneshot(request(
            "PUT",
            &the_publication_path("acme/bundle", "2.0.0"),
            Some("alice"),
            Some(descriptor),
        ))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::UNPROCESSABLE_ENTITY);
}

#[tokio::test]
async fn mcpb_raw_digest_does_not_verify_declared_package_version() {
    let (app, catalog, _dir) = the_app();
    let digest = "a".repeat(64);
    catalog.add_repository(ACCOUNT, "visible", RepositoryFormat::Raw);
    catalog
        .publish(
            ACCOUNT,
            Publication {
                repository: "visible".to_string(),
                asset_path: "bundle.mcpb".to_string(),
                coordinates: PackageCoordinates {
                    package_name: "bundle.mcpb".to_string(),
                    package_version: digest.clone(),
                },
                digest: ContentDigest::sha256(digest.clone()),
                size_bytes: 1,
                tags: Vec::new(),
                actor: "test".to_string(),
                correlation_id: "test".to_string(),
                overwrite: false,
                precondition: None,
                subject: None,
            },
        )
        .await
        .expect("publish raw fixture");

    for version in ["1.0.0", "2.0.0"] {
        let mut descriptor = the_descriptor("acme/bundle", version);
        descriptor["packages"] = json!([{
            "registryType": "mcpb", "registryBaseUrl": format!("{PUBLIC_BASE_URL}/repository/visible"),
            "identifier": format!("{PUBLIC_BASE_URL}/repository/visible/bundle.mcpb"),
            "version": version, "fileSha256": digest, "transport": { "type": "stdio" }
        }]);
        let response = app
            .clone()
            .oneshot(request(
                "PUT",
                &the_publication_path("acme/bundle", version),
                Some("alice"),
                Some(descriptor),
            ))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::UNPROCESSABLE_ENTITY);
        assert!(
            the_body(response).await["detail"]
                .as_str()
                .unwrap()
                .contains("MCPB version cannot be verified")
        );
        let response = app
            .clone()
            .oneshot(request(
                "GET",
                &the_publication_path("acme/bundle", version),
                Some("alice"),
                None,
            ))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::NOT_FOUND);
    }
}

#[tokio::test]
async fn oci_resolution_rejects_local_registry_with_unserved_path() {
    let (app, catalog, _dir) = the_app();
    let repository = "private-image";
    let digest = "b".repeat(64);
    catalog.add_repository(ACCOUNT, repository, RepositoryFormat::Oci);
    catalog
        .publish(
            ACCOUNT,
            Publication {
                repository: repository.to_string(),
                asset_path: "manifests/1.0.0".to_string(),
                coordinates: PackageCoordinates {
                    package_name: repository.to_string(),
                    package_version: "1.0.0".to_string(),
                },
                digest: ContentDigest::sha256(digest.clone()),
                size_bytes: 1,
                tags: Vec::new(),
                actor: "test".to_string(),
                correlation_id: "test".to_string(),
                overwrite: false,
                precondition: None,
                subject: None,
            },
        )
        .await
        .expect("publish manifest");

    for (descriptor_version, registry_path, expected) in [
        ("1.0.0", "/v2", StatusCode::CREATED),
        ("2.0.0", "/other", StatusCode::UNPROCESSABLE_ENTITY),
    ] {
        let mut descriptor = the_descriptor("acme/image-path", descriptor_version);
        descriptor["packages"] = json!([{
            "registryType": "oci", "registryBaseUrl": format!("{PUBLIC_BASE_URL}{registry_path}"),
            "identifier": repository, "version": "1.0.0",
            "fileSha256": digest, "transport": { "type": "stdio" }
        }]);
        let response = app
            .clone()
            .oneshot(request(
                "PUT",
                &the_publication_path("acme/image-path", descriptor_version),
                Some("alice"),
                Some(descriptor),
            ))
            .await
            .unwrap();
        assert_eq!(
            response.status(),
            expected,
            "{:?}",
            the_body(response).await
        );
    }
}

#[tokio::test]
async fn oci_resolution_requires_repository_download_permission() {
    let (app, catalog, _dir) = the_app();
    let repository = "private-image";
    let digest = "b".repeat(64);
    catalog.add_repository(ACCOUNT, repository, RepositoryFormat::Oci);
    catalog
        .publish(
            ACCOUNT,
            Publication {
                repository: repository.to_string(),
                asset_path: "manifests/1.0.0".to_string(),
                coordinates: PackageCoordinates {
                    package_name: repository.to_string(),
                    package_version: "1.0.0".to_string(),
                },
                digest: ContentDigest::sha256(digest.clone()),
                size_bytes: 1,
                tags: Vec::new(),
                actor: "test".to_string(),
                correlation_id: "test".to_string(),
                overwrite: false,
                precondition: None,
                subject: None,
            },
        )
        .await
        .expect("publish manifest");
    catalog
        .move_tag(
            ACCOUNT,
            repository,
            "stable",
            PackageCoordinates {
                package_name: repository.to_string(),
                package_version: "1.0.0".to_string(),
            },
        )
        .await
        .expect("publish tag");

    for (descriptor_version, package_version) in [("1.0.0", "1.0.0"), ("2.0.0", "stable")] {
        let mut descriptor = the_descriptor("acme/image", descriptor_version);
        descriptor["packages"] = json!([{
            "registryType": "oci", "registryBaseUrl": format!("{PUBLIC_BASE_URL}/v2"),
            "identifier": repository, "version": package_version,
            "fileSha256": digest, "transport": { "type": "stdio" }
        }]);
        let path = the_publication_path("acme/image", descriptor_version);
        let published = app
            .clone()
            .oneshot(request("PUT", &path, Some("alice"), Some(descriptor)))
            .await
            .unwrap();
        assert_eq!(
            published.status(),
            StatusCode::CREATED,
            "{:?}",
            the_body(published).await
        );
        let allowed = app
            .clone()
            .oneshot(request("GET", &path, Some("alice"), None))
            .await
            .unwrap();
        assert_eq!(allowed.status(), StatusCode::OK);
        let allowed = the_body(allowed).await;
        assert_eq!(
            allowed["resolution"]["packages"][0]["hosting"]["digest"],
            digest
        );
        assert_eq!(
            allowed["resolution"]["packages"][0]["digest_verified"],
            true
        );
        let denied = app
            .clone()
            .oneshot(request("GET", &path, Some("bob"), None))
            .await
            .unwrap();
        assert_eq!(denied.status(), StatusCode::FORBIDDEN);
        let denied_body = the_body(denied).await;
        assert!(!denied_body.to_string().contains(&digest));
        let hidden = hide(&catalog, repository);
        let missing = app
            .clone()
            .oneshot(request("GET", &path, Some("bob"), None))
            .await
            .unwrap();
        assert_eq!(missing.status(), StatusCode::FORBIDDEN);
        assert_eq!(the_body(missing).await, denied_body);
        restore(&catalog, hidden);
    }
}

/// The assets of the catalog of the test.
type Assets = BTreeMap<(String, String, String), AssetRecord>;

/// The tags of the catalog of the test.
type Tags = BTreeMap<(String, String, String), MutableTag>;

/// Hides the assets and the tags of a repository, and returns what was
/// there.
///
/// The lock of the catalog is taken and released inside: the test that
/// uses this waits for answers of the service with the lock released.
fn hide(catalog: &MemoryCatalog, repository: &str) -> (Assets, Tags) {
    let mut state = catalog.state.lock().expect("the catalog");
    let assets = std::mem::take(&mut state.assets);
    let tags = std::mem::take(&mut state.tags);
    // The records of the descriptors stay: what is hidden is the manifest
    // of the image and its tag.
    state.assets = assets
        .iter()
        .filter(|(_, asset)| asset.repository != repository)
        .map(|(key, asset)| (key.clone(), asset.clone()))
        .collect();
    (assets, tags)
}

/// Puts back what [`hide`] took away.
fn restore(catalog: &MemoryCatalog, hidden: (Assets, Tags)) {
    let mut state = catalog.state.lock().expect("the catalog");
    state.assets = hidden.0;
    state.tags = hidden.1;
}

/// The namespace of the account is derived from the account and from
/// nothing else.
#[test]
fn the_namespace_of_the_account_is_the_one_of_the_account() {
    assert!(AccountId::new("Acme").is_ok());
    assert!(AccountId::new("acme").is_ok());
    assert_ne!(
        mcp::namespace_of_account("Acme"),
        mcp::namespace_of_account("acme")
    );
    assert_ne!(
        mcp::namespace_of_account("acme_team"),
        mcp::namespace_of_account("acme-team")
    );
    assert_eq!(
        mcp::namespace_of_account(ACCOUNT).as_deref(),
        Some("acme"),
        "the namespace of the account is its own"
    );
    assert_ne!(
        mcp::namespace_of_account(ACCOUNT),
        mcp::namespace_of_account(OTHER),
        "two accounts do not share a namespace"
    );
}

// ---------------------------------------------------------------------------
// The declared contract and the answers that the code serves
// ---------------------------------------------------------------------------

/// The media type of a content type, without its parameters.
///
/// The contract names the media type (`text/plain`) and the code sends the
/// content type with its parameters (`text/plain; charset=utf-8`): the two
/// are compared without the parameters.
fn the_media_type(content_type: &str) -> &str {
    content_type
        .split(';')
        .next()
        .unwrap_or(content_type)
        .trim()
}

/// The failure answers of the MCP surface, frozen when the modular YAML
/// was retired.
///
/// The served contract does not announce the MCP dialect yet, and the two
/// YAML fragments that described this surface were retired together with
/// the modular documents. This table is the exact freezing of what those
/// fragments declared on their last day: operation, status and media
/// types are theirs verbatim, extracted by a one-pass reading of the
/// fragments. The states that are not failure modes were left out at the
/// extraction: the success of an operation (`200` or `201`) is not a
/// failure mode, and the `408` of the request timeout is a property of
/// the transport of the service, not of the operation.
///
/// The home of this contract is the annotation of the surface into the
/// served contract. When that annotation exists, this table is re-derived
/// from it and this suite compares against the served authority again;
/// until then the freezing holds the guarantee of the tests below alive:
/// what the code serves has to be declared, and what is declared has to
/// be served.
const THE_DECLARED_ANSWERS: &[(&str, &[(u16, &[&str])])] = &[
    (
        "mcpDescribeServerVersion",
        &[
            (400, &["application/problem+json"]),
            (401, &["application/problem+json"]),
            (403, &["application/problem+json"]),
            (404, &["application/problem+json"]),
            (422, &["application/problem+json"]),
            (503, &["application/problem+json"]),
        ],
    ),
    (
        "mcpGetServerVersion",
        &[
            (400, &["application/problem+json"]),
            (401, &["application/problem+json"]),
            (403, &["application/problem+json"]),
            (404, &["application/problem+json"]),
            (503, &["application/problem+json"]),
        ],
    ),
    (
        "mcpListServerVersions",
        &[
            (400, &["application/problem+json"]),
            (401, &["application/problem+json"]),
            (403, &["application/problem+json"]),
            (404, &["application/problem+json"]),
            (503, &["application/problem+json"]),
        ],
    ),
    (
        "mcpListServers",
        &[
            (400, &["application/problem+json"]),
            (401, &["application/problem+json"]),
            (403, &["application/problem+json"]),
            (422, &["application/problem+json"]),
            (503, &["application/problem+json"]),
        ],
    ),
    (
        "mcpMirrorGetServerVersion",
        &[
            (400, &["application/problem+json"]),
            (401, &["application/problem+json"]),
            (403, &["application/problem+json"]),
            (404, &["application/problem+json"]),
            (503, &["application/problem+json"]),
        ],
    ),
    (
        "mcpMirrorListServers",
        &[
            (400, &["application/problem+json"]),
            (401, &["application/problem+json"]),
            (403, &["application/problem+json"]),
            (503, &["application/problem+json"]),
        ],
    ),
    (
        "mcpMirrorReview",
        &[
            (400, &["application/problem+json"]),
            (401, &["text/plain"]),
            (403, &["text/plain"]),
            (404, &["application/problem+json"]),
            (500, &["text/plain"]),
            (503, &["application/problem+json"]),
        ],
    ),
    (
        "mcpMirrorSync",
        &[
            (400, &["application/problem+json"]),
            (401, &["text/plain"]),
            (403, &["text/plain"]),
            (500, &["text/plain"]),
            (502, &["application/problem+json"]),
            (503, &["application/problem+json"]),
        ],
    ),
    (
        "mcpPublishServerVersion",
        &[
            (400, &["application/problem+json"]),
            (401, &["text/plain"]),
            (403, &["application/problem+json", "text/plain"]),
            (404, &["application/problem+json"]),
            (409, &["application/problem+json"]),
            (422, &["application/problem+json"]),
            (500, &["text/plain"]),
            (503, &["application/problem+json"]),
        ],
    ),
    (
        "mcpValidateServer",
        &[
            (400, &["application/problem+json"]),
            (401, &["application/problem+json"]),
            (503, &["application/problem+json"]),
        ],
    ),
];

/// The answers that the MCP surface declares, by operation.
fn the_declared_answers() -> BTreeMap<String, BTreeMap<u16, BTreeSet<String>>> {
    THE_DECLARED_ANSWERS
        .iter()
        .map(|(operation, answers)| {
            let answers = answers
                .iter()
                .map(|(status, media)| {
                    let media: BTreeSet<String> = media
                        .iter()
                        .map(|media_type| (*media_type).to_string())
                        .collect();
                    (*status, media)
                })
                .collect();
            ((*operation).to_string(), answers)
        })
        .collect()
}

/// A method that is not the one of the route is a `405` of the **route**.
///
/// It is not a failure mode of an operation: in the contract the
/// `operationId` is method plus path, and a route that does not admit
/// the method is not an operation that can fail. That is why the `405` is
/// not in the catalogue of the failure modes and is not declared as a
/// response of any operation in the OpenAPI: it is declared in the
/// document of the product, and this test is what holds it there.
#[tokio::test]
async fn a_method_that_is_not_the_one_of_the_route_is_not_allowed() {
    let (app, _catalog, _dir) = the_app();
    for (method, path) in [
        ("POST", "/v0.1/servers"),
        ("DELETE", "/v0.1/servers/acme%2Fweather/versions/1.0.0"),
        ("POST", "/api/v1/mcp/servers/acme%2Fweather/versions/1.0.0"),
    ] {
        let response = app
            .clone()
            .oneshot(request(method, path, Some("alice"), None))
            .await
            .expect("the response");
        assert_eq!(
            response.status(),
            StatusCode::METHOD_NOT_ALLOWED,
            "{method} {path}: the route answers another status"
        );
        let bytes = axum::body::to_bytes(response.into_body(), 1024 * 1024)
            .await
            .expect("the body");
        assert!(
            bytes.is_empty(),
            "{method} {path}: the 405 of the route has a body"
        );
    }
}

/// The status and the type of content of an answer.
async fn the_answer(app: axum::Router, request: Request<Body>) -> (StatusCode, String) {
    let response = app.oneshot(request).await.expect("the response");
    let status = response.status();
    let content_type = response
        .headers()
        .get(axum::http::header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .unwrap_or_default()
        .to_string();
    (status, content_type)
}

/// A request whose body is not a document.
fn a_request_with_a_body_that_is_not_a_document(
    method: &str,
    path: &str,
    token: Option<&str>,
) -> Request<Body> {
    let mut builder = Request::builder().method(method).uri(path);
    if let Some(token) = token {
        builder = builder.header("authorization", format!("Bearer {token}"));
    }
    builder
        .header("content-type", "application/json")
        .body(Body::from("this is not a document"))
        .expect("a request")
}

/// The answer that the code really serves for a case of the list of failure
/// modes.
///
/// Every case is **provoked**: the request that provokes it for real is
/// sent to the service, and what is looked at is the status and the
/// content type of the answer. The list of the failure modes lives next
/// to the handler (`hodei_artifacts_api::handlers::mcp::THE_FAILURE_MODES`),
/// and this function is the part that knows how to provoke them.
async fn the_served_answer(key: &str) -> (StatusCode, String) {
    match key {
        // -- The publication --------------------------------------------------
        "publish_no_credential" => {
            let (app, _catalog, _dir) = the_app();
            the_answer(
                app,
                request(
                    "PUT",
                    &the_publication_path("acme/weather", "1.0.0"),
                    None,
                    Some(the_descriptor("acme/weather", "1.0.0")),
                ),
            )
            .await
        }
        "publish_permission_denied" => {
            let (app, _catalog, _dir) = the_app();
            // `bob` has no permission of the administrative surface.
            the_answer(
                app,
                request(
                    "PUT",
                    &the_publication_path("acme/weather", "1.0.0"),
                    Some("bob"),
                    Some(the_descriptor("acme/weather", "1.0.0")),
                ),
            )
            .await
        }
        "publish_bad_name" => {
            let (app, _catalog, _dir) = the_app();
            the_answer(
                app,
                request(
                    "PUT",
                    &the_publication_path("not-a-server", "1.0.0"),
                    Some("alice"),
                    Some(the_descriptor("acme/weather", "1.0.0")),
                ),
            )
            .await
        }
        "publish_bad_path" => {
            let (app, _catalog, _dir) = the_app();
            // The name of the path is not UTF-8: the extractor refuses it,
            // and the refusal is a `400` of the dialect of the surface.
            the_answer(
                app,
                request(
                    "PUT",
                    "/api/v1/mcp/servers/%FF/versions/1.0.0",
                    Some("alice"),
                    Some(the_descriptor("acme/weather", "1.0.0")),
                ),
            )
            .await
        }
        "publish_bad_version" => {
            let (app, _catalog, _dir) = the_app();
            the_answer(
                app,
                request(
                    "PUT",
                    &the_publication_path("acme/weather", "^1.0.0"),
                    Some("alice"),
                    Some(the_descriptor("acme/weather", "1.0.0")),
                ),
            )
            .await
        }
        "publish_body_is_not_a_document" => {
            let (app, _catalog, _dir) = the_app();
            the_answer(
                app,
                a_request_with_a_body_that_is_not_a_document(
                    "PUT",
                    &the_publication_path("acme/weather", "1.0.0"),
                    Some("alice"),
                ),
            )
            .await
        }
        "publish_name_mismatch" => {
            let (app, _catalog, _dir) = the_app();
            the_answer(
                app,
                request(
                    "PUT",
                    &the_publication_path("acme/weather", "1.0.0"),
                    Some("alice"),
                    Some(the_descriptor("acme/other", "1.0.0")),
                ),
            )
            .await
        }
        "publish_version_mismatch" => {
            let (app, _catalog, _dir) = the_app();
            the_answer(
                app,
                request(
                    "PUT",
                    &the_publication_path("acme/weather", "1.0.0"),
                    Some("alice"),
                    Some(the_descriptor("acme/weather", "2.0.0")),
                ),
            )
            .await
        }
        "publish_foreign_namespace" => {
            let (app, _catalog, _dir) = the_app();
            // `upper` is of another account: its namespace is not the one
            // of the path.
            the_answer(
                app,
                request(
                    "PUT",
                    &the_publication_path("acme/weather", "1.0.0"),
                    Some("upper"),
                    Some(the_descriptor("acme/weather", "1.0.0")),
                ),
            )
            .await
        }
        "publish_package_permission_denied" => {
            let (app, catalog, _dir) = the_app();
            catalog.add_repository(ACCOUNT, "npm-packages", RepositoryFormat::Npm);
            // `dave` may publish and may read the registry, but the
            // package of the descriptor is not his.
            the_answer(
                app,
                request(
                    "PUT",
                    &the_publication_path("acme/weather", "1.0.0"),
                    Some("dave"),
                    Some(a_descriptor_with_a_package()),
                ),
            )
            .await
        }
        "publish_outside_the_profile" => {
            let (app, _catalog, _dir) = the_app();
            the_answer(
                app,
                request(
                    "PUT",
                    &the_publication_path("acme/weather", "1.0.0"),
                    Some("alice"),
                    Some(a_document_with_a_property_outside_the_profile()),
                ),
            )
            .await
        }
        "publish_conflict" => {
            let (app, _catalog, _dir) = the_app();
            publish(app.clone(), "acme/weather", "1.0.0").await;
            let mut changed = the_descriptor("acme/weather", "1.0.0");
            changed["websiteUrl"] = json!("https://weather.example.com");
            the_answer(
                app,
                request(
                    "PUT",
                    &the_publication_path("acme/weather", "1.0.0"),
                    Some("alice"),
                    Some(changed),
                ),
            )
            .await
        }
        "publish_package_not_here" => {
            let (app, catalog, _dir) = the_app();
            catalog.add_repository(ACCOUNT, "npm-packages", RepositoryFormat::Npm);
            let mut descriptor = the_descriptor("acme/weather", "1.0.0");
            descriptor["packages"] = json!([{
                "registryType": "npm",
                "registryBaseUrl": format!("{PUBLIC_BASE_URL}/npm/npm-packages"),
                "identifier": "weather-mcp",
                "version": "1.0.0",
                "fileSha256": the_tarball_digest(),
                "transport": { "type": "stdio" }
            }]);
            the_answer(
                app,
                request(
                    "PUT",
                    &the_publication_path("acme/weather", "1.0.0"),
                    Some("alice"),
                    Some(descriptor),
                ),
            )
            .await
        }
        "publish_catalog_unavailable" => {
            let app = the_app_without_a_catalog();
            the_answer(
                app,
                request(
                    "PUT",
                    &the_publication_path("acme/weather", "1.0.0"),
                    Some("alice"),
                    Some(the_descriptor("acme/weather", "1.0.0")),
                ),
            )
            .await
        }
        "publish_catalog_missing" => {
            let (app, catalog, _dir) = the_app();
            // The row of the repository of the account disappears between
            // that it is created and that the descriptor is published.
            catalog.the_repository_disappears();
            the_answer(
                app,
                request(
                    "PUT",
                    &the_publication_path("acme/weather", "1.0.0"),
                    Some("alice"),
                    Some(the_descriptor("acme/weather", "1.0.0")),
                ),
            )
            .await
        }
        // -- The resolution ---------------------------------------------------
        "describe_no_credential" => {
            let (app, _catalog, _dir) = the_app();
            the_answer(
                app,
                request(
                    "GET",
                    "/api/v1/mcp/servers/acme%2Fweather/versions/1.0.0",
                    None,
                    None,
                ),
            )
            .await
        }
        "describe_permission_denied" => {
            let (app, _catalog, _dir) = the_app_with(cedar_without_reading());
            publish(app.clone(), "acme/weather", "1.0.0").await;
            the_answer(
                app,
                request(
                    "GET",
                    "/api/v1/mcp/servers/acme%2Fweather/versions/1.0.0",
                    Some("alice"),
                    None,
                ),
            )
            .await
        }
        "describe_bad_name" => {
            let (app, _catalog, _dir) = the_app();
            the_answer(
                app,
                request(
                    "GET",
                    "/api/v1/mcp/servers/not-a-server/versions/1.0.0",
                    Some("alice"),
                    None,
                ),
            )
            .await
        }
        "describe_bad_path" => {
            let (app, _catalog, _dir) = the_app();
            the_answer(
                app,
                request(
                    "GET",
                    "/api/v1/mcp/servers/%FF/versions/1.0.0",
                    Some("alice"),
                    None,
                ),
            )
            .await
        }
        "describe_not_found" => {
            let (app, _catalog, _dir) = the_app();
            publish(app.clone(), "acme/weather", "1.0.0").await;
            the_answer(
                app,
                request(
                    "GET",
                    "/api/v1/mcp/servers/acme%2Fweather/versions/9.9.9",
                    Some("alice"),
                    None,
                ),
            )
            .await
        }
        "describe_package_not_here" => {
            let (app, catalog, dir) = the_app();
            catalog.add_repository(ACCOUNT, "npm-packages", RepositoryFormat::Npm);
            let digest = ContentDigest::sha256(the_tarball_digest());
            let store = FileBlobStore::new(dir.path().join("cas")).expect("the store");
            store
                .put(&the_tarball())
                .await
                .expect("the tarball is stored");
            catalog
                .publish(
                    ACCOUNT,
                    Publication {
                        repository: "npm-packages".to_string(),
                        asset_path: "weather-mcp/-/weather-mcp-1.0.0.tgz".to_string(),
                        coordinates: PackageCoordinates {
                            package_name: "weather-mcp".to_string(),
                            package_version: "1.0.0".to_string(),
                        },
                        digest: digest.clone(),
                        size_bytes: the_tarball().len() as u64,
                        tags: Vec::new(),
                        actor: "alice".to_string(),
                        correlation_id: "test".to_string(),
                        overwrite: false,
                        precondition: None,
                        subject: None,
                    },
                )
                .await
                .expect("the package is published");
            let mut descriptor = the_descriptor("acme/weather", "1.0.0");
            descriptor["packages"] = json!([{
                "registryType": "npm",
                "registryBaseUrl": format!("{PUBLIC_BASE_URL}/npm/npm-packages"),
                "identifier": "weather-mcp",
                "version": "1.0.0",
                "fileSha256": the_tarball_digest(),
                "transport": { "type": "stdio" }
            }]);
            let published = app
                .clone()
                .oneshot(request(
                    "PUT",
                    &the_publication_path("acme/weather", "1.0.0"),
                    Some("alice"),
                    Some(descriptor),
                ))
                .await
                .expect("the response");
            assert_eq!(published.status(), StatusCode::CREATED);
            // The artifact goes away: the resolution is recalculated on
            // every read, and what was true at publication time may stop
            // being true.
            catalog
                .delete_asset(
                    ACCOUNT,
                    "npm-packages",
                    "weather-mcp/-/weather-mcp-1.0.0.tgz",
                    "alice",
                    "test",
                )
                .await
                .expect("the artifact is deleted");
            the_answer(
                app,
                request(
                    "GET",
                    "/api/v1/mcp/servers/acme%2Fweather/versions/1.0.0",
                    Some("alice"),
                    None,
                ),
            )
            .await
        }
        "describe_package_permission_denied" => {
            let (app, catalog, dir) = the_app();
            the_package_is_there(&catalog, &dir).await;
            let published = app
                .clone()
                .oneshot(request(
                    "PUT",
                    &the_publication_path("acme/weather", "1.0.0"),
                    Some("alice"),
                    Some(a_descriptor_with_a_package()),
                ))
                .await
                .expect("the response");
            assert_eq!(published.status(), StatusCode::CREATED);
            // `dave` may read the registry, but the package of the
            // descriptor is not his.
            the_answer(
                app,
                request(
                    "GET",
                    "/api/v1/mcp/servers/acme%2Fweather/versions/1.0.0",
                    Some("dave"),
                    None,
                ),
            )
            .await
        }
        "describe_catalog_unavailable" => {
            let app = the_app_without_a_catalog();
            the_answer(
                app,
                request(
                    "GET",
                    "/api/v1/mcp/servers/acme%2Fweather/versions/1.0.0",
                    Some("alice"),
                    None,
                ),
            )
            .await
        }
        "describe_authenticator_unavailable" => {
            let app = the_app_with_an_unavailable_authenticator();
            the_answer(
                app,
                request(
                    "GET",
                    "/api/v1/mcp/servers/acme%2Fweather/versions/1.0.0",
                    Some("alice"),
                    None,
                ),
            )
            .await
        }
        // -- The listing ------------------------------------------------------
        "list_no_credential" => {
            let (app, _catalog, _dir) = the_app();
            the_answer(app, request("GET", "/v0.1/servers", None, None)).await
        }
        "list_permission_denied" => {
            let (app, _catalog, _dir) = the_app_with(cedar_without_reading());
            publish(app.clone(), "acme/weather", "1.0.0").await;
            the_answer(app, request("GET", "/v0.1/servers", Some("alice"), None)).await
        }
        "list_bad_filter" => {
            let (app, _catalog, _dir) = the_app();
            the_answer(
                app,
                request("GET", "/v0.1/servers?limit=0", Some("alice"), None),
            )
            .await
        }
        "list_bad_query" => {
            let (app, _catalog, _dir) = the_app();
            // The query carries the cursor twice: the extractor refuses
            // it, and the refusal is a `400` of the dialect.
            the_answer(
                app,
                request(
                    "GET",
                    "/v0.1/servers?cursor=a&cursor=b",
                    Some("alice"),
                    None,
                ),
            )
            .await
        }
        "list_short_search" => {
            let (app, _catalog, _dir) = the_app();
            the_answer(
                app,
                request("GET", "/v0.1/servers?search=ab", Some("alice"), None),
            )
            .await
        }
        "list_catalog_unavailable" => {
            let app = the_app_without_a_catalog();
            the_answer(app, request("GET", "/v0.1/servers", Some("alice"), None)).await
        }
        "list_authenticator_unavailable" => {
            let app = the_app_with_an_unavailable_authenticator();
            the_answer(app, request("GET", "/v0.1/servers", Some("alice"), None)).await
        }
        // -- The versions -----------------------------------------------------
        "versions_no_credential" => {
            let (app, _catalog, _dir) = the_app();
            the_answer(
                app,
                request("GET", "/v0.1/servers/acme%2Fweather/versions", None, None),
            )
            .await
        }
        "versions_permission_denied" => {
            let (app, _catalog, _dir) = the_app_with(cedar_without_reading());
            publish(app.clone(), "acme/weather", "1.0.0").await;
            the_answer(
                app,
                request(
                    "GET",
                    "/v0.1/servers/acme%2Fweather/versions",
                    Some("alice"),
                    None,
                ),
            )
            .await
        }
        "versions_bad_name" => {
            let (app, _catalog, _dir) = the_app();
            the_answer(
                app,
                request(
                    "GET",
                    "/v0.1/servers/not-a-server/versions",
                    Some("alice"),
                    None,
                ),
            )
            .await
        }
        "versions_bad_path" => {
            let (app, _catalog, _dir) = the_app();
            the_answer(
                app,
                request("GET", "/v0.1/servers/%FF/versions", Some("alice"), None),
            )
            .await
        }
        "versions_not_found" => {
            let (app, _catalog, _dir) = the_app();
            the_answer(
                app,
                request(
                    "GET",
                    "/v0.1/servers/acme%2Fnothing/versions",
                    Some("alice"),
                    None,
                ),
            )
            .await
        }
        "versions_catalog_unavailable" => {
            let app = the_app_without_a_catalog();
            the_answer(
                app,
                request(
                    "GET",
                    "/v0.1/servers/acme%2Fweather/versions",
                    Some("alice"),
                    None,
                ),
            )
            .await
        }
        "versions_authenticator_unavailable" => {
            let app = the_app_with_an_unavailable_authenticator();
            the_answer(
                app,
                request(
                    "GET",
                    "/v0.1/servers/acme%2Fweather/versions",
                    Some("alice"),
                    None,
                ),
            )
            .await
        }
        // -- One version ------------------------------------------------------
        "version_no_credential" => {
            let (app, _catalog, _dir) = the_app();
            the_answer(
                app,
                request(
                    "GET",
                    "/v0.1/servers/acme%2Fweather/versions/1.0.0",
                    None,
                    None,
                ),
            )
            .await
        }
        "version_permission_denied" => {
            let (app, _catalog, _dir) = the_app_with(cedar_without_reading());
            publish(app.clone(), "acme/weather", "1.0.0").await;
            the_answer(
                app,
                request(
                    "GET",
                    "/v0.1/servers/acme%2Fweather/versions/1.0.0",
                    Some("alice"),
                    None,
                ),
            )
            .await
        }
        "version_bad_name" => {
            let (app, _catalog, _dir) = the_app();
            the_answer(
                app,
                request(
                    "GET",
                    "/v0.1/servers/not-a-server/versions/1.0.0",
                    Some("alice"),
                    None,
                ),
            )
            .await
        }
        "version_bad_path" => {
            let (app, _catalog, _dir) = the_app();
            the_answer(
                app,
                request(
                    "GET",
                    "/v0.1/servers/%FF/versions/1.0.0",
                    Some("alice"),
                    None,
                ),
            )
            .await
        }
        "version_not_found" => {
            let (app, _catalog, _dir) = the_app();
            publish(app.clone(), "acme/weather", "1.0.0").await;
            the_answer(
                app,
                request(
                    "GET",
                    "/v0.1/servers/acme%2Fweather/versions/9.9.9",
                    Some("alice"),
                    None,
                ),
            )
            .await
        }
        "version_catalog_unavailable" => {
            let app = the_app_without_a_catalog();
            the_answer(
                app,
                request(
                    "GET",
                    "/v0.1/servers/acme%2Fweather/versions/1.0.0",
                    Some("alice"),
                    None,
                ),
            )
            .await
        }
        "version_authenticator_unavailable" => {
            let app = the_app_with_an_unavailable_authenticator();
            the_answer(
                app,
                request(
                    "GET",
                    "/v0.1/servers/acme%2Fweather/versions/1.0.0",
                    Some("alice"),
                    None,
                ),
            )
            .await
        }
        // -- The validation ---------------------------------------------------
        "validate_no_credential" => {
            let (app, _catalog, _dir) = the_app();
            the_answer(
                app,
                request(
                    "POST",
                    "/v0.1/validate",
                    None,
                    Some(the_descriptor("acme/weather", "1.0.0")),
                ),
            )
            .await
        }
        "validate_body_is_not_a_document" => {
            let (app, _catalog, _dir) = the_app();
            the_answer(
                app,
                a_request_with_a_body_that_is_not_a_document(
                    "POST",
                    "/v0.1/validate",
                    Some("alice"),
                ),
            )
            .await
        }
        "validate_authenticator_unavailable" => {
            let app = the_app_with_an_unavailable_authenticator();
            the_answer(
                app,
                request(
                    "POST",
                    "/v0.1/validate",
                    Some("alice"),
                    Some(the_descriptor("acme/weather", "1.0.0")),
                ),
            )
            .await
        }
        // The mirror of the upstream MCP registry (HSP-380) has its own
        // laboratory, in the shared support: the upstream in process, the
        // catalog in memory and the applications that wire the mirror with
        // one or the other.
        other if other.starts_with("mirror_") => {
            support::mcp_mirror_lab::the_mirror_answer(other).await
        }
        other => panic!("the failure mode {other} is not provoked by this check"),
    }
}

/// The answers that the catalogue of the failure modes names, by
/// operation.
///
/// The catalogue is the one that lives next to the handler
/// (`THE_FAILURE_MODES`), and it is read here the same way the contract
/// is read: by operation, by status and by type of content.
fn the_catalogue_answers() -> BTreeMap<String, BTreeMap<u16, BTreeSet<String>>> {
    let mut answers: BTreeMap<String, BTreeMap<u16, BTreeSet<String>>> = BTreeMap::new();
    for mode in hodei_artifacts_api::handlers::mcp::THE_FAILURE_MODES {
        answers
            .entry(mode.operation.to_string())
            .or_default()
            .entry(mode.status)
            .or_default()
            .insert(the_media_type(mode.content_type).to_string());
    }
    answers
}

/// Compares what the contract declares with what the catalogue names.
///
/// The comparison is in **both** directions, and that is the point: a
/// state that the contract declares and the catalogue does not name is a
/// contract that promises an answer the code does not serve, and a state
/// that the catalogue names and the contract does not declare is a
/// failure the contract does not cover. The two sets have to be the same
/// set, and with the same forms.
fn the_same_answers(
    operation: &str,
    declared: &BTreeMap<u16, BTreeSet<String>>,
    catalogue: &BTreeMap<u16, BTreeSet<String>>,
) {
    for (status, media) in declared {
        let named = catalogue.get(status).unwrap_or_else(|| {
            panic!(
                "the operation {operation} declares the {status} ({media:?}) and the catalogue of the failure modes does not name it"
            )
        });
        assert_eq!(
            named, media,
            "the operation {operation} declares the {status} with {media:?} and the catalogue of the failure modes names it with {named:?}"
        );
    }
    for (status, media) in catalogue {
        assert!(
            declared.contains_key(status),
            "the operation {operation} names the {status} ({media:?}) in the catalogue of the failure modes and the contract does not declare it"
        );
    }
}

/// The contract declares exactly the failures that the code can serve.
///
/// **The limit of this check**: it is about the **MCP surface**, not
/// about the whole service, and it is about the **fidelity of the
/// declared contract**: which states each operation declares and with
/// what shape. It is not a global gate, and it says nothing of the other
/// surfaces.
///
/// The list of the failure modes is the one that lives next to the
/// handler (`THE_FAILURE_MODES`): it is exhaustive for the failure modes
/// of the operations it names, and a new failure mode has to be added to
/// that list. The check ties the two halves together in **both**
/// directions: what the code serves has to be declared, and what is
/// declared has to be served.
///
/// The transport of the service (the timeout of the request, the CORS
/// preflight) is not a failure mode of these operations, and that is why
/// it is not in the list; the success of an operation is not a failure
/// mode either, and that is why neither of the two is compared here.
#[tokio::test]
async fn the_contract_declares_exactly_the_failures_that_the_code_serves() {
    let declared = the_declared_answers();
    let catalogue = the_catalogue_answers();
    for (operation, answers) in &catalogue {
        let answers_of_the_contract = declared
            .get(operation)
            .unwrap_or_else(|| panic!("the operation {operation} is not declared in the contract"));
        the_same_answers(operation, answers_of_the_contract, answers);
    }
    for (operation, answers) in &declared {
        assert!(
            catalogue.contains_key(operation),
            "the operation {operation} declares {answers:?} and the catalogue of the failure modes does not name it"
        );
    }
}

/// The code serves the failures that the list declares, and the contract
/// declares them with that shape.
///
/// Every case of the list is **provoked for real**: the request that
/// provokes it is sent and the status and the content type of the answer
/// are looked at. What is compared with the contract is the same thing:
/// the status and the content type that the code serves.
///
/// The one case that cannot be provoked is the `500` of the
/// administrative gate: it needs a resource that the legacy HRN refuses,
/// and every account the authenticator admits is one that it accepts.
/// Its answer is **published by the code that serves it** (the constants
/// `ADMIN_GATE_UNAVAILABLE` and `ADMIN_GATE_UNAVAILABLE_FORM`), and the
/// catalogue names those constants instead of a literal: the description
/// of the answer and the answer itself are the same thing, and this
/// check ties them to the contract.
#[tokio::test]
async fn the_code_serves_the_failures_that_the_list_declares() {
    for mode in hodei_artifacts_api::handlers::mcp::THE_FAILURE_MODES {
        if !mode.exercisable {
            assert_eq!(
                mode.status,
                hodei_artifacts_api::handlers::mcp::ADMIN_GATE_UNAVAILABLE,
                "{}: the case that cannot be provoked has to name the answer of the code that serves it",
                mode.case
            );
            assert_eq!(
                the_media_type(mode.content_type),
                the_media_type(hodei_artifacts_api::handlers::mcp::ADMIN_GATE_UNAVAILABLE_FORM),
                "{}: the case that cannot be provoked has to name the form of the answer of the code that serves it",
                mode.case
            );
            continue;
        }
        let (status, content_type) = the_served_answer(mode.key).await;
        assert_eq!(
            status.as_u16(),
            mode.status,
            "{}: the code serves another status",
            mode.case
        );
        assert_eq!(
            the_media_type(&content_type),
            the_media_type(mode.content_type),
            "{}: the code serves another type of content",
            mode.case
        );
    }
}
