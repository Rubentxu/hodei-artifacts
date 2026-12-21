//! HSP-410 — [LST-04B] Raw: GET and Range through the common verified reader.
//!
//! The falsable question of the task, made a number: can a large Range
//! consume memory proportional to the size it asks for, or lose an HTTP
//! condition, on the raw surface?
//!
//! The instrument is a counting double of the content store: it records
//! every ask the serving path makes to the source, and the size of the
//! largest one. The verified reader of the transfer seam (HSP-405)
//! verifies once and serves from what was verified, so no ask to the
//! source may carry the requested interval in one piece.
//!
//! - `a_whole_get_and_a_large_range_do_not_ask_the_source_for_one_big_piece`
//!   is the red of the task: before the adoption the raw handler reads
//!   the whole content with one `get` (a `Vec` of the whole content) and
//!   the interval with one `read_range` of the whole range (a `Vec` of
//!   the range), so the largest single ask of the source is the size the
//!   client asked for.
//! - The rest pin the contract that must survive the adoption: ETag,
//!   If-Match, If-None-Match, 206 with its Content-Range and exact
//!   bytes, 416, the lengths of HEAD, the group member that wins and
//!   the lifetime of the budget lease after a body is cancelled.
//!
//! The router is driven in process, through `tower::ServiceExt::oneshot`:
//! no port is bound, no graph is needed, and the catalog is the memory
//! laboratory. The content store is the real file CAS behind the counting
//! double.

mod support;

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use async_trait::async_trait;
use axum::Router;
use axum::body::{Body, to_bytes};
use axum::http::{Method, Request, StatusCode, header};
use cedar_policy::Entities;
use hodei_artifacts_api::app_state::AppState;
use hodei_artifacts_api::authorization::AuthorizerPort;
use hodei_artifacts_api::composition_root::CompositionRoot;
use hodei_artifacts_api::upload_budget::{
    BudgetProfile, DataPlaneLimits, UploadBudget, UploadBudgetLimits,
};
use hodei_artifacts_api::{AppConfig, build_router};
use hodei_authz::cedar::CedarAuthorizer;
use hodei_authz::hrn_mapper::HrnCedarMapper;
use hodei_authz::{
    AccountId, AuthenticationError, Credentials, PrincipalAuthenticator, PrincipalClaims,
    PrincipalId,
};
use hodei_catalog::{
    CatalogWriter, DigestScope, RepositoryConfig, RepositoryDescriptor, RepositoryFormat,
    RepositoryMode, repository_hrn,
};
use hodei_evidence::ContentDigest;
use hodei_hub::blob::{
    BlobError, BlobReadSession, BlobStore, FileBlobStore, ReadPolicy, ReadRequest,
};
use serde_json::json;
use support::mcp_mirror_lab::MemoryCatalog;
use tower::ServiceExt;

/// The account of the principal of the laboratory.
const ACCOUNT: &str = "acme";

/// The principal that may publish and download.
const ALLOWED: &str = "alice";

/// The hosted raw repository that publishes.
const MEMBER: &str = "member";

/// The group that composes the member.
const GROUP: &str = "bundle";

/// The path the laboratory publishes and reads.
const PATH: &str = "app.bin";

/// The small content of the laboratory: a deterministic pattern.
const SMALL_CONTENT: &[u8] = &[
    0u8, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16, 17, 18, 19, 20, 21, 22, 23, 24, 25,
    26, 27, 28, 29, 30, 31,
];

/// The large content of the laboratory: 2 MiB, above the verified small
/// route (`THE_VERIFIED_SMALL_BYTES`, 1 MiB), so the strict read takes
/// the spool route and the serving is bounded chunks.
fn the_large_content() -> Vec<u8> {
    (0u32..2 * 1024 * 1024)
        .map(|value| (value % 251) as u8)
        .collect()
}

/// The ceiling of the verified small route (`THE_VERIFIED_SMALL_BYTES`
/// of `src/resolution.rs`): no single ask to the source may pass it,
/// whatever the client asked for.
const THE_VERIFIED_SMALL_CEILING: u64 = 1024 * 1024;

// ---------------------------------------------------------------------------
// The counting double: the largest ask to the source is a number
// ---------------------------------------------------------------------------

/// A native file store that counts every ask the serving path makes to
/// the source, and the size of the largest one: whole reads, verifying
/// reads, range reads and session chunks. The shared counters travel in
/// `Arc` because the sessions the serving hands out outlive the call
/// that opened them.
struct CountingStore {
    inner: FileBlobStore,
    whole_reads: AtomicU64,
    verifying_reads: AtomicU64,
    range_reads: AtomicU64,
    session_opens: AtomicU64,
    session_chunks: Arc<AtomicU64>,
    largest_ask: Arc<AtomicU64>,
}

impl CountingStore {
    fn over(inner: FileBlobStore) -> Arc<Self> {
        Arc::new(Self {
            inner,
            whole_reads: AtomicU64::new(0),
            verifying_reads: AtomicU64::new(0),
            range_reads: AtomicU64::new(0),
            session_opens: AtomicU64::new(0),
            session_chunks: Arc::new(AtomicU64::new(0)),
            largest_ask: Arc::new(AtomicU64::new(0)),
        })
    }

    fn record_ask(&self, bytes: u64) {
        self.largest_ask.fetch_max(bytes, Ordering::SeqCst);
    }

    /// The size of the largest single ask the source received.
    fn the_largest_ask(&self) -> u64 {
        self.largest_ask.load(Ordering::SeqCst)
    }

    /// How many range reads the source received: the serving of an
    /// interval never carves it from the source in one ask.
    fn the_range_reads(&self) -> u64 {
        self.range_reads.load(Ordering::SeqCst)
    }
}

#[async_trait]
impl BlobStore for CountingStore {
    async fn put(&self, bytes: &[u8]) -> Result<ContentDigest, BlobError> {
        self.inner.put(bytes).await
    }

    async fn get(&self, digest: &ContentDigest) -> Result<Vec<u8>, BlobError> {
        let bytes = self.inner.get(digest).await?;
        self.whole_reads.fetch_add(1, Ordering::SeqCst);
        self.record_ask(bytes.len() as u64);
        Ok(bytes)
    }

    async fn exists(&self, digest: &ContentDigest) -> Result<bool, BlobError> {
        self.inner.exists(digest).await
    }

    async fn begin(&self) -> Result<Box<dyn hodei_hub::blob::BlobWriteSession>, BlobError> {
        self.inner.begin().await
    }

    async fn get_with(
        &self,
        digest: &ContentDigest,
        policy: ReadPolicy,
    ) -> Result<Vec<u8>, BlobError> {
        let bytes = self.inner.get_with(digest, policy).await?;
        self.verifying_reads.fetch_add(1, Ordering::SeqCst);
        self.record_ask(bytes.len() as u64);
        Ok(bytes)
    }

    async fn length(&self, digest: &ContentDigest) -> Result<u64, BlobError> {
        self.inner.length(digest).await
    }

    async fn read_range(
        &self,
        digest: &ContentDigest,
        offset: u64,
        length: u64,
    ) -> Result<Vec<u8>, BlobError> {
        self.range_reads.fetch_add(1, Ordering::SeqCst);
        self.record_ask(length);
        self.inner.read_range(digest, offset, length).await
    }

    async fn open_read(
        &self,
        digest: &ContentDigest,
        request: ReadRequest,
    ) -> Result<Box<dyn BlobReadSession>, BlobError> {
        self.session_opens.fetch_add(1, Ordering::SeqCst);
        let inner = self.inner.open_read(digest, request).await?;
        Ok(Box::new(CountingSession {
            inner,
            chunks: Arc::clone(&self.session_chunks),
            largest_ask: Arc::clone(&self.largest_ask),
        }))
    }

    async fn verify(&self, digest: &ContentDigest) -> Result<(), BlobError> {
        self.inner.verify(digest).await
    }
}

/// The counting session: every served chunk is one ask more, and its
/// size is one bounded ask.
struct CountingSession {
    inner: Box<dyn BlobReadSession>,
    chunks: Arc<AtomicU64>,
    largest_ask: Arc<AtomicU64>,
}

#[async_trait]
impl BlobReadSession for CountingSession {
    fn the_info(&self) -> &hodei_hub::blob::ReadSessionInfo {
        self.inner.the_info()
    }

    async fn next_chunk(&mut self) -> Result<Option<bytes::Bytes>, BlobError> {
        let chunk = self.inner.next_chunk().await?;
        if let Some(chunk) = &chunk {
            self.chunks.fetch_add(1, Ordering::SeqCst);
            self.largest_ask
                .fetch_max(chunk.len() as u64, Ordering::SeqCst);
        }
        Ok(chunk)
    }

    fn bytes_read(&self) -> u64 {
        self.inner.bytes_read()
    }

    async fn close(&mut self) -> Result<(), BlobError> {
        self.inner.close().await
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
        if token.as_str() != ALLOWED {
            return Err(AuthenticationError::InvalidCredentials);
        }
        Ok(PrincipalClaims::new(
            PrincipalId::new(format!("hrn:hodei:iam::{ACCOUNT}:User/{ALLOWED}")).unwrap(),
            AccountId::new(ACCOUNT).unwrap(),
        ))
    }
}

/// The Cedar bundle: alice publishes and downloads on the member and on
/// the group.
fn cedar() -> Arc<dyn AuthorizerPort> {
    let member = repository_hrn("hodei", "artifacts", "eu", ACCOUNT, MEMBER);
    let group = repository_hrn("hodei", "artifacts", "eu", ACCOUNT, GROUP);
    let policy = format!(
        r#"permit(
        principal == Iam::User::"hrn:hodei:iam::{ACCOUNT}:User/{ALLOWED}",
        action in [Artifacts::Action::"UploadAsset", Artifacts::Action::"DownloadAsset"],
        resource == Artifacts::Repository::"{member}"
    );
    permit(
        principal == Iam::User::"hrn:hodei:iam::{ACCOUNT}:User/{ALLOWED}",
        action == Artifacts::Action::"DownloadAsset",
        resource == Artifacts::Repository::"{group}"
    );"#
    );
    Arc::new(hodei_artifacts_api::authorization::SharedAuthorizer::new(
        Arc::new(
            CedarAuthorizer::from_policies_unchecked(
                policy.as_str(),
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
impl hodei_policies::build_schema::ports::SchemaStoragePort for StubSchemaStorage {
    async fn save_schema(
        &self,
        _schema_json: String,
        _version: Option<String>,
    ) -> Result<String, hodei_policies::build_schema::error::BuildSchemaError> {
        Ok("stub".to_string())
    }

    async fn get_latest_schema(
        &self,
    ) -> Result<Option<String>, hodei_policies::build_schema::error::BuildSchemaError> {
        Ok(None)
    }

    async fn get_schema_by_version(
        &self,
        _schema_id: &str,
    ) -> Result<Option<String>, hodei_policies::build_schema::error::BuildSchemaError> {
        Ok(None)
    }

    async fn delete_schema(
        &self,
        _schema_id: &str,
    ) -> Result<bool, hodei_policies::build_schema::error::BuildSchemaError> {
        Ok(false)
    }

    async fn list_schema_versions(
        &self,
    ) -> Result<Vec<String>, hodei_policies::build_schema::error::BuildSchemaError> {
        Ok(vec![])
    }
}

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

/// The joint budget of the laboratory: a pool that fits the traffic, a
/// spool ceiling the tests pick, zero wait (fail closed at once). The
/// pool must admit the spool route's transport lease
/// (`READ_CHUNK_CEILING_BYTES`, 8 MiB): a smaller pool refuses every
/// large verified read with `BufferExceeds` before a byte is asked
/// for, which is why the large cases pass 16 MiB here (HSP-595).
fn the_budget(max_spool_bytes: usize, pool: usize) -> UploadBudget {
    UploadBudget::the_joint_budget(
        UploadBudgetLimits {
            max_metadata_bytes: 1024 * 1024,
            max_payload_bytes: 64 * 1024 * 1024,
            max_in_flight_bytes: pool,
            max_concurrent_uploads: 4,
            acquire_timeout: Duration::ZERO,
            retry_after_secs: 2,
        },
        DataPlaneLimits {
            profile: BudgetProfile::Balanced,
            max_concurrent_validations: 1,
            max_multipart_sessions: 1,
            max_multipart_bytes: 1024,
            max_maintenance_transfers: 1,
            max_maintenance_bytes: 512,
            max_concurrent_per_account: 2,
            max_spool_bytes,
            replicas: 1,
            per_replica_bytes: pool,
        },
    )
}

/// The laboratory: the counting store, the memory catalog, the group
/// over the member, and the spool and budget the verified reader draws.
struct Laboratory {
    app: Router,
    store: Arc<CountingStore>,
    /// Keeps the spool directory alive for the whole case.
    _spool: tempfile::TempDir,
}

impl Laboratory {
    /// A laboratory with the group and its member declared, and nothing
    /// published yet.
    async fn new(max_spool_bytes: usize, pool: usize) -> Self {
        let cas = tempfile::tempdir().expect("the temporal directory of the CAS");
        let store = CountingStore::over(
            FileBlobStore::new(cas.path()).expect("the file store of the laboratory"),
        );
        let catalog = Arc::new(MemoryCatalog::default());
        catalog.add_repository(ACCOUNT, MEMBER, RepositoryFormat::Raw);

        let mut config = RepositoryConfig::new(DigestScope::Global);
        config.config_settings = json!({ "group": { "members": [MEMBER] } });
        let now = chrono::Utc::now();
        catalog
            .create_repository(
                ACCOUNT,
                RepositoryDescriptor {
                    hrn: repository_hrn("hodei", "artifacts", "eu", ACCOUNT, GROUP),
                    account: ACCOUNT.to_string(),
                    repo_key: GROUP.to_string(),
                    format: RepositoryFormat::Raw,
                    mode: RepositoryMode::Group,
                    config,
                    created_at: now,
                    updated_at: now,
                },
            )
            .await
            .expect("the group of the laboratory");

        let spool = tempfile::tempdir().expect("the temporal spool of the laboratory");
        let root =
            CompositionRoot::production(Arc::new(StubSchemaStorage), Arc::new(StubPolicyAdapter));
        let state = AppState::from_composition_root("test".to_string(), root)
            .with_authorization(cedar())
            .with_authenticator(Arc::new(TestAuthenticator))
            .with_catalog(
                catalog.clone() as Arc<dyn hodei_catalog::CatalogReader>,
                catalog.clone() as Arc<dyn CatalogWriter>,
            )
            .with_content_store(store.clone() as Arc<dyn BlobStore>)
            .with_verified_spool_dir(spool.path().to_path_buf())
            .with_upload_budget(the_budget(max_spool_bytes, pool));
        let mut config = AppConfig::default();
        config.security.raw_api_enabled = true;
        let app = build_router(state, &config);
        Self {
            app,
            store,
            _spool: spool,
        }
    }

    /// Publishes the content at `path` of the member, through the raw
    /// surface itself.
    async fn publish(&self, path: &str, content: &[u8]) {
        let uri = format!("/repository/{MEMBER}/{path}");
        let request = Request::builder()
            .method(Method::PUT)
            .uri(uri)
            .header(header::AUTHORIZATION, format!("Bearer {ALLOWED}"))
            .body(Body::from(content.to_vec()))
            .expect("the publish request");
        let response = self
            .app
            .clone()
            .oneshot(request)
            .await
            .expect("the publish answer");
        let status = response.status();
        assert_eq!(
            status,
            StatusCode::CREATED,
            "the content is published: {}",
            String::from_utf8_lossy(
                &to_bytes(response.into_body(), 4096)
                    .await
                    .unwrap_or_default()
            )
        );
    }

    /// A GET of the member with the given headers.
    fn a_member_get(&self, path: &str, range: Option<&str>) -> Request<Body> {
        self.a_get(MEMBER, path, range)
    }

    /// A GET of any repository with the given headers.
    fn a_get(&self, repository: &str, path: &str, range: Option<&str>) -> Request<Body> {
        let mut builder = Request::builder()
            .method(Method::GET)
            .uri(format!("/repository/{repository}/{path}"))
            .header(header::AUTHORIZATION, format!("Bearer {ALLOWED}"));
        if let Some(range) = range {
            builder = builder.header(header::RANGE, range);
        }
        builder.body(Body::empty()).expect("the GET request")
    }

    /// A HEAD of any repository with the given headers.
    fn a_head(&self, repository: &str, path: &str, range: Option<&str>) -> Request<Body> {
        let mut builder = Request::builder()
            .method(Method::HEAD)
            .uri(format!("/repository/{repository}/{path}"))
            .header(header::AUTHORIZATION, format!("Bearer {ALLOWED}"));
        if let Some(range) = range {
            builder = builder.header(header::RANGE, range);
        }
        builder.body(Body::empty()).expect("the HEAD request")
    }

    async fn send(&self, request: Request<Body>) -> axum::http::Response<Body> {
        self.app
            .clone()
            .oneshot(request)
            .await
            .expect("the answer of the service")
    }
}

/// The body of an answer, whole.
async fn the_body(response: axum::http::Response<Body>) -> Vec<u8> {
    to_bytes(response.into_body(), usize::MAX)
        .await
        .expect("the body of the answer")
        .to_vec()
}

// ---------------------------------------------------------------------------
// The red of the task: the largest ask to the source is a number
// ---------------------------------------------------------------------------

/// THE RED of HSP-410 (GET). A whole GET over a 2 MiB content must not
/// ask the source for the whole content in one piece: the verified
/// reader verifies once (bounded chunks) and serves from what was
/// verified, so the largest single ask of the source stays under the
/// verified small ceiling. Before the adoption the handler reads the
/// whole content with one `get`: the largest ask IS the size of the
/// content, which is memory proportional to it.
#[tokio::test]
async fn a_whole_get_does_not_ask_the_source_for_the_whole_content_in_one_piece() {
    let content = the_large_content();
    let lab = Laboratory::new(8 * 1024 * 1024, 16 * 1024 * 1024).await;
    lab.publish(PATH, &content).await;

    let response = lab.send(lab.a_member_get(PATH, None)).await;
    assert_eq!(response.status(), StatusCode::OK);
    let served = the_body(response).await;
    assert_eq!(served, content, "the whole content is served intact");
    assert!(
        lab.store.the_largest_ask() <= THE_VERIFIED_SMALL_CEILING,
        "the largest single ask of the source for a whole GET was {} bytes: \
         the serving path asked for one piece of the whole content, which \
         is memory proportional to the content",
        lab.store.the_largest_ask()
    );
}

/// THE RED of HSP-410 (Range). A large Range (`bytes=0-` over 2 MiB,
/// the worst case) must not allocate the requested interval in one
/// piece: the interval is carved from what was verified, never from the
/// source with a range read. Before the adoption the handler reads the
/// interval with one `read_range` of the whole range: the largest ask
/// IS the size the client asked for.
#[tokio::test]
async fn a_large_range_does_not_allocate_the_requested_interval_in_one_piece() {
    let content = the_large_content();
    let lab = Laboratory::new(8 * 1024 * 1024, 16 * 1024 * 1024).await;
    lab.publish(PATH, &content).await;

    let response = lab.send(lab.a_member_get(PATH, Some("bytes=0-"))).await;
    assert_eq!(response.status(), StatusCode::PARTIAL_CONTENT);
    let served = the_body(response).await;
    assert_eq!(served, content, "the interval is the whole content, intact");
    assert_eq!(
        lab.store.the_range_reads(),
        0,
        "the serving of the interval asked the source for a range read"
    );
    assert!(
        lab.store.the_largest_ask() <= THE_VERIFIED_SMALL_CEILING,
        "the largest single ask of the source for a Range of {} bytes was \
         {} bytes: the serving path allocated the requested range in one \
         piece, which is memory proportional to the size requested",
        content.len(),
        lab.store.the_largest_ask()
    );
}

/// A midsize Range (one window, not the whole) is served with 206, its
/// Content-Range and its exact bytes, whatever the serving path is.
#[tokio::test]
async fn a_window_range_answers_206_with_its_content_range_and_exact_bytes() {
    let lab = Laboratory::new(8 * 1024 * 1024, 16 * 1024 * 1024).await;
    lab.publish(PATH, SMALL_CONTENT).await;

    let response = lab.send(lab.a_member_get(PATH, Some("bytes=8-15"))).await;
    assert_eq!(response.status(), StatusCode::PARTIAL_CONTENT);
    assert_eq!(
        response
            .headers()
            .get(header::CONTENT_RANGE)
            .and_then(|value| value.to_str().ok()),
        Some("bytes 8-15/32"),
        "the Content-Range says what is served"
    );
    assert_eq!(
        response
            .headers()
            .get(header::CONTENT_LENGTH)
            .and_then(|value| value.to_str().ok()),
        Some("8"),
        "the Content-Length is the length of the window"
    );
    assert_eq!(
        response.headers().get(header::ACCEPT_RANGES).map(|_| ()),
        Some(()),
        "the surface still announces that it serves ranges"
    );
    let served = the_body(response).await;
    assert_eq!(&served, &SMALL_CONTENT[8..16], "the exact window bytes");
}

/// A range that does not fit is 416 with the Content-Range that says
/// how much the content has, and no content is read.
#[tokio::test]
async fn an_unsatisfiable_range_answers_416_without_reading_the_content() {
    let lab = Laboratory::new(8 * 1024 * 1024, 16 * 1024 * 1024).await;
    lab.publish(PATH, SMALL_CONTENT).await;
    lab.store.largest_ask.store(0, Ordering::SeqCst);

    let response = lab.send(lab.a_member_get(PATH, Some("bytes=99999-"))).await;
    assert_eq!(response.status(), StatusCode::RANGE_NOT_SATISFIABLE);
    assert_eq!(
        response
            .headers()
            .get(header::CONTENT_RANGE)
            .and_then(|value| value.to_str().ok()),
        Some("bytes */32"),
        "the 416 says how much the content has"
    );
    assert_eq!(
        lab.store.the_largest_ask(),
        0,
        "an unsatisfiable range reads no content at all"
    );
}

/// The conditions of RFC 9110 survive whatever the serving path is:
/// the ETag of the digest, the 304 that does not serve, the 412 of an
/// If-Match that is not met, and the 200 of one that is.
#[tokio::test]
async fn the_conditions_of_a_read_keep_the_etag_the_304_and_the_412() {
    let lab = Laboratory::new(8 * 1024 * 1024, 16 * 1024 * 1024).await;
    lab.publish(PATH, SMALL_CONTENT).await;
    let digest = hodei_evidence::ContentDigest::of_bytes(SMALL_CONTENT);
    let etag = format!("\"{digest}\"");

    let response = lab.send(lab.a_member_get(PATH, None)).await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        response
            .headers()
            .get(header::ETAG)
            .and_then(|v| v.to_str().ok()),
        Some(etag.as_str()),
        "the ETag is the digest of the content"
    );

    let mut request = lab.a_member_get(PATH, None);
    request
        .headers_mut()
        .insert(header::IF_NONE_MATCH, etag.parse().expect("the header"));
    let response = lab.send(request).await;
    assert_eq!(response.status(), StatusCode::NOT_MODIFIED);
    assert_eq!(
        response.headers().get(header::ETAG).map(|_| ()),
        Some(()),
        "the 304 carries the tag so the client knows which one it has"
    );

    let mut request = lab.a_member_get(PATH, None);
    request
        .headers_mut()
        .insert(header::IF_MATCH, "not-the-tag".parse().expect("the header"));
    let response = lab.send(request).await;
    assert_eq!(response.status(), StatusCode::PRECONDITION_FAILED);

    let mut request = lab.a_member_get(PATH, None);
    request
        .headers_mut()
        .insert(header::IF_MATCH, etag.parse().expect("the header"));
    let response = lab.send(request).await;
    assert_eq!(response.status(), StatusCode::OK);
    let served = the_body(response).await;
    assert_eq!(served, SMALL_CONTENT, "a met If-Match serves the content");
}

/// A HEAD declares the length of the GET it mirrors — the whole length
/// without a range, the window's length with one — and materializes
/// nothing.
#[tokio::test]
async fn a_head_declares_the_length_of_the_get_it_mirrors_and_reads_nothing() {
    let lab = Laboratory::new(8 * 1024 * 1024, 16 * 1024 * 1024).await;
    lab.publish(PATH, &the_large_content()).await;
    lab.store.largest_ask.store(0, Ordering::SeqCst);

    let response = lab.send(lab.a_head(MEMBER, PATH, None)).await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        response
            .headers()
            .get(header::CONTENT_LENGTH)
            .and_then(|value| value.to_str().ok()),
        Some(format!("{}", 2 * 1024 * 1024).as_str()),
        "the HEAD states the length of the whole GET"
    );

    let response = lab.send(lab.a_head(MEMBER, PATH, Some("bytes=0-99"))).await;
    assert_eq!(response.status(), StatusCode::PARTIAL_CONTENT);
    assert_eq!(
        response
            .headers()
            .get(header::CONTENT_LENGTH)
            .and_then(|value| value.to_str().ok()),
        Some("100"),
        "the HEAD of a range states the length of the window"
    );
    assert_eq!(
        lab.store.the_largest_ask(),
        0,
        "a HEAD materializes no content"
    );
    assert_eq!(
        lab.store.the_range_reads(),
        0,
        "a HEAD of a range carves no range from the source"
    );
}

/// The group that composes the member serves the winning member's
/// bytes, with its provenance headers, through the same transfer.
#[tokio::test]
async fn a_range_of_the_group_serves_the_member_bytes_with_its_provenance() {
    let lab = Laboratory::new(8 * 1024 * 1024, 16 * 1024 * 1024).await;
    lab.publish(PATH, SMALL_CONTENT).await;

    let response = lab.send(lab.a_get(GROUP, PATH, Some("bytes=4-11"))).await;
    assert_eq!(response.status(), StatusCode::PARTIAL_CONTENT);
    assert_eq!(
        response
            .headers()
            .get(header::CONTENT_RANGE)
            .and_then(|value| value.to_str().ok()),
        Some("bytes 4-11/32"),
    );
    assert_eq!(
        response
            .headers()
            .get("x-hodei-resolved-from")
            .and_then(|value| value.to_str().ok()),
        Some(MEMBER),
        "the group names the member that won"
    );
    assert_eq!(
        response
            .headers()
            .get("x-hodei-group-version")
            .and_then(|value| value.to_str().ok()),
        Some("1"),
        "the group names the version of its configuration"
    );
    let served = the_body(response).await;
    assert_eq!(&served, &SMALL_CONTENT[4..12], "the member's exact bytes");
}

/// An emitted frame retains the spool lease after cancellation until its
/// last owner is dropped, then the ceiling admits another complete read.
#[tokio::test]
async fn a_cancelled_body_keeps_the_lease_until_the_last_frame_owner_is_dropped() {
    let content = the_large_content();
    // The pool fits exactly one transport lease (`READ_CHUNK_CEILING_BYTES`):
    // the retained frame's own buffer lease leaves the next verification's
    // transport short until the last owner of the frame is dropped.
    let lab = Laboratory::new(8 * 1024 * 1024, 8 * 1024 * 1024).await;
    lab.publish(PATH, &content).await;

    let response = lab.send(lab.a_member_get(PATH, None)).await;
    assert_eq!(response.status(), StatusCode::OK);
    let mut stream = response.into_body().into_data_stream();
    let first = futures_util::StreamExt::next(&mut stream)
        .await
        .expect("the first frame of the body")
        .expect("the first frame is not an error");
    assert!(!first.is_empty(), "a frame arrived");
    let last_owner = first.clone();
    drop(stream);

    let response = lab.send(lab.a_member_get(PATH, None)).await;
    assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
    drop(response);
    drop(first);

    let response = lab.send(lab.a_member_get(PATH, None)).await;
    assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
    drop(response);
    drop(last_owner);

    let response = lab.send(lab.a_member_get(PATH, None)).await;
    assert_eq!(
        response.status(),
        StatusCode::OK,
        "the budget admitted the next read"
    );
    let served = the_body(response).await;
    assert_eq!(served, content, "the next read serves the whole content");
}
