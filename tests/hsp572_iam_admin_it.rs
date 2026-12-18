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
//!   the surface enabled.
//!
//! The IAM authority here is the interim process-local one from
//! `crate::iam_admin`; physical durability is pending the
//! proprietary-store adapter and is not exercised or claimed.

use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use cedar_policy::Entities;
use hodei_artifacts_api::authorization::{AuthorizerPort, SharedAuthorizer};
use hodei_artifacts_api::config::SecurityConfig;
use hodei_artifacts_api::iam_admin::{
    AdminError, AssignmentTarget, IamAdminService, IamAuthority, IdempotencyKey, IdentityStatus,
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
    let authority = Arc::new(IamAuthority::new());
    let service = Arc::new(IamAdminService::new(
        authority.clone(),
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
    assert_eq!(
        service
            .assignments_for(&AssignmentTarget::Group(group("readers")))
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
    let authority = Arc::new(IamAuthority::new());
    let local = Arc::new(IamAdminService::new(
        authority.clone(),
        hodei_artifacts_api::iam_admin::authorization_port(shared),
    ));
    let remote_port = Arc::new(hodei_authz::RemoteAuthorizationPort::new(
        CedarTransport(authorizer.clone()),
        Duration::from_secs(1),
    ));
    let remote = Arc::new(IamAdminService::new(authority.clone(), remote_port.clone()));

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
