//! The registered artifact transfer use, over the real router in
//! memory: the raw route is the only producer, and this surface
//! publishes what it counted for the caller's own triple.
//!
//! A complete download sums bytes and a completion apart from the
//! authorization that preceded it; a drop halfway sums a cancellation
//! with partial bytes and no completion; a `HEAD` sums heads and last
//! access, never a start; a missing or malformed triple is the house
//! 400; and another account reads its own honest empty with the
//! coverage declared, never the owner's numbers. The catalog and the
//! store of content are real (an in-memory catalog double with the
//! production rules and the file CAS), driven through the very router
//! a deployment serves.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use axum::body::Body;
use axum::http::{HeaderMap, Request, StatusCode};
use cedar_policy::Entities;
use chrono::Utc;
use futures_util::StreamExt;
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
use hodei_catalog::{
    AssetDeletion, AssetDisposition, AssetRecord, BlobReference, CatalogError, CatalogReader,
    CatalogWriter, DigestScope, MutableTag, PackageCoordinates, PackageVersion, Precondition,
    Publication, PublishOutcome, ReferrerRecord, RepositoryConfig, RepositoryDescriptor,
    RepositoryFormat, RepositoryMode, TrustState, repository_hrn,
};
use hodei_evidence::ContentDigest;
use hodei_hub::blob::FileBlobStore;
use hodei_policies::build_schema::error::BuildSchemaError;
use hodei_policies::build_schema::ports::SchemaStoragePort;
use serde_json::{Value, json};
use tower::ServiceExt;

const ACME: &str = "acme";
const GLOBEX: &str = "globex";
const REPOSITORY: &str = "releases";
const SMALL: &[u8] = b"the artifact usage sample\n";
/// Over the verified reader's in-memory ceiling (1 MiB), so the
/// download streams from the spool in bounded frames and a drop after
/// the first frame leaves partial bytes behind.
const BIG_LEN: usize = 1024 * 1024 + 128 * 1024;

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
        let account = match token {
            "alice" => ACME,
            "bob" => GLOBEX,
            _ => return Err(AuthenticationError::InvalidCredentials),
        };
        Ok(PrincipalClaims::new(
            PrincipalId::new(format!("hrn:hodei:iam::{account}:User/{token}")).unwrap(),
            AccountId::new(account).unwrap(),
        ))
    }
}

/// The schema storage of the test: this surface does not touch it.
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

/// The policy adapter of the test: this surface does not touch the policies.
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

fn permit_all() -> Arc<dyn AuthorizerPort> {
    Arc::new(hodei_artifacts_api::authorization::SharedAuthorizer::new(
        Arc::new(
            CedarAuthorizer::from_policies_unchecked(
                "permit(principal, action, resource);",
                Entities::empty(),
                Arc::new(HrnCedarMapper),
            )
            .expect("the authorizer of the test"),
        ),
    ))
}

/// The catalog of the test, in memory: the same rules the production
/// wiring exercises elsewhere — a repository of one account does not
/// exist for another, and a publication replaces only when the
/// precondition and the overwrite flag allow it.
#[derive(Default)]
struct CatalogState {
    repos: HashMap<(String, String), RepositoryDescriptor>,
    assets: HashMap<(String, String, String), AssetRecord>,
}

#[derive(Default)]
struct InMemoryCatalog {
    state: Mutex<CatalogState>,
}

impl InMemoryCatalog {
    fn add_repository(&self, account: &str, repo_key: &str, format: RepositoryFormat) {
        let now = Utc::now();
        let descriptor = RepositoryDescriptor {
            repo_key: repo_key.to_string(),
            account: account.to_string(),
            hrn: repository_hrn("hodei", "artifacts", "eu", account, repo_key),
            format,
            mode: RepositoryMode::Hosted,
            config: RepositoryConfig {
                version: 1,
                digest_scope: DigestScope::Global,
                config_settings: json!({}),
            },
            created_at: now,
            updated_at: now,
        };
        self.state
            .lock()
            .unwrap()
            .repos
            .insert((account.to_string(), repo_key.to_string()), descriptor);
    }
}

#[async_trait]
impl CatalogReader for InMemoryCatalog {
    async fn repository(
        &self,
        principal_account: &str,
        repo_key: &str,
    ) -> Result<RepositoryDescriptor, CatalogError> {
        self.state
            .lock()
            .unwrap()
            .repos
            .get(&(principal_account.to_string(), repo_key.to_string()))
            .cloned()
            .ok_or_else(|| CatalogError::Missing {
                kind: "repository",
                key: repo_key.to_string(),
            })
    }

    async fn assets_under(
        &self,
        principal_account: &str,
        repository: &str,
        prefix: &str,
    ) -> Result<Vec<AssetRecord>, CatalogError> {
        let mut found: Vec<AssetRecord> = self
            .state
            .lock()
            .unwrap()
            .assets
            .values()
            .filter(|asset| {
                asset.account == principal_account
                    && asset.repository == repository
                    && asset.asset_path.starts_with(prefix)
            })
            .cloned()
            .collect();
        found.sort_by(|a, b| a.asset_path.cmp(&b.asset_path));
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
            .unwrap()
            .assets
            .get(&(
                principal_account.to_string(),
                repository.to_string(),
                asset_path.to_string(),
            ))
            .cloned()
            .ok_or_else(|| CatalogError::Missing {
                kind: "asset",
                key: asset_path.to_string(),
            })
    }

    async fn version(
        &self,
        _principal_account: &str,
        _repository: &str,
        coordinates: &PackageCoordinates,
    ) -> Result<PackageVersion, CatalogError> {
        Err(CatalogError::Missing {
            kind: "version",
            key: coordinates.package_name.clone(),
        })
    }

    async fn tag(
        &self,
        _principal_account: &str,
        _repository: &str,
        tag_name: &str,
    ) -> Result<MutableTag, CatalogError> {
        Err(CatalogError::Missing {
            kind: "tag",
            key: tag_name.to_string(),
        })
    }

    async fn reference(
        &self,
        _principal_account: &str,
        _repository: &str,
        asset_path: &str,
    ) -> Result<BlobReference, CatalogError> {
        Err(CatalogError::Missing {
            kind: "reference",
            key: asset_path.to_string(),
        })
    }

    async fn tags(
        &self,
        _principal_account: &str,
        _repository: &str,
    ) -> Result<Vec<MutableTag>, CatalogError> {
        Ok(vec![])
    }

    async fn referrers(
        &self,
        _principal_account: &str,
        _repository: &str,
        _subject: &ContentDigest,
    ) -> Result<Vec<ReferrerRecord>, CatalogError> {
        Ok(vec![])
    }
}

#[async_trait]
impl CatalogWriter for InMemoryCatalog {
    async fn create_repository(
        &self,
        principal_account: &str,
        descriptor: RepositoryDescriptor,
    ) -> Result<RepositoryDescriptor, CatalogError> {
        self.state.lock().unwrap().repos.insert(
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
        let mut guard = self.state.lock().unwrap();
        let repo = guard
            .repos
            .get_mut(&(principal_account.to_string(), repo_key.to_string()))
            .ok_or_else(|| CatalogError::Missing {
                kind: "repository",
                key: repo_key.to_string(),
            })?;
        repo.config = config;
        Ok(repo.clone())
    }

    async fn publish(
        &self,
        principal_account: &str,
        publication: Publication,
    ) -> Result<PublishOutcome, CatalogError> {
        let mut guard = self.state.lock().unwrap();
        let key = (
            principal_account.to_string(),
            publication.repository.clone(),
            publication.asset_path.clone(),
        );
        let existing = guard.assets.get(&key);
        if let Some(precondition) = &publication.precondition {
            match precondition {
                Precondition::Absent if existing.is_some() => {
                    return Err(CatalogError::PreconditionFailed {
                        kind: "asset",
                        key: publication.asset_path.clone(),
                        detail: "asset already exists".into(),
                    });
                }
                Precondition::Present(expected) => match existing {
                    Some(current) if expected.contains(&current.digest) => {}
                    _ => {
                        return Err(CatalogError::PreconditionFailed {
                            kind: "asset",
                            key: publication.asset_path.clone(),
                            detail: "digest mismatch".into(),
                        });
                    }
                },
                _ => {}
            }
        }
        if !publication.overwrite && existing.is_some() {
            return Err(CatalogError::Conflict {
                kind: "asset",
                key: publication.asset_path.clone(),
                detail: "asset already exists".into(),
            });
        }
        let now = Utc::now();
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
        guard.assets.insert(key, asset.clone());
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
        _principal_account: &str,
        _repository: &str,
        tag_name: &str,
        _coordinates: PackageCoordinates,
    ) -> Result<MutableTag, CatalogError> {
        Err(CatalogError::Missing {
            kind: "tag",
            key: tag_name.to_string(),
        })
    }

    async fn move_asset(
        &self,
        _principal_account: &str,
        _repository: &str,
        asset_path: &str,
        _coordinates: PackageCoordinates,
    ) -> Result<AssetRecord, CatalogError> {
        Err(CatalogError::Missing {
            kind: "asset",
            key: asset_path.to_string(),
        })
    }

    async fn delete_asset(
        &self,
        _principal_account: &str,
        _repository: &str,
        _asset_path: &str,
        _actor: &str,
        _correlation_id: &str,
    ) -> Result<AssetDeletion, CatalogError> {
        Ok(AssetDeletion {
            removed: false,
            released: vec![],
            versions_removed: 0,
            settled: true,
            partial: false,
        })
    }
}

/// The router of the test plus the directories that keep its store
/// and its verified spool alive.
struct TheRouter {
    app: axum::Router,
    #[allow(dead_code)]
    cas: tempfile::TempDir,
    #[allow(dead_code)]
    spool: tempfile::TempDir,
}

fn the_router() -> TheRouter {
    let cas = tempfile::tempdir().expect("the cas dir");
    let spool = tempfile::tempdir().expect("the spool dir");
    let store = Arc::new(FileBlobStore::new(cas.path().join("cas")).expect("the store of content"));
    let catalog = Arc::new(InMemoryCatalog::default());
    catalog.add_repository(ACME, REPOSITORY, RepositoryFormat::Raw);
    catalog.add_repository(GLOBEX, REPOSITORY, RepositoryFormat::Raw);
    let root =
        CompositionRoot::production(Arc::new(StubSchemaStorage), Arc::new(StubPolicyAdapter));
    let state = AppState::from_composition_root("test".to_string(), root)
        .with_authorization(permit_all())
        .with_authenticator(Arc::new(TestAuthenticator))
        .with_catalog(catalog.clone(), catalog.clone())
        .with_content_store(store)
        .with_body_limit(10 * 1024 * 1024)
        .with_verified_spool_dir(spool.path().to_path_buf());
    let mut config = AppConfig::default();
    config.security.admin_api_enabled = true;
    config.security.raw_api_enabled = true;
    TheRouter {
        app: build_router(state, &config),
        cas,
        spool,
    }
}

async fn send(
    router: &TheRouter,
    method: &str,
    uri: &str,
    token: Option<&str>,
    body: Vec<u8>,
) -> (StatusCode, HeaderMap, Vec<u8>) {
    let mut builder = Request::builder().method(method).uri(uri);
    if let Some(token) = token {
        builder = builder.header("authorization", format!("Bearer {token}"));
    }
    let response = router
        .app
        .clone()
        .oneshot(builder.body(Body::from(body)).expect("the request"))
        .await
        .expect("the router answers");
    let status = response.status();
    let headers = response.headers().clone();
    let bytes = axum::body::to_bytes(response.into_body(), 16 * 1024 * 1024)
        .await
        .expect("the body");
    (status, headers, bytes.to_vec())
}

async fn publish(router: &TheRouter, path: &str, content: &[u8]) {
    let (status, _, bytes) = send(
        router,
        "PUT",
        &format!("/repository/{REPOSITORY}/{path}"),
        Some("alice"),
        content.to_vec(),
    )
    .await;
    assert!(
        status.is_success(),
        "publishing {path} failed: {status} {}",
        String::from_utf8_lossy(&bytes)
    );
}

fn digest_of(content: &[u8]) -> String {
    ContentDigest::of_bytes(content).to_string()
}

fn usage_uri(repository: Option<&str>, digest: Option<&str>, extra: &str) -> String {
    let mut query = String::new();
    if let Some(repository) = repository {
        query.push_str(&format!("repository={repository}"));
    }
    if let Some(digest) = digest {
        if !query.is_empty() {
            query.push('&');
        }
        query.push_str(&format!("digest={digest}"));
    }
    if !extra.is_empty() {
        if !query.is_empty() {
            query.push('&');
        }
        query.push_str(extra);
    }
    if query.is_empty() {
        "/api/v1/observability/artifact-usage".to_string()
    } else {
        format!("/api/v1/observability/artifact-usage?{query}")
    }
}

async fn ask_usage(
    router: &TheRouter,
    token: Option<&str>,
    uri: &str,
) -> (StatusCode, Value, String) {
    let (status, headers, bytes) = send(router, "GET", uri, token, vec![]).await;
    let challenge = headers
        .get(axum::http::header::WWW_AUTHENTICATE)
        .and_then(|value| value.to_str().ok())
        .unwrap_or_default()
        .to_string();
    let text = String::from_utf8(bytes).expect("utf8");
    let value = serde_json::from_str(&text).unwrap_or(Value::Null);
    (status, value, challenge)
}

async fn usage_of(router: &TheRouter, token: &str, repository: &str, digest: &str) -> Value {
    let (status, body, _) = ask_usage(
        router,
        Some(token),
        &usage_uri(Some(repository), Some(digest), ""),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "asking the registered use: {body}");
    body
}

fn num(value: &Value) -> u64 {
    value.as_u64().expect("a counter")
}

/// The coverage declaration every answer carries, empty or not: the
/// producer's literals verbatim and each inherited limit named. An
/// answer that omitted the declaration, or presented the numbers as
/// exact, fails here.
fn assert_coverage_declared(body: &Value) {
    assert_eq!(
        body["coverage"],
        json!("partial; one process/repository asset route; loss or restart possible")
    );
    assert_eq!(body["completion"], json!("server body only"));
    assert_eq!(body["window_seconds"], json!(3600));
    assert_eq!(body["retention_seconds"], json!(86400));
    let windows = body["windows"].as_array().expect("the windows");
    assert_eq!(body["window_count"], json!(windows.len()));
    let limitations = body["limitations"]
        .as_array()
        .expect("the limitations")
        .iter()
        .map(|limitation| limitation.as_str().expect("a limitation"))
        .collect::<Vec<_>>();
    assert!(
        !limitations.is_empty(),
        "the limitations are declared: {body}"
    );
    let joined = limitations.join("\n");
    for needle in [
        "one process",
        "raw route only",
        "volatile",
        "24h",
        "10000",
        "silent discard",
        "crossing the hour",
        "never client receipt",
        "installation",
        "authorized",
    ] {
        assert!(
            joined.contains(needle),
            "the declaration names {needle:?}: {joined}"
        );
    }
    assert!(
        !joined.contains("exact"),
        "the numbers are never presented as exact: {joined}"
    );
}

/// The totals are the windows summed, counter by counter, and every
/// window start is hour-aligned.
fn assert_totals_are_the_windows_summed(body: &Value) {
    let windows = body["windows"].as_array().expect("the windows");
    for window in windows {
        assert_eq!(
            num(&window["window_start"]) % 3600,
            0,
            "hour-aligned window: {window}"
        );
    }
    for field in [
        "authorized",
        "heads",
        "started",
        "ranges",
        "cache_hits",
        "cache_misses",
        "cache_mixed",
        "cache_unknown",
        "completed",
        "failed",
        "cancelled",
        "bytes_emitted",
    ] {
        let summed: u64 = windows.iter().map(|window| num(&window[field])).sum();
        assert_eq!(
            num(&body["totals"][field]),
            summed,
            "the totals sum the windows for {field}: {body}"
        );
    }
    let latest = windows
        .iter()
        .filter_map(|window| window["last_access"].as_u64())
        .max();
    assert_eq!(
        body["totals"]["last_access"].as_u64(),
        latest,
        "the totals keep the latest access: {body}"
    );
}

/// An honest empty: no windows, zero totals, no access instant.
fn assert_honest_empty(body: &Value) {
    assert_eq!(
        body["windows"],
        json!([]),
        "no windows for this triple: {body}"
    );
    for field in [
        "authorized",
        "heads",
        "started",
        "ranges",
        "cache_hits",
        "cache_misses",
        "cache_mixed",
        "cache_unknown",
        "completed",
        "failed",
        "cancelled",
        "bytes_emitted",
    ] {
        assert_eq!(body["totals"][field], json!(0), "{field} is zero: {body}");
    }
    assert!(body["totals"]["last_access"].is_null(), "no access: {body}");
    assert_coverage_declared(body);
    assert_totals_are_the_windows_summed(body);
}

#[tokio::test]
async fn a_missing_or_malformed_triple_is_the_house_400_and_anonymous_is_401() {
    let router = the_router();
    let digest = digest_of(SMALL);

    for (uri, message) in [
        (usage_uri(None, None, ""), "the repository is required"),
        (
            usage_uri(Some(REPOSITORY), None, ""),
            "the digest is required",
        ),
        (
            usage_uri(None, Some(&digest), ""),
            "the repository is required",
        ),
        (
            usage_uri(Some(""), Some(&digest), ""),
            "the repository is required",
        ),
        (
            usage_uri(Some(REPOSITORY), Some(""), ""),
            "the digest is required",
        ),
        (
            usage_uri(Some(REPOSITORY), Some("not-a-digest"), ""),
            "the digest is not sha256:<64 hex>",
        ),
        (
            usage_uri(Some(REPOSITORY), Some("sha256:xyz"), ""),
            "the digest is not sha256:<64 hex>",
        ),
        (
            usage_uri(
                Some(REPOSITORY),
                Some(&format!("sha256:{}", "A".repeat(64))),
                "",
            ),
            "the digest is not sha256:<64 hex>",
        ),
        (
            usage_uri(Some(REPOSITORY), Some(&digest["sha256:".len()..]), ""),
            "the digest is not sha256:<64 hex>",
        ),
    ] {
        let (status, body, _) = ask_usage(&router, Some("alice"), &uri).await;
        assert_eq!(
            status,
            StatusCode::BAD_REQUEST,
            "{uri} is refused as incoherent: {body}"
        );
        assert_eq!(body["error"], json!("invalid"), "{uri}: {body}");
        assert_eq!(body["message"], json!(message), "{uri}: {body}");
    }

    // Authentication comes first: an anonymous caller is refused with
    // the challenge even when the triple is also missing.
    for uri in [
        usage_uri(Some(REPOSITORY), Some(&digest), ""),
        usage_uri(None, None, ""),
    ] {
        let (status, _, challenge) = ask_usage(&router, None, &uri).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED, "{uri}");
        assert_eq!(challenge, "Bearer", "{uri}");
    }

    // A well-formed triple with no observations is an honest empty,
    // not an error: the registry answers for the exact triple only.
    let unknown = format!("sha256:{}", "0".repeat(64));
    let body = usage_of(&router, "alice", REPOSITORY, &unknown).await;
    assert_eq!(body["account"], json!(ACME));
    assert_eq!(body["repository"], json!(REPOSITORY));
    assert_eq!(body["digest"], json!(unknown));
    assert_honest_empty(&body);
}

#[tokio::test]
async fn a_complete_download_and_a_head_are_counted_apart_from_authorized() {
    let router = the_router();
    publish(&router, "sample.bin", SMALL).await;
    let digest = digest_of(SMALL);

    // Publishing feeds no download counter: before any download the
    // triple reads empty, coverage declared.
    let before = usage_of(&router, "alice", REPOSITORY, &digest).await;
    assert_honest_empty(&before);

    // A complete download: one authorization, one start, one
    // completion and the whole body emitted by the server.
    let (status, _, bytes) = send(
        &router,
        "GET",
        &format!("/repository/{REPOSITORY}/sample.bin"),
        Some("alice"),
        vec![],
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(bytes, SMALL);

    let after_get = usage_of(&router, "alice", REPOSITORY, &digest).await;
    assert_coverage_declared(&after_get);
    assert_totals_are_the_windows_summed(&after_get);
    assert_eq!(after_get["totals"]["authorized"], json!(1));
    assert_eq!(after_get["totals"]["started"], json!(1));
    assert_eq!(after_get["totals"]["completed"], json!(1));
    assert_eq!(after_get["totals"]["failed"], json!(0));
    assert_eq!(after_get["totals"]["cancelled"], json!(0));
    assert_eq!(after_get["totals"]["heads"], json!(0));
    assert_eq!(
        after_get["totals"]["bytes_emitted"],
        json!(SMALL.len() as u64),
        "the server emitted the sample whole: {after_get}"
    );
    assert!(
        !after_get["totals"]["last_access"].is_null(),
        "the stream start stamped an access: {after_get}"
    );

    // A HEAD authorizes again and stamps heads and last access, but
    // never starts a transfer and emits no bytes.
    let (status, _, bytes) = send(
        &router,
        "HEAD",
        &format!("/repository/{REPOSITORY}/sample.bin"),
        Some("alice"),
        vec![],
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert!(bytes.is_empty(), "a HEAD carries no body");

    let after_head = usage_of(&router, "alice", REPOSITORY, &digest).await;
    assert_coverage_declared(&after_head);
    assert_totals_are_the_windows_summed(&after_head);
    assert_eq!(after_head["totals"]["authorized"], json!(2));
    assert_eq!(after_head["totals"]["heads"], json!(1));
    assert_eq!(
        after_head["totals"]["started"],
        json!(1),
        "a HEAD never starts: {after_head}"
    );
    assert_eq!(
        after_head["totals"]["completed"],
        json!(1),
        "authorization is not delivery: {after_head}"
    );
    assert_eq!(
        after_head["totals"]["bytes_emitted"],
        json!(SMALL.len() as u64),
        "a HEAD emits nothing: {after_head}"
    );
}

#[tokio::test]
async fn a_mid_stream_drop_is_cancelled_with_partial_bytes_and_no_completion() {
    let router = the_router();
    let big: Vec<u8> = (0..BIG_LEN).map(|value| (value % 251) as u8).collect();
    publish(&router, "big.bin", &big).await;
    let digest = digest_of(&big);

    let request = Request::builder()
        .method("GET")
        .uri(format!("/repository/{REPOSITORY}/big.bin"))
        .header("authorization", "Bearer alice")
        .body(Body::empty())
        .expect("the request");
    let response = router
        .app
        .clone()
        .oneshot(request)
        .await
        .expect("the router answers");
    assert_eq!(response.status(), StatusCode::OK);
    let mut stream = response.into_body().into_data_stream();
    let first = stream
        .next()
        .await
        .expect("the first frame")
        .expect("the first frame reads");
    assert!(!first.is_empty(), "the server emitted a first frame");
    // Dropping halfway: the transfer dies unfinished.
    drop(stream);

    let body = usage_of(&router, "alice", REPOSITORY, &digest).await;
    assert_coverage_declared(&body);
    assert_totals_are_the_windows_summed(&body);
    assert_eq!(body["totals"]["authorized"], json!(1));
    assert_eq!(body["totals"]["started"], json!(1));
    assert_eq!(
        body["totals"]["completed"],
        json!(0),
        "a dropped transfer never completes: {body}"
    );
    assert_eq!(body["totals"]["cancelled"], json!(1));
    assert_eq!(body["totals"]["failed"], json!(0));
    let emitted = num(&body["totals"]["bytes_emitted"]);
    assert!(
        emitted > 0 && emitted < BIG_LEN as u64,
        "partial bytes were emitted before the drop: {emitted} of {BIG_LEN}"
    );
}

#[tokio::test]
async fn another_account_reads_its_own_empty_and_a_named_account_does_not_redirect() {
    let router = the_router();
    publish(&router, "sample.bin", SMALL).await;
    let digest = digest_of(SMALL);
    let (status, _, _) = send(
        &router,
        "GET",
        &format!("/repository/{REPOSITORY}/sample.bin"),
        Some("alice"),
        vec![],
    )
    .await;
    assert_eq!(status, StatusCode::OK);

    // Bob asks for the same triple: his own snapshot is empty, with
    // the coverage declared — not an error, and never Alice's numbers.
    let bobs = usage_of(&router, "bob", REPOSITORY, &digest).await;
    assert_eq!(bobs["account"], json!(GLOBEX));
    assert_honest_empty(&bobs);

    // An account named in the query redirects nothing: Alice still
    // reads her own counters, Bob still reads his own empty.
    let (status, named_by_alice, _) = ask_usage(
        &router,
        Some("alice"),
        &usage_uri(Some(REPOSITORY), Some(&digest), "account=globex"),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{named_by_alice}");
    assert_eq!(named_by_alice["account"], json!(ACME));
    assert_eq!(named_by_alice["totals"]["authorized"], json!(1));
    assert_eq!(named_by_alice["totals"]["completed"], json!(1));

    let (status, named_by_bob, _) = ask_usage(
        &router,
        Some("bob"),
        &usage_uri(Some(REPOSITORY), Some(&digest), "account=acme"),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{named_by_bob}");
    assert_eq!(named_by_bob["account"], json!(GLOBEX));
    assert_honest_empty(&named_by_bob);
}
