//! Effective authorization wiring for Artifacts (embedded and remote).
//!
//! This module wires the canonical `hodei-authz` 0.1.4 contract into the
//! real gate. The revision/permit/guarantee types come from its
//! `effective` module and the remote adapter types from its `remote`
//! module (behind the real `hvp` feature); both are re-exported here so
//! Artifacts names one contract:
//!
//! - [`EffectiveRevision`] names the written/published/effective lifecycle
//!   of a policy change. Removing a permission publishes a new revision
//!   whose evaluation no longer permits, so the same request that was
//!   allowed denies after retirement.
//! - [`Permit`] binds an outcome to account, resource HRN and generation,
//!   action and effective revision. [`AuthorizeResourceUseCase`] re-verifies
//!   the binding at the moment of acting instead of trusting a past allow.
//! - [`GuaranteedAuthorizer`] applies the mandatory guarantees
//!   (caller, account scope, resource generation/binding, freshness,
//!   revocation, policy revision) computed from trusted sources only.
//!   In production bootstrap it wraps the Cedar `Authorizer` directly
//!   (through [`crate::authorization::SharedAuthorizer`]); the invoking
//!   client contributes none of those facts: the use-case entry points
//!   take no caller attributes and no store choice.
//! - [`RemoteAuthorizationPort`] is the canonical `hvp` adapter behind
//!   the common `hodei_authz::AuthorizationPort`, generic over its
//!   transport: deadline enforced, transport failures mapped to
//!   blocking `Indeterminate`, no fallback to a local or stale decision.
//!   The real gRPC transport lives with the HVP SDKs; until that
//!   repository is wired in, the profile gate refuses to boot in `grpc`
//!   mode rather than pretending (see [`profile_gate`]).
//! - [`MutationLedger`] keeps retriable mutations in process memory:
//!   one stored result per idempotency key at an expected revision,
//!   with the audit record appended under the same lock as the mutation
//!   itself. That state does not survive a restart; real durability
//!   (and cross-replica exactly-once) is pending the proprietary-store
//!   (Dgraph) adapter, as the delivery doc states.

use std::collections::HashMap;
use std::sync::Mutex;

use thiserror::Error;

use hodei_authz::hodei_hrn::Hrn;
use hodei_authz::{
    ActionId, AuthorizationOutcome, AuthorizationPort, AuthorizationRequest,
    DataAuthorityPlacement, DeploymentManager, ExecutionProfile, FreshnessPolicy,
    IndeterminateReason, ResourceRef, SecurityConfig, StartupValidationError,
};

use crate::authorization::AuthorizeResourceUseCase;

/// Canonical effective-authorization types from `hodei-authz` 0.1.4,
/// re-exported so Artifacts wiring names the published contract instead
/// of a local mirror. `GuaranteedAuthorizer` wraps a canonical
/// `Authorizer`; `RemoteAuthorizationPort` is generic over its
/// `AuthorizationTransport` (`new(transport, deadline)`).
pub use hodei_authz::effective::mandatory_failures;
pub use hodei_authz::{
    AuthorizationTransport, EffectiveRevision, EffectiveRevisionError, GuaranteeContext,
    GuaranteedAuthorizer, Permit, PermitError, RawDecision, RemoteAuthorizationPort,
    TransportError,
};

/// Build the `hodei-authz` security configuration for an Artifacts
/// authorization mode and run the startup gate against this binary.
///
/// `None` and `"embedded"` are the in-process profile (local store,
/// authoritative freshness). `"grpc"` is the remote-service profile
/// (central authority, bounded freshness): it passes only when the
/// binary was compiled with the `hvp` capability. `"snapshot"` and any
/// other value are rejected as unsupported instead of being interpreted
/// loosely. A profile whose capability is missing fails here, at
/// startup, never by degrading to another engine.
pub fn profile_gate(mode: Option<&str>) -> Result<SecurityConfig, ProfileGateError> {
    let config = match mode {
        None | Some("embedded") => SecurityConfig::new(
            ExecutionProfile::Embedded,
            DataAuthorityPlacement::LocalStore,
            DeploymentManager::Direct,
            FreshnessPolicy::authoritative(),
        ),
        Some("grpc") => SecurityConfig::new(
            ExecutionProfile::RemoteService,
            DataAuthorityPlacement::CentralService,
            DeploymentManager::HelmOrGitOps,
            FreshnessPolicy::bounded(hodei_authz::FreshnessProfile::CentralService, 30)
                .map_err(|error| ProfileGateError::Startup(error.to_string()))?,
        ),
        Some(other) => return Err(ProfileGateError::UnsupportedMode(other.to_string())),
    }
    .map_err(|error| ProfileGateError::Startup(error.to_string()))?;
    config
        .validate_for_startup()
        .map_err(ProfileGateError::StartupValidation)?;
    Ok(config)
}

/// Why the configured authorization profile cannot start this binary.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
#[non_exhaustive]
pub enum ProfileGateError {
    #[error("unsupported authorization execution mode {0:?}: declare embedded or grpc")]
    UnsupportedMode(String),
    #[error("authorization profile gate failed: {0}")]
    Startup(String),
    #[error(transparent)]
    StartupValidation(#[from] StartupValidationError),
}

impl AuthorizeResourceUseCase {
    /// Authorize and bind the outcome to `permit`, re-verified against the
    /// operation being performed now. A permit issued for another account,
    /// resource/generation, action or effective revision blocks as
    /// `Indeterminate` before the engine is consulted.
    pub fn execute_bound(
        &self,
        context: hodei_authz::VerifiedContext,
        action: ActionId,
        resource: ResourceRef,
        permit: &Permit,
        current_effective: EffectiveRevision,
    ) -> AuthorizationOutcome {
        let account = context.account().clone();
        if let Err(error) = permit.verify_at_use(&account, &resource, &action, current_effective) {
            return AuthorizationOutcome::indeterminate(IndeterminateReason::Other(
                error.to_string(),
            ));
        }
        self.execute(context, action, resource)
    }

    /// Async entry point over a [`AuthorizationPort`] (embedded port or
    /// remote adapter). Applies the same account/partition scope checks
    /// as [`Self::execute`] before asking the port; a transport failure
    /// surfaces as the port's blocking `Indeterminate`, never as a local
    /// decision.
    pub async fn execute_async(
        &self,
        context: hodei_authz::VerifiedContext,
        action: ActionId,
        resource: ResourceRef,
        port: &dyn AuthorizationPort,
    ) -> AuthorizationOutcome {
        let request = AuthorizationRequest::new(context, action, resource);
        let principal_hrn: Hrn = match request.principal().subject().as_str().parse() {
            Ok(hrn) => hrn,
            Err(_) => {
                return AuthorizationOutcome::deny(hodei_authz::DenyReason::ScopeMismatch);
            }
        };
        if !request.is_same_account()
            || principal_hrn.partition() != "hodei"
            || request.resource().hrn().partition() != "hodei"
            || principal_hrn.partition() != request.resource().hrn().partition()
        {
            return AuthorizationOutcome::deny(hodei_authz::DenyReason::ScopeMismatch);
        }
        port.decide(&request).await
    }
}

/// Idempotency key of a retriable mutation, bound by the caller to its
/// account and payload fingerprint at the call site.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct IdempotencyKey(String);

impl IdempotencyKey {
    pub fn new(value: impl Into<String>) -> Result<Self, LedgerError> {
        let value = value.into();
        if value.is_empty() || value.len() > 256 {
            return Err(LedgerError::InvalidKey);
        }
        Ok(Self(value))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// Result of one applied mutation, held in process memory by
/// [`MutationLedger`] (not yet persisted across restarts).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StoredMutation {
    pub key: IdempotencyKey,
    pub result_revision: u64,
    pub result: String,
}

/// One audit record, appended under the same lock as its mutation
/// (in-process atomicity only; see [`MutationLedger`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AuditRecord {
    pub key: IdempotencyKey,
    pub event: String,
    pub result_revision: u64,
}

/// Why a mutation was refused without side effects.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
#[non_exhaustive]
pub enum LedgerError {
    #[error("idempotency key is empty or too long")]
    InvalidKey,
    #[error("expected revision {expected} but the ledger is at {current}")]
    RevisionConflict { expected: u64, current: u64 },
    #[error("idempotency key was already used with a different payload")]
    KeyReuseWithDifferentPayload,
    #[error("mutation failed: {0}")]
    MutationFailed(String),
}

struct LedgerState {
    revision: u64,
    entries: HashMap<String, (String, StoredMutation)>,
    audit: Vec<AuditRecord>,
}

/// One-writer ledger for retriable mutations, in process memory only:
/// each idempotency key lands exactly once at an expected revision
/// within this process, and the audit record required with the mutation
/// is appended under the same lock, so a change and its audit record
/// either both exist in memory or neither does. A retry after a lost
/// response returns the stored result without re-running the mutation;
/// a timeout therefore never duplicates a grant within one process
/// lifetime. Nothing here survives a restart and replicas do not share
/// it: real durability is pending the proprietary-store (Dgraph)
/// adapter, as the delivery doc states.
pub struct MutationLedger {
    state: Mutex<LedgerState>,
}

impl MutationLedger {
    pub fn new() -> Self {
        Self {
            state: Mutex::new(LedgerState {
                revision: 0,
                entries: HashMap::new(),
                audit: Vec::new(),
            }),
        }
    }

    pub fn current_revision(&self) -> u64 {
        self.lock().revision
    }

    pub fn audit_trail(&self) -> Vec<AuditRecord> {
        self.lock().audit.clone()
    }

    /// Apply `mutate` exactly once for `key`.
    ///
    /// `payload_fingerprint` identifies the intended mutation: the same
    /// key with a different fingerprint is refused. `expected_revision`
    /// must equal the ledger revision for a new key. On success the
    /// stored result, the bumped revision and the audit record commit
    /// together in memory; if `mutate` fails, nothing is stored and no
    /// audit is appended. Committing to a durable store is the pending
    /// proprietary-store adapter's job, not this type's.
    pub fn apply(
        &self,
        key: IdempotencyKey,
        payload_fingerprint: &str,
        expected_revision: u64,
        audit_event: &str,
        mutate: impl FnOnce() -> Result<String, String>,
    ) -> Result<StoredMutation, LedgerError> {
        let mut state = self.lock();
        if let Some((fingerprint, stored)) = state.entries.get(key.as_str()) {
            if fingerprint == payload_fingerprint {
                return Ok(stored.clone());
            }
            return Err(LedgerError::KeyReuseWithDifferentPayload);
        }
        if expected_revision != state.revision {
            return Err(LedgerError::RevisionConflict {
                expected: expected_revision,
                current: state.revision,
            });
        }
        let result = mutate().map_err(LedgerError::MutationFailed)?;
        state.revision += 1;
        let stored = StoredMutation {
            key: key.clone(),
            result_revision: state.revision,
            result,
        };
        state.entries.insert(
            key.as_str().to_string(),
            (payload_fingerprint.to_string(), stored.clone()),
        );
        let result_revision = state.revision;
        state.audit.push(AuditRecord {
            key,
            event: audit_event.to_string(),
            result_revision,
        });
        Ok(stored)
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, LedgerState> {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }
}

impl Default for MutationLedger {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::authorization::{AuthorizerPort, CachedAuthorizer, SharedAuthorizer};
    use async_trait::async_trait;
    use cedar_policy::Entities;
    use hodei_authz::cedar::CedarAuthorizer;
    use hodei_authz::hrn_mapper::HrnCedarMapper;
    use hodei_authz::{
        AccountId, AuthenticationError, Authorizer, CallerId, Credentials, DenyReason,
        PolicyRevision, PrincipalAuthenticator, PrincipalClaims, PrincipalId, ResourceGeneration,
        UnverifiedPrincipalInput, VerifiedContext, verify_principal,
    };
    use std::collections::BTreeMap;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::Duration;

    struct TestAuthenticator;

    #[async_trait]
    impl PrincipalAuthenticator for TestAuthenticator {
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

    struct RejectingAuthenticator;

    #[async_trait]
    impl PrincipalAuthenticator for RejectingAuthenticator {
        async fn authenticate(
            &self,
            _credentials: &Credentials,
        ) -> Result<PrincipalClaims, AuthenticationError> {
            Err(AuthenticationError::InvalidCredentials)
        }
    }

    async fn context(caller: Option<&str>) -> VerifiedContext {
        let principal = verify_principal(&TestAuthenticator, &Credentials::bearer("token"))
            .await
            .unwrap();
        let mut context = VerifiedContext::from_principal(principal);
        if let Some(caller) = caller {
            context = context.with_caller(CallerId::new(caller).unwrap());
        }
        context
    }

    fn revision(value: u64) -> PolicyRevision {
        PolicyRevision::new(value).unwrap()
    }

    fn resource() -> ResourceRef {
        let hrn: Hrn = "hrn:hodei:artifacts:eu:acme:repository/releases"
            .parse()
            .unwrap();
        ResourceRef::new(hrn)
            .unwrap()
            .with_generation(ResourceGeneration::new(3).unwrap())
    }

    fn read_action() -> ActionId {
        ActionId::new("artifacts", "ReadRepository").unwrap()
    }

    fn cedar(policy: &str) -> Arc<dyn AuthorizerPort> {
        Arc::new(SharedAuthorizer::new(Arc::new(
            CedarAuthorizer::from_policies_unchecked(
                policy,
                Entities::empty(),
                Arc::new(HrnCedarMapper),
            )
            .unwrap(),
        )))
    }

    const PERMIT_POLICY: &str = r#"permit(
        principal == Iam::User::"hrn:hodei:iam::acme:User/alice",
        action == Artifacts::Action::"ReadRepository",
        resource
    );"#;

    /// Bridges a local [`AuthorizerPort`] stack to the canonical
    /// `Authorizer` so [`GuaranteedAuthorizer`] can wrap it. Test-only:
    /// production bootstrap wraps the Cedar `Authorizer` directly and
    /// holds no decision cache.
    struct AuthorizerPortAdapter(Arc<dyn AuthorizerPort>);

    impl Authorizer for AuthorizerPortAdapter {
        fn decide(&self, request: &AuthorizationRequest) -> AuthorizationOutcome {
            self.0.authorize(request)
        }
    }

    /// Swappable inner evaluator for the retirement test: publishing a
    /// new set goes through the cache's ordered invalidation
    /// (`replace_policies`). That cache is the test-proven path;
    /// production bootstrap wraps `SharedAuthorizer` directly and
    /// retirement propagates by bundle reload/rollout.
    struct SwapAuthorizer {
        current: Mutex<Arc<dyn AuthorizerPort>>,
    }

    impl AuthorizerPort for SwapAuthorizer {
        fn authorize(&self, request: &AuthorizationRequest) -> AuthorizationOutcome {
            self.current
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .clone()
                .authorize(request)
        }
    }

    #[tokio::test]
    async fn assign_permit_retire_deny_on_the_real_gate() {
        let swap = Arc::new(SwapAuthorizer {
            current: Mutex::new(cedar("")),
        });
        let swap_port: Arc<dyn AuthorizerPort> = swap.clone();
        let cached = Arc::new(CachedAuthorizer::new(swap_port, 16));
        let cached_port: Arc<dyn AuthorizerPort> = cached.clone();
        let use_case = AuthorizeResourceUseCase::new(Arc::new(SharedAuthorizer::new(Arc::new(
            GuaranteedAuthorizer::new(Arc::new(AuthorizerPortAdapter(cached_port)), |_| {
                GuaranteeContext::new(FreshnessPolicy::authoritative(), 100, 100)
            }),
        ))));

        let ctx = context(None).await;
        let account = ctx.account().clone();
        let res = resource();
        let act = read_action();
        let rev7 = EffectiveRevision::converged(revision(7));

        // Before assignment the same request denies.
        assert_eq!(
            use_case.execute_bound(
                ctx.clone(),
                act.clone(),
                res.clone(),
                &Permit::issue(account.clone(), &res, act.clone(), rev7),
                rev7
            ),
            AuthorizationOutcome::deny(DenyReason::NoMatchingPolicy)
        );

        // Assign: publish the permitting set (written/published/effective 7).
        let permit = Permit::issue(account.clone(), &res, act.clone(), rev7);
        cached.replace_policies(|| {
            *swap
                .current
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner) = cedar(PERMIT_POLICY);
        });
        assert_eq!(
            use_case.execute_bound(ctx.clone(), act.clone(), res.clone(), &permit, rev7),
            AuthorizationOutcome::Permit
        );

        // Retire: publish the empty set at revision 8. The old permit no
        // longer binds (revision moved) and evaluation itself now denies.
        let rev8 = EffectiveRevision::converged(revision(8));
        cached.replace_policies(|| {
            *swap
                .current
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner) = cedar("");
        });
        assert!(
            !use_case
                .execute_bound(ctx.clone(), act.clone(), res.clone(), &permit, rev8)
                .allows_access(),
            "a superseded permit must not authorize"
        );
        let permit8 = Permit::issue(account, &res, act.clone(), rev8);
        assert_eq!(
            use_case.execute_bound(ctx, act, res, &permit8, rev8),
            AuthorizationOutcome::deny(DenyReason::NoMatchingPolicy),
            "retiring the permission changes the real authorization"
        );
    }

    #[tokio::test]
    async fn permit_for_another_resource_generation_action_or_account_never_authorizes() {
        let use_case = AuthorizeResourceUseCase::new(cedar(PERMIT_POLICY));
        let ctx = context(None).await;
        let account = ctx.account().clone();
        let res = resource();
        let act = read_action();
        let rev = EffectiveRevision::converged(revision(7));
        let permit = Permit::issue(account.clone(), &res, act.clone(), rev);

        let other_hrn: Hrn = "hrn:hodei:artifacts:eu:acme:repository/other"
            .parse()
            .unwrap();
        let other_resource = ResourceRef::new(other_hrn)
            .unwrap()
            .with_generation(ResourceGeneration::new(3).unwrap());
        let recreated = res
            .clone()
            .with_generation(ResourceGeneration::new(4).unwrap());
        let other_action = ActionId::new("artifacts", "PublishRepository").unwrap();

        for (label, resource, action) in [
            ("resource", other_resource, act.clone()),
            ("generation", recreated, act.clone()),
            ("action", res.clone(), other_action),
        ] {
            let outcome = use_case.execute_bound(ctx.clone(), action, resource, &permit, rev);
            assert!(
                matches!(outcome, AuthorizationOutcome::Indeterminate(_)),
                "{label}: expected blocking indeterminate, got {outcome:?}"
            );
            assert!(!outcome.allows_access(), "{label} must not authorize");
        }
        assert_eq!(
            permit.verify_at_use(&AccountId::new("victim").unwrap(), &res, &act, rev),
            Err(PermitError::AccountMismatch)
        );
    }

    #[tokio::test]
    async fn client_cannot_inject_caller_or_attributes() {
        // Decoded-but-unverified input claiming admin groups and an
        // authenticated flag still needs a real authenticator.
        let input = UnverifiedPrincipalInput::new(
            PrincipalId::new("hrn:hodei:iam::acme:User/alice").unwrap(),
            AccountId::new("acme").unwrap(),
        )
        .with_authenticated_flag(true)
        .with_attributes(BTreeMap::from([(
            "role".to_string(),
            hodei_authz::AttributeValue::String("admin".to_string()),
        )]));
        let claims = input.into_claims();
        assert!(
            verify_principal(&RejectingAuthenticator, &Credentials::bearer("token"))
                .await
                .is_err()
        );
        let _ = claims;

        // Even with a permitting engine and a forged admin context
        // attribute on the request, an absent/foreign caller blocks:
        // guarantees come from the trusted provider, not the request.
        let guaranteed = GuaranteedAuthorizer::new(
            Arc::new(AuthorizerPortAdapter(cedar(PERMIT_POLICY))),
            |_| {
                GuaranteeContext::new(FreshnessPolicy::authoritative(), 100, 100)
                    .with_expected_callers(vec![CallerId::new("artifacts-api").unwrap()])
            },
        );

        let principal = verify_principal(&TestAuthenticator, &Credentials::bearer("token"))
            .await
            .unwrap();
        let forged = AuthorizationRequest::new(
            VerifiedContext::from_principal(principal),
            read_action(),
            resource(),
        )
        .with_context_attributes(BTreeMap::from([(
            "role".to_string(),
            hodei_authz::AttributeValue::String("admin".to_string()),
        )]));
        assert_eq!(
            guaranteed.decide(&forged),
            AuthorizationOutcome::indeterminate(IndeterminateReason::MissingContext)
        );

        // The admitted caller passes the same request shape.
        let admitted_ctx = context(Some("artifacts-api")).await;
        let admitted = AuthorizationRequest::new(admitted_ctx, read_action(), resource());
        assert_eq!(guaranteed.decide(&admitted), AuthorizationOutcome::Permit);
    }

    struct ScriptedTransport(RawDecision);

    #[async_trait]
    impl AuthorizationTransport for ScriptedTransport {
        async fn decide(
            &self,
            _request: &AuthorizationRequest,
            _deadline: Duration,
        ) -> Result<RawDecision, TransportError> {
            Ok(self.0.clone())
        }
    }

    struct FailingTransport;

    #[async_trait]
    impl AuthorizationTransport for FailingTransport {
        async fn decide(
            &self,
            _request: &AuthorizationRequest,
            _deadline: Duration,
        ) -> Result<RawDecision, TransportError> {
            Err(TransportError::Unavailable(
                "connection refused".to_string(),
            ))
        }
    }

    struct SlowTransport;

    #[async_trait]
    impl AuthorizationTransport for SlowTransport {
        async fn decide(
            &self,
            _request: &AuthorizationRequest,
            _deadline: Duration,
        ) -> Result<RawDecision, TransportError> {
            tokio::time::sleep(Duration::from_secs(5)).await;
            Ok(RawDecision::Permit)
        }
    }

    #[tokio::test]
    async fn remote_matches_local_contract_and_failures_block() {
        let use_case = AuthorizeResourceUseCase::new(cedar(PERMIT_POLICY));
        let guarantees = |_: &AuthorizationRequest| {
            GuaranteeContext::new(FreshnessPolicy::authoritative(), 100, 100)
        };

        let permitting = RemoteAuthorizationPort::new(
            ScriptedTransport(RawDecision::Permit),
            Duration::from_secs(1),
        )
        .with_guarantees(guarantees);

        // Same inputs, same time: embedded and remote-simulated agree.
        let embedded = use_case.execute(context(None).await, read_action(), resource());
        let remote = use_case
            .execute_async(context(None).await, read_action(), resource(), &permitting)
            .await;
        assert_eq!(embedded, AuthorizationOutcome::Permit);
        assert_eq!(remote, embedded);

        // Transport failure blocks even though local evaluation permits:
        // there is no silent fallback to the embedded decision.
        let failing = RemoteAuthorizationPort::new(FailingTransport, Duration::from_secs(1));
        let outcome = use_case
            .execute_async(context(None).await, read_action(), resource(), &failing)
            .await;
        assert!(matches!(outcome, AuthorizationOutcome::Indeterminate(_)));

        let slow = RemoteAuthorizationPort::new(SlowTransport, Duration::from_millis(50));
        let outcome = use_case
            .execute_async(context(None).await, read_action(), resource(), &slow)
            .await;
        assert!(matches!(outcome, AuthorizationOutcome::Indeterminate(_)));

        let unknown = RemoteAuthorizationPort::new(
            ScriptedTransport(RawDecision::Unknown(42)),
            Duration::from_secs(1),
        );
        assert_eq!(
            use_case
                .execute_async(context(None).await, read_action(), resource(), &unknown)
                .await,
            AuthorizationOutcome::indeterminate(IndeterminateReason::UnrecognizedDecision)
        );
    }

    #[tokio::test]
    async fn timeout_retry_never_duplicates_a_grant_and_audit_is_atomic() {
        let ledger = MutationLedger::new();
        let key = IdempotencyKey::new("acme:grant-1").unwrap();
        let runs = Arc::new(AtomicUsize::new(0));
        let runs_clone = runs.clone();

        let first = ledger
            .apply(
                key.clone(),
                "grant:alice:repo-read",
                0,
                "grant.created",
                move || {
                    runs_clone.fetch_add(1, Ordering::SeqCst);
                    Ok("grant-id-1".to_string())
                },
            )
            .unwrap();
        assert_eq!(first.result_revision, 1);

        // The response was lost (timeout after commit): retrying the same
        // key and payload returns the stored result without re-running.
        let retry_runs = runs.clone();
        let retry = ledger
            .apply(
                key.clone(),
                "grant:alice:repo-read",
                0,
                "grant.created",
                move || {
                    retry_runs.fetch_add(1, Ordering::SeqCst);
                    Ok("grant-id-DUPLICATE".to_string())
                },
            )
            .unwrap();
        assert_eq!(retry, first);
        assert_eq!(runs.load(Ordering::SeqCst), 1, "grant ran exactly once");
        assert_eq!(ledger.audit_trail().len(), 1);

        // Same key, different payload: refused, nothing changes.
        assert_eq!(
            ledger.apply(
                key.clone(),
                "grant:bob:repo-read",
                1,
                "grant.created",
                || Ok("x".to_string())
            ),
            Err(LedgerError::KeyReuseWithDifferentPayload)
        );

        // Stale expected revision on a new key: conflict, no audit.
        assert!(matches!(
            ledger.apply(
                IdempotencyKey::new("acme:grant-2").unwrap(),
                "grant:alice:repo-read",
                0,
                "grant.created",
                || Ok("x".to_string())
            ),
            Err(LedgerError::RevisionConflict { .. })
        ));
        assert_eq!(ledger.audit_trail().len(), 1);

        // A failing mutation stores neither result nor audit.
        assert!(matches!(
            ledger.apply(
                IdempotencyKey::new("acme:grant-3").unwrap(),
                "grant:alice:repo-read",
                1,
                "grant.created",
                || Err("store unavailable".to_string())
            ),
            Err(LedgerError::MutationFailed(_))
        ));
        assert_eq!(ledger.audit_trail().len(), 1);
        assert_eq!(ledger.current_revision(), 1);
    }

    #[test]
    fn profile_gate_maps_modes_and_rejects_snapshot() {
        assert!(profile_gate(None).is_ok());
        assert!(profile_gate(Some("embedded")).is_ok());
        assert_eq!(
            profile_gate(Some("snapshot")),
            Err(ProfileGateError::UnsupportedMode("snapshot".to_string()))
        );
        assert!(matches!(
            profile_gate(Some("bogus")),
            Err(ProfileGateError::UnsupportedMode(_))
        ));
        // The grpc profile passes only with the hvp capability compiled
        // into this binary (bounded_profiles proves the refusal when it
        // is absent); the gate maps it to the remote-service axes.
        let grpc = profile_gate(Some("grpc")).expect("hvp capability compiled");
        assert_eq!(grpc.execution(), ExecutionProfile::RemoteService);
    }
}
