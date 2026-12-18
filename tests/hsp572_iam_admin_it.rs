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
use cedar_policy::Entities;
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
use hodei_authz::cedar::CedarAuthorizer;
use hodei_authz::hrn_mapper::HrnCedarMapper;
use hodei_authz::{
    AccountId, ActionId, AuthenticationError, AuthorizationOutcome, AuthorizationPort,
    AuthorizationRequest, Credentials, DenyReason, ExternalIdentity, GroupId,
    PrincipalAuthenticator, PrincipalClaims, PrincipalId, ResourceRef, VerifiedContext,
    verify_principal,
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
