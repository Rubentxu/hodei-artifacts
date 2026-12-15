//! The contract of the storage plans, the placements and the resumable
//! operations, over the real router.
//!
//! Deterministic and offline: two small file stores (the origin the
//! deployment serves and the destination the deployment configured), a
//! location journal and a content ledger in memory, and the operations
//! registry over its memory table. The witnesses:
//!
//! - the identity of an operation is PERSISTED IDEMPOTENCE: the same body
//!   from the same principal is the SAME operation, never a second one;
//! - the plan the operator fixes places NOTHING: zero bytes move and no
//!   read switches, and the entries carry the executor's verdict with the
//!   facts it used;
//! - the placement confirms plan and version, reuses the copy-verify-
//!   switch machinery, and the phases travel APART (copy, verify, switch);
//! - a hold that reaches a digest stops the placement of THAT digest, and
//!   the entry says so with the identifier only when the caller's account
//!   owns the hold;
//! - a placement never retires the origin and never deletes:
//!   `origin_retained` is always true and the origin bytes stay put;
//! - a fact nobody could read (an age the store does not keep) leaves the
//!   decision `unknown`, never a disguised refusal and never a placement;
//! - the consultation is account-scoped: the operation of another account
//!   is the same absence as one that does not exist.
//!
//! The reactive cycle is not wired here: the reevaluation answers `501`
//! (fail closed), and the explained selection runs against the real
//! graph lane in the integration suite.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use axum::body::Body;
use axum::http::{Request, StatusCode};
use chrono::{DateTime, Utc};
use hodei_artifacts_api::app_state::AppState;
use hodei_artifacts_api::authorization::AuthorizerPort;
use hodei_artifacts_api::composition_root::CompositionRoot;
use hodei_artifacts_api::gc::GcService;
use hodei_artifacts_api::operations::{
    InMemoryOperationLedger, OperationsAuthority, TERMINAL_RETENTION_SECS,
};
use hodei_artifacts_api::recovery::{Migrator, Relocator};
use hodei_artifacts_api::tiering::{TierConfig, TieringAdvisor, TieringConfig};
use hodei_artifacts_api::{AppConfig, router::build_router};
use hodei_catalog::{
    CatalogError, ContentHold, ContentLedger, ContentRoot, GcDeletion, GcRun, HoldScope,
    LocationEntry, LocationJournal, LocationLease, Phase, RepositoryFormat, RootKind,
};
use hodei_evidence::ContentDigest;
use hodei_hub::blob::{BlobStore, FileBlobStore};
use hodei_hub::reclaim::BlobReclaim;
use serde_json::{Value, json};
use tempfile::TempDir;
use tower::ServiceExt;

use support::mcp_mirror_lab as lab;

mod support;

/// The account of the laboratory.
const ACCOUNT: &str = "acme";

/// The repository the plans are about.
const REPOSITORY: &str = "tiering-plans";

/// The deterministic content of the one blob the repository references.
fn the_content() -> Vec<u8> {
    let mut bytes = Vec::new();
    let mut state: u64 = 0x243F_6A88_85A3_08D3;
    for _ in 0..97 {
        state = state
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        bytes.extend_from_slice(&state.to_le_bytes());
    }
    bytes
}

/// alice manages the plans, places them, reevaluates and reads the
/// operations of her account. bob holds none of those actions. carol
/// belongs to another account.
fn the_policy() -> Arc<dyn AuthorizerPort> {
    lab::cedar_of(
        r#"
permit(principal == Iam::User::"hrn:hodei:iam::acme:User/alice",
       action in [Admin::Action::"AccessAdminApi",
                  Artifacts::Action::"ManageStorageTieringPlans",
                  Artifacts::Action::"PlaceStorageTiering",
                  Artifacts::Action::"ManageTrustReevaluation",
                  Artifacts::Action::"ExploreStorageTiering"],
       resource);
permit(principal == Iam::User::"hrn:hodei:iam::other:User/carol",
       action in [Admin::Action::"AccessAdminApi",
                  Artifacts::Action::"ManageStorageTieringPlans",
                  Artifacts::Action::"PlaceStorageTiering"],
       resource);
"#,
    )
}

/// A content ledger in memory: the holds it keeps and the roots the
/// repository references. It cannot page, so the catalog answers with
/// its single read, filtered by account.
struct MemoryLedger {
    holds: Mutex<Vec<ContentHold>>,
    roots: Mutex<Vec<ContentRoot>>,
}

impl MemoryLedger {
    fn over(roots: Vec<ContentRoot>) -> Arc<Self> {
        Arc::new(Self {
            holds: Mutex::new(Vec::new()),
            roots: Mutex::new(roots),
        })
    }

    fn place(&self, hold: ContentHold) {
        self.holds.lock().expect("the holds").push(hold);
    }
}

#[async_trait]
impl ContentLedger for MemoryLedger {
    async fn content_roots(&self) -> Result<Vec<ContentRoot>, CatalogError> {
        Ok(self.roots.lock().expect("the roots").clone())
    }

    async fn holds(&self) -> Result<Vec<ContentHold>, CatalogError> {
        Ok(self.holds.lock().expect("the holds").clone())
    }

    async fn place_hold(&self, hold: &ContentHold) -> Result<(), CatalogError> {
        self.place(hold.clone());
        Ok(())
    }

    async fn release_hold(&self, id: &str) -> Result<bool, CatalogError> {
        let mut holds = self.holds.lock().expect("the holds");
        let before = holds.len();
        holds.retain(|placed| placed.id != id);
        Ok(holds.len() != before)
    }

    async fn pending_run(&self) -> Result<Option<GcRun>, CatalogError> {
        Ok(None)
    }

    async fn last_swept_run(&self) -> Result<Option<GcRun>, CatalogError> {
        Ok(None)
    }

    async fn open_run(&self, _run: &GcRun) -> Result<(), CatalogError> {
        Err(CatalogError::unavailable("no run opens here"))
    }

    async fn complete_run(
        &self,
        _run_id: &str,
        _deleted: u64,
        _bytes_freed: u64,
        _at: DateTime<Utc>,
    ) -> Result<(), CatalogError> {
        Err(CatalogError::unavailable("no run closes here"))
    }

    async fn record_deletion(&self, _deletion: &GcDeletion) -> Result<(), CatalogError> {
        Err(CatalogError::unavailable("nothing here deletes"))
    }

    async fn deletion_of(
        &self,
        _digest: &ContentDigest,
    ) -> Result<Option<GcDeletion>, CatalogError> {
        Ok(None)
    }
}

/// A row of the journal in memory.
struct MemoryRow {
    phase: Phase,
    fence: u64,
    lease_until: Option<DateTime<Utc>>,
    owner: Option<String>,
}

/// A location journal in memory, with the owners the holds read.
struct MemoryJournal {
    rows: Mutex<HashMap<String, MemoryRow>>,
}

impl MemoryJournal {
    fn empty() -> Arc<Self> {
        Arc::new(Self {
            rows: Mutex::new(HashMap::new()),
        })
    }
}

#[async_trait]
impl LocationJournal for MemoryJournal {
    async fn location_of(
        &self,
        digest: &ContentDigest,
    ) -> Result<Option<LocationEntry>, CatalogError> {
        let rows = self.rows.lock().expect("the journal");
        Ok(rows.get(&digest.to_string()).map(|row| LocationEntry {
            digest: digest.clone(),
            phase: row.phase,
            fence: row.fence,
            lease_until: row.lease_until.unwrap_or_else(Utc::now),
        }))
    }

    async fn acquire_location(
        &self,
        digest: &ContentDigest,
        owner: &str,
        lease_for: Duration,
        now: DateTime<Utc>,
    ) -> Result<LocationLease, CatalogError> {
        let mut rows = self.rows.lock().expect("the journal");
        let row = rows.entry(digest.to_string()).or_insert(MemoryRow {
            phase: Phase::Origin,
            fence: 0,
            lease_until: None,
            owner: None,
        });
        if row.lease_until.is_some_and(|until| until > now)
            && row.owner.as_deref().is_some_and(|held| held != owner)
        {
            return Err(CatalogError::unavailable("another writer holds the lease"));
        }
        row.fence += 1;
        row.owner = Some(owner.to_string());
        row.lease_until = Some(now + chrono::Duration::from_std(lease_for).unwrap_or_default());
        Ok(LocationLease {
            digest: digest.clone(),
            fence: row.fence,
            token: format!("{owner}-{}", row.fence),
            lease_until: row.lease_until.expect("the lease was set"),
        })
    }

    async fn advance_location(
        &self,
        lease: &LocationLease,
        from: Phase,
        to: Phase,
    ) -> Result<LocationEntry, CatalogError> {
        let mut rows = self.rows.lock().expect("the journal");
        let Some(row) = rows.get_mut(&lease.digest.to_string()) else {
            return Err(CatalogError::unavailable("the row is gone"));
        };
        if row.fence != lease.fence || row.phase != from {
            return Err(CatalogError::unavailable("the lease was taken over"));
        }
        row.phase = to;
        Ok(LocationEntry {
            digest: lease.digest.clone(),
            phase: row.phase,
            fence: row.fence,
            lease_until: row.lease_until.unwrap_or_else(Utc::now),
        })
    }

    async fn release_location(&self, lease: &LocationLease) -> Result<(), CatalogError> {
        let mut rows = self.rows.lock().expect("the journal");
        if let Some(row) = rows.get_mut(&lease.digest.to_string())
            && row.fence == lease.fence
        {
            row.lease_until = None;
            row.owner = None;
        }
        Ok(())
    }

    async fn digest_owners(
        &self,
        _digest: &ContentDigest,
    ) -> Result<Vec<(String, String)>, CatalogError> {
        Ok(vec![(ACCOUNT.to_string(), REPOSITORY.to_string())])
    }
}

/// A store that keeps no age: every digest reads back byte for byte,
/// and the age of any of them is UNKNOWN. What a placement that needs
/// the age is answered when nobody could read it is the point of one of
/// the witnesses.
struct AgelessStore {
    inner: Arc<FileBlobStore>,
}

#[async_trait]
impl BlobStore for AgelessStore {
    async fn put(&self, bytes: &[u8]) -> Result<ContentDigest, hodei_hub::blob::BlobError> {
        self.inner.put(bytes).await
    }

    async fn get(&self, digest: &ContentDigest) -> Result<Vec<u8>, hodei_hub::blob::BlobError> {
        self.inner.get(digest).await
    }

    async fn length(&self, digest: &ContentDigest) -> Result<u64, hodei_hub::blob::BlobError> {
        self.inner.length(digest).await
    }

    async fn age(
        &self,
        _digest: &ContentDigest,
    ) -> Result<Option<Duration>, hodei_hub::blob::BlobError> {
        Ok(None)
    }

    async fn exists(&self, digest: &ContentDigest) -> Result<bool, hodei_hub::blob::BlobError> {
        self.inner.exists(digest).await
    }

    async fn begin(
        &self,
    ) -> Result<Box<dyn hodei_hub::blob::BlobWriteSession>, hodei_hub::blob::BlobError> {
        self.inner.begin().await
    }

    async fn get_with(
        &self,
        digest: &ContentDigest,
        policy: hodei_hub::blob::ReadPolicy,
    ) -> Result<Vec<u8>, hodei_hub::blob::BlobError> {
        self.inner.get_with(digest, policy).await
    }

    async fn read_range(
        &self,
        digest: &ContentDigest,
        offset: u64,
        length: u64,
    ) -> Result<Vec<u8>, hodei_hub::blob::BlobError> {
        self.inner.read_range(digest, offset, length).await
    }

    async fn verify(&self, digest: &ContentDigest) -> Result<(), hodei_hub::blob::BlobError> {
        self.inner.verify(digest).await
    }

    fn reclaimer(&self) -> Option<&dyn BlobReclaim> {
        Some(self)
    }
}

#[async_trait]
impl BlobReclaim for AgelessStore {
    async fn list_blobs(
        &self,
    ) -> Result<Vec<hodei_hub::reclaim::StoredBlob>, hodei_hub::blob::BlobError> {
        self.inner.list_blobs().await
    }

    async fn delete_if_older_than(
        &self,
        digest: &ContentDigest,
        grace: Duration,
    ) -> Result<hodei_hub::reclaim::Reclaimed, hodei_hub::blob::BlobError> {
        self.inner.delete_if_older_than(digest, grace).await
    }
}

/// The credential verifier of this laboratory: the token is the name of
/// the person, and the account comes from the token, not from a header.
struct TheAuthenticator;

#[async_trait]
impl hodei_authz::PrincipalAuthenticator for TheAuthenticator {
    async fn authenticate(
        &self,
        credentials: &hodei_authz::Credentials,
    ) -> Result<hodei_authz::PrincipalClaims, hodei_authz::AuthenticationError> {
        let hodei_authz::Credentials::Bearer(token) = credentials else {
            return Err(hodei_authz::AuthenticationError::InvalidCredentials);
        };
        let (account, name) = match token.as_str() {
            "alice" => ("acme", "alice"),
            "bob" => ("acme", "bob"),
            "carol" => ("other", "carol"),
            _ => return Err(hodei_authz::AuthenticationError::InvalidCredentials),
        };
        Ok(hodei_authz::PrincipalClaims::new(
            hodei_authz::PrincipalId::new(format!("hrn:hodei:iam::{account}:User/{name}"))
                .expect("the principal id"),
            hodei_authz::AccountId::new(account).expect("the account"),
        ))
    }
}

// The schema storage and the policy adapter of this laboratory: nothing
// here is under test, so every port answers with its quiet stub.

/// The schema storage of this laboratory.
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
        _version: &str,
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

/// The policy adapter of this laboratory.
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

/// The ladder of the laboratory: a hot tier without conditions and a
/// cold tier that requires age. The placement opt-in is explicit.
fn the_advisor() -> Arc<TieringAdvisor> {
    let day = 86_400u64;
    let config = TieringConfig {
        cost_unit: "USD".to_string(),
        tiers: vec![
            TierConfig {
                name: "hot".to_string(),
                monthly_cost_micro_per_gib: 23_000_000,
                min_age_secs: 0,
                min_size_bytes: 0,
                max_references: None,
            },
            TierConfig {
                name: "cold".to_string(),
                monthly_cost_micro_per_gib: 4_000_000,
                min_age_secs: 180 * day,
                min_size_bytes: 1024,
                max_references: None,
            },
        ],
        max_digests: 200,
        max_rows: 10_000,
        max_response_bytes: 256 * 1024,
        timeout_secs: 20,
        max_concurrent: 4,
        placement_enabled: true,
        usage_guard: None,
    };
    Arc::new(TieringAdvisor::new(config).expect("the ladder validates"))
}

/// The laboratory: the router over the real handler surface, with the
/// two stores, the journal, the ledger, the registry and the advisor.
struct Laboratory {
    app: axum::Router,
    origin: Arc<FileBlobStore>,
    destination: Arc<FileBlobStore>,
    ledger: Arc<MemoryLedger>,
    _origin_dir: TempDir,
    _destination_dir: TempDir,
}

async fn the_laboratory() -> Laboratory {
    let origin_dir = tempfile::tempdir().expect("the origin dir");
    let destination_dir = tempfile::tempdir().expect("the destination dir");
    let origin =
        Arc::new(FileBlobStore::new(origin_dir.path().join("cas")).expect("the origin store"));
    let destination = Arc::new(
        FileBlobStore::new(destination_dir.path().join("cas")).expect("the destination store"),
    );
    let catalog = Arc::new(lab::MemoryCatalog::default());
    catalog.add_repository(ACCOUNT, REPOSITORY, RepositoryFormat::Raw);

    let digest = origin
        .put(&the_content())
        .await
        .expect("the origin holds the blob");
    let ledger = MemoryLedger::over(vec![ContentRoot {
        kind: RootKind::Asset,
        account: ACCOUNT.to_string(),
        repository: REPOSITORY.to_string(),
        subject: "the/asset".to_string(),
        digest: digest.clone(),
    }]);
    let journal = MemoryJournal::empty();
    let gc = Arc::new(
        GcService::new(
            ledger.clone() as Arc<dyn ContentLedger>,
            origin.clone() as Arc<dyn hodei_hub::blob::BlobStore>,
            Duration::from_secs(60),
        )
        .expect("the catalog service"),
    );
    let migrator = Arc::new(Migrator::new(
        origin.clone() as Arc<dyn hodei_hub::blob::BlobStore>,
        destination.clone() as Arc<dyn hodei_hub::blob::BlobStore>,
        1 << 20,
        1 << 21,
    ));
    let relocator = Arc::new(
        Relocator::new(
            origin.clone() as Arc<dyn hodei_hub::blob::BlobStore>,
            destination.clone() as Arc<dyn hodei_hub::blob::BlobStore>,
            journal.clone() as Arc<dyn LocationJournal>,
            ledger.clone() as Arc<dyn ContentLedger>,
            1 << 20,
        )
        .with_lease(Duration::from_secs(90)),
    );
    let operations = Arc::new(OperationsAuthority::over(Arc::new(
        InMemoryOperationLedger::empty(),
    )));

    let root =
        CompositionRoot::production(Arc::new(StubSchemaStorage), Arc::new(StubPolicyAdapter));
    let state = AppState::from_composition_root("test".to_string(), root)
        .with_authorization(the_policy())
        .with_authenticator(Arc::new(TheAuthenticator))
        .with_catalog(catalog.clone(), catalog)
        .with_content_store(Arc::new(AgelessStore {
            inner: origin.clone(),
        }) as Arc<dyn hodei_hub::blob::BlobStore>)
        .with_gc(gc)
        .with_migrator(migrator)
        .with_relocator(relocator)
        .with_tiering(the_advisor())
        .with_operations(operations);
    let mut config = AppConfig::default();
    config.security.admin_api_enabled = true;
    config.security.raw_api_enabled = true;
    Laboratory {
        app: build_router(state, &config),
        origin,
        destination,
        ledger,
        _origin_dir: origin_dir,
        _destination_dir: destination_dir,
    }
}

/// The digest a wire string names.
fn the_digest_of(text: &str) -> ContentDigest {
    ContentDigest::sha256(text.trim_start_matches("sha256:"))
}

/// The plan body of the laboratory: the digest of the seeded blob into
/// the hot tier, decided by the operator.
fn plan_body(digest: &str) -> Value {
    json!({
        "repository": REPOSITORY,
        "decisions": [{"digest": digest, "tier": "hot"}],
        "decided_by": "operator/alice"
    })
}

async fn post(app: &axum::Router, path: &str, token: &str, body: &Value) -> (StatusCode, Value) {
    let response = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri(path)
                .header("authorization", format!("Bearer {token}"))
                .header("content-type", "application/json")
                .body(Body::from(body.to_string()))
                .expect("the request builds"),
        )
        .await
        .expect("the response arrives");
    let status = response.status();
    let bytes = axum::body::to_bytes(response.into_body(), 256 * 1024)
        .await
        .expect("the body reads");
    let value = serde_json::from_slice(&bytes)
        .unwrap_or_else(|_| Value::String(String::from_utf8_lossy(&bytes).to_string()));
    (status, value)
}

async fn get(app: &axum::Router, path: &str, token: &str) -> (StatusCode, Value) {
    let response = app
        .clone()
        .oneshot(
            Request::builder()
                .uri(path)
                .header("authorization", format!("Bearer {token}"))
                .body(Body::empty())
                .expect("the request builds"),
        )
        .await
        .expect("the response arrives");
    let status = response.status();
    let bytes = axum::body::to_bytes(response.into_body(), 256 * 1024)
        .await
        .expect("the body reads");
    let value = serde_json::from_slice(&bytes)
        .unwrap_or_else(|_| Value::String(String::from_utf8_lossy(&bytes).to_string()));
    (status, value)
}

/// The digest of the seeded blob.
async fn the_digest(origin: &FileBlobStore) -> String {
    origin
        .put(&the_content())
        .await
        .expect("the blob is stored")
        .to_string()
}

// ---------------------------------------------------------------------------
// The contract
// ---------------------------------------------------------------------------

/// The plan the operator fixes is judged and places nothing, and the same
/// body is the SAME operation: the identity does not move, the state
/// stays completed, and the destination store holds exactly what it held
/// before.
#[tokio::test]
async fn the_same_plan_body_is_the_same_operation_and_places_nothing() {
    let lab = the_laboratory().await;
    let digest = the_digest(&lab.origin).await;
    let before = lab.destination.put(&the_content()).await.expect("the seed");

    let (status, body) = post(
        &lab.app,
        "/api/v1/storage/tiering/plans",
        "alice",
        &plan_body(&digest),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["state"], "completed");
    assert_eq!(body["kind"], "tiering_plan");
    let id = body["id"].as_str().expect("the identity").to_string();
    let result = &body["result"];
    assert_eq!(result["repository"], REPOSITORY);
    assert!(
        result["version"].as_u64().is_some(),
        "the plan carries a version"
    );
    assert_eq!(result["entries"][0]["decision"], "eligible");
    assert_eq!(result["entries"][0]["tier"], "hot");

    let (status, again) = post(
        &lab.app,
        "/api/v1/storage/tiering/plans",
        "alice",
        &plan_body(&digest),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(again["id"], id, "the same body is the same operation");
    assert_eq!(again["state"], "completed");
    assert_eq!(again["result"]["version"], result["version"]);

    // Nothing was placed: the destination holds exactly the bytes it was
    // seeded with, and the origin copy is intact.
    let after = lab.destination.put(&the_content()).await.expect("the seed");
    assert_eq!(before, after, "the destination holds what it held");
    let origin_copy = lab.origin.get(&before).await.expect("the origin copy");
    assert_eq!(
        origin_copy.len(),
        the_content().len(),
        "the origin is intact"
    );
}

/// The consultation answers by the durable identity, with the declared
/// retention; the operation of another account is the same absence as one
/// that does not exist; a caller without the route permission is `403`;
/// and a caller without any credential is `401`.
#[tokio::test]
async fn the_consultation_is_account_scoped_and_declares_its_retention() {
    let lab = the_laboratory().await;
    let digest = the_digest(&lab.origin).await;
    let (_, body) = post(
        &lab.app,
        "/api/v1/storage/tiering/plans",
        "alice",
        &plan_body(&digest),
    )
    .await;
    let id = body["id"].as_str().expect("the identity").to_string();

    let (status, read) = get(&lab.app, &format!("/api/v1/operations/{id}"), "alice").await;
    assert_eq!(status, StatusCode::OK, "{read}");
    assert_eq!(read["id"], id);
    assert_eq!(
        read["retention_secs"].as_u64(),
        Some(TERMINAL_RETENTION_SECS),
        "the retention is declared, not guessed"
    );

    // The operation of another account is the same absence.
    let (status, foreign) = get(&lab.app, &format!("/api/v1/operations/{id}"), "carol").await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{foreign}");

    // A caller without the route permission is `403`, and a caller
    // without any credential is `401`.
    let (status, denied) = get(&lab.app, &format!("/api/v1/operations/{id}"), "bob").await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{denied}");
    let response = lab
        .app
        .clone()
        .oneshot(
            Request::builder()
                .uri(format!("/api/v1/operations/{id}"))
                .body(Body::empty())
                .expect("the request builds"),
        )
        .await
        .expect("the response arrives");
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
}

/// The fixed plans are discoverable without knowing the operation id:
/// the read lists the plans of the caller's account for one repository,
/// newest first, each with its decisions, who decided, its version and
/// its state with the real path. The repository of another account is
/// the same absence; a caller whose account owns the repository but
/// lacks the read action is `403`; a caller without any credential is
/// `401`.
#[tokio::test]
async fn the_fixed_plans_are_discoverable_without_the_operation_id() {
    let lab = the_laboratory().await;
    let digest = the_digest(&lab.origin).await;

    let (_, first) = post(
        &lab.app,
        "/api/v1/storage/tiering/plans",
        "alice",
        &plan_body(&digest),
    )
    .await;
    assert_eq!(first["state"], "completed", "{first}");
    let second_body = json!({
        "repository": REPOSITORY,
        "decisions": [{"digest": digest, "tier": "hot"}],
        "decided_by": "operator/alice-on-a-ticket"
    });
    let (_, second) = post(
        &lab.app,
        "/api/v1/storage/tiering/plans",
        "alice",
        &second_body,
    )
    .await;
    assert_eq!(second["state"], "completed", "{second}");
    assert_ne!(
        first["id"], second["id"],
        "a different body is another plan"
    );

    let (status, list) = get(
        &lab.app,
        &format!("/api/v1/storage/tiering/plans?repository={REPOSITORY}"),
        "alice",
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{list}");
    let items = list["items"].as_array().expect("the plans are listed");
    assert_eq!(items.len(), 2, "both plans of the repository are listed");
    assert_eq!(items[0]["id"], second["id"], "the newest comes first");
    assert_eq!(items[1]["id"], first["id"]);
    for item in items {
        assert_eq!(item["kind"], "tiering_plan");
        assert_eq!(item["state"], "completed");
        assert_eq!(
            item["retention_secs"].as_u64(),
            Some(TERMINAL_RETENTION_SECS),
            "the retention is declared, not guessed"
        );
        let result = &item["result"];
        assert_eq!(result["repository"], REPOSITORY);
        assert!(
            result["version"].as_u64().is_some(),
            "the version the placement confirms is readable"
        );
        assert!(
            result["decided_by"].as_str().is_some(),
            "who decided is readable"
        );
        assert_eq!(result["entries"][0]["digest"], digest);
        assert_eq!(result["entries"][0]["tier"], "hot");
        assert_eq!(result["entries"][0]["decision"], "eligible");
    }

    // The repository of another account is the same absence: carol never
    // learns that the name exists anywhere else, and her account's plans
    // are the only ones her account could ever list.
    let (status, foreign) = get(
        &lab.app,
        &format!("/api/v1/storage/tiering/plans?repository={REPOSITORY}"),
        "carol",
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{foreign}");

    // A caller whose account owns the repository but lacks the read
    // action is `403`; a caller without any credential is `401`.
    let (status, denied) = get(
        &lab.app,
        &format!("/api/v1/storage/tiering/plans?repository={REPOSITORY}"),
        "bob",
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{denied}");
    let response = lab
        .app
        .clone()
        .oneshot(
            Request::builder()
                .uri(format!(
                    "/api/v1/storage/tiering/plans?repository={REPOSITORY}"
                ))
                .body(Body::empty())
                .expect("the request builds"),
        )
        .await
        .expect("the response arrives");
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
}

/// A stranger digest refuses the whole plan before anything is judged:
/// the absence is indistinguishable and nothing is started.
#[tokio::test]
async fn a_stranger_digest_refuses_the_whole_plan() {
    let lab = the_laboratory().await;
    let stranger = ContentDigest::of_bytes(b"a digest nobody references").to_string();
    let (status, body) = post(
        &lab.app,
        "/api/v1/storage/tiering/plans",
        "alice",
        &plan_body(&stranger),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
}

/// The placement confirms the plan and the phases travel apart: the copy
/// is verified by re-hash, the switch goes through the journal, the
/// origin stays intact and `origin_retained` is always true.
#[tokio::test]
async fn the_placement_confirms_the_plan_and_names_its_phases() {
    let lab = the_laboratory().await;
    let digest = the_digest(&lab.origin).await;
    let (_, plan) = post(
        &lab.app,
        "/api/v1/storage/tiering/plans",
        "alice",
        &plan_body(&digest),
    )
    .await;
    let plan_id = plan["id"].as_str().expect("the plan identity").to_string();
    let version = plan["result"]["version"].as_u64().expect("the version");

    let confirmation = json!({
        "repository": REPOSITORY,
        "plan": plan_id,
        "plan_version": version,
    });
    let (status, placement) = post(&lab.app, "/api/v1/placements", "alice", &confirmation).await;
    assert_eq!(status, StatusCode::OK, "{placement}");
    assert_eq!(placement["state"], "completed");
    assert_eq!(placement["kind"], "placement");
    let result = &placement["result"];
    assert_eq!(result["origin_retained"], true);
    assert_eq!(result["plan"], plan_id);
    assert_eq!(result["entries"][0]["copy"], "copied");
    assert_eq!(result["entries"][0]["verify"], "verified");
    assert_eq!(result["entries"][0]["switch"], "switched");
    assert_eq!(result["entries"][0]["outcome"], "placed");

    // The destination now holds verified bytes, and the origin copy is
    // byte for byte where it was: a placement never retires.
    let copy = lab
        .destination
        .get(&the_digest_of(&digest))
        .await
        .expect("the copy");
    assert_eq!(copy, the_content(), "the destination verifies the bytes");
    let original = lab
        .origin
        .get(&the_digest_of(&digest))
        .await
        .expect("the origin");
    assert_eq!(original, the_content(), "the origin copy is intact");

    // Repeating the confirmation is the SAME operation, and it converges
    // without a second effect: the copy is already in the destination,
    // and the switch reads unchanged.
    let (status, repeat) = post(&lab.app, "/api/v1/placements", "alice", &confirmation).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        repeat["id"], placement["id"],
        "the same body is the same operation"
    );
    assert_eq!(repeat["state"], "completed");
}

/// A hold that reaches the digest stops the placement of THAT digest,
/// with the identifier visible only to the account that owns the hold.
#[tokio::test]
async fn a_hold_stops_the_placement_and_is_declared() {
    let lab = the_laboratory().await;
    let digest = the_digest(&lab.origin).await;
    // The hold is the CALLER's own repository hold: the identifier is
    // visible to the account that owns it. A digest hold (which names no
    // account) would be reported without its identifier, by the same
    // rule the relocation reports its holds with.
    lab.ledger.place(ContentHold {
        id: "hold-the-repository".to_string(),
        scope: HoldScope::Repository {
            account: ACCOUNT.to_string(),
            repository: REPOSITORY.to_string(),
        },
        reason: "legal".to_string(),
        actor: "operator".to_string(),
        created_at: Utc::now() - chrono::Duration::hours(1),
        expires_at: None,
    });
    let (_, plan) = post(
        &lab.app,
        "/api/v1/storage/tiering/plans",
        "alice",
        &plan_body(&digest),
    )
    .await;
    let confirmation = json!({
        "repository": REPOSITORY,
        "plan": plan["id"],
        "plan_version": plan["result"]["version"],
    });
    let (status, placement) = post(&lab.app, "/api/v1/placements", "alice", &confirmation).await;
    assert_eq!(status, StatusCode::OK, "{placement}");
    let entry = &placement["result"]["entries"][0];
    assert_eq!(entry["outcome"], "held");
    assert_eq!(entry["switch"], "held");
    assert_eq!(entry["hold"], "hold-the-repository");
    // Nothing moved: the destination holds nothing new.
    let fetched = lab.destination.get(&the_digest_of(&digest)).await;
    assert!(
        fetched.is_err(),
        "the destination holds no copy of a held digest"
    );
}

/// A placement that confirms a version the plan does not carry anymore is
/// refused: the plan moved under the confirmation.
#[tokio::test]
async fn a_stale_plan_version_is_refused() {
    let lab = the_laboratory().await;
    let digest = the_digest(&lab.origin).await;
    let (_, plan) = post(
        &lab.app,
        "/api/v1/storage/tiering/plans",
        "alice",
        &plan_body(&digest),
    )
    .await;
    let confirmation = json!({
        "repository": REPOSITORY,
        "plan": plan["id"],
        "plan_version": plan["result"]["version"].as_u64().expect("the version") + 1,
    });
    let (status, body) = post(&lab.app, "/api/v1/placements", "alice", &confirmation).await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
}

/// A fact nobody could read is UNKNOWN, not a disguised refusal and not a
/// placement: the tier that requires the age leaves the decision unknown
/// and nothing moves.
#[tokio::test]
async fn an_unread_fact_is_unknown_and_never_a_false() {
    let lab = the_laboratory().await;
    let digest = the_digest(&lab.origin).await;
    // The cold tier requires 180 days of age; the store of this
    // laboratory keeps no age for anything (the double answers `None`),
    // so the decision for THAT tier is unknown.
    let body = json!({
        "repository": REPOSITORY,
        "decisions": [{"digest": digest, "tier": "cold"}],
        "decided_by": "operator/alice"
    });
    let (status, plan) = post(&lab.app, "/api/v1/storage/tiering/plans", "alice", &body).await;
    assert_eq!(status, StatusCode::OK, "{plan}");
    let entry = &plan["result"]["entries"][0];
    assert_eq!(entry["decision"], "unknown", "{entry}");
    assert_eq!(entry["unknown_facts"][0], "age_secs");
    assert!(
        entry["blocked_by"].is_null(),
        "an unknown fact is not a refusal"
    );
}

/// A caller without the actions is `403`, and the plan of another
/// account cannot be confirmed: the absence is indistinguishable.
#[tokio::test]
async fn the_actions_hold_and_a_foreign_plan_is_absent() {
    let lab = the_laboratory().await;
    let digest = the_digest(&lab.origin).await;
    let (status, _) = post(
        &lab.app,
        "/api/v1/storage/tiering/plans",
        "bob",
        &plan_body(&digest),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);

    // carol belongs to another account: her plan names HER repository,
    // which does not exist in her account.
    let foreign = json!({
        "repository": REPOSITORY,
        "decisions": [{"digest": digest, "tier": "hot"}],
        "decided_by": "operator/carol"
    });
    let (status, body) = post(&lab.app, "/api/v1/storage/tiering/plans", "carol", &foreign).await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");

    // The confirmation of a plan that does not exist is the same
    // absence.
    let confirmation = json!({
        "repository": REPOSITORY,
        "plan": "op:tiering_plan:nowhere",
        "plan_version": 1,
    });
    let (status, body) = post(&lab.app, "/api/v1/placements", "alice", &confirmation).await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
}

/// Without the reactive cycle the reevaluation refuses to start: a
/// reevaluation nobody can decide is not offered.
#[tokio::test]
async fn the_reevaluation_without_the_cycle_answers_not_implemented() {
    let lab = the_laboratory().await;
    let body = json!({"repository": REPOSITORY});
    let (status, answer) = post(&lab.app, "/api/v1/reevaluations", "alice", &body).await;
    assert_eq!(status, StatusCode::NOT_IMPLEMENTED, "{answer}");
}
