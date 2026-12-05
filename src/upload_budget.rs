//! Global memory and concurrency budgets for package uploads (npm and PyPI).
//!
//! Package registries receive large client uploads over two very different
//! wire formats:
//!
//! - **PyPI** (`multipart/form-data`): streams the distribution file straight
//!   into CAS staging (`BlobWriteSession`), so its in-process RAM footprint is
//!   bounded by its metadata fields plus a small streaming buffer, independent
//!   of artifact size.
//! - **npm** (`application/json` with base64 `_attachments`): carries the
//!   tarball encoded inside a JSON object where keys may arrive in any order.
//!   Even with zero-copy borrowed base64 decoding, one upload temporarily holds
//!   both the wire body and the decoded tarball in RAM before writing to CAS.
//!
//! Without a process-wide budget, concurrent uploads can multiply peak RSS
//! without bound. [`UploadBudget`] enforces:
//!
//! 1. **Per-request separation** between metadata bytes (`max_metadata_bytes`)
//!    and decoded artifact bytes (`max_payload_bytes`).
//! 2. **Global concurrency slots** (`max_concurrent_uploads`) and **global
//!    in-flight byte permits** (`max_in_flight_bytes`) backed by FIFO-fair
//!    Tokio semaphores.
//! 3. **Deadlock-free single-phase acquisition**: every request acquires its
//!    concurrency slot and its peak byte reservation up front in one fixed
//!    order (`slots` then `bytes`) and never re-acquires while holding permits.
//! 4. **Bounded backpressure and fail-closed rejection**: waiting past
//!    `acquire_timeout` fails closed with [`UploadBudgetRefusal::Saturated`]
//!    (`503 Service Unavailable` + `Retry-After`). A single request whose
//!    minimum need exceeds the entire global budget fails immediately with
//!    [`UploadBudgetRefusal::ExceedsBudget`] (`413 Payload Too Large`).
//! 5. **RAII cleanup**: dropping an [`UploadLease`] on completion, error,
//!    panic, or client cancellation immediately returns all held permits, and
//!    [`UploadLease::release_bytes`] lets handlers shrink their reservation as
//!    intermediate buffers are freed.

use std::sync::Arc;
use std::time::{Duration, Instant};

use tokio::sync::{OwnedSemaphorePermit, Semaphore};

/// Default per-request metadata cap: 256 KiB.
pub const DEFAULT_MAX_METADATA_BYTES: usize = 256 * 1024;

/// Default global in-flight RAM budget across concurrent uploads: 128 MiB.
///
/// Accommodates a single 50 MiB npm upload under `config/dgraph.toml` (~117 MiB
/// peak wire + decoded) while strictly bounding concurrent burst RSS.
pub const DEFAULT_MAX_IN_FLIGHT_BYTES: usize = 128 * 1024 * 1024;

/// Default maximum number of concurrent npm/PyPI upload requests in flight.
pub const DEFAULT_MAX_CONCURRENT_UPLOADS: usize = 16;

/// Default backpressure wait window before failing closed: 5 seconds.
pub const DEFAULT_ACQUIRE_TIMEOUT_MS: u64 = 5_000;

/// Default `Retry-After` hint, in seconds, when the global budget is saturated.
pub const DEFAULT_RETRY_AFTER_SECS: u64 = 1;

/// Transport slack for PyPI multipart boundaries and MIME headers on top of
/// `max_payload_bytes + max_metadata_bytes`.
pub const PYPI_ENVELOPE_SLACK: usize = 64 * 1024;

/// JSON framing slack for npm publish envelopes (`_attachments` wrapper keys
/// and punctuation) on top of `base64(max_payload_bytes) + max_metadata_bytes`.
pub const NPM_ENVELOPE_SLACK: usize = 1024;

/// Validated runtime limits of an [`UploadBudget`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UploadBudgetLimits {
    /// Maximum metadata bytes per upload request.
    pub max_metadata_bytes: usize,
    /// Maximum decoded artifact payload bytes per upload request.
    pub max_payload_bytes: usize,
    /// Maximum global in-flight RAM bytes across concurrent uploads.
    pub max_in_flight_bytes: usize,
    /// Maximum concurrent npm/PyPI uploads in flight across the deployment.
    pub max_concurrent_uploads: usize,
    /// Backpressure wait window before failing closed (`Duration::ZERO` = try-acquire).
    pub acquire_timeout: Duration,
    /// `Retry-After` seconds advertised on saturation.
    pub retry_after_secs: u64,
}

impl UploadBudgetLimits {
    /// Default limits for a given server `max_body_size`.
    pub fn for_body_limit(max_body_size: usize) -> Self {
        let max_payload_bytes = max_body_size.max(1);
        Self {
            max_metadata_bytes: DEFAULT_MAX_METADATA_BYTES,
            max_payload_bytes,
            max_in_flight_bytes: DEFAULT_MAX_IN_FLIGHT_BYTES,
            max_concurrent_uploads: DEFAULT_MAX_CONCURRENT_UPLOADS,
            acquire_timeout: Duration::from_millis(DEFAULT_ACQUIRE_TIMEOUT_MS),
            retry_after_secs: DEFAULT_RETRY_AFTER_SECS,
        }
    }
}

/// Why the global upload budget refused admission.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UploadBudgetRefusal {
    /// A single request requires more memory than the entire configured global
    /// budget; retrying cannot make it fit (`413 Payload Too Large`).
    ExceedsBudget,
    /// Global concurrency or memory budget stayed exhausted past the
    /// backpressure wait window (`503 Service Unavailable` + `Retry-After`).
    Saturated { retry_after_secs: u64 },
}

impl std::fmt::Display for UploadBudgetRefusal {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::ExceedsBudget => {
                formatter.write_str("the upload exceeds the server's in-flight memory budget")
            }
            Self::Saturated { .. } => {
                formatter.write_str("the upload capacity is temporarily saturated; retry later")
            }
        }
    }
}

impl std::error::Error for UploadBudgetRefusal {}

/// Shared process-wide upload memory and concurrency gate.
#[derive(Debug, Clone)]
pub struct UploadBudget {
    limits: UploadBudgetLimits,
    slots: Arc<Semaphore>,
    bytes: Arc<Semaphore>,
}

impl UploadBudget {
    /// Creates a new budget enforcing `limits`.
    ///
    /// # Panics
    ///
    /// Panics if `max_concurrent_uploads == 0`, `max_in_flight_bytes == 0`, or
    /// `max_in_flight_bytes > u32::MAX as usize`. All configurations validated
    /// through [`crate::config::UploadBudgetConfig::validate`] uphold these
    /// invariants.
    pub fn new(limits: UploadBudgetLimits) -> Self {
        assert!(
            limits.max_concurrent_uploads > 0,
            "max_concurrent_uploads must be greater than zero"
        );
        assert!(
            limits.max_in_flight_bytes > 0 && limits.max_in_flight_bytes <= u32::MAX as usize,
            "max_in_flight_bytes must be between 1 and u32::MAX"
        );
        Self {
            slots: Arc::new(Semaphore::new(limits.max_concurrent_uploads)),
            bytes: Arc::new(Semaphore::new(limits.max_in_flight_bytes)),
            limits,
        }
    }

    /// Default budget anchored to `max_body_size`.
    pub fn for_body_limit(max_body_size: usize) -> Self {
        Self::new(UploadBudgetLimits::for_body_limit(max_body_size))
    }

    /// Returns a copy of this budget with `max_payload_bytes` adjusted to `limit`.
    ///
    /// Used when tests adjust `AppState::with_body_limit` without configuring a
    /// separate `UploadBudgetConfig`.
    pub fn with_payload_limit(&self, limit: usize) -> Self {
        let mut limits = self.limits.clone();
        limits.max_payload_bytes = limit.max(1);
        Self::new(limits)
    }

    /// The validated limits of this budget.
    pub fn limits(&self) -> &UploadBudgetLimits {
        &self.limits
    }

    /// Per-request cap on metadata bytes.
    pub fn max_metadata_bytes(&self) -> usize {
        self.limits.max_metadata_bytes
    }

    /// Per-request cap on decoded artifact payload bytes.
    pub fn max_payload_bytes(&self) -> usize {
        self.limits.max_payload_bytes
    }

    /// Global in-flight RAM cap, in bytes.
    pub fn max_in_flight_bytes(&self) -> usize {
        self.limits.max_in_flight_bytes
    }

    /// Currently available global byte permits (for tests and diagnostics).
    pub fn available_bytes(&self) -> usize {
        self.bytes.available_permits()
    }

    /// Currently available global concurrency slots (for tests and diagnostics).
    pub fn available_slots(&self) -> usize {
        self.slots.available_permits()
    }

    /// Transport body limit for the PyPI multipart route (`DefaultBodyLimit`).
    pub fn pypi_transport_limit(&self) -> usize {
        self.limits
            .max_payload_bytes
            .saturating_add(self.limits.max_metadata_bytes)
            .saturating_add(PYPI_ENVELOPE_SLACK)
    }

    /// RAM reservation for a streaming PyPI upload.
    ///
    /// Because the distribution file is streamed directly into CAS staging,
    /// RAM usage is bounded by `max_metadata_bytes`, not the artifact size.
    pub fn pypi_memory_need(&self, content_length: Option<usize>) -> usize {
        let ceiling = self
            .limits
            .max_metadata_bytes
            .min(self.limits.max_in_flight_bytes);
        match content_length {
            Some(length) => length.max(1).min(ceiling),
            None => ceiling,
        }
    }

    /// Maximum standard base64 character length for `max_payload_bytes`.
    pub fn npm_max_base64_len(&self) -> usize {
        self.limits.max_payload_bytes.div_ceil(3).saturating_mul(4)
    }

    /// Maximum HTTP wire body size accepted by `PUT /npm/{repo}/{name}`.
    pub fn npm_wire_limit(&self) -> usize {
        self.npm_max_base64_len()
            .saturating_add(self.limits.max_metadata_bytes)
            .saturating_add(NPM_ENVELOPE_SLACK)
    }

    /// Peak RAM estimate for an npm publish body of `wire_bytes`.
    ///
    /// With zero-copy borrowed base64 decoding (`visit_borrowed_str`), peak RAM
    /// during parsing is the raw wire buffer (`wire_bytes`) plus the decoded
    /// tarball (`<= min(max_payload_bytes, floor(wire_bytes * 3 / 4) + 3)`),
    /// without allocating a second copy of the base64 string.
    pub fn npm_peak_memory_estimate(&self, wire_bytes: usize) -> usize {
        let decoded_upper = (wire_bytes / 4)
            .saturating_mul(3)
            .saturating_add(3)
            .min(self.limits.max_payload_bytes);
        wire_bytes.saturating_add(decoded_upper)
    }

    /// Acquires one concurrency slot and `bytes_needed` memory permits in strict
    /// deadlock-free order (`slots` then `bytes`).
    pub async fn acquire(&self, bytes_needed: usize) -> Result<UploadLease, UploadBudgetRefusal> {
        if bytes_needed > self.limits.max_in_flight_bytes {
            return Err(UploadBudgetRefusal::ExceedsBudget);
        }
        let permits =
            u32::try_from(bytes_needed).map_err(|_| UploadBudgetRefusal::ExceedsBudget)?;
        let retry_after_secs = self.limits.retry_after_secs;

        if self.limits.acquire_timeout.is_zero() {
            let slot = Arc::clone(&self.slots)
                .try_acquire_owned()
                .map_err(|_| UploadBudgetRefusal::Saturated { retry_after_secs })?;
            let bytes = if permits > 0 {
                let permit = Arc::clone(&self.bytes)
                    .try_acquire_many_owned(permits)
                    .map_err(|_| UploadBudgetRefusal::Saturated { retry_after_secs })?;
                Some(permit)
            } else {
                None
            };
            return Ok(UploadLease { _slot: slot, bytes });
        }

        let deadline = Instant::now() + self.limits.acquire_timeout;
        let slot =
            acquire_with_deadline(Arc::clone(&self.slots), 1, deadline, retry_after_secs).await?;
        let bytes = if permits > 0 {
            let permit =
                acquire_with_deadline(Arc::clone(&self.bytes), permits, deadline, retry_after_secs)
                    .await?;
            Some(permit)
        } else {
            None
        };
        Ok(UploadLease { _slot: slot, bytes })
    }
}

async fn acquire_with_deadline(
    semaphore: Arc<Semaphore>,
    permits: u32,
    deadline: Instant,
    retry_after_secs: u64,
) -> Result<OwnedSemaphorePermit, UploadBudgetRefusal> {
    let remaining = deadline.saturating_duration_since(Instant::now());
    if remaining.is_zero() {
        return semaphore
            .try_acquire_many_owned(permits)
            .map_err(|_| UploadBudgetRefusal::Saturated { retry_after_secs });
    }
    match tokio::time::timeout(remaining, semaphore.acquire_many_owned(permits)).await {
        Ok(Ok(permit)) => Ok(permit),
        Ok(Err(_)) | Err(_) => Err(UploadBudgetRefusal::Saturated { retry_after_secs }),
    }
}

/// RAII reservation of one upload concurrency slot and a slice of global RAM.
///
/// Dropping the lease (on normal exit, error, panic, or mid-flight future
/// cancellation) immediately returns both the concurrency slot and every
/// remaining byte permit.
#[derive(Debug)]
pub struct UploadLease {
    _slot: OwnedSemaphorePermit,
    bytes: Option<OwnedSemaphorePermit>,
}

impl UploadLease {
    /// Bytes currently reserved by this lease.
    pub fn reserved_bytes(&self) -> usize {
        self.bytes
            .as_ref()
            .map_or(0, OwnedSemaphorePermit::num_permits)
    }

    /// Releases `amount` bytes back to the global budget early, waking waiting
    /// uploads as soon as an intermediate buffer is dropped.
    pub fn release_bytes(&mut self, amount: usize) {
        if amount == 0 {
            return;
        }
        let Some(permit) = self.bytes.as_mut() else {
            return;
        };
        let held = permit.num_permits();
        if amount >= held {
            self.bytes = None;
        } else if let Some(released) = permit.split(amount) {
            drop(released);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tight_budget(max_in_flight_bytes: usize, max_concurrent_uploads: usize) -> UploadBudget {
        UploadBudget::new(UploadBudgetLimits {
            max_metadata_bytes: 1024,
            max_payload_bytes: 4096,
            max_in_flight_bytes,
            max_concurrent_uploads,
            acquire_timeout: Duration::ZERO,
            retry_after_secs: 2,
        })
    }

    #[tokio::test]
    async fn single_request_above_global_budget_fails_immediately_with_exceeds_budget() {
        let budget = UploadBudget::new(UploadBudgetLimits {
            max_metadata_bytes: 1024,
            max_payload_bytes: 4096,
            max_in_flight_bytes: 2048,
            max_concurrent_uploads: 4,
            acquire_timeout: Duration::from_secs(30),
            retry_after_secs: 1,
        });
        let start = Instant::now();
        let err = budget.acquire(4096).await.expect_err("must reject");
        assert_eq!(err, UploadBudgetRefusal::ExceedsBudget);
        assert!(
            start.elapsed() < Duration::from_secs(1),
            "must fail fast without waiting on the semaphore"
        );
        assert_eq!(budget.available_bytes(), 2048);
        assert_eq!(budget.available_slots(), 4);
    }

    #[tokio::test]
    async fn byte_and_slot_saturation_fail_closed_and_release_on_drop() {
        let budget = tight_budget(1000, 2);
        let mut first = budget.acquire(700).await.expect("first fits");
        assert_eq!(budget.available_bytes(), 300);
        assert_eq!(budget.available_slots(), 1);

        // Second needs 500 > 300 available: saturated, and must not leak slot.
        let err = budget.acquire(500).await.expect_err("bytes saturated");
        assert_eq!(
            err,
            UploadBudgetRefusal::Saturated {
                retry_after_secs: 2
            }
        );
        assert_eq!(budget.available_bytes(), 300);
        assert_eq!(budget.available_slots(), 1);

        // Partial early release frees 400 bytes -> 700 available.
        first.release_bytes(400);
        assert_eq!(first.reserved_bytes(), 300);
        assert_eq!(budget.available_bytes(), 700);

        let second = budget.acquire(500).await.expect("now fits");
        assert_eq!(budget.available_bytes(), 200);
        assert_eq!(budget.available_slots(), 0);

        // Third hits concurrency slot cap even though 200 bytes remain.
        let err = budget.acquire(100).await.expect_err("slots saturated");
        assert_eq!(
            err,
            UploadBudgetRefusal::Saturated {
                retry_after_secs: 2
            }
        );

        drop(first);
        drop(second);
        assert_eq!(budget.available_bytes(), 1000);
        assert_eq!(budget.available_slots(), 2);
    }

    #[tokio::test]
    async fn backpressure_waits_and_admits_once_prior_lease_releases() {
        let budget = Arc::new(UploadBudget::new(UploadBudgetLimits {
            max_metadata_bytes: 1024,
            max_payload_bytes: 4096,
            max_in_flight_bytes: 1000,
            max_concurrent_uploads: 4,
            acquire_timeout: Duration::from_secs(2),
            retry_after_secs: 1,
        }));
        let held = budget.acquire(800).await.expect("initial");
        let waiter_budget = Arc::clone(&budget);
        let waiter = tokio::spawn(async move { waiter_budget.acquire(800).await });

        tokio::time::sleep(Duration::from_millis(50)).await;
        drop(held);

        let admitted = waiter
            .await
            .expect("task joined")
            .expect("admitted after release");
        assert_eq!(admitted.reserved_bytes(), 800);
        drop(admitted);
        assert_eq!(budget.available_bytes(), 1000);
        assert_eq!(budget.available_slots(), 4);
    }

    #[tokio::test]
    async fn cancelled_waiter_returns_slot_without_leaking() {
        let budget = Arc::new(UploadBudget::new(UploadBudgetLimits {
            max_metadata_bytes: 1024,
            max_payload_bytes: 4096,
            max_in_flight_bytes: 1000,
            max_concurrent_uploads: 2,
            acquire_timeout: Duration::from_secs(10),
            retry_after_secs: 1,
        }));
        let held = budget.acquire(900).await.expect("initial");
        let waiter_budget = Arc::clone(&budget);
        let handle = tokio::spawn(async move { waiter_budget.acquire(500).await });

        tokio::time::sleep(Duration::from_millis(40)).await;
        // Waiter acquired slot #2 and is blocked waiting on bytes.
        handle.abort();
        let _ = handle.await;

        assert_eq!(
            budget.available_slots(),
            1,
            "cancelled waiter released slot"
        );
        assert_eq!(budget.available_bytes(), 100);
        drop(held);
        assert_eq!(budget.available_slots(), 2);
        assert_eq!(budget.available_bytes(), 1000);
    }
}

#[cfg(test)]
pub(crate) mod test_support {
    use std::collections::HashMap;
    use std::sync::{Arc, Mutex};

    use async_trait::async_trait;
    use axum::Router;
    use chrono::Utc;
    use hodei_authz::{
        AccountId, AuthenticationError, AuthorizationOutcome, AuthorizationRequest, Credentials,
        PrincipalAuthenticator, PrincipalClaims, PrincipalId,
    };
    use hodei_catalog::{
        AssetDeletion, AssetDisposition, AssetRecord, BlobReference, CatalogError, CatalogReader,
        CatalogWriter, DigestScope, MutableTag, PackageCoordinates, PackageVersion, Precondition,
        Publication, PublishOutcome, ReferrerRecord, RepositoryConfig, RepositoryDescriptor,
        RepositoryFormat, RepositoryMode, TrustState,
    };
    use hodei_evidence::ContentDigest;
    use hodei_hub::blob::FileBlobStore;
    use hodei_policies::build_schema::error::BuildSchemaError;
    use hodei_policies::build_schema::ports::SchemaStoragePort;
    use kernel::Hrn;
    use tempfile::TempDir;

    use crate::app_state::AppState;
    use crate::authorization::AuthorizerPort;
    use crate::composition_root::CompositionRoot;
    use crate::config::AppConfig;
    use crate::quota::QuotaLimits;
    use crate::router::build_router;
    use crate::upload_budget::{UploadBudget, UploadBudgetLimits};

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
            _hrn: &Hrn,
        ) -> Result<
            hodei_iam::features::get_policy::dto::PolicyView,
            hodei_iam::features::get_policy::error::GetPolicyError,
        > {
            Err(
                hodei_iam::features::get_policy::error::GetPolicyError::PolicyNotFound(
                    "stub".into(),
                ),
            )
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
            _principal_hrn: &Hrn,
        ) -> Result<
            kernel::domain::policy::HodeiPolicySet,
            hodei_iam::features::evaluate_iam_policies::ports::PolicyFinderError,
        > {
            Ok(kernel::domain::policy::HodeiPolicySet::new(Vec::new()))
        }
    }

    struct PermitAllAuthorizer;
    impl AuthorizerPort for PermitAllAuthorizer {
        fn authorize(&self, _request: &AuthorizationRequest) -> AuthorizationOutcome {
            AuthorizationOutcome::Permit
        }
    }

    struct StaticAuthenticator;
    #[async_trait]
    impl PrincipalAuthenticator for StaticAuthenticator {
        async fn authenticate(
            &self,
            _credentials: &Credentials,
        ) -> Result<PrincipalClaims, AuthenticationError> {
            Ok(PrincipalClaims::new(
                PrincipalId::new("hrn:hodei:iam::acme:User/alice").unwrap(),
                AccountId::new("acme").unwrap(),
            ))
        }
    }

    #[derive(Default)]
    struct CatalogState {
        repos: HashMap<(String, String), RepositoryDescriptor>,
        assets: HashMap<(String, String, String), AssetRecord>,
    }

    #[derive(Default)]
    pub(crate) struct InMemoryCatalog {
        state: Mutex<CatalogState>,
    }

    impl InMemoryCatalog {
        pub(crate) fn add_repository(
            &self,
            account: &str,
            repo_key: &str,
            format: RepositoryFormat,
            settings: serde_json::Value,
        ) {
            let now = Utc::now();
            let descriptor = RepositoryDescriptor {
                repo_key: repo_key.to_string(),
                account: account.to_string(),
                hrn: Hrn::from_string(&format!(
                    "hrn:hodei:artifacts:eu:{account}:repository/{repo_key}"
                ))
                .expect("valid hrn"),
                format,
                mode: RepositoryMode::Hosted,
                config: RepositoryConfig {
                    version: 1,
                    digest_scope: DigestScope::Global,
                    config_settings: settings,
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

        pub(crate) fn asset_count(&self) -> usize {
            self.state.lock().unwrap().assets.len()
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

    pub(crate) struct UploadTestHarness {
        pub(crate) router: Router,
        pub(crate) state: AppState,
        pub(crate) catalog: Arc<InMemoryCatalog>,
        pub(crate) store: Arc<FileBlobStore>,
        pub(crate) _dir: TempDir,
    }

    impl UploadTestHarness {
        pub(crate) fn new(
            format: RepositoryFormat,
            repo_key: &str,
            repo_settings: serde_json::Value,
            budget_limits: UploadBudgetLimits,
            quota_limits: QuotaLimits,
        ) -> Self {
            Self::new_wired(
                format,
                repo_key,
                repo_settings,
                budget_limits,
                quota_limits,
                |state| state,
            )
        }

        /// The harness with an extra wiring step applied to the state before
        /// the router is built. It lets a suite mount what the production
        /// composition roots mount and the plain harness does not carry
        /// (a proxy plane, a decorated content store), keeping every other
        /// stub identical.
        pub(crate) fn new_wired(
            format: RepositoryFormat,
            repo_key: &str,
            repo_settings: serde_json::Value,
            budget_limits: UploadBudgetLimits,
            quota_limits: QuotaLimits,
            wiring: impl FnOnce(AppState) -> AppState,
        ) -> Self {
            let dir = tempfile::tempdir().expect("tempdir");
            let store = Arc::new(FileBlobStore::new(dir.path().join("cas")).expect("cas store"));
            let catalog = Arc::new(InMemoryCatalog::default());
            catalog.add_repository("acme", repo_key, format, repo_settings);

            let root = CompositionRoot::production(
                Arc::new(StubSchemaStorage),
                Arc::new(StubPolicyAdapter),
            );
            let max_body = budget_limits.max_payload_bytes;
            let state = AppState::from_composition_root("test".to_string(), root)
                .with_authorization(Arc::new(PermitAllAuthorizer))
                .with_authenticator(Arc::new(StaticAuthenticator))
                .with_catalog(catalog.clone(), catalog.clone())
                .with_content_store(store.clone())
                .with_body_limit(max_body)
                .with_upload_budget(UploadBudget::new(budget_limits))
                .with_quota(quota_limits);
            let state = wiring(state);

            let mut config = AppConfig::default();
            config.security.raw_api_enabled = true;
            config.server.max_body_size = max_body;
            config.server.request_timeout_secs = 30;
            let router = build_router(state.clone(), &config);

            Self {
                router,
                state,
                catalog,
                store,
                _dir: dir,
            }
        }
    }
}
