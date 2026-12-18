//! HSP-578: the production bearer JWT authenticator resolves the IAM
//! authority (PROP-I-07 follow-up to HSP-572's CTR-11 reservation).
//!
//! Recorrido bearer-only over the real gate stack (production
//! `JwtAuthenticator` + IAM `link_resolver()` + `SharedAuthorizer`
//! wrapping the canonical Cedar authorizer):
//! - a linked principal without membership is denied by the gate;
//! - assigning the IAM membership flips the SAME bearer credential
//!   to Permit (authoritative re-resolution per authentication, no
//!   cache window);
//! - retiring the membership flips it back to Deny;
//! - suspension refuses authentication itself, exactly as the
//!   session resolver refuses a suspended identity;
//! - an unlinked principal is refused even when its token carries a
//!   matching email claim (email never links) and even when it
//!   carries group claims (a group claim without IAM membership
//!   grants nothing — token group claims are never read);
//! - without a wired resolver the authenticator keeps its declared
//!   pre-IAM behaviour: HRN claims, no groups, nothing invented.
//!
//! Bearer contract unchanged (HSP-578 scope): `sub` is the canonical
//! HRN and the `account` claim must match it, as before; the IAM link
//! is keyed by that verified `(issuer, subject)` pair. The IAM
//! authority is the published crate's process-local in-memory store;
//! durability is pending the proprietary-store adapter and is not
//! exercised or claimed here.

use std::sync::Arc;

use cedar_policy::Entities;
use hodei_artifacts_api::auth::JwtAuthenticator;
use hodei_artifacts_api::authorization::{AuthorizerPort, SharedAuthorizer};
use hodei_artifacts_api::iam_admin::{
    IamAdminService, IdempotencyKey, IdentityStatus, InMemoryIamStore,
};
use hodei_authn::IdentityLinkResolver;
use hodei_authz::cedar::CedarAuthorizer;
use hodei_authz::hrn_mapper::HrnCedarMapper;
use hodei_authz::{
    AccountId, ActionId, AuthenticationError, AuthorizationOutcome, AuthorizationRequest,
    Credentials, DenyReason, GroupId, PrincipalAuthenticator, PrincipalId, ResourceRef,
    VerifiedContext, verify_principal,
};
use jsonwebtoken::{EncodingKey, Header, encode};
use serde::Serialize;

const ISSUER: &str = "https://idp.example.test";
const AUDIENCE: &str = "hodei-artifacts";
const SECRET: &str = "0123456789abcdef0123456789abcdef";

const POLICIES: &str = r#"
permit(principal in Iam::Group::"hrn:hodei:iam::acme:Group/iam-admins", action == Iam::Action::"CreateIdentity", resource);
permit(principal in Iam::Group::"hrn:hodei:iam::acme:Group/iam-admins", action == Iam::Action::"LinkIdentity", resource);
permit(principal in Iam::Group::"hrn:hodei:iam::acme:Group/iam-admins", action == Iam::Action::"SuspendIdentity", resource);
permit(principal in Iam::Group::"hrn:hodei:iam::acme:Group/iam-admins", action == Iam::Action::"ReinstateIdentity", resource);
permit(principal in Iam::Group::"hrn:hodei:iam::acme:Group/iam-admins", action == Iam::Action::"CreateGroup", resource);
permit(principal in Iam::Group::"hrn:hodei:iam::acme:Group/iam-admins", action == Iam::Action::"ManageMembership", resource);
permit(principal in Iam::Group::"hrn:hodei:iam::acme:Group/readers", action == Artifacts::Action::"ReadRepository", resource);
"#;

fn account() -> AccountId {
    AccountId::new("acme").unwrap()
}

fn principal(short: &str) -> PrincipalId {
    PrincipalId::new(format!("hrn:hodei:iam::acme:User/{short}")).unwrap()
}

fn group(name: &str) -> GroupId {
    GroupId::new(name).unwrap()
}

fn key(value: &str) -> IdempotencyKey {
    IdempotencyKey::new(value).unwrap()
}

#[derive(Serialize)]
struct BearerClaims {
    sub: String,
    account: String,
    exp: usize,
    iss: String,
    aud: String,
    /// Extra IdP-declared claims the verifier must never consume as
    /// authority: present to prove they grant nothing on their own.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    groups: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    email: Option<String>,
}

fn bearer_token(short: &str) -> String {
    bearer_token_claims(short, Vec::new(), None)
}

fn bearer_token_claims(short: &str, groups: Vec<String>, email: Option<&str>) -> String {
    encode(
        &Header::new(jsonwebtoken::Algorithm::HS256),
        &BearerClaims {
            sub: format!("hrn:hodei:iam::acme:User/{short}"),
            account: "acme".to_string(),
            exp: (chrono::Utc::now().timestamp() + 3600) as usize,
            iss: ISSUER.to_string(),
            aud: AUDIENCE.to_string(),
            groups,
            email: email.map(str::to_string),
        },
        &EncodingKey::from_secret(SECRET.as_bytes()),
    )
    .expect("hs256 bearer token")
}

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

async fn bearer_context(
    authenticator: &JwtAuthenticator,
    short: &str,
) -> Result<VerifiedContext, AuthenticationError> {
    let principal =
        verify_principal(authenticator, &Credentials::bearer(bearer_token(short))).await?;
    Ok(VerifiedContext::from_principal(principal))
}

#[tokio::test]
async fn membership_flip_changes_bearer_decision_and_suspension_refuses_authentication() {
    let shared: Arc<dyn AuthorizerPort> = Arc::new(SharedAuthorizer::new(cedar()));
    let service = Arc::new(IamAdminService::new(
        Arc::new(InMemoryIamStore::new()),
        hodei_artifacts_api::iam_admin::authorization_port(shared.clone()),
    ));
    // The production composition under test: the same resolver instance
    // shape bootstrap hands to login/session (HSP-572) now also backs
    // the bearer authenticator (HSP-578).
    let resolver: Arc<dyn IdentityLinkResolver> = Arc::new(service.link_resolver());
    let authenticator = JwtAuthenticator::new(SECRET, ISSUER.to_string(), AUDIENCE.to_string())
        .expect("valid secret")
        .with_link_resolver(resolver);

    // Audited bootstrap administrator, linked by its verified pair.
    service
        .bootstrap_admin(
            account(),
            principal("root"),
            ISSUER,
            principal("root"),
            group("iam-admins"),
        )
        .expect("bootstrap root");
    let root = bearer_context(&authenticator, "root")
        .await
        .expect("bootstrap admin authenticates by bearer alone");
    assert!(
        root.principal().groups().contains(&group("iam-admins")),
        "the bootstrap admin's group arrives from IAM resolution, not claims"
    );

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
        .link_identity(
            &root,
            key("bob-link"),
            service.current_revision(),
            ISSUER,
            principal("bob"),
            principal("bob"),
        )
        .await
        .expect("link bob");
    service
        .create_group(
            &root,
            key("readers-create"),
            service.current_revision(),
            group("readers"),
        )
        .await
        .expect("create readers");

    // Linked + active, but no membership yet: authenticated, gate Deny.
    let bob = bearer_context(&authenticator, "bob")
        .await
        .expect("linked bob authenticates");
    assert!(bob.principal().groups().is_empty());
    assert_eq!(
        shared.authorize(&read_request(bob)),
        AuthorizationOutcome::deny(DenyReason::NoMatchingPolicy)
    );

    // Membership flip: the SAME credential now permits, on this very
    // next authentication (authoritative freshness, no cache window).
    service
        .add_membership(
            &root,
            key("bob-add"),
            service.current_revision(),
            group("readers"),
            principal("bob"),
        )
        .await
        .expect("assign readers membership");
    let bob = bearer_context(&authenticator, "bob")
        .await
        .expect("bob still authenticates after the flip");
    assert!(bob.principal().groups().contains(&group("readers")));
    assert_eq!(
        shared.authorize(&read_request(bob)),
        AuthorizationOutcome::Permit
    );

    // Retire: back to Deny with the same credential.
    service
        .remove_membership(
            &root,
            key("bob-remove"),
            service.current_revision(),
            group("readers"),
            principal("bob"),
        )
        .await
        .expect("retire membership");
    let bob = bearer_context(&authenticator, "bob")
        .await
        .expect("bob authenticates after retirement");
    assert_eq!(
        shared.authorize(&read_request(bob)),
        AuthorizationOutcome::deny(DenyReason::NoMatchingPolicy)
    );

    // Suspension cuts bearer authentication itself, as it cuts the
    // session resolver (HSP-571/572): no principal is produced.
    service
        .suspend_identity(
            &root,
            key("bob-suspend"),
            service.current_revision(),
            principal("bob"),
        )
        .await
        .expect("suspend bob");
    assert!(matches!(
        bearer_context(&authenticator, "bob").await,
        Err(AuthenticationError::InvalidCredentials)
    ));
    service
        .reinstate_identity(
            &root,
            key("bob-reinstate"),
            service.current_revision(),
            principal("bob"),
        )
        .await
        .expect("reinstate bob");
    assert!(
        bearer_context(&authenticator, "bob").await.is_ok(),
        "reinstatement restores bearer authentication through the same resolver"
    );
}

#[tokio::test]
async fn unlinked_bearer_is_refused_even_with_email_and_group_claims() {
    let shared: Arc<dyn AuthorizerPort> = Arc::new(SharedAuthorizer::new(cedar()));
    let service = Arc::new(IamAdminService::new(
        Arc::new(InMemoryIamStore::new()),
        hodei_artifacts_api::iam_admin::authorization_port(shared.clone()),
    ));
    let resolver: Arc<dyn IdentityLinkResolver> = Arc::new(service.link_resolver());
    let authenticator = JwtAuthenticator::new(SECRET, ISSUER.to_string(), AUDIENCE.to_string())
        .expect("valid secret")
        .with_link_resolver(resolver);
    service
        .bootstrap_admin(
            account(),
            principal("root"),
            ISSUER,
            principal("root"),
            group("iam-admins"),
        )
        .expect("bootstrap root");

    // Carol has no IAM identity/link at all. Her token asserts an
    // email matching the admin's linked pair and a `readers` group
    // claim: neither links her, neither grants anything.
    let carol = bearer_token_claims(
        "carol",
        vec!["readers".to_string()],
        Some("hrn:hodei:iam::acme:User/root"),
    );
    assert!(matches!(
        authenticator
            .authenticate(&Credentials::bearer(&carol))
            .await,
        Err(AuthenticationError::InvalidCredentials)
    ));

    // Root without asking the gate again for the token-claim check:
    // a linked principal whose token claims `iam-admins` but who has
    // no such IAM membership carries no groups from the claim.
    let root = bearer_context(&authenticator, "root")
        .await
        .expect("root linked");
    service
        .create_identity(
            &root,
            key("dave-create"),
            service.current_revision(),
            principal("dave"),
            IdentityStatus::Active,
            Default::default(),
        )
        .await
        .expect("create dave");
    service
        .link_identity(
            &root,
            key("dave-link"),
            service.current_revision(),
            ISSUER,
            principal("dave"),
            principal("dave"),
        )
        .await
        .expect("link dave");
    let dave_claims = authenticator
        .authenticate(&Credentials::bearer(bearer_token_claims(
            "dave",
            vec!["iam-admins".to_string(), "readers".to_string()],
            None,
        )))
        .await
        .expect("linked dave authenticates");
    assert!(
        dave_claims.groups().is_empty(),
        "token group claims without IAM membership grant nothing"
    );
}

#[tokio::test]
async fn bearer_without_wired_iam_keeps_declared_fail_closed_behaviour() {
    // No resolver composed (IAM administration not declared): the
    // authenticator authenticates the HRN claims with no groups —
    // exactly the pre-HSP-578 declared posture. Nothing is invented
    // from token claims.
    let authenticator = JwtAuthenticator::new(SECRET, ISSUER.to_string(), AUDIENCE.to_string())
        .expect("valid secret");
    let claims = authenticator
        .authenticate(&Credentials::bearer(bearer_token_claims(
            "alice",
            vec!["readers".to_string()],
            Some("alice@example.test"),
        )))
        .await
        .expect("unwired authenticator keeps its declared behaviour");
    assert!(claims.groups().is_empty());
    assert!(claims.external_identity().is_none());
    assert_eq!(
        claims.subject(),
        &PrincipalId::new("hrn:hodei:iam::acme:User/alice").unwrap()
    );
}
