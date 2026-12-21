//! HSP-595 — [R21-FREEZE] Serving pinned contents without loading the
//! whole object into memory.
//!
//! The falsable question: can one large frozen content consume memory
//! proportional to its size per simultaneous client, as the freeze
//! handler did when it read the whole object with one `get` before the
//! first byte? The freeze must serve through the same bounded verified
//! reader as Raw (HSP-410), over the freeze's immobile origin, with no
//! second verification policy.
//!
//! The instrument is a counting double of the content store, like the
//! one of HSP-410, plus a guard: when armed, a total read (`get`,
//! `get_with`, `read_range`) larger than the verified small ceiling is
//! refused by the double itself, so a serving path that needs the whole
//! object in one piece cannot succeed at all.
//!
//! - `a_large_frozen_content_is_served_through_the_bounded_reader` is
//!   the red of the task: before the adoption the freeze handler reads
//!   the whole object with one `get` (the largest ask IS the content,
//!   and with the guard armed the serving fails outright).
//! - The rest pin the shared integrity policy (altered content and a
//!   wrong count are refused exactly as Raw refuses them; a revoked
//!   digest stays `403 E_WITHHELD`), the small-content control, the
//!   budget/cancellation lifetime, and the bounded asks and first-byte
//!   times with one and with several concurrent readers.
//!
//! The router is driven in process (`oneshot`): no port, no graph. The
//! catalog is the memory laboratory, the GC ledger and the trust ledger
//! are in-memory doubles, and the content store is the real file CAS
//! behind the counting double.

mod support;

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use axum::Router;
use axum::body::{Body, to_bytes};
use axum::http::{Method, Request, StatusCode, header};
use cedar_policy::Entities;
use chrono::Utc;
use hodei_artifacts_api::app_state::AppState;
use hodei_artifacts_api::authorization::AuthorizerPort;
use hodei_artifacts_api::composition_root::CompositionRoot;
use hodei_artifacts_api::gc::GcService;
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
    CatalogError, CatalogWriter, ContentHold, ContentLedger, ContentRoot, DigestScope, GcDeletion,
    GcRun, RepositoryConfig, RepositoryDescriptor, RepositoryFormat, RepositoryMode, TrustGrant,
    TrustLedger, repository_hrn,
};
use hodei_evidence::ContentDigest;
use hodei_hub::blob::{
    BlobError, BlobReadSession, BlobStore, FileBlobStore, ReadPolicy, ReadRequest,
};
use serde_json::{Value, json};
use support::mcp_mirror_lab::MemoryCatalog;
use tower::ServiceExt;

/// The account of the principal of the laboratory.
const ACCOUNT: &str = "acme";

/// The principal that publishes, downloads and freezes.
const ALLOWED: &str = "alice";

/// The hosted raw repository that publishes and is frozen.
const MEMBER: &str = "member";

/// The hosted raw repository of the trusted channel (revocation case).
const GATED: &str = "gated";

/// The path of the large content.
const PATH: &str = "app.bin";

/// The ceiling of the verified small route (`THE_VERIFIED_SMALL_BYTES`
/// of `src/resolution.rs`, 1 MiB): no single ask to the source may pass
/// it, whatever the client asked for.
const THE_VERIFIED_SMALL_CEILING: u64 = 1024 * 1024;

/// The large content: 2 MiB, above the verified small ceiling, so the
/// strict read takes the spool route and the serving is bounded chunks.
fn the_large_content() -> Vec<u8> {
    (0u32..2 * 1024 * 1024)
        .map(|value| (value % 251) as u8)
        .collect()
}

/// The small content of the laboratory: a deterministic pattern.
const SMALL_CONTENT: &[u8] = b"small frozen bytes, below every ceiling";

// ---------------------------------------------------------------------------
// The counting double with a guard: the largest ask is a number, and a
// total read above the ceiling is refused outright when armed
// ---------------------------------------------------------------------------

/// A file store that counts every ask of the serving path, records the
/// largest single one, and — when the guard is armed — refuses any
/// total read (`get`/`get_with`/`read_range`) larger than the limit
/// without performing it: a serving path that needs the whole object
/// in one piece cannot succeed through this double.
struct CountingStore {
    inner: FileBlobStore,
    largest_ask: Arc<AtomicU64>,
    largest_whole_get: Arc<AtomicU64>,
    session_chunks: Arc<AtomicU64>,
    session_opens: AtomicU64,
    /// Total reads the guard refused; `0` disables the guard.
    forbidden_attempts: Arc<AtomicU64>,
    forbid_total_above: Arc<AtomicU64>,
}

impl CountingStore {
    fn over(inner: FileBlobStore) -> Arc<Self> {
        Arc::new(Self {
            inner,
            largest_ask: Arc::new(AtomicU64::new(0)),
            largest_whole_get: Arc::new(AtomicU64::new(0)),
            session_chunks: Arc::new(AtomicU64::new(0)),
            session_opens: AtomicU64::new(0),
            forbidden_attempts: Arc::new(AtomicU64::new(0)),
            forbid_total_above: Arc::new(AtomicU64::new(0)),
        })
    }

    fn record_ask(&self, bytes: u64) {
        self.largest_ask.fetch_max(bytes, Ordering::SeqCst);
    }

    fn the_largest_ask(&self) -> u64 {
        self.largest_ask.load(Ordering::SeqCst)
    }

    fn the_largest_whole_get(&self) -> u64 {
        self.largest_whole_get.load(Ordering::SeqCst)
    }

    fn the_session_opens(&self) -> u64 {
        self.session_opens.load(Ordering::SeqCst)
    }

    fn the_forbidden_attempts(&self) -> u64 {
        self.forbidden_attempts.load(Ordering::SeqCst)
    }

    /// Arms the guard: total reads above `limit` bytes are refused.
    fn forbid_total_reads_above(&self, limit: u64) {
        self.forbid_total_above.store(limit, Ordering::SeqCst);
    }

    fn disarm(&self) {
        self.forbid_total_above.store(0, Ordering::SeqCst);
    }

    /// Whether a total read of `len` bytes is forbidden right now.
    fn is_forbidden(&self, len: u64) -> bool {
        let limit = self.forbid_total_above.load(Ordering::SeqCst);
        limit > 0 && len > limit
    }

    fn reset_counters(&self) {
        self.largest_ask.store(0, Ordering::SeqCst);
        self.largest_whole_get.store(0, Ordering::SeqCst);
        self.session_chunks.store(0, Ordering::SeqCst);
        self.session_opens.store(0, Ordering::SeqCst);
        self.forbidden_attempts.store(0, Ordering::SeqCst);
    }

    /// Where a blob lives in the CAS, so a case can alter it on disk.
    fn path_of(&self, digest: &ContentDigest) -> PathBuf {
        self.inner.the_path_of(digest)
    }
}

#[async_trait]
impl BlobStore for CountingStore {
    async fn put(&self, bytes: &[u8]) -> Result<ContentDigest, BlobError> {
        self.inner.put(bytes).await
    }

    async fn get(&self, digest: &ContentDigest) -> Result<Vec<u8>, BlobError> {
        if self.is_forbidden(self.inner.length(digest).await?) {
            self.forbidden_attempts.fetch_add(1, Ordering::SeqCst);
            return Err(BlobError::Unavailable(
                "the double forbids a total read above the ceiling".to_string(),
            ));
        }
        let bytes = self.inner.get(digest).await?;
        self.record_ask(bytes.len() as u64);
        self.largest_whole_get
            .fetch_max(bytes.len() as u64, Ordering::SeqCst);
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
        if self.is_forbidden(self.inner.length(digest).await?) {
            self.forbidden_attempts.fetch_add(1, Ordering::SeqCst);
            return Err(BlobError::Unavailable(
                "the double forbids a verifying total read above the ceiling".to_string(),
            ));
        }
        let bytes = self.inner.get_with(digest, policy).await?;
        self.record_ask(bytes.len() as u64);
        self.largest_whole_get
            .fetch_max(bytes.len() as u64, Ordering::SeqCst);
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
        if self.is_forbidden(length) {
            self.forbidden_attempts.fetch_add(1, Ordering::SeqCst);
            return Err(BlobError::Unavailable(
                "the double forbids a range read above the ceiling".to_string(),
            ));
        }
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

    fn reclaimer(&self) -> Option<&dyn hodei_hub::reclaim::BlobReclaim> {
        self.inner.reclaimer()
    }
}

/// The counting session: every served chunk is one bounded ask more.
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
// The in-memory ledgers: the GC holds of the freezes and the trust grants
// ---------------------------------------------------------------------------

/// The GC ledger of the laboratory: the holds in a map, the census empty
/// (the cases exercise serving, not sweeping).
struct MemoryLedger {
    holds: Mutex<BTreeMap<String, ContentHold>>,
}

#[async_trait]
impl ContentLedger for MemoryLedger {
    async fn content_roots(&self) -> Result<Vec<ContentRoot>, CatalogError> {
        Ok(Vec::new())
    }

    async fn holds(&self) -> Result<Vec<ContentHold>, CatalogError> {
        Ok(self
            .holds
            .lock()
            .expect("the holds")
            .values()
            .cloned()
            .collect())
    }

    async fn hold(&self, id: &str) -> Result<Option<ContentHold>, CatalogError> {
        Ok(self.holds.lock().expect("the holds").get(id).cloned())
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
        _at: chrono::DateTime<Utc>,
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

/// The trust ledger of the laboratory: grants in a vector, revocation
/// stamps `revoked_at` — the exact surface `admit` and `servable` read.
#[derive(Default)]
struct MemoryTrust {
    grants: Mutex<Vec<TrustGrant>>,
}

#[async_trait]
impl TrustLedger for MemoryTrust {
    async fn grant(&self, grants: &[TrustGrant]) -> Result<(), CatalogError> {
        self.grants
            .lock()
            .expect("the grants")
            .extend_from_slice(grants);
        Ok(())
    }

    async fn revoke_decision(
        &self,
        account: &str,
        repository: &str,
        decision_id: &str,
        _actor: &str,
        _reason: &str,
        at: chrono::DateTime<Utc>,
    ) -> Result<u64, CatalogError> {
        let mut revoked = 0;
        for grant in self.grants.lock().expect("the grants").iter_mut() {
            if grant.account == account
                && grant.repository == repository
                && grant.decision_id == decision_id
                && grant.revoked_at.is_none()
            {
                grant.revoked_at = Some(at);
                revoked += 1;
            }
        }
        Ok(revoked)
    }

    async fn revoke_decision_for_account(
        &self,
        account: &str,
        decision_id: &str,
        _actor: &str,
        _reason: &str,
        at: chrono::DateTime<Utc>,
    ) -> Result<u64, CatalogError> {
        let mut revoked = 0;
        for grant in self.grants.lock().expect("the grants").iter_mut() {
            if grant.account == account
                && grant.decision_id == decision_id
                && grant.revoked_at.is_none()
            {
                grant.revoked_at = Some(at);
                revoked += 1;
            }
        }
        Ok(revoked)
    }

    async fn revoke_digest(
        &self,
        account: &str,
        repository: &str,
        digest: &ContentDigest,
        _actor: &str,
        _reason: &str,
        at: chrono::DateTime<Utc>,
    ) -> Result<u64, CatalogError> {
        let mut revoked = 0;
        for grant in self.grants.lock().expect("the grants").iter_mut() {
            if grant.account == account
                && grant.repository == repository
                && &grant.digest == digest
                && grant.revoked_at.is_none()
            {
                grant.revoked_at = Some(at);
                revoked += 1;
            }
        }
        Ok(revoked)
    }

    async fn active_grant(
        &self,
        account: &str,
        repository: &str,
        digest: &ContentDigest,
        _at: chrono::DateTime<Utc>,
    ) -> Result<Option<TrustGrant>, CatalogError> {
        Ok(self
            .grants
            .lock()
            .expect("the grants")
            .iter()
            .find(|grant| {
                grant.account == account
                    && grant.repository == repository
                    && &grant.digest == digest
            })
            .cloned())
    }

    async fn grants_of(
        &self,
        account: &str,
        repository: &str,
    ) -> Result<Vec<TrustGrant>, CatalogError> {
        Ok(self
            .grants
            .lock()
            .expect("the grants")
            .iter()
            .filter(|grant| grant.account == account && grant.repository == repository)
            .cloned()
            .collect())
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

/// Alice publishes, downloads and operates freezes on both repositories.
fn cedar() -> Arc<dyn AuthorizerPort> {
    let member = repository_hrn("hodei", "artifacts", "eu", ACCOUNT, MEMBER);
    let gated = repository_hrn("hodei", "artifacts", "eu", ACCOUNT, GATED);
    let policy = format!(
        r#"permit(
        principal == Iam::User::"hrn:hodei:iam::{ACCOUNT}:User/{ALLOWED}",
        action in [Artifacts::Action::"UploadAsset", Artifacts::Action::"DownloadAsset",
                   Artifacts::Action::"ManageDependencyFreeze"],
        resource == Artifacts::Repository::"{member}"
    );
    permit(
        principal == Iam::User::"hrn:hodei:iam::{ACCOUNT}:User/{ALLOWED}",
        action in [Artifacts::Action::"UploadAsset", Artifacts::Action::"DownloadAsset",
                   Artifacts::Action::"ManageDependencyFreeze"],
        resource == Artifacts::Repository::"{gated}"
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
/// (`READ_CHUNK_CEILING_BYTES`, 8 MiB per concurrent verification):
/// a smaller pool refuses every large verified read with
/// `BufferExceeds` before a byte is asked for — the same refusal the
/// Raw laboratory meets on the base revision.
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
            max_concurrent_per_account: 8,
            max_spool_bytes,
            replicas: 1,
            per_replica_bytes: pool,
        },
    )
}

/// The laboratory: the counting store, the memory catalog with the
/// member and the gated repositories, the in-memory GC and trust
/// ledgers, and the spool and budget the verified reader draws.
struct Laboratory {
    app: Router,
    store: Arc<CountingStore>,
    trust: Arc<MemoryTrust>,
    spool_dir: PathBuf,
    /// Keeps the spool and CAS directories alive for the whole case.
    _spool: tempfile::TempDir,
    _cas: tempfile::TempDir,
}

impl Laboratory {
    async fn new(max_spool_bytes: usize, pool: usize) -> Self {
        let cas = tempfile::tempdir().expect("the temporal directory of the CAS");
        let store = CountingStore::over(
            FileBlobStore::new(cas.path()).expect("the file store of the laboratory"),
        );
        let catalog = Arc::new(MemoryCatalog::default());
        catalog.add_repository(ACCOUNT, MEMBER, RepositoryFormat::Raw);

        let mut gated_config = RepositoryConfig::new(DigestScope::Global);
        gated_config.config_settings = json!({ "trust": { "serve": "trusted" } });
        let now = chrono::Utc::now();
        catalog
            .create_repository(
                ACCOUNT,
                RepositoryDescriptor {
                    hrn: repository_hrn("hodei", "artifacts", "eu", ACCOUNT, GATED),
                    account: ACCOUNT.to_string(),
                    repo_key: GATED.to_string(),
                    format: RepositoryFormat::Raw,
                    mode: RepositoryMode::Hosted,
                    config: gated_config,
                    created_at: now,
                    updated_at: now,
                },
            )
            .await
            .expect("the gated repository of the laboratory");

        let spool = tempfile::tempdir().expect("the temporal spool of the laboratory");
        let trust = Arc::new(MemoryTrust::default());
        let ledger: Arc<dyn ContentLedger> = Arc::new(MemoryLedger {
            holds: Mutex::new(BTreeMap::new()),
        });
        let gc = Arc::new(
            GcService::new(ledger, store.clone() as Arc<dyn BlobStore>, Duration::ZERO)
                .expect("the GC service of the laboratory"),
        );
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
            .with_gc(gc)
            .with_trust_ledger(trust.clone() as Arc<dyn TrustLedger>)
            .with_verified_spool_dir(spool.path().to_path_buf())
            .with_upload_budget(the_budget(max_spool_bytes, pool));
        let mut config = AppConfig::default();
        config.security.raw_api_enabled = true;
        let app = build_router(state, &config);
        Self {
            spool_dir: spool.path().to_path_buf(),
            app,
            store,
            trust,
            _spool: spool,
            _cas: cas,
        }
    }

    /// Publishes the content at `path` of `repository`, through the raw
    /// surface itself.
    async fn publish(&self, repository: &str, path: &str, content: &[u8]) {
        let uri = format!("/repository/{repository}/{path}");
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

    /// Freezes `repository` (the whole prefix) and returns the freeze id.
    async fn freeze(&self, repository: &str) -> String {
        let request = Request::builder()
            .method(Method::POST)
            .uri("/api/v1/freezes")
            .header(header::AUTHORIZATION, format!("Bearer {ALLOWED}"))
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(
                serde_json::to_vec(&json!({ "repository": repository })).unwrap(),
            ))
            .expect("the freeze request");
        let response = self
            .app
            .clone()
            .oneshot(request)
            .await
            .expect("the freeze answer");
        let status = response.status();
        let bytes = to_bytes(response.into_body(), usize::MAX)
            .await
            .expect("the freeze body");
        assert_eq!(
            status,
            StatusCode::CREATED,
            "the freeze is created: {}",
            String::from_utf8_lossy(&bytes)
        );
        let body: Value = serde_json::from_slice(&bytes).expect("the freeze answer is JSON");
        body["id"].as_str().expect("the freeze id").to_string()
    }

    /// A GET of one frozen path.
    fn frozen_get(&self, id: &str, path: &str) -> Request<Body> {
        Request::builder()
            .method(Method::GET)
            .uri(format!("/api/v1/freezes/{id}/content/{path}"))
            .header(header::AUTHORIZATION, format!("Bearer {ALLOWED}"))
            .body(Body::empty())
            .expect("the frozen GET request")
    }

    /// A GET of the live repository (the Raw control of the same policy).
    fn raw_get(&self, repository: &str, path: &str) -> Request<Body> {
        Request::builder()
            .method(Method::GET)
            .uri(format!("/repository/{repository}/{path}"))
            .header(header::AUTHORIZATION, format!("Bearer {ALLOWED}"))
            .body(Body::empty())
            .expect("the raw GET request")
    }

    async fn send(&self, request: Request<Body>) -> axum::http::Response<Body> {
        self.app
            .clone()
            .oneshot(request)
            .await
            .expect("the answer of the service")
    }

    /// How many private spool files stay in the spool directory now.
    fn spool_files(&self) -> usize {
        std::fs::read_dir(&self.spool_dir)
            .map(|entries| entries.count())
            .unwrap_or(0)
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
// The red of the task and its small control
// ---------------------------------------------------------------------------

/// THE RED of HSP-595. A frozen content of 2 MiB (above the verified
/// small ceiling) must be served through the bounded verified reader:
/// with the guard armed the double refuses every total read above the
/// ceiling, so only a chunked session serving can succeed — and the
/// largest single ask of the source stays under the ceiling. Before
/// the adoption the freeze handler reads the whole object with one
/// `get`: the guard refuses it and no byte is served.
#[tokio::test]
async fn a_large_frozen_content_is_served_through_the_bounded_reader() {
    let content = the_large_content();
    let lab = Laboratory::new(8 * 1024 * 1024, 16 * 1024 * 1024).await;
    lab.publish(MEMBER, PATH, &content).await;
    let id = lab.freeze(MEMBER).await;
    let digest = ContentDigest::of_bytes(&content).to_string();

    lab.store.reset_counters();
    lab.store
        .forbid_total_reads_above(THE_VERIFIED_SMALL_CEILING);
    let response = lab.send(lab.frozen_get(&id, PATH)).await;
    assert_eq!(
        response.status(),
        StatusCode::OK,
        "a large frozen content is served with total reads forbidden: {}",
        lab.store.the_forbidden_attempts()
    );
    assert_eq!(
        response
            .headers()
            .get("x-hodei-freeze")
            .and_then(|v| v.to_str().ok()),
        Some(id.as_str()),
        "the freeze header keeps naming the freeze"
    );
    assert_eq!(
        response
            .headers()
            .get("x-hodei-digest")
            .and_then(|v| v.to_str().ok()),
        Some(digest.as_str()),
        "the digest header keeps naming the pinned content"
    );
    assert_eq!(
        response
            .headers()
            .get(header::ETAG)
            .and_then(|v| v.to_str().ok()),
        Some(format!("\"{digest}\"").as_str()),
        "the ETag keeps the pinned digest"
    );
    assert_eq!(
        response
            .headers()
            .get(header::CONTENT_LENGTH)
            .and_then(|v| v.to_str().ok()),
        Some(content.len().to_string().as_str()),
        "the verified length is declared before the first byte"
    );
    let served = the_body(response).await;
    assert_eq!(served, content, "the whole frozen content, intact");
    assert_eq!(
        lab.store.the_forbidden_attempts(),
        0,
        "the serving of a large frozen content attempted a total read"
    );
    assert!(
        lab.store.the_largest_whole_get() <= THE_VERIFIED_SMALL_CEILING,
        "the largest whole-object read was {} bytes: memory proportional to the content",
        lab.store.the_largest_whole_get()
    );
    assert!(
        lab.store.the_largest_ask() <= THE_VERIFIED_SMALL_CEILING,
        "the largest single ask of the source was {} bytes, above the verified small ceiling",
        lab.store.the_largest_ask()
    );
    assert!(
        lab.store.the_session_opens() >= 1,
        "the serving verified the content through a bounded read session"
    );
    lab.store.disarm();
}

/// The small control: a content under the ceiling is served intact
/// through the same path, before and after the adoption.
#[tokio::test]
async fn a_small_frozen_content_keeps_serving_intact() {
    let lab = Laboratory::new(8 * 1024 * 1024, 16 * 1024 * 1024).await;
    lab.publish(MEMBER, PATH, SMALL_CONTENT).await;
    let id = lab.freeze(MEMBER).await;

    let response = lab.send(lab.frozen_get(&id, PATH)).await;
    assert_eq!(response.status(), StatusCode::OK);
    let served = the_body(response).await;
    assert_eq!(served, SMALL_CONTENT, "the small frozen content, intact");

    let response = lab.send(lab.frozen_get(&id, "not-pinned.bin")).await;
    assert_eq!(response.status(), StatusCode::NOT_FOUND);
    let body = the_body(response).await;
    let parsed: Value = serde_json::from_slice(&body).expect("the JSON error");
    assert_eq!(
        parsed["error"].as_str(),
        Some("E_MISSING_DEPENDENCY"),
        "a path the freeze does not name stays an explicit missing dependency: {}",
        String::from_utf8_lossy(&body)
    );
}

// ---------------------------------------------------------------------------
// One integrity policy: altered content and a wrong count, as Raw refuses
// ---------------------------------------------------------------------------

/// Altered bytes (same length, flipped content) and a wrong count
/// (the stored object is longer than the pinned size) are refused by
/// the freeze with exactly the verdict Raw gives the same corruption:
/// one verification policy, never a byte served.
#[tokio::test]
async fn altered_and_wrong_count_contents_are_refused_like_raw() {
    let content = the_large_content();
    let lab = Laboratory::new(8 * 1024 * 1024, 16 * 1024 * 1024).await;
    lab.publish(MEMBER, PATH, &content).await;
    let id = lab.freeze(MEMBER).await;
    let digest = ContentDigest::of_bytes(&content);
    let blob_path = lab.store.path_of(&digest);

    // Altered: one byte flipped, the length untouched.
    let mut altered = content.clone();
    altered[12345] ^= 0xFF;
    std::fs::write(&blob_path, &altered).expect("the altered blob lands on disk");
    let raw = lab.send(lab.raw_get(MEMBER, PATH)).await;
    let raw_status = raw.status();
    let _ = the_body(raw).await;
    let frozen = lab.send(lab.frozen_get(&id, PATH)).await;
    let frozen_status = frozen.status();
    let frozen_body = the_body(frozen).await;
    assert_ne!(
        raw_status,
        StatusCode::OK,
        "Raw refuses the altered content"
    );
    assert_eq!(
        frozen_status, raw_status,
        "the freeze refuses the altered content with the Raw verdict"
    );
    assert_ne!(frozen_body, content, "no altered byte is served");

    // Wrong count: one byte more than the pinned size.
    let mut longer = content.clone();
    longer.push(0xAB);
    std::fs::write(&blob_path, &longer).expect("the longer blob lands on disk");
    let raw = lab.send(lab.raw_get(MEMBER, PATH)).await;
    let raw_status = raw.status();
    let _ = the_body(raw).await;
    let frozen = lab.send(lab.frozen_get(&id, PATH)).await;
    let frozen_status = frozen.status();
    let frozen_body = the_body(frozen).await;
    assert_ne!(raw_status, StatusCode::OK, "Raw refuses the wrong count");
    assert_eq!(
        frozen_status, raw_status,
        "the freeze refuses the wrong count with the Raw verdict"
    );
    assert_ne!(frozen_body, content, "no wrongly counted byte is served");

    // Restored: both surfaces serve the pinned bytes again.
    std::fs::write(&blob_path, &content).expect("the blob is restored");
    let frozen = lab.send(lab.frozen_get(&id, PATH)).await;
    assert_eq!(
        frozen.status(),
        StatusCode::OK,
        "the restored content serves"
    );
    assert_eq!(
        the_body(frozen).await,
        content,
        "the restored bytes, intact"
    );
}

/// A grant helper for the trusted channel of the laboratory.
fn a_grant(repository: &str, bytes: &[u8]) -> TrustGrant {
    TrustGrant {
        account: ACCOUNT.to_string(),
        repository: repository.to_string(),
        digest: ContentDigest::of_bytes(bytes),
        decision_id: "d-lab".to_string(),
        actor: ALLOWED.to_string(),
        granted_at: Utc::now(),
        revoked_at: None,
        revoked_by: None,
        revoke_reason: None,
        subject: Some("hrn:hodei:artifacts:eu:acme:Artifact/x".to_string()),
        policy_version: Some("1".to_string()),
        capsule_hash: Some("sha256:cap".to_string()),
        risk_version: Some(1),
        valid_until: Some(Utc::now() + chrono::Duration::hours(1)),
    }
}

/// Revocation: a digest the trusted channel stops admitting is not
/// served by the freeze (`403 E_WITHHELD`, its standing contract) —
/// and Raw does not serve it either. The rest keeps serving.
#[tokio::test]
async fn a_revoked_digest_is_withheld_by_the_freeze() {
    let lab = Laboratory::new(8 * 1024 * 1024, 16 * 1024 * 1024).await;
    lab.publish(GATED, "a.txt", b"alpha").await;
    lab.publish(GATED, "b.txt", b"bravo").await;
    lab.trust
        .grant(&[a_grant(GATED, b"alpha"), a_grant(GATED, b"bravo")])
        .await
        .expect("the grants land");
    let id = lab.freeze(GATED).await;

    let response = lab.send(lab.frozen_get(&id, "b.txt")).await;
    assert_eq!(response.status(), StatusCode::OK, "granted: it serves");
    assert_eq!(the_body(response).await, b"bravo");

    let revoked = lab
        .trust
        .revoke_digest(
            ACCOUNT,
            GATED,
            &ContentDigest::of_bytes(b"bravo"),
            ALLOWED,
            "withdrawn",
            Utc::now(),
        )
        .await
        .expect("the revocation lands");
    assert_eq!(revoked, 1);

    let response = lab.send(lab.frozen_get(&id, "b.txt")).await;
    assert_eq!(response.status(), StatusCode::FORBIDDEN);
    let body = the_body(response).await;
    let parsed: Value = serde_json::from_slice(&body).expect("the JSON error");
    assert_eq!(
        parsed["error"].as_str(),
        Some("E_WITHHELD"),
        "a revoked digest stays withheld by the freeze: {}",
        String::from_utf8_lossy(&body)
    );

    let raw = lab.send(lab.raw_get(GATED, "b.txt")).await;
    assert_ne!(raw.status(), StatusCode::OK, "Raw does not serve it either");
    let _ = the_body(raw).await;

    let response = lab.send(lab.frozen_get(&id, "a.txt")).await;
    assert_eq!(response.status(), StatusCode::OK, "the rest is untouched");
    assert_eq!(the_body(response).await, b"alpha");
}

// ---------------------------------------------------------------------------
// Budget lifetime, cancellation, and the measurement with several readers
// ---------------------------------------------------------------------------

/// Cancellation frees the budget and leaves no temporal spool behind:
/// an emitted frame retains its share of the reservation until its
/// last owner is dropped (the HSP-410 lifetime, shared through the
/// same reader), and a complete serving removes its private spool.
#[tokio::test]
async fn a_cancelled_frozen_body_releases_budget_and_spool() {
    let content = the_large_content();
    // The pool fits exactly one transport lease (`READ_CHUNK_CEILING_BYTES`):
    // the retained frame's own buffer lease leaves the next verification's
    // transport short until the last owner of the frame is dropped.
    let lab = Laboratory::new(8 * 1024 * 1024, 8 * 1024 * 1024).await;
    lab.publish(MEMBER, PATH, &content).await;
    let id = lab.freeze(MEMBER).await;

    let response = lab.send(lab.frozen_get(&id, PATH)).await;
    assert_eq!(response.status(), StatusCode::OK);
    let mut stream = response.into_body().into_data_stream();
    let first = futures_util::StreamExt::next(&mut stream)
        .await
        .expect("the first frame of the body")
        .expect("the first frame is not an error");
    assert!(!first.is_empty(), "a frame arrived");
    let last_owner = first.clone();
    drop(stream);

    let response = lab.send(lab.frozen_get(&id, PATH)).await;
    assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
    drop(response);
    drop(first);

    let response = lab.send(lab.frozen_get(&id, PATH)).await;
    assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
    drop(response);
    drop(last_owner);

    let response = lab.send(lab.frozen_get(&id, PATH)).await;
    assert_eq!(
        response.status(),
        StatusCode::OK,
        "cancellation admitted the next read: the budget was freed"
    );
    let served = the_body(response).await;
    assert_eq!(served, content, "the next read serves the whole content");
    assert_eq!(
        lab.spool_files(),
        0,
        "no private spool survives a finished or cancelled serving"
    );
}

/// The measurement (AC3): with one reader and with several concurrent
/// ones, the largest ask of the source stays bounded — the honest peak
/// instrument is the retained-budget refusal above plus this per-ask
/// bound, never process RSS — and the first byte arrives while the
/// body still streams. The numbers are printed for the task record.
#[tokio::test]
async fn bounded_asks_and_first_byte_with_one_and_several_readers() {
    let content = the_large_content();
    let lab = Laboratory::new(16 * 1024 * 1024, 64 * 1024 * 1024).await;
    lab.publish(MEMBER, PATH, &content).await;
    let id = lab.freeze(MEMBER).await;

    // One reader: time to the first frame, then to the last byte.
    lab.store.reset_counters();
    let started = Instant::now();
    let response = lab.send(lab.frozen_get(&id, PATH)).await;
    assert_eq!(response.status(), StatusCode::OK);
    let mut stream = response.into_body().into_data_stream();
    let first = futures_util::StreamExt::next(&mut stream)
        .await
        .expect("the first frame")
        .expect("the first frame is not an error")
        .to_vec();
    let first_at = started.elapsed();
    let mut served = first;
    while let Some(frame) = futures_util::StreamExt::next(&mut stream).await {
        served.extend_from_slice(&frame.expect("a frame is not an error"));
    }
    let whole_at = started.elapsed();
    assert_eq!(
        served, content,
        "the single reader receives the content intact"
    );
    eprintln!(
        "HSP-595 measure readers=1 largest_ask_bytes={} first_byte={:?} whole_body={:?}",
        lab.store.the_largest_ask(),
        first_at,
        whole_at
    );
    assert!(
        lab.store.the_largest_ask() <= THE_VERIFIED_SMALL_CEILING,
        "one reader: the largest ask was {} bytes",
        lab.store.the_largest_ask()
    );

    // Several concurrent readers over the same frozen content.
    lab.store.reset_counters();
    let started = Instant::now();
    let mut handles = Vec::new();
    for _ in 0..4 {
        let app = lab.app.clone();
        let id = id.clone();
        handles.push(tokio::spawn(async move {
            let request = Request::builder()
                .method(Method::GET)
                .uri(format!("/api/v1/freezes/{id}/content/{PATH}"))
                .header(header::AUTHORIZATION, format!("Bearer {ALLOWED}"))
                .body(Body::empty())
                .expect("the frozen GET request");
            let t0 = Instant::now();
            let response = app.oneshot(request).await.expect("the frozen answer");
            assert_eq!(response.status(), StatusCode::OK);
            let mut stream = response.into_body().into_data_stream();
            let first = futures_util::StreamExt::next(&mut stream).await;
            let first_at = t0.elapsed();
            let mut bytes = first
                .expect("the first frame")
                .expect("the first frame is not an error")
                .to_vec();
            while let Some(frame) = futures_util::StreamExt::next(&mut stream).await {
                bytes.extend_from_slice(&frame.expect("a frame is not an error"));
            }
            (first_at, bytes)
        }));
    }
    let mut slowest_first = Duration::ZERO;
    for handle in handles {
        let (first_at, bytes) = handle.await.expect("the reader task");
        assert_eq!(
            bytes, content,
            "each concurrent reader receives the content intact"
        );
        slowest_first = slowest_first.max(first_at);
    }
    eprintln!(
        "HSP-595 measure readers=4 largest_ask_bytes={} slowest_first_byte={:?} wall={:?}",
        lab.store.the_largest_ask(),
        slowest_first,
        started.elapsed()
    );
    assert!(
        lab.store.the_largest_ask() <= THE_VERIFIED_SMALL_CEILING,
        "several readers: the largest ask was {} bytes (memory must not scale with readers x size)",
        lab.store.the_largest_ask()
    );
    assert!(
        lab.store.the_largest_whole_get() <= THE_VERIFIED_SMALL_CEILING,
        "several readers: the largest whole-object read was {} bytes",
        lab.store.the_largest_whole_get()
    );
}
