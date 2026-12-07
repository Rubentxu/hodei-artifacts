//! HSP-411 — [LST-04C] APM hosted and Hugging Face through the common
//! verified reader.
//!
//! The falsable question of the task, made a number: does any migrated
//! serving confuse the validation the catalog recorded once with the
//! integrity of the object the store holds now, or use a range as
//! streaming (one ask per 64 KiB fragment) on the APM and HF surfaces?
//!
//! The instrument is a counting double of the content store: it records
//! every ask the serving path makes to the source -- whole reads,
//! verifying reads, range reads, native session opens -- and the size of
//! the largest one. The verified reader of the transfer seam (HSP-405)
//! verifies once per read and serves from what was verified, so a
//! serving of the current object is ONE native read session, and no
//! single ask of the source may pass the verified small ceiling.
//!
//! - `a_whole_hf_blob_get_uses_one_native_read_session` is the red of
//!   the task on HF: before the adoption the blob handler streams
//!   `read_range` fragments of 64 KiB, one ask per fragment.
//! - `a_hf_blob_altered_after_its_publication_is_never_served_intact` is
//!   the other red: before the adoption the streamed bytes are never
//!   checked against the digest the catalog names, so an object altered
//!   after its publication goes out whole under the `ETag` of the bytes
//!   it is not.
//! - `an_apm_hosted_get_does_not_ask_the_source_for_the_whole_archive_in_one_piece`
//!   is the representative consumer red on APM: before the adoption the
//!   hosted download materializes the whole archive with one `get`, a
//!   piece the size of the archive.
//! - The rest pin the dialect contract that must survive the adoption:
//!   the HF `ETag` (the quoted sha256), the linked metadata headers, the
//!   `206` with its `Content-Range` and exact bytes, the `416`, the
//!   `HEAD` that reads nothing, and the APM `Digest`/`ETag` headers.
//!
//! The router is driven in process, through `tower::ServiceExt::oneshot`:
//! no port is bound, no graph is needed, and the catalog is the memory
//! laboratory. The content store is the real file CAS behind the counting
//! double. The HF model is seeded through the catalog writer itself (the
//! publication surface and its signing keys are not what this suite
//! proves); the APM archive is published through the surface, which
//! validates it fail closed before any byte is committed.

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
    CatalogWriter, PackageCoordinates, Publication, RepositoryFormat, repository_hrn,
};
use hodei_evidence::ContentDigest;
use hodei_hub::blob::{
    BlobError, BlobReadSession, BlobStore, FileBlobStore, ReadPolicy, ReadRequest,
};
use support::mcp_mirror_lab::MemoryCatalog;
use tower::ServiceExt;

/// The account of the principal of the laboratory.
const ACCOUNT: &str = "acme";

/// The principal that may publish and download.
const ALLOWED: &str = "alice";

/// The hosted HF repository of the laboratory.
const HUB: &str = "hub";

/// The hosted APM repository of the laboratory.
const HOSTED: &str = "hosted";

/// The model the laboratory seeds: `hodei/demo` with one file.
const THE_MODEL: (&str, &str) = ("hodei", "demo");

/// The file of the model.
const THE_FILE: &str = "model.bin";

/// The APM package identity, the same one the in-surface fixtures use.
const THE_PACKAGE: (&str, &str) = ("acme", "web-skills");

/// The version of the APM package.
const THE_VERSION: &str = "1.0.0";

/// The small content of the laboratory: a deterministic pattern.
const SMALL_CONTENT: &[u8] = &[
    0u8, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16, 17, 18, 19, 20, 21, 22, 23, 24, 25,
    26, 27, 28, 29, 30, 31,
];

/// The large content of the laboratory: 2 MiB, above the verified small
/// route (`THE_VERIFIED_SMALL_BYTES`, 1 MiB), so the strict read takes
/// the spool route and the serving is bounded chunks; and far above the
/// 64 KiB chunk of the per-fragment loops, so the loop is countable.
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
// The counting double: the asks to the source are numbers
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

    /// How many range reads the source received.
    fn the_range_reads(&self) -> u64 {
        self.range_reads.load(Ordering::SeqCst)
    }

    /// How many native read sessions the source opened.
    fn the_session_opens(&self) -> u64 {
        self.session_opens.load(Ordering::SeqCst)
    }

    fn reset(&self) {
        self.whole_reads.store(0, Ordering::SeqCst);
        self.verifying_reads.store(0, Ordering::SeqCst);
        self.range_reads.store(0, Ordering::SeqCst);
        self.session_opens.store(0, Ordering::SeqCst);
        self.session_chunks.store(0, Ordering::SeqCst);
        self.largest_ask.store(0, Ordering::SeqCst);
    }

    /// The path the inner file store keeps a digest at, where a case
    /// tampers with the stored object.
    fn the_path_of(&self, digest: ContentDigest) -> std::path::PathBuf {
        self.inner.the_path_of(&digest)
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

/// The Cedar bundle: alice publishes and downloads on the APM repository
/// and downloads on the HF hub.
fn cedar() -> Arc<dyn AuthorizerPort> {
    let hosted = repository_hrn("hodei", "artifacts", "eu", ACCOUNT, HOSTED);
    let hub = repository_hrn("hodei", "artifacts", "eu", ACCOUNT, HUB);
    let policy = format!(
        r#"permit(
        principal == Iam::User::"hrn:hodei:iam::{ACCOUNT}:User/{ALLOWED}",
        action in [Artifacts::Action::"UploadAsset", Artifacts::Action::"DownloadAsset"],
        resource == Artifacts::Repository::"{hosted}"
    );
    permit(
        principal == Iam::User::"hrn:hodei:iam::{ACCOUNT}:User/{ALLOWED}",
        action == Artifacts::Action::"DownloadAsset",
        resource == Artifacts::Repository::"{hub}"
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
/// spool ceiling the tests pick, zero wait (fail closed at once).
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

/// The laboratory: the counting store, the memory catalog, the spool and
/// the budget the verified reader draws, and the hosted repository of
/// the format the case asks for.
struct Laboratory {
    app: Router,
    store: Arc<CountingStore>,
    catalog: Arc<MemoryCatalog>,
    /// Keeps the spool directory alive for the whole case.
    _spool: tempfile::TempDir,
}

impl Laboratory {
    /// A laboratory with the hosted repository of `format` declared, and
    /// nothing published yet.
    async fn new(format: RepositoryFormat, max_spool_bytes: usize, pool: usize) -> Self {
        let cas = tempfile::tempdir().expect("the temporal directory of the CAS");
        let store = CountingStore::over(
            FileBlobStore::new(cas.path()).expect("the file store of the laboratory"),
        );
        let catalog = Arc::new(MemoryCatalog::default());
        let repo_key = match format {
            RepositoryFormat::Hf => HUB,
            _ => HOSTED,
        };
        catalog.add_repository(ACCOUNT, repo_key, format);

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
            catalog,
            _spool: spool,
        }
    }

    /// The hosted HF laboratory, with `content` seeded as the model's
    /// file. The publication goes through the catalog writer itself (the
    /// signing keys of the upload surface are not what this suite
    /// proves), and the bytes go into the CAS the catalog names.
    async fn the_seeded_hub(content: &[u8], max_spool_bytes: usize, pool: usize) -> Self {
        let lab = Self::new(RepositoryFormat::Hf, max_spool_bytes, pool).await;
        let stored = lab.store.put(content).await.expect("the blob is seeded");
        assert_eq!(
            stored.value,
            ContentDigest::of_bytes(content).value,
            "the CAS keeps the content by its digest"
        );
        let publication = Publication {
            repository: HUB.to_string(),
            asset_path: format!("artifacts/{}/{}/{}", THE_MODEL.0, THE_MODEL.1, THE_FILE),
            coordinates: PackageCoordinates {
                package_name: format!("{}/{}", THE_MODEL.0, THE_MODEL.1),
                package_version: "1".to_string(),
            },
            digest: ContentDigest::of_bytes(content),
            size_bytes: content.len() as u64,
            tags: vec![],
            actor: ALLOWED.to_string(),
            correlation_id: "hsp411".to_string(),
            overwrite: false,
            precondition: None,
            subject: None,
        };
        let writer: Arc<dyn CatalogWriter> = lab.catalog.clone();
        writer
            .publish(ACCOUNT, publication)
            .await
            .expect("the model is seeded");
        lab
    }

    /// Publishes the archive through the APM surface itself: the dialect
    /// validates it fail closed before any byte is committed.
    async fn publish_the_package(&self, archive: &[u8]) {
        let response = self.send(self.an_apm_publish(archive)).await;
        let status = response.status();
        assert_eq!(
            status,
            StatusCode::CREATED,
            "the package is published: {}",
            String::from_utf8_lossy(
                &to_bytes(response.into_body(), 4096)
                    .await
                    .unwrap_or_default()
            )
        );
    }

    /// An APM GET of the archive of the package.
    fn an_apm_download(&self, method: Method) -> Request<Body> {
        let uri = format!(
            "/apm/{HOSTED}/v1/packages/{}/{}/versions/{THE_VERSION}/download",
            THE_PACKAGE.0, THE_PACKAGE.1
        );
        Request::builder()
            .method(method)
            .uri(uri)
            .header(header::AUTHORIZATION, format!("Bearer {ALLOWED}"))
            .body(Body::empty())
            .expect("the download request")
    }

    /// An APM PUT that publishes the archive of the package.
    fn an_apm_publish(&self, archive: &[u8]) -> Request<Body> {
        let uri = format!(
            "/apm/{HOSTED}/v1/packages/{}/{}/versions/{THE_VERSION}",
            THE_PACKAGE.0, THE_PACKAGE.1
        );
        Request::builder()
            .method(Method::PUT)
            .uri(uri)
            .header(header::AUTHORIZATION, format!("Bearer {ALLOWED}"))
            .header(header::CONTENT_TYPE, "application/zip")
            .header(header::CONTENT_LENGTH, archive.len().to_string())
            .body(Body::from(archive.to_vec()))
            .expect("the publish request")
    }

    /// An HF request of the model's blob by its digest URL.
    fn a_blob_request(&self, method: Method, digest: &str, range: Option<&str>) -> Request<Body> {
        let mut builder = Request::builder()
            .method(method)
            .uri(format!(
                "/hf/{HUB}/cdn-lfs/{}/{}/{digest}/{THE_FILE}",
                THE_MODEL.0, THE_MODEL.1
            ))
            .header(header::AUTHORIZATION, format!("Bearer {ALLOWED}"));
        if let Some(range) = range {
            builder = builder.header(header::RANGE, range);
        }
        builder.body(Body::empty()).expect("the blob request")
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
// The APM package of the laboratory
// ---------------------------------------------------------------------------

/// Valid `SKILL.md` frontmatter, the same fixture the in-surface tests use.
const VALID_SKILL_DOC: &[u8] = b"---\nname: hello\ndescription: says hello\n---\n\n# hello\n";

fn with_entry(writer: &mut zip::ZipWriter<std::io::Cursor<Vec<u8>>>, path: &str, body: &[u8]) {
    let options =
        zip::write::SimpleFileOptions::default().compression_method(zip::CompressionMethod::Stored);
    writer.start_file(path.to_string(), options).expect("entry");
    std::io::Write::write_all(writer, body).expect("body");
}

/// A valid package: `apm.yml` at the root and one Agent Skill.
fn a_package() -> Vec<u8> {
    let manifest = format!(
        "name: {}/{}\nversion: {THE_VERSION}\ndescription: a skill package of the suite\n",
        THE_PACKAGE.0, THE_PACKAGE.1
    );
    let mut writer = zip::ZipWriter::new(std::io::Cursor::new(Vec::new()));
    with_entry(&mut writer, "apm.yml", manifest.as_bytes());
    with_entry(&mut writer, ".apm/skills/hello/SKILL.md", VALID_SKILL_DOC);
    with_entry(&mut writer, "README.md", b"# web-skills\n");
    writer.finish().expect("the zip").into_inner()
}

/// The same valid package carrying a payload of `payload_len` stored
/// bytes, the shape of a real bundle past the verified small ceiling.
fn a_package_with_payload(payload_len: usize) -> Vec<u8> {
    let manifest = format!(
        "name: {}/{}\nversion: {THE_VERSION}\ndescription: a skill package of the suite\n",
        THE_PACKAGE.0, THE_PACKAGE.1
    );
    let mut writer = zip::ZipWriter::new(std::io::Cursor::new(Vec::new()));
    with_entry(&mut writer, "apm.yml", manifest.as_bytes());
    with_entry(&mut writer, ".apm/skills/hello/SKILL.md", VALID_SKILL_DOC);
    with_entry(&mut writer, "README.md", b"# web-skills\n");
    let payload = vec![b'0'; payload_len];
    with_entry(&mut writer, ".apm/skills/hello/PAYLOAD.bin", &payload);
    writer.finish().expect("the zip").into_inner()
}

fn sha256_hex(bytes: &[u8]) -> String {
    use sha2::Digest as _;
    format!("{:x}", sha2::Sha256::digest(bytes))
}

// ---------------------------------------------------------------------------
// The reds of the task: the asks to the source are numbers
// ---------------------------------------------------------------------------

/// THE RED of HSP-411 (HF, the counter). A whole GET of a 2 MiB blob is
/// ONE native read session: the verified reader verifies once (bounded
/// chunks on the spool route) and serves from what was verified. Before
/// the adoption the blob handler streams `read_range` fragments of
/// 64 KiB -- a range used as streaming, one ask per fragment, and not
/// one byte of it ever checked against the digest the catalog names.
#[tokio::test]
async fn a_whole_hf_blob_get_uses_one_native_read_session() {
    let content = the_large_content();
    let lab = Laboratory::the_seeded_hub(&content, 8 * 1024 * 1024, 4 * 1024 * 1024).await;
    let digest = sha256_hex(&content);

    let response = lab
        .send(lab.a_blob_request(Method::GET, &digest, None))
        .await;
    assert_eq!(response.status(), StatusCode::OK);
    let served = the_body(response).await;
    assert_eq!(served, content, "the blob is served intact");
    assert_eq!(
        lab.store.the_range_reads(),
        0,
        "the serving of the blob asked the source for {} range reads: a \
         range used as streaming is one ask per 64 KiB fragment",
        lab.store.the_range_reads()
    );
    assert_eq!(
        lab.store.the_session_opens(),
        1,
        "the serving of the blob opened {} native read sessions: one \
         strict read is one native session",
        lab.store.the_session_opens()
    );
}

/// THE RED of HSP-411 (HF, the falsable question). A blob altered in the
/// store after its publication, preserving its length, is never served
/// as the content the catalog names: the streamed read never checked a
/// byte against the digest, so the altered object went out whole under
/// the `ETag` of the bytes it is not -- the historical validation of the
/// catalog confused with the integrity of the object now. The `HEAD`
/// keeps its metadata contract: existence and length, without reading a
/// byte it does not serve.
#[tokio::test]
async fn a_hf_blob_altered_after_its_publication_is_never_served_intact() {
    let lab = Laboratory::the_seeded_hub(SMALL_CONTENT, 8 * 1024 * 1024, 4 * 1024 * 1024).await;
    let digest = sha256_hex(SMALL_CONTENT);

    // The first GET serves the bytes the digest names.
    let response = lab
        .send(lab.a_blob_request(Method::GET, &digest, None))
        .await;
    assert_eq!(response.status(), StatusCode::OK);
    let served = the_body(response).await;
    assert_eq!(served, SMALL_CONTENT, "the intact blob serves");

    // The store object is altered after the publication, preserving its
    // length: the corruption a range-as-streaming read cannot see.
    let blob_path = lab.store.the_path_of(ContentDigest::sha256(digest.clone()));
    let mut stored = std::fs::read(&blob_path).expect("the seeded blob");
    assert_eq!(stored, SMALL_CONTENT, "the blob holds the seeded bytes");
    let mid = stored.len() / 2;
    stored[mid] ^= 0xff;
    std::fs::write(&blob_path, &stored).expect("the tamper");

    // A later GET must not deliver the altered object as the model file.
    let response = lab
        .send(lab.a_blob_request(Method::GET, &digest, None))
        .await;
    assert!(
        !response.status().is_success(),
        "the altered blob was served whole ({}), under the ETag of bytes \
         it is not",
        response.status()
    );

    // The HEAD keeps its contract: existence and length, without
    // reading nor serving a byte.
    let response = lab
        .send(lab.a_blob_request(Method::HEAD, &digest, None))
        .await;
    assert_eq!(
        response.status(),
        StatusCode::OK,
        "the HEAD keeps its existence and length contract"
    );
    assert_eq!(
        response
            .headers()
            .get(header::CONTENT_LENGTH)
            .and_then(|value| value.to_str().ok()),
        Some(format!("{}", SMALL_CONTENT.len()).as_str()),
        "the HEAD states the length the catalog declares"
    );
}

/// THE RED of HSP-411 (APM hosted, the representative consumer). A whole
/// GET of a ~2 MiB archive must not ask the source for the whole archive
/// in one piece: the verified reader verifies once in bounded chunks and
/// serves from what was verified. Before the adoption the hosted handler
/// materializes the whole archive with one `get`: the largest single ask
/// of the source IS the size of the archive.
#[tokio::test]
async fn an_apm_hosted_get_does_not_ask_the_source_for_the_whole_archive_in_one_piece() {
    let archive = a_package_with_payload(2 * 1024 * 1024);
    let lab = Laboratory::new(RepositoryFormat::Apm, 8 * 1024 * 1024, 8 * 1024 * 1024).await;
    lab.publish_the_package(&archive).await;
    lab.store.reset();

    let response = lab.send(lab.an_apm_download(Method::GET)).await;
    assert_eq!(response.status(), StatusCode::OK);
    let served = the_body(response).await;
    assert_eq!(served, archive, "the archive is served intact");
    assert_eq!(
        lab.store.the_range_reads(),
        0,
        "the serving carved no range from the source"
    );
    assert!(
        lab.store.the_largest_ask() <= THE_VERIFIED_SMALL_CEILING,
        "the largest single ask of the source for a {} bytes archive was \
         {} bytes: the serving path asked for one piece of the whole \
         archive, which is memory proportional to it",
        archive.len(),
        lab.store.the_largest_ask()
    );
}

// ---------------------------------------------------------------------------
// The dialect pins that must survive the adoption
// ---------------------------------------------------------------------------

/// A window Range keeps the dialect: `206`, its `Content-Range`, its
/// exact bytes, its `ETag` (the quoted sha256) and the announcement that
/// the surface serves ranges.
#[tokio::test]
async fn a_hf_window_range_keeps_the_206_the_content_range_and_the_exact_bytes() {
    let lab = Laboratory::the_seeded_hub(SMALL_CONTENT, 8 * 1024 * 1024, 4 * 1024 * 1024).await;
    let digest = sha256_hex(SMALL_CONTENT);

    let response = lab
        .send(lab.a_blob_request(Method::GET, &digest, Some("bytes=8-15")))
        .await;
    assert_eq!(response.status(), StatusCode::PARTIAL_CONTENT);
    assert_eq!(
        response
            .headers()
            .get(header::CONTENT_RANGE)
            .and_then(|value| value.to_str().ok()),
        Some(format!("bytes 8-15/{}", SMALL_CONTENT.len()).as_str()),
        "the Content-Range says what is served"
    );
    assert_eq!(
        response
            .headers()
            .get(header::ETAG)
            .and_then(|value| value.to_str().ok()),
        Some(format!("\"{digest}\"").as_str()),
        "the ETag is the quoted sha256 of the content"
    );
    assert_eq!(
        response.headers().get(header::ACCEPT_RANGES).map(|_| ()),
        Some(()),
        "the surface still announces that it serves ranges"
    );
    let served = the_body(response).await;
    assert_eq!(&served, &SMALL_CONTENT[8..16], "the exact window bytes");
}

/// A range that does not fit is answered with the length the content
/// has, and no content is read.
#[tokio::test]
async fn an_unsatisfiable_hf_range_answers_without_reading_the_content() {
    let lab = Laboratory::the_seeded_hub(SMALL_CONTENT, 8 * 1024 * 1024, 4 * 1024 * 1024).await;
    let digest = sha256_hex(SMALL_CONTENT);
    lab.store.reset();

    let response = lab
        .send(lab.a_blob_request(Method::GET, &digest, Some("bytes=99999-")))
        .await;
    assert_eq!(response.status(), StatusCode::RANGE_NOT_SATISFIABLE);
    assert_eq!(
        response
            .headers()
            .get(header::CONTENT_RANGE)
            .and_then(|value| value.to_str().ok()),
        Some(format!("bytes */{}", SMALL_CONTENT.len()).as_str()),
        "the 416 says how much the content has"
    );
    assert_eq!(
        lab.store.the_largest_ask(),
        0,
        "an unsatisfiable range reads no content at all"
    );
}

/// A `HEAD` of the blob carries the dialect metadata -- the `ETag` of
/// the classic hub and the linked headers -- and materializes nothing.
#[tokio::test]
async fn a_hf_head_carries_the_metadata_and_reads_nothing() {
    let content = the_large_content();
    let lab = Laboratory::the_seeded_hub(&content, 8 * 1024 * 1024, 4 * 1024 * 1024).await;
    let digest = sha256_hex(&content);
    lab.store.reset();

    let response = lab
        .send(lab.a_blob_request(Method::HEAD, &digest, None))
        .await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        response
            .headers()
            .get(header::ETAG)
            .and_then(|value| value.to_str().ok()),
        Some(format!("\"{digest}\"").as_str()),
        "the ETag is the quoted sha256 of the content"
    );
    assert_eq!(
        response
            .headers()
            .get(header::CONTENT_LENGTH)
            .and_then(|value| value.to_str().ok()),
        Some(format!("{}", content.len()).as_str()),
        "the HEAD states the length of the GET it mirrors"
    );
    assert_eq!(
        lab.store.the_largest_ask(),
        0,
        "a HEAD materializes no content"
    );
    assert_eq!(
        lab.store.the_range_reads(),
        0,
        "a HEAD carves no range from the source"
    );
}

/// The APM download keeps its dialect headers through the adoption: the
/// RFC 3230 `Digest`, the quoted `ETag` and the `application/zip` type.
#[tokio::test]
async fn an_apm_hosted_download_keeps_its_digest_etag_and_type() {
    let archive = a_package();
    let lab = Laboratory::new(RepositoryFormat::Apm, 8 * 1024 * 1024, 8 * 1024 * 1024).await;
    lab.publish_the_package(&archive).await;
    let digest = sha256_hex(&archive);

    let response = lab.send(lab.an_apm_download(Method::GET)).await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        response
            .headers()
            .get(header::CONTENT_TYPE)
            .and_then(|value| value.to_str().ok()),
        Some("application/zip"),
        "the archive keeps its type"
    );
    assert_eq!(
        response
            .headers()
            .get(header::ETAG)
            .and_then(|value| value.to_str().ok()),
        Some(format!("\"{digest}\"").as_str()),
        "the ETag is the quoted sha256 of the archive"
    );
    assert_eq!(
        response
            .headers()
            .get(header::HeaderName::from_static("digest"))
            .and_then(|value| value.to_str().ok()),
        Some(format!("sha-256={}", b64_of(&digest)).as_str()),
        "the RFC 3230 digest carries the base64 of the raw sha256"
    );
    let served = the_body(response).await;
    assert_eq!(served, archive, "the bytes are the archive");
}

/// The base64 of the raw bytes of a hex sha256, the form the RFC 3230
/// `Digest` header carries.
fn b64_of(hex: &str) -> String {
    use base64::Engine as _;
    let raw: Vec<u8> = (0..hex.len())
        .step_by(2)
        .map(|index| u8::from_str_radix(&hex[index..index + 2], 16).expect("hex byte"))
        .collect();
    base64::engine::general_purpose::STANDARD.encode(raw)
}
