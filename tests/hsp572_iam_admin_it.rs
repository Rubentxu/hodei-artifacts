//! HSP-572: IAM administration modifies real permissions in
//! Artifacts' own gate stack.
//!
//! Proven over the production-shaped stack (`SharedAuthorizer`
//! wrapping the canonical Cedar `Authorizer`, adapted to the
//! common `AuthorizationPort` for the IAM service):
//! - audited one-shot bootstrap creates the first administrator;
//! - create/invite → link → membership assignment flips a real
//!   `ReadRepository` decision Deny → Permit → Deny (retire);
//! - a non-admin mutation is gate-refused without side effects,
//!   with a refused audit event;
//! - idempotent replay returns the same stored result, a stale
//!   expected revision conflicts, and the audit trail lands one
//!   applied event per revision;
//! - suspension cuts link resolution (the port sessions
//!   re-resolve on every validation);
//! - the same administration and decision contract travels over a
//!   simulated remote transport behind `RemoteAuthorizationPort`
//!   (real HVP transport NOT_RUN);
//! - the bootstrap config declaration is all-or-none and requires
//!   the surface enabled; enabled without the trio is rejected;
//! - over the real production router (`build_router` +
//!   `oneshot`): without wired authority the `/iam-admin/*`
//!   routes do not exist (404); wired, a caller without IAM
//!   permissions is refused (403) without mutating.
//!
//! The IAM authority here is the published `hodei-iam` crate's
//! process-local in-memory store, wired through
//! `crate::iam_admin`; physical durability is pending the
//! proprietary-store adapter and is not exercised or claimed.

use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use axum::body::Body;
use axum::http::{Request, StatusCode, header};
use cedar_policy::{Entities, EntityUid};
use hodei_artifacts_api::authorization::{AuthorizerPort, SharedAuthorizer};
use hodei_artifacts_api::composition_root::CompositionRoot;
use hodei_artifacts_api::config::SecurityConfig;
use hodei_artifacts_api::{AppConfig, AppState, build_router};
use hodei_policies::build_schema::error::BuildSchemaError;
use hodei_policies::build_schema::ports::SchemaStoragePort;
use kernel::Hrn;
use tower::ServiceExt;
use hodei_artifacts_api::iam_admin::{
    AdminError, AssignmentTarget, IamAdminService, IamStore, IdempotencyKey, IdentityStatus,
    InMemoryIamStore,
};
use hodei_authn::IdentityLinkResolver;
use hodei_authz::cedar::{CedarAuthorizer, CedarEntityMapper, CedarMappingError};
use hodei_authz::hrn_mapper::HrnCedarMapper;
use hodei_authz::{
    AccountId, ActionId, AuthenticationError, AuthorizationOutcome, AuthorizationPort,
    AuthorizationRequest, Credentials, DenyReason, ExternalIdentity, GroupId, IndeterminateReason,
    PrincipalAuthenticator, PrincipalClaims, PrincipalId, ResourceRef, VerifiedContext,
    VerifiedPrincipal, verify_principal,
};

const ISSUER: &str = "https://idp.example.test";

fn account() -> AccountId {
    AccountId::new("acme").unwrap()
}

fn principal(short: &str) -> PrincipalId {
    PrincipalId::new(format!("hrn:hodei:iam::acme:User/{short}")).unwrap()
}

fn external(short: &str) -> PrincipalId {
    PrincipalId::new(format!("sub-{short}")).unwrap()
}

fn group(name: &str) -> GroupId {
    GroupId::new(name).unwrap()
}

const POLICIES: &str = r#"
permit(principal in Iam::Group::"hrn:hodei:iam::acme:Group/iam-admins", action == Iam::Action::"CreateIdentity", resource);
permit(principal in Iam::Group::"hrn:hodei:iam::acme:Group/iam-admins", action == Iam::Action::"LinkIdentity", resource);
permit(principal in Iam::Group::"hrn:hodei:iam::acme:Group/iam-admins", action == Iam::Action::"SuspendIdentity", resource);
permit(principal in Iam::Group::"hrn:hodei:iam::acme:Group/iam-admins", action == Iam::Action::"ReinstateIdentity", resource);
permit(principal in Iam::Group::"hrn:hodei:iam::acme:Group/iam-admins", action == Iam::Action::"CreateGroup", resource);
permit(principal in Iam::Group::"hrn:hodei:iam::acme:Group/iam-admins", action == Iam::Action::"ManageMembership", resource);
permit(principal in Iam::Group::"hrn:hodei:iam::acme:Group/iam-admins", action == Iam::Action::"AssignPolicy", resource);
permit(principal in Iam::Group::"hrn:hodei:iam::acme:Group/iam-admins", action == Iam::Action::"UnassignPolicy", resource);
permit(principal in Iam::Group::"hrn:hodei:iam::acme:Group/iam-admins", action == Iam::Action::"QueryAudit", resource);
permit(principal in Iam::Group::"hrn:hodei:iam::acme:Group/readers", action == Artifacts::Action::"ReadRepository", resource);
"#;

fn cedar() -> Arc<CedarAuthorizer> {
    Arc::new(
        CedarAuthorizer::from_policies_unchecked(
            POLICIES,
            Entities::empty(),
            Arc::new(HrnCedarMapper),
        )
        .unwrap(),
    )
}

struct ResolverAuthenticator(Arc<IamAdminService>);

#[async_trait]
impl PrincipalAuthenticator for ResolverAuthenticator {
    async fn authenticate(
        &self,
        credentials: &Credentials,
    ) -> Result<PrincipalClaims, AuthenticationError> {
        let Credentials::Bearer(token) = credentials else {
            return Err(AuthenticationError::MissingCredentials);
        };
        let external = ExternalIdentity::new(ISSUER, PrincipalId::new(token.as_str()).unwrap())
            .map_err(|_| AuthenticationError::InvalidCredentials)?;
        let linked = self
            .0
            .resolve_external(&external)
            .ok_or(AuthenticationError::InvalidCredentials)?;
        Ok(PrincipalClaims::new(linked.subject, linked.account)
            .with_groups(linked.groups)
            .with_attributes(linked.attributes)
            .with_external_identity(external))
    }
}

async fn context_for(service: Arc<IamAdminService>, short: &str) -> VerifiedContext {
    let authenticator = ResolverAuthenticator(service);
    VerifiedContext::from_principal(
        verify_principal(&authenticator, &Credentials::bearer(format!("sub-{short}")))
            .await
            .expect("linked identity must authenticate"),
    )
}

fn read_request(context: VerifiedContext) -> AuthorizationRequest {
    let hrn: hodei_authz::hodei_hrn::Hrn = "hrn:hodei:artifacts:eu:acme:repository/releases"
        .parse()
        .unwrap();
    AuthorizationRequest::new(
        context,
        ActionId::new("artifacts", "ReadRepository").unwrap(),
        ResourceRef::new(hrn).unwrap(),
    )
}

fn key(value: &str) -> IdempotencyKey {
    IdempotencyKey::new(value).unwrap()
}

#[tokio::test]
async fn create_assign_permit_retire_deny_on_the_artifacts_gate() {
    let authorizer = cedar();
    let shared: Arc<dyn AuthorizerPort> = Arc::new(SharedAuthorizer::new(authorizer.clone()));
    let service = Arc::new(IamAdminService::new(
        Arc::new(InMemoryIamStore::new()),
        hodei_artifacts_api::iam_admin::authorization_port(shared.clone()),
    ));

    service
        .bootstrap_admin(
            account(),
            principal("root"),
            ISSUER,
            external("root"),
            group("iam-admins"),
        )
        .expect("bootstrap");
    let root = context_for(service.clone(), "root").await;

    service
        .create_identity(
            &root,
            key("bob-create"),
            service.current_revision(),
            principal("bob"),
            IdentityStatus::Invited,
            Default::default(),
        )
        .await
        .expect("invite bob");
    service
        .create_group(
            &root,
            key("readers-create"),
            service.current_revision(),
            group("readers"),
        )
        .await
        .expect("create readers");
    service
        .link_identity(
            &root,
            key("bob-link"),
            service.current_revision(),
            ISSUER,
            external("bob"),
            principal("bob"),
        )
        .await
        .expect("link bob");

    let bob = context_for(service.clone(), "bob").await;
    assert_eq!(
        shared.authorize(&read_request(bob.clone())),
        AuthorizationOutcome::deny(DenyReason::NoMatchingPolicy)
    );

    let assigned = service
        .add_membership(
            &root,
            key("bob-add"),
            service.current_revision(),
            group("readers"),
            principal("bob"),
        )
        .await
        .expect("assign membership");
    let bob = context_for(service.clone(), "bob").await;
    assert_eq!(
        shared.authorize(&read_request(bob.clone())),
        AuthorizationOutcome::Permit,
        "membership must permit on the artifacts gate"
    );

    // Replay + stale revision + non-admin refusal.
    let replayed = service
        .add_membership(
            &root,
            key("bob-add"),
            service.current_revision(),
            group("readers"),
            principal("bob"),
        )
        .await
        .expect("replay");
    assert_eq!(replayed, assigned);
    let stale = service
        .create_group(&root, key("ops"), 0, group("ops"))
        .await;
    assert!(matches!(stale, Err(AdminError::RevisionConflict { .. })));
    let rev_before = service.current_revision();
    let refused = service
        .create_group(&bob, key("bob-ops"), rev_before, group("ops"))
        .await;
    assert!(matches!(refused, Err(AdminError::NotAuthorized { .. })));
    assert_eq!(service.current_revision(), rev_before);

    service
        .assign_policy(
            &root,
            key("bob-assign"),
            service.current_revision(),
            AssignmentTarget::Group(group("readers")),
            "repo-readers",
        )
        .await
        .expect("assign policy attachment");
    // The published crate's service-level `assignments_for` derives
    // the account from a principal identity, so a group target
    // reads through the store port with the account named
    // explicitly (the interim service-level read filtered by
    // target alone). Same recorded attachment, crate semantics.
    assert_eq!(
        service
            .store()
            .assignments_for(&account(), &AssignmentTarget::Group(group("readers")))
            .len(),
        1
    );

    // Retire → deny; suspend → resolver (session port) resolves none.
    service
        .remove_membership(
            &root,
            key("bob-remove"),
            service.current_revision(),
            group("readers"),
            principal("bob"),
        )
        .await
        .expect("remove membership");
    let bob = context_for(service.clone(), "bob").await;
    assert_eq!(
        shared.authorize(&read_request(bob)),
        AuthorizationOutcome::deny(DenyReason::NoMatchingPolicy)
    );

    let resolver: Arc<dyn IdentityLinkResolver> = Arc::new(service.link_resolver());
    let bob_external = ExternalIdentity::new(ISSUER, external("bob")).unwrap();
    assert!(resolver.resolve(&bob_external).await.unwrap().is_some());
    service
        .suspend_identity(
            &root,
            key("bob-suspend"),
            service.current_revision(),
            principal("bob"),
        )
        .await
        .expect("suspend bob");
    assert!(
        resolver.resolve(&bob_external).await.unwrap().is_none(),
        "suspension must cut resolution (the session revocation source)"
    );

    let trail = service.audit_trail();
    assert_eq!(trail[0].event, "BootstrapAdmin");
    let applied: Vec<u64> = trail
        .iter()
        .filter(|event| event.outcome == hodei_artifacts_api::iam_admin::AuditOutcome::Applied)
        .map(|event| event.result_revision)
        .collect();
    assert_eq!(
        applied,
        (1..=service.current_revision()).collect::<Vec<_>>()
    );
}

/// Simulated remote transport (HSP-569 pattern): the Cedar-backed
/// service behind `RemoteAuthorizationPort`. Same authority, same
/// operations, same decisions; real HVP transport NOT_RUN.
struct CedarTransport(Arc<CedarAuthorizer>);

#[async_trait]
impl hodei_authz::AuthorizationTransport for CedarTransport {
    async fn decide(
        &self,
        request: &AuthorizationRequest,
        _deadline: Duration,
    ) -> Result<hodei_authz::RawDecision, hodei_authz::TransportError> {
        use hodei_authz::Authorizer as _;
        Ok(match self.0.decide(request) {
            AuthorizationOutcome::Permit => hodei_authz::RawDecision::Permit,
            AuthorizationOutcome::Deny(reason) => hodei_authz::RawDecision::Deny(reason),
            AuthorizationOutcome::Indeterminate(reason) => {
                return Err(hodei_authz::TransportError::Malformed(format!(
                    "simulated service answered indeterminate: {reason:?}"
                )));
            }
        })
    }
}

#[tokio::test]
async fn remote_port_carries_the_same_administration_in_artifacts() {
    let authorizer = cedar();
    let shared: Arc<dyn AuthorizerPort> = Arc::new(SharedAuthorizer::new(authorizer.clone()));
    let store: Arc<dyn IamStore> = Arc::new(InMemoryIamStore::new());
    let local = Arc::new(IamAdminService::new(
        store.clone(),
        hodei_artifacts_api::iam_admin::authorization_port(shared),
    ));
    let remote_port = Arc::new(hodei_authz::RemoteAuthorizationPort::new(
        CedarTransport(authorizer.clone()),
        Duration::from_secs(1),
    ));
    let remote = Arc::new(IamAdminService::new(store, remote_port.clone()));

    local
        .bootstrap_admin(
            account(),
            principal("root"),
            ISSUER,
            external("root"),
            group("iam-admins"),
        )
        .expect("bootstrap");
    let root = context_for(local.clone(), "root").await;
    remote
        .create_identity(
            &root,
            key("remote-bob"),
            remote.current_revision(),
            principal("bob"),
            IdentityStatus::Active,
            Default::default(),
        )
        .await
        .expect("remote-gated create");
    remote
        .link_identity(
            &root,
            key("remote-bob-link"),
            remote.current_revision(),
            ISSUER,
            external("bob"),
            principal("bob"),
        )
        .await
        .expect("remote-gated link");
    remote
        .create_group(
            &root,
            key("remote-readers"),
            remote.current_revision(),
            group("readers"),
        )
        .await
        .expect("remote-gated group");
    remote
        .add_membership(
            &root,
            key("remote-bob-add"),
            remote.current_revision(),
            group("readers"),
            principal("bob"),
        )
        .await
        .expect("remote-gated membership");

    let bob = context_for(local.clone(), "bob").await;
    assert_eq!(
        remote_port.decide(&read_request(bob)).await,
        AuthorizationOutcome::Permit
    );

    remote
        .remove_membership(
            &root,
            key("remote-bob-remove"),
            remote.current_revision(),
            group("readers"),
            principal("bob"),
        )
        .await
        .expect("remote-gated removal");
    let bob = context_for(local.clone(), "bob").await;
    assert_eq!(
        remote_port.decide(&read_request(bob)).await,
        AuthorizationOutcome::deny(DenyReason::NoMatchingPolicy)
    );
}

#[test]
fn bootstrap_declaration_is_all_or_none_and_requires_the_surface() {
    let mut config = SecurityConfig::default();
    config.validate_iam_admin().expect("undeclared is valid");
    config.iam_bootstrap_admin_subject = Some("hrn:hodei:iam::acme:User/root".to_string());
    let error = config
        .validate_iam_admin()
        .expect_err("partial bootstrap must fail");
    assert!(
        error.to_string().contains("iam_bootstrap_admin_issuer"),
        "{error}"
    );
    config.iam_bootstrap_admin_issuer = Some(ISSUER.to_string());
    config.iam_bootstrap_admin_external_subject = Some("sub-root".to_string());
    let error = config
        .validate_iam_admin()
        .expect_err("bootstrap for a closed surface must fail");
    assert!(error.to_string().contains("iam_admin_enabled"), "{error}");
    config.iam_admin_enabled = true;
    config.validate_iam_admin().expect("complete declaration");
}

#[test]
fn enabled_without_bootstrap_trio_is_rejected() {
    // HSP-572 corrective: an enabled surface without its first
    // administrator is rejected at startup instead of mounting an
    // announced but unusable authority.
    let mut config = SecurityConfig::default();
    config.iam_admin_enabled = true;
    let error = config
        .validate_iam_admin()
        .expect_err("enabled without bootstrap must fail");
    assert!(
        error.to_string().contains("iam_bootstrap_admin_subject"),
        "{error}"
    );
    config.iam_bootstrap_admin_subject = Some("hrn:hodei:iam::acme:User/root".to_string());
    config.iam_bootstrap_admin_issuer = Some(ISSUER.to_string());
    config.iam_bootstrap_admin_external_subject = Some("sub-root".to_string());
    config
        .validate_iam_admin()
        .expect("complete declaration with the surface enabled");
}

// ---------------------------------------------------------------------
// HTTP mount test over the real production router (HSP-572
// corrective). The state is composed by hand
// (`AppState::from_composition_root` + in-memory stubs, the same
// shape as the `app_state` unit tests) so the proof needs no
// Dgraph: what is exercised is routing, the admin gate and the
// service gate, not the graph profile.
// ---------------------------------------------------------------------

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

/// Token authenticator for the HTTP proof: `bob` is a verified
/// caller with no IAM groups and no `Iam` permission. Group
/// resolution is deliberately absent: the denial must come from
/// the gate/service, not from a missing identity.
struct BobAuthenticator;

#[async_trait]
impl PrincipalAuthenticator for BobAuthenticator {
    async fn authenticate(
        &self,
        credentials: &Credentials,
    ) -> Result<PrincipalClaims, AuthenticationError> {
        let Credentials::Bearer(token) = credentials else {
            return Err(AuthenticationError::InvalidCredentials);
        };
        if token.as_str() == "bob" {
            Ok(PrincipalClaims::new(principal("bob"), account()))
        } else {
            Err(AuthenticationError::InvalidCredentials)
        }
    }
}

fn cedar_http() -> Arc<CedarAuthorizer> {
    Arc::new(
        CedarAuthorizer::from_policies_unchecked(
            &format!(
                "{POLICIES}\npermit(principal == Iam::User::\"hrn:hodei:iam::acme:User/bob\", action == Admin::Action::\"AccessAdminApi\", resource);\n"
            ),
            Entities::empty(),
            Arc::new(HrnCedarMapper),
        )
        .unwrap(),
    )
}

fn http_state(
    service: Option<Arc<IamAdminService>>,
    authorizer: Arc<dyn AuthorizerPort>,
) -> AppState {
    let root = CompositionRoot::production(Arc::new(StubSchemaStorage), Arc::new(StubPolicyAdapter));
    let state = AppState::from_composition_root("test".to_string(), root)
        .with_authenticator(Arc::new(BobAuthenticator))
        .with_authorization(authorizer);
    match service {
        Some(service) => state.with_iam_admin(service),
        None => state,
    }
}

async fn create_identity_request(app: &axum::Router, revision: u64) -> StatusCode {
    let response = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/v1/iam-admin/identities")
                .header(header::AUTHORIZATION, "Bearer bob")
                .header(header::CONTENT_TYPE, "application/json")
                .header("Idempotency-Key", "http-bob-create")
                .header("X-Expected-Revision", revision.to_string())
                .body(Body::from(
                    r#"{"subject":"hrn:hodei:iam::acme:User/carol","status":"active"}"#,
                ))
                .expect("request"),
        )
        .await
        .expect("response");
    response.status()
}

#[tokio::test]
async fn iam_admin_routes_exist_only_when_wired_and_deny_without_mutation() {
    let shared: Arc<dyn AuthorizerPort> = Arc::new(SharedAuthorizer::new(cedar_http()));
    let service = Arc::new(IamAdminService::new(
        Arc::new(InMemoryIamStore::new()),
        hodei_artifacts_api::iam_admin::authorization_port(shared.clone()),
    ));
    service
        .bootstrap_admin(
            account(),
            principal("root"),
            ISSUER,
            external("root"),
            group("iam-admins"),
        )
        .expect("bootstrap");
    let revision_before = service.current_revision();

    let mut config = AppConfig::default();
    config.security.admin_api_enabled = true;

    // Without wired authority the route does not exist: the admin
    // gate admits bob (AccessAdminApi is granted) and the router
    // answers 404 for the unmounted surface.
    let unwired = build_router(http_state(None, shared.clone()), &config);
    assert_eq!(
        create_identity_request(&unwired, revision_before).await,
        StatusCode::NOT_FOUND,
        "unwired IAM administration must not mount /iam-admin/*"
    );

    // Wired: bob reaches the handler but holds no Iam permission,
    // so the service gate refuses with 403 and nothing mutates.
    let wired = build_router(http_state(Some(service.clone()), shared), &config);
    assert_eq!(
        create_identity_request(&wired, revision_before).await,
        StatusCode::FORBIDDEN,
        "a caller without IAM permissions must be refused"
    );
    assert_eq!(
        service.current_revision(),
        revision_before,
        "the refused mutation must not advance the revision"
    );
}

// ---------------------------------------------------------------------------
// HSP-580: the HTTP audit read obeys `iam/QueryAudit` and the verified
// account, and serves events and revision from the same cut.
// ---------------------------------------------------------------------------

fn globex_account() -> AccountId {
    AccountId::new("globex").unwrap()
}

fn globex_principal(short: &str) -> PrincipalId {
    PrincipalId::new(format!("hrn:hodei:iam::globex:User/{short}")).unwrap()
}

/// Test mapper: the shipped `HrnCedarMapper` rejects the
/// `AdminApi` resource segment the admin gate builds (pre-existing
/// at this base: `production_auth` fails the same way), so the
/// gate would answer Indeterminate for every caller. Normalize
/// only that segment's case and delegate everything else; policy
/// evaluation itself stays the real Cedar stack.
struct AdminApiTolerantMapper(HrnCedarMapper);

impl AdminApiTolerantMapper {
    fn normalized(resource: &ResourceRef) -> Option<ResourceRef> {
        let hrn = resource.hrn();
        let fixed = hodei_authz::hodei_hrn::Hrn::new(
            hrn.partition(),
            hrn.service(),
            hrn.region(),
            hrn.account(),
            &hrn.resource_type().to_lowercase(),
            hrn.resource_path(),
        )
        .ok()?;
        ResourceRef::new(fixed).ok()
    }
}

impl CedarEntityMapper for AdminApiTolerantMapper {
    fn principal_uid(&self, principal: &VerifiedPrincipal) -> Result<EntityUid, CedarMappingError> {
        self.0.principal_uid(principal)
    }

    fn resource_uid(&self, resource: &ResourceRef) -> Result<EntityUid, CedarMappingError> {
        match self.0.resource_uid(resource) {
            Ok(uid) => Ok(uid),
            Err(_) => match Self::normalized(resource) {
                Some(fixed) => self.0.resource_uid(&fixed),
                None => self.0.resource_uid(resource),
            },
        }
    }

    fn principal_parents(
        &self,
        principal: &VerifiedPrincipal,
    ) -> Result<std::collections::HashSet<EntityUid>, CedarMappingError> {
        self.0.principal_parents(principal)
    }

    fn resource_parents(
        &self,
        resource: &ResourceRef,
    ) -> Result<std::collections::HashSet<EntityUid>, CedarMappingError> {
        match self.0.resource_parents(resource) {
            Ok(parents) => Ok(parents),
            Err(_) => match Self::normalized(resource) {
                Some(fixed) => self.0.resource_parents(&fixed),
                None => Ok(std::collections::HashSet::new()),
            },
        }
    }

    fn entity_reference(&self, value: &str) -> Result<EntityUid, CedarMappingError> {
        self.0.entity_reference(value)
    }
}

fn cedar_audit() -> Arc<CedarAuthorizer> {
    Arc::new(
        CedarAuthorizer::from_policies_unchecked(
            &format!(
                "{POLICIES}\n\
                 permit(principal == Iam::User::\"hrn:hodei:iam::acme:User/root\", action == Admin::Action::\"AccessAdminApi\", resource);\n\
                 permit(principal == Iam::User::\"hrn:hodei:iam::acme:User/bob\", action == Admin::Action::\"AccessAdminApi\", resource);\n\
                 permit(principal in Iam::Group::\"hrn:hodei:iam::globex:Group/iam-admins\", action == Iam::Action::\"CreateGroup\", resource);\n\
                 permit(principal in Iam::Group::\"hrn:hodei:iam::globex:Group/iam-admins\", action == Iam::Action::\"QueryAudit\", resource);\n\
                 permit(principal == Iam::User::\"hrn:hodei:iam::globex:User/root\", action == Admin::Action::\"AccessAdminApi\", resource);\n"
            ),
            Entities::empty(),
            Arc::new(AdminApiTolerantMapper(HrnCedarMapper)),
        )
        .unwrap(),
    )
}

/// Token authenticator for the audit-read proofs: two account
/// administrators (acme + globex), a caller admitted to the admin
/// surface without any `Iam` permission (bob), and a caller with no
/// permission at all (mallory, stopped by the administrative gate).
struct AuditAuthenticator;

#[async_trait]
impl PrincipalAuthenticator for AuditAuthenticator {
    async fn authenticate(
        &self,
        credentials: &Credentials,
    ) -> Result<PrincipalClaims, AuthenticationError> {
        let Credentials::Bearer(token) = credentials else {
            return Err(AuthenticationError::MissingCredentials);
        };
        match token.as_str() {
            "root" => Ok(PrincipalClaims::new(principal("root"), account())
                .with_groups([group("iam-admins")])),
            "root-globex" => Ok(
                PrincipalClaims::new(globex_principal("root"), globex_account())
                    .with_groups([group("iam-admins")]),
            ),
            "bob" => Ok(PrincipalClaims::new(principal("bob"), account())),
            "mallory" => Ok(PrincipalClaims::new(principal("mallory"), account())),
            _ => Err(AuthenticationError::InvalidCredentials),
        }
    }
}

fn audit_state(service: Arc<IamAdminService>, authorizer: Arc<dyn AuthorizerPort>) -> AppState {
    let root =
        CompositionRoot::production(Arc::new(StubSchemaStorage), Arc::new(StubPolicyAdapter));
    AppState::from_composition_root("test".to_string(), root)
        .with_authenticator(Arc::new(AuditAuthenticator))
        .with_authorization(authorizer)
        .with_iam_admin(service)
}

fn audit_service(authorizer: Arc<dyn AuthorizerPort>) -> Arc<IamAdminService> {
    Arc::new(IamAdminService::new(
        Arc::new(InMemoryIamStore::new()),
        hodei_artifacts_api::iam_admin::authorization_port(authorizer),
    ))
}

fn bootstrap_acme(service: &IamAdminService) {
    service
        .bootstrap_admin(
            account(),
            principal("root"),
            ISSUER,
            external("root"),
            group("iam-admins"),
        )
        .expect("bootstrap");
}

async fn globex_admin_context() -> VerifiedContext {
    VerifiedContext::from_principal(
        verify_principal(&AuditAuthenticator, &Credentials::bearer("root-globex"))
            .await
            .expect("globex administrator must authenticate"),
    )
}

async fn audit_request(app: &axum::Router, token: &str) -> (StatusCode, serde_json::Value) {
    let response = app
        .clone()
        .oneshot(
            Request::builder()
                .method("GET")
                .uri("/api/v1/iam-admin/audit")
                .header(header::AUTHORIZATION, format!("Bearer {token}"))
                .body(Body::empty())
                .expect("request"),
        )
        .await
        .expect("response");
    let status = response.status();
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .expect("body");
    let json = serde_json::from_slice(&bytes).unwrap_or(serde_json::Value::Null);
    (status, json)
}

#[tokio::test]
async fn audit_read_returns_only_the_verified_account_events() {
    let shared: Arc<dyn AuthorizerPort> = Arc::new(SharedAuthorizer::new(cedar_audit()));
    let service = audit_service(shared.clone());
    bootstrap_acme(&service);

    // One applied event per account in the same store: the globex
    // administrator acts through its own verified context.
    let root = context_for(service.clone(), "root").await;
    service
        .create_group(
            &root,
            key("acme-ops"),
            service.current_revision(),
            group("ops"),
        )
        .await
        .expect("acme group");
    let globex_root = globex_admin_context().await;
    service
        .create_group(
            &globex_root,
            key("globex-ops"),
            service.current_revision(),
            group("ops"),
        )
        .await
        .expect("globex group");

    let mut config = AppConfig::default();
    config.security.admin_api_enabled = true;
    let app = build_router(audit_state(service.clone(), shared), &config);

    let (status, body) = audit_request(&app, "root").await;
    assert_eq!(
        status,
        StatusCode::OK,
        "acme admin may read its audit trail: {body}"
    );
    assert_eq!(
        body["revision"],
        service.current_revision(),
        "quiescent read must report the current revision"
    );
    let events = body["events"].as_array().expect("events array");
    assert!(!events.is_empty(), "acme trail must not be empty");
    assert!(
        events.iter().all(|e| e["account"] == "acme"),
        "acme read must return only acme events: {events:?}"
    );
    assert!(
        events.iter().any(|e| e["event"] == "BootstrapAdmin"),
        "acme read must include its own bootstrap event: {events:?}"
    );

    let (status, body) = audit_request(&app, "root-globex").await;
    assert_eq!(
        status,
        StatusCode::OK,
        "globex admin may read its audit trail: {body}"
    );
    let events = body["events"].as_array().expect("events array");
    assert!(
        !events.is_empty() && events.iter().all(|e| e["account"] == "globex"),
        "globex read must return only globex events: {events:?}"
    );

    // The administrative gate still applies before the handler: a
    // caller without AccessAdminApi never reaches the trail.
    let (status, _) = audit_request(&app, "mallory").await;
    assert_eq!(
        status,
        StatusCode::FORBIDDEN,
        "caller without administrative access must be refused by the gate"
    );
}

#[tokio::test]
async fn audit_read_denied_or_indeterminate_delivers_no_events() {
    let shared: Arc<dyn AuthorizerPort> = Arc::new(SharedAuthorizer::new(cedar_audit()));
    let service = audit_service(shared.clone());
    bootstrap_acme(&service);

    let mut config = AppConfig::default();
    config.security.admin_api_enabled = true;
    let app = build_router(audit_state(service.clone(), shared.clone()), &config);

    // Bob passes the administrative gate (AccessAdminApi) but holds
    // no iam/QueryAudit permission: the specific permission refuses.
    let (status, body) = audit_request(&app, "bob").await;
    assert_eq!(
        status,
        StatusCode::FORBIDDEN,
        "denied QueryAudit must refuse the read: {body}"
    );
    assert!(
        body.get("events").is_none(),
        "denied read must not deliver events: {body}"
    );

    // Indeterminate is not a permit: a gate that cannot decide
    // QueryAudit must also refuse without delivering events.
    struct IndeterminateQueryAudit(Arc<dyn AuthorizationPort>);
    #[async_trait]
    impl AuthorizationPort for IndeterminateQueryAudit {
        async fn decide(&self, request: &AuthorizationRequest) -> AuthorizationOutcome {
            if request.action() == &ActionId::new("iam", "QueryAudit").unwrap() {
                AuthorizationOutcome::Indeterminate(IndeterminateReason::EvaluationError)
            } else {
                self.0.decide(request).await
            }
        }
    }
    let indeterminate_service = Arc::new(IamAdminService::new(
        Arc::new(InMemoryIamStore::new()),
        Arc::new(IndeterminateQueryAudit(
            hodei_artifacts_api::iam_admin::authorization_port(shared.clone()),
        )),
    ));
    bootstrap_acme(&indeterminate_service);
    let app = build_router(audit_state(indeterminate_service, shared), &config);
    let (status, body) = audit_request(&app, "root").await;
    assert_eq!(
        status,
        StatusCode::FORBIDDEN,
        "indeterminate QueryAudit must refuse the read: {body}"
    );
    assert!(
        body.get("events").is_none(),
        "indeterminate read must not deliver events: {body}"
    );
}

#[tokio::test]
async fn audit_read_is_coherent_under_a_concurrent_change() {
    use std::sync::atomic::{AtomicBool, Ordering};

    // Gate that applies one real mutation the first time QueryAudit
    // is decided: the change lands between the handler's revision
    // read and its event snapshot unless the read re-checks the cut.
    struct ConcurrentChangePort {
        inner: Arc<dyn AuthorizationPort>,
        fired: AtomicBool,
        service: std::sync::OnceLock<Arc<IamAdminService>>,
    }
    #[async_trait]
    impl AuthorizationPort for ConcurrentChangePort {
        async fn decide(&self, request: &AuthorizationRequest) -> AuthorizationOutcome {
            if request.action() == &ActionId::new("iam", "QueryAudit").unwrap()
                && !self.fired.swap(true, Ordering::SeqCst)
                && let Some(service) = self.service.get()
            {
                service
                    .create_group(
                        request.context(),
                        key("concurrent-group"),
                        service.current_revision(),
                        group("concurrent"),
                    )
                    .await
                    .expect("concurrent mutation applies");
            }
            self.inner.decide(request).await
        }
    }

    let shared: Arc<dyn AuthorizerPort> = Arc::new(SharedAuthorizer::new(cedar_audit()));
    let port = Arc::new(ConcurrentChangePort {
        inner: hodei_artifacts_api::iam_admin::authorization_port(shared.clone()),
        fired: AtomicBool::new(false),
        service: std::sync::OnceLock::new(),
    });
    let service_gate: Arc<dyn AuthorizationPort> = port.clone();
    let service = Arc::new(IamAdminService::new(
        Arc::new(InMemoryIamStore::new()),
        service_gate,
    ));
    assert!(
        port.service.set(service.clone()).is_ok(),
        "service installed once"
    );
    bootstrap_acme(&service);

    let mut config = AppConfig::default();
    config.security.admin_api_enabled = true;
    let app = build_router(audit_state(service.clone(), shared), &config);

    let (status, body) = audit_request(&app, "root").await;
    assert_eq!(
        status,
        StatusCode::OK,
        "concurrent read must succeed: {body}"
    );
    let events = body["events"].as_array().expect("events array");
    assert!(
        events.iter().any(|e| e["event"] == "Iam.CreateGroup"),
        "the concurrent change must be observed in the same cut: {events:?}"
    );
    assert_eq!(
        body["revision"],
        service.current_revision(),
        "returned revision must be the quiescent current revision"
    );
    let observed = events
        .iter()
        .filter_map(|e| e["result_revision"].as_u64())
        .max()
        .expect("applied events carry a result revision");
    assert_eq!(
        observed, body["revision"],
        "events and revision must correspond to the same cut"
    );
}

#[tokio::test]
async fn audit_read_exhaustion_returns_the_last_revision_read() {
    use std::sync::atomic::{AtomicU64, Ordering};

    // Gate that applies one real globex mutation on *every*
    // QueryAudit decision: the global revision moves inside every
    // attempt, so no cut ever stabilizes and the read must fall
    // back. The caller's own snapshot never changes (globex
    // events are filtered out), which isolates the revision half
    // of the fallback.
    struct OtherAccountChurnPort {
        inner: Arc<dyn AuthorizationPort>,
        service: std::sync::OnceLock<Arc<IamAdminService>>,
        other: VerifiedContext,
        counter: AtomicU64,
    }
    #[async_trait]
    impl AuthorizationPort for OtherAccountChurnPort {
        async fn decide(&self, request: &AuthorizationRequest) -> AuthorizationOutcome {
            if request.action() == &ActionId::new("iam", "QueryAudit").unwrap()
                && let Some(service) = self.service.get()
            {
                let n = self.counter.fetch_add(1, Ordering::SeqCst);
                service
                    .create_group(
                        &self.other,
                        IdempotencyKey::new(format!("churn-key-{n}")).unwrap(),
                        service.current_revision(),
                        GroupId::new(format!("churn-{n}")).unwrap(),
                    )
                    .await
                    .expect("other-account mutation applies");
            }
            self.inner.decide(request).await
        }
    }

    let shared: Arc<dyn AuthorizerPort> = Arc::new(SharedAuthorizer::new(cedar_audit()));
    let port = Arc::new(OtherAccountChurnPort {
        inner: hodei_artifacts_api::iam_admin::authorization_port(shared.clone()),
        service: std::sync::OnceLock::new(),
        other: globex_admin_context().await,
        counter: AtomicU64::new(0),
    });
    let service_gate: Arc<dyn AuthorizationPort> = port.clone();
    let service = Arc::new(IamAdminService::new(
        Arc::new(InMemoryIamStore::new()),
        service_gate,
    ));
    assert!(
        port.service.set(service.clone()).is_ok(),
        "service installed once"
    );
    bootstrap_acme(&service);
    let revision_at_start = service.current_revision();

    let mut config = AppConfig::default();
    config.security.admin_api_enabled = true;
    let app = build_router(audit_state(service.clone(), shared), &config);

    let (status, body) = audit_request(&app, "root").await;
    assert_eq!(
        status,
        StatusCode::OK,
        "exhausted read still answers: {body}"
    );
    let events = body["events"].as_array().expect("events array");
    assert!(
        events.iter().all(|e| e["account"] == "acme"),
        "exhausted read must not leak other-account events: {events:?}"
    );
    assert_eq!(
        events.len(),
        1,
        "only the caller's own bootstrap event is in the snapshot: {events:?}"
    );
    // 8 attempts (handler constant), 2 gate decisions per attempt,
    // one globex mutation per decision: the final attempt read
    // revision_at_start + 2 * 7 before its snapshots, and that
    // read value — never 0, never an inferred stamp — is the
    // fallback revision.
    assert_eq!(
        body["revision"],
        revision_at_start + 14,
        "fallback revision must be the last current_revision() value read"
    );
    assert_eq!(
        service.current_revision(),
        revision_at_start + 16,
        "every decision really applied its other-account mutation"
    );
}

#[tokio::test]
async fn audit_read_retries_when_a_refused_event_lands_between_snapshots() {
    use std::sync::atomic::{AtomicU64, Ordering};

    // Gate that records one own-account refused event during the
    // *second* snapshot's decision: revisions stay equal, so only
    // the snapshot comparison can detect the change and retry.
    struct RefusedOnSecondQueryPort {
        inner: Arc<dyn AuthorizationPort>,
        service: std::sync::OnceLock<Arc<IamAdminService>>,
        refused_context: VerifiedContext,
        seen: AtomicU64,
    }
    #[async_trait]
    impl AuthorizationPort for RefusedOnSecondQueryPort {
        async fn decide(&self, request: &AuthorizationRequest) -> AuthorizationOutcome {
            if request.action() == &ActionId::new("iam", "QueryAudit").unwrap()
                && self.seen.fetch_add(1, Ordering::SeqCst) == 1
                && let Some(service) = self.service.get()
            {
                // Bob holds no CreateGroup permission: the attempt
                // is refused and its refused event is appended
                // without advancing the revision.
                let refused = service
                    .create_group(
                        &self.refused_context,
                        key("bob-refused-once"),
                        service.current_revision(),
                        group("bob-group"),
                    )
                    .await;
                assert!(refused.is_err(), "bob's mutation must be refused");
            }
            self.inner.decide(request).await
        }
    }

    let shared: Arc<dyn AuthorizerPort> = Arc::new(SharedAuthorizer::new(cedar_audit()));
    let bob = VerifiedContext::from_principal(
        verify_principal(&AuditAuthenticator, &Credentials::bearer("bob"))
            .await
            .expect("bob must authenticate"),
    );
    let port = Arc::new(RefusedOnSecondQueryPort {
        inner: hodei_artifacts_api::iam_admin::authorization_port(shared.clone()),
        service: std::sync::OnceLock::new(),
        refused_context: bob,
        seen: AtomicU64::new(0),
    });
    let service_gate: Arc<dyn AuthorizationPort> = port.clone();
    let service = Arc::new(IamAdminService::new(
        Arc::new(InMemoryIamStore::new()),
        service_gate,
    ));
    assert!(
        port.service.set(service.clone()).is_ok(),
        "service installed once"
    );
    bootstrap_acme(&service);

    let mut config = AppConfig::default();
    config.security.admin_api_enabled = true;
    let app = build_router(audit_state(service.clone(), shared), &config);

    let (status, body) = audit_request(&app, "root").await;
    assert_eq!(status, StatusCode::OK, "retried read must succeed: {body}");
    let events = body["events"].as_array().expect("events array");
    assert!(
        events
            .iter()
            .any(|e| { e["outcome"] == "refused" && e["actor"] == "hrn:hodei:iam::acme:User/bob" }),
        "the refused event between snapshots must be observed after retry: {events:?}"
    );
    assert_eq!(
        body["revision"],
        service.current_revision(),
        "stable retry reports the current revision"
    );
}
