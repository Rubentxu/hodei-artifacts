//! HSP-574 (PROP-I-09; CTR-04/13/14/24): workloads and PassRole over
//! the trusted-publisher exchange, without regressing it.
//!
//! The legacy exchange keeps its exact contract (covered by
//! `hsp321j_publishers_exchange`, re-run alongside this file); these
//! tests add the role-adapter half: receiver trust (binding +
//! IAM trust/origin), assigner authorization, bounded assumption,
//! workload/human credential separation, and withdrawal denying at
//! the publish gate. The issuer is the same loopback fake; IAM is
//! the published `hodei-iam` in-memory service behind a stub gate.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use axum::extract::State;
use axum::http::{StatusCode, header};
use axum::response::IntoResponse;
use hodei_artifacts_api::actions;
use hodei_artifacts_api::auth::JwtAuthenticator;
use hodei_artifacts_api::iam_admin::IamAdminService;
use hodei_artifacts_api::proxy::egress::{AllowedHost, EgressPolicy};
use hodei_artifacts_api::proxy::fetch::{FetchLimits, ProxyFetcher};
use hodei_artifacts_api::publishers::credential::iam_service_principal;
use hodei_artifacts_api::publishers::{
    ExchangeError, GateError, InMemoryPublisherRegistry, PublisherRegistry, PublisherSettings,
    PublishersService, TrustedPublisher,
};
use hodei_authz::{
    AccountId, Attributes, AuthenticationError, AuthorityBoundary, AuthorizationOutcome,
    AuthorizationPort, AuthorizationRequest, Credentials, DenyReason, PrincipalAuthenticator,
    PrincipalClaims, PrincipalId, RoleId, VerifiedContext, verify_principal,
};
use hodei_iam_admin::{AdminError, IdempotencyKey, IdentityStatus, RoleTrust};
use jsonwebtoken::{Algorithm, EncodingKey, Header, encode};
use serde_json::{Value, json};

const SECRET: &str = "publisher-credential-secret-0123456789abcdef";
const USER_SECRET: &str = "user-bearer-secret-that-is-32-bytes-long!";
const AUDIENCE: &str = "hodei-artifacts";
const SUBJECT: &str = "repo:acme/app:ref:refs/heads/main";
const ACCOUNT: &str = "acme";
const REPO: &str = "releases";
const ROLE: &str = "publisher";
const RESOURCE_HRN: &str = "hrn:hodei:artifacts:eu:acme:repository/releases";
const ADMIN: &str = "hrn:hodei:iam::acme:User/admin";
const MALLORY: &str = "hrn:hodei:iam::acme:User/mallory";

fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs()
}

fn fixture(name: &str) -> String {
    std::fs::read_to_string(format!(
        "{}/tests/fixtures/hsp152/{name}",
        env!("CARGO_MANIFEST_DIR")
    ))
    .expect("fixture")
}

fn pem_of(name: &str) -> String {
    let key: Value = serde_json::from_str(&fixture(name)).unwrap();
    key["pem_lines"]
        .as_array()
        .unwrap()
        .iter()
        .map(|l| l.as_str().unwrap())
        .collect::<Vec<_>>()
        .join("\n")
}

// ---- loopback issuer (same shape as the HSP-321j rig) ---------------------

#[derive(Clone)]
struct Issuer {
    body: Arc<Mutex<(u16, String)>>,
    port: u16,
}

impl Issuer {
    fn url(&self) -> String {
        format!("http://127.0.0.1:{}", self.port)
    }
}

async fn jwks(State(issuer): State<Issuer>) -> axum::response::Response {
    let (status, body) = issuer.body.lock().unwrap().clone();
    (StatusCode::from_u16(status).unwrap(), body).into_response()
}

async fn redirect() -> axum::response::Response {
    (StatusCode::FOUND, [(header::LOCATION, "/landing")]).into_response()
}

async fn start_issuer() -> Issuer {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let issuer = Issuer {
        body: Arc::new(Mutex::new((200, fixture("issuer-jwks-1.json")))),
        port,
    };
    let app = axum::Router::new()
        .route("/jwks", axum::routing::get(jwks))
        .route("/redirect", axum::routing::get(redirect))
        .with_state(issuer.clone());
    tokio::spawn(async move { axum::serve(listener, app).await.ok() });
    issuer
}

fn fetcher_for(port: u16) -> ProxyFetcher {
    let policy = EgressPolicy::new(vec![AllowedHost {
        host: "127.0.0.1".into(),
        port: Some(port),
        allow_private: true,
        allow_http: true,
    }])
    .unwrap();
    ProxyFetcher::new(
        policy,
        FetchLimits {
            connect_timeout: Duration::from_secs(2),
            total_timeout: Duration::from_secs(5),
            max_bytes: 1 << 20,
        },
        4,
    )
}

fn record(issuer: &Issuer, resource_hrn: &str) -> TrustedPublisher {
    TrustedPublisher {
        id: "ci-main".into(),
        account: ACCOUNT.into(),
        repository: REPO.into(),
        issuer: issuer.url(),
        audience: AUDIENCE.into(),
        jwks_url: format!("{}/jwks", issuer.url()),
        subject: SUBJECT.into(),
        claims: BTreeMap::from([
            ("repository".to_string(), "acme/app".to_string()),
            ("ref".to_string(), "refs/heads/main".to_string()),
            ("workflow".to_string(), "release.yml".to_string()),
        ]),
        resource_hrn: resource_hrn.into(),
        created_by: ADMIN.into(),
        created_at: "2026-01-01T00:00:00Z".into(),
    }
}

static JTI: AtomicUsize = AtomicUsize::new(0);

fn claims(issuer: &str) -> Value {
    let n = now();
    json!({
        "iss": issuer, "aud": AUDIENCE, "sub": SUBJECT,
        "iat": n, "nbf": n, "exp": n + 300,
        "jti": format!("jti-{}", JTI.fetch_add(1, Ordering::SeqCst)),
        "repository": "acme/app", "ref": "refs/heads/main", "workflow": "release.yml"
    })
}

fn sign(body: &Value) -> String {
    let mut header = Header::new(Algorithm::RS256);
    header.kid = Some("issuer-key-1".to_string());
    encode(
        &header,
        body,
        &EncodingKey::from_rsa_pem(pem_of("issuer-key-1.json").as_bytes()).unwrap(),
    )
    .unwrap()
}

// ---- IAM gate stub and contexts --------------------------------------------

/// Admits the administrator for every IAM action and the workload
/// service principal only for `AssumeRole`; anything else denies.
struct GateStub;

#[async_trait::async_trait]
impl AuthorizationPort for GateStub {
    async fn decide(&self, request: &AuthorizationRequest) -> AuthorizationOutcome {
        let subject = request.context().principal().subject().as_str();
        let action = request.action().name();
        let allowed = (subject == ADMIN)
            || (subject == iam_service_principal(ACCOUNT, SUBJECT) && action == "AssumeRole");
        if allowed {
            AuthorizationOutcome::Permit
        } else {
            AuthorizationOutcome::deny(DenyReason::NoMatchingPolicy)
        }
    }
}

struct StaticClaims(PrincipalClaims);

#[async_trait::async_trait]
impl PrincipalAuthenticator for StaticClaims {
    async fn authenticate(
        &self,
        _credentials: &Credentials,
    ) -> Result<PrincipalClaims, AuthenticationError> {
        Ok(self.0.clone())
    }
}

async fn context_of(subject: &str) -> VerifiedContext {
    let claims = PrincipalClaims::new(
        PrincipalId::new(subject).unwrap(),
        AccountId::new(ACCOUNT).unwrap(),
    );
    let principal = verify_principal(&StaticClaims(claims), &Credentials::bearer("stub"))
        .await
        .unwrap();
    VerifiedContext::from_principal(principal)
}

fn sa_principal() -> PrincipalId {
    PrincipalId::new(iam_service_principal(ACCOUNT, SUBJECT)).unwrap()
}

fn key(name: &str) -> IdempotencyKey {
    IdempotencyKey::new(format!(
        "hsp574-{name}-{}",
        JTI.fetch_add(1, Ordering::SeqCst)
    ))
    .unwrap()
}

fn ceiling() -> AuthorityBoundary {
    AuthorityBoundary::new([actions::upload_asset()], [RESOURCE_HRN]).unwrap()
}

/// Create the workload identity, define the role trusting it from
/// the loopback issuer, and return the current IAM revision.
async fn seed_role(
    iam: &IamAdminService,
    admin: &VerifiedContext,
    trust_principals: BTreeSet<PrincipalId>,
    origins: BTreeSet<String>,
    ceiling: AuthorityBoundary,
) -> u64 {
    let created = iam
        .create_identity(
            admin,
            key("create-sa"),
            iam.current_revision(),
            sa_principal(),
            IdentityStatus::Active,
            Attributes::new(),
        )
        .await
        .expect("create the workload identity");
    iam.define_role(
        admin,
        key("define-role"),
        created.result_revision,
        RoleId::new(ROLE).unwrap(),
        RoleTrust {
            principals: trust_principals,
            groups: BTreeSet::new(),
            origins,
        },
        ceiling,
        900,
    )
    .await
    .expect("define the publisher role")
    .result_revision
}

struct Rig {
    service: PublishersService,
    registry: Arc<InMemoryPublisherRegistry>,
    issuer: Issuer,
    iam: IamAdminService,
}

async fn rig() -> Rig {
    rig_with_hrn(RESOURCE_HRN).await
}

async fn rig_unpinned() -> Rig {
    rig_with_hrn("").await
}

async fn rig_with_hrn(resource_hrn: &str) -> Rig {
    let issuer = start_issuer().await;
    let registry = Arc::new(InMemoryPublisherRegistry::default());
    registry.put(&record(&issuer, resource_hrn)).await.unwrap();
    let service = PublishersService::new(
        registry.clone(),
        fetcher_for(issuer.port),
        SECRET,
        PublisherSettings::default(),
    )
    .unwrap();
    let iam = IamAdminService::with_in_memory_store(Arc::new(GateStub));
    Rig {
        service,
        registry,
        issuer,
        iam,
    }
}

async fn seed_happy(rig: &Rig) -> u64 {
    let admin = context_of(ADMIN).await;
    seed_role(
        &rig.iam,
        &admin,
        BTreeSet::from([sa_principal()]),
        BTreeSet::from([rig.issuer.url()]),
        ceiling(),
    )
    .await
}

fn denied(result: Result<hodei_artifacts_api::publishers::Exchange, ExchangeError>, reason: &str) {
    match result {
        Err(ExchangeError::Denied(found)) => assert_eq!(found, reason),
        other => panic!("expected Denied({reason}), got {other:?}"),
    }
}

// ---- AC#1 + happy path: role-bound exchange over the same binding ----------

#[tokio::test]
async fn a_role_exchange_assumes_a_bounded_session_and_the_legacy_exchange_is_unchanged() {
    let rig = rig().await;
    let _rev = seed_happy(&rig).await;

    // Legacy path: same binding, same shape as before HSP-574.
    let legacy_token = sign(&claims(&rig.issuer.url()));
    let legacy = rig
        .service
        .exchange(&legacy_token, ACCOUNT, REPO)
        .await
        .expect("the legacy exchange still succeeds");
    assert!(legacy.role.is_none() && legacy.role_session.is_none());
    let legacy_verified = rig
        .service
        .verify_credential(&legacy.credential)
        .await
        .expect("a live legacy credential");
    assert!(legacy_verified.claims.role.is_none());
    assert!(
        legacy_verified
            .claims
            .sub
            .starts_with("hrn:hodei:iam::acme:Workload/")
    );

    // Role path: same token proof, plus a bounded IAM session behind it.
    let token = sign(&claims(&rig.issuer.url()));
    let exchange = rig
        .service
        .exchange_with_role(&token, ACCOUNT, REPO, ROLE, &rig.iam)
        .await
        .expect("the role exchange succeeds");
    assert_eq!(exchange.role.as_deref(), Some(ROLE));
    assert!(exchange.role_session.is_some());
    assert_eq!(exchange.account, ACCOUNT);
    assert_eq!(exchange.repository, REPO);
    assert!(exchange.expires_in <= 900 && exchange.expires_in > 0);

    let sessions = rig.iam.role_sessions_of(&sa_principal());
    assert_eq!(sessions.len(), 1);
    let session = &sessions[0];
    assert_eq!(
        exchange.role_session.as_deref(),
        Some(session.id().as_str())
    );
    assert_eq!(session.subject(), &sa_principal());
    let probe: hodei_authz::hodei_hrn::Hrn = RESOURCE_HRN.parse().unwrap();
    assert!(session.boundary.allows(&actions::upload_asset(), &probe));

    let verified = rig
        .service
        .verify_credential_with_iam(&exchange.credential, Some(&rig.iam))
        .await
        .expect("a live role-bound credential");
    assert_eq!(verified.claims.role.as_deref(), Some(ROLE));
    assert_eq!(verified.claims.sub, iam_service_principal(ACCOUNT, SUBJECT));
    assert!(verified.may_upload_to(REPO));
    assert!(!verified.may_upload_to("other"));
    // No IAM service, no role credential: fail closed.
    assert!(matches!(
        rig.service.verify_credential(&exchange.credential).await,
        Err(GateError::Invalid)
    ));
}

// ---- AC#2: assignment is not delivery ---------------------------------------

#[tokio::test]
async fn assigning_the_role_delivers_nothing_to_the_administrator() {
    let rig = rig().await;
    let admin = context_of(ADMIN).await;
    // Role initially trusts only the administrator; the workload is
    // merely created. Assignment (gated) adds it to the trust set.
    let rev = seed_role(
        &rig.iam,
        &admin,
        BTreeSet::from([PrincipalId::new(ADMIN).unwrap()]),
        BTreeSet::from([rig.issuer.url()]),
        ceiling(),
    )
    .await;
    rig.iam
        .assign_role(
            &admin,
            key("assign-sa"),
            rev,
            RoleId::new(ROLE).unwrap(),
            sa_principal(),
        )
        .await
        .expect("the administrator assigns the role to the workload");

    // Assignment created no session for anyone.
    assert!(rig.iam.role_sessions_of(&sa_principal()).is_empty());
    assert!(
        rig.iam
            .role_sessions_of(&PrincipalId::new(ADMIN).unwrap())
            .is_empty()
    );

    // The administrator's plain context cannot assume at all: it
    // carries no verified origin (no external identity, no workload
    // caller), and assumption names the caller's own subject — never
    // the workload's. Delivery needs the workload context only the
    // adapter builds from a verified CI token.
    let assumed = rig
        .iam
        .assume_role(
            &admin,
            key("admin-assume"),
            rig.iam.current_revision(),
            RoleId::new(ROLE).unwrap(),
            ceiling(),
            300,
            now() as i64,
            None,
        )
        .await;
    assert!(matches!(
        assumed,
        Err(AdminError::InvalidInput(ref why)) if why.contains("verified origin")
    ));
    assert!(rig.iam.role_sessions_of(&sa_principal()).is_empty());

    // Only the workload's own CI token receives a session.
    let token = sign(&claims(&rig.issuer.url()));
    rig.service
        .exchange_with_role(&token, ACCOUNT, REPO, ROLE, &rig.iam)
        .await
        .expect("the workload assumes its assigned role");
    assert_eq!(rig.iam.role_sessions_of(&sa_principal()).len(), 1);
    assert!(
        rig.iam
            .role_sessions_of(&PrincipalId::new(ADMIN).unwrap())
            .is_empty()
    );
}

// ---- AC#4: assigner authorization and receiver trust, separately ------------

#[tokio::test]
async fn an_unauthorized_assigner_cannot_assign_and_the_exchange_stays_denied() {
    let rig = rig().await;
    let admin = context_of(ADMIN).await;
    let mallory = context_of(MALLORY).await;
    // The role exists and trusts nobody yet; only the gate can change that.
    let rev = seed_role(
        &rig.iam,
        &admin,
        BTreeSet::from([PrincipalId::new(ADMIN).unwrap()]),
        BTreeSet::from([rig.issuer.url()]),
        ceiling(),
    )
    .await;
    let refused = rig
        .iam
        .assign_role(
            &mallory,
            key("mallory-assign"),
            rev,
            RoleId::new(ROLE).unwrap(),
            sa_principal(),
        )
        .await;
    assert!(matches!(refused, Err(AdminError::NotAuthorized { .. })));
    let definition = rig
        .iam
        .role_definition(
            &AccountId::new(ACCOUNT).unwrap(),
            &RoleId::new(ROLE).unwrap(),
        )
        .expect("the role");
    assert!(!definition.trust.principals.contains(&sa_principal()));

    let token = sign(&claims(&rig.issuer.url()));
    denied(
        rig.service
            .exchange_with_role(&token, ACCOUNT, REPO, ROLE, &rig.iam)
            .await,
        "receiver_not_trusted",
    );
    assert!(rig.iam.role_sessions_of(&sa_principal()).is_empty());
}

#[tokio::test]
async fn a_valid_binding_without_assignment_never_issues() {
    let rig = rig().await;
    let admin = context_of(ADMIN).await;
    let _rev = seed_role(
        &rig.iam,
        &admin,
        BTreeSet::from([PrincipalId::new(ADMIN).unwrap()]),
        BTreeSet::from([rig.issuer.url()]),
        ceiling(),
    )
    .await;
    // The binding itself is sound: the legacy exchange succeeds…
    let legacy_token = sign(&claims(&rig.issuer.url()));
    rig.service
        .exchange(&legacy_token, ACCOUNT, REPO)
        .await
        .expect("the legacy binding is valid");
    // …but the workload was never assigned the role, so nothing issues.
    let token = sign(&claims(&rig.issuer.url()));
    denied(
        rig.service
            .exchange_with_role(&token, ACCOUNT, REPO, ROLE, &rig.iam)
            .await,
        "receiver_not_trusted",
    );
    assert!(rig.iam.role_sessions_of(&sa_principal()).is_empty());
}

#[tokio::test]
async fn an_assignment_without_a_matching_binding_never_issues() {
    let rig = rig().await;
    let _rev = seed_happy(&rig).await;

    // Right workload, wrong pinned claim (a different ref).
    let mut body = claims(&rig.issuer.url());
    body["ref"] = json!("refs/heads/feature");
    denied(
        rig.service
            .exchange_with_role(&sign(&body), ACCOUNT, REPO, ROLE, &rig.iam)
            .await,
        "token_not_trusted",
    );
    // Right token, wrong repository target: no binding is even selected.
    let token = sign(&claims(&rig.issuer.url()));
    denied(
        rig.service
            .exchange_with_role(&token, ACCOUNT, "other-repo", ROLE, &rig.iam)
            .await,
        "no_trusted_publisher",
    );
    assert!(rig.iam.role_sessions_of(&sa_principal()).is_empty());
}

#[tokio::test]
async fn an_untrusted_origin_is_denied_even_when_assigned() {
    let rig = rig().await;
    let admin = context_of(ADMIN).await;
    let _rev = seed_role(
        &rig.iam,
        &admin,
        BTreeSet::from([sa_principal()]),
        BTreeSet::from(["https://other-issuer.example".to_string()]),
        ceiling(),
    )
    .await;
    let token = sign(&claims(&rig.issuer.url()));
    denied(
        rig.service
            .exchange_with_role(&token, ACCOUNT, REPO, ROLE, &rig.iam)
            .await,
        "receiver_origin_not_trusted",
    );
    assert!(rig.iam.role_sessions_of(&sa_principal()).is_empty());
}

#[tokio::test]
async fn a_ceiling_that_excludes_the_upload_or_the_repository_denies() {
    // Ceiling allows the repository but no action at all.
    let rig = rig().await;
    let admin = context_of(ADMIN).await;
    let empty_actions = AuthorityBoundary::new([], [RESOURCE_HRN]).unwrap();
    let _rev = seed_role(
        &rig.iam,
        &admin,
        BTreeSet::from([sa_principal()]),
        BTreeSet::from([rig.issuer.url()]),
        empty_actions,
    )
    .await;
    let token = sign(&claims(&rig.issuer.url()));
    denied(
        rig.service
            .exchange_with_role(&token, ACCOUNT, REPO, ROLE, &rig.iam)
            .await,
        "outside_role_boundary",
    );
    assert!(rig.iam.role_sessions_of(&sa_principal()).is_empty());

    // Ceiling allows UploadAsset but on a different repository.
    let rig = rig_with_hrn(RESOURCE_HRN).await;
    let admin = context_of(ADMIN).await;
    let wrong_resource = AuthorityBoundary::new(
        [actions::upload_asset()],
        ["hrn:hodei:artifacts:eu:acme:repository/other"],
    )
    .unwrap();
    let _rev = seed_role(
        &rig.iam,
        &admin,
        BTreeSet::from([sa_principal()]),
        BTreeSet::from([rig.issuer.url()]),
        wrong_resource,
    )
    .await;
    let token = sign(&claims(&rig.issuer.url()));
    denied(
        rig.service
            .exchange_with_role(&token, ACCOUNT, REPO, ROLE, &rig.iam)
            .await,
        "outside_role_boundary",
    );
    assert!(rig.iam.role_sessions_of(&sa_principal()).is_empty());
}

#[tokio::test]
async fn an_unpinned_binding_is_legacy_only() {
    let rig = rig_unpinned().await;
    let _rev = seed_happy(&rig).await;
    let legacy_token = sign(&claims(&rig.issuer.url()));
    rig.service
        .exchange(&legacy_token, ACCOUNT, REPO)
        .await
        .expect("the legacy exchange ignores the pin");
    let token = sign(&claims(&rig.issuer.url()));
    denied(
        rig.service
            .exchange_with_role(&token, ACCOUNT, REPO, ROLE, &rig.iam)
            .await,
        "binding_resource_unpinned",
    );
    assert!(rig.iam.role_sessions_of(&sa_principal()).is_empty());
}

// ---- AC#3: workload and human credentials never cross -------------------------

fn user_jwt() -> String {
    let n = now();
    let body = json!({
        "sub": "hrn:hodei:iam::acme:User/alice",
        "account": ACCOUNT,
        "exp": n + 300,
        "iss": "https://issuer.example",
        "aud": AUDIENCE,
    });
    encode(
        &Header::new(Algorithm::HS256),
        &body,
        &EncodingKey::from_secret(USER_SECRET.as_bytes()),
    )
    .unwrap()
}

#[tokio::test]
async fn workload_and_human_credentials_never_cross() {
    let rig = rig().await;
    let _rev = seed_happy(&rig).await;
    let token = sign(&claims(&rig.issuer.url()));
    let exchange = rig
        .service
        .exchange_with_role(&token, ACCOUNT, REPO, ROLE, &rig.iam)
        .await
        .expect("a role-bound workload credential");
    let session_id = exchange.role_session.clone().expect("a session id");

    let human_auth = JwtAuthenticator::from_secret(
        USER_SECRET,
        "https://issuer.example".to_string(),
        AUDIENCE.to_string(),
    )
    .unwrap();

    // A workload credential is not a human credential…
    assert!(
        human_auth
            .authenticate(&Credentials::bearer(&exchange.credential))
            .await
            .is_err()
    );
    // …and the bare role-session id is not a credential anywhere:
    // hodei-iam 0.2.0 mints sequential ids, so no surface here accepts
    // one (see the opaque-id reserve in `publishers::role_adapter`).
    assert!(session_id.starts_with("rs-"));
    assert!(
        human_auth
            .authenticate(&Credentials::bearer(&session_id))
            .await
            .is_err()
    );
    assert!(matches!(
        rig.service
            .verify_credential_with_iam(&session_id, Some(&rig.iam))
            .await,
        Err(GateError::Invalid)
    ));

    // A human bearer is not a workload credential…
    let human = user_jwt();
    assert!(rig.iam.role_sessions_of(&sa_principal()).len() == 1);
    assert!(matches!(
        rig.service.verify_credential(&human).await,
        Err(GateError::Invalid)
    ));
    denied(
        rig.service
            .exchange_with_role(&human, ACCOUNT, REPO, ROLE, &rig.iam)
            .await,
        "algorithm_not_allowed",
    );
    // …nor a legacy publisher credential at the exchange.
    assert!(matches!(
        rig.service.exchange(&human, ACCOUNT, REPO).await,
        Err(ExchangeError::Denied("algorithm_not_allowed"))
    ));
    // The human token created no session and assumption count is unchanged.
    assert_eq!(rig.iam.role_sessions_of(&sa_principal()).len(), 1);
}

// ---- Lifecycle: operation, then every withdrawal denies ----------------------

#[tokio::test]
async fn withdrawal_of_assignment_session_or_binding_denies_at_the_gate() {
    let rig = rig().await;
    let admin = context_of(ADMIN).await;
    let _rev = seed_happy(&rig).await;

    // Operation: the role-bound credential verifies and uploads here.
    let token = sign(&claims(&rig.issuer.url()));
    let exchange = rig
        .service
        .exchange_with_role(&token, ACCOUNT, REPO, ROLE, &rig.iam)
        .await
        .expect("a live role credential");
    assert!(
        rig.service
            .verify_credential_with_iam(&exchange.credential, Some(&rig.iam))
            .await
            .is_ok()
    );

    // Withdraw the assignment: the next authoritative validation denies.
    rig.iam
        .unassign_role(
            &admin,
            key("unassign-sa"),
            rig.iam.current_revision(),
            RoleId::new(ROLE).unwrap(),
            sa_principal(),
        )
        .await
        .expect("withdraw the assignment");
    assert!(matches!(
        rig.service
            .verify_credential_with_iam(&exchange.credential, Some(&rig.iam))
            .await,
        Err(GateError::Invalid)
    ));
    let token = sign(&claims(&rig.issuer.url()));
    denied(
        rig.service
            .exchange_with_role(&token, ACCOUNT, REPO, ROLE, &rig.iam)
            .await,
        "receiver_not_trusted",
    );

    // Reassign, mint again, then revoke the session explicitly.
    rig.iam
        .assign_role(
            &admin,
            key("reassign-sa"),
            rig.iam.current_revision(),
            RoleId::new(ROLE).unwrap(),
            sa_principal(),
        )
        .await
        .expect("reassign the role");
    let token = sign(&claims(&rig.issuer.url()));
    let exchange = rig
        .service
        .exchange_with_role(&token, ACCOUNT, REPO, ROLE, &rig.iam)
        .await
        .expect("a fresh role credential");
    let session_id =
        hodei_authz::RoleSessionId::new(exchange.role_session.clone().unwrap()).unwrap();
    rig.iam
        .revoke_role_session(
            &admin,
            key("revoke-session"),
            rig.iam.current_revision(),
            &session_id,
        )
        .await
        .expect("revoke the session");
    assert!(matches!(
        rig.service
            .verify_credential_with_iam(&exchange.credential, Some(&rig.iam))
            .await,
        Err(GateError::Invalid)
    ));

    // Mint once more, then remove the binding itself.
    let token = sign(&claims(&rig.issuer.url()));
    let exchange = rig
        .service
        .exchange_with_role(&token, ACCOUNT, REPO, ROLE, &rig.iam)
        .await
        .expect("another fresh role credential");
    assert!(rig.registry.delete(ACCOUNT, REPO, "ci-main").await.unwrap());
    assert!(matches!(
        rig.service
            .verify_credential_with_iam(&exchange.credential, Some(&rig.iam))
            .await,
        Err(GateError::Invalid)
    ));
}

#[tokio::test]
async fn a_binding_recreated_with_other_content_does_not_resurrect_the_credential() {
    let rig = rig().await;
    let _rev = seed_happy(&rig).await;
    let token = sign(&claims(&rig.issuer.url()));
    let exchange = rig
        .service
        .exchange_with_role(&token, ACCOUNT, REPO, ROLE, &rig.iam)
        .await
        .expect("a live role credential");

    // Same id, different subject: the fingerprint no longer matches.
    assert!(rig.registry.delete(ACCOUNT, REPO, "ci-main").await.unwrap());
    let mut replacement = record(&rig.issuer, RESOURCE_HRN);
    replacement.subject = "repo:acme/app:ref:refs/heads/other".into();
    rig.registry.put(&replacement).await.unwrap();
    assert!(matches!(
        rig.service
            .verify_credential_with_iam(&exchange.credential, Some(&rig.iam))
            .await,
        Err(GateError::Invalid)
    ));
}

// ---- Review F1: the legacy fingerprint is untouched ---------------------------

#[test]
fn unpinned_binding_fingerprint_is_byte_identical_to_the_pre_hsp574_base() {
    use sha2::{Digest, Sha256};
    let legacy = TrustedPublisher {
        id: "ci-main".into(),
        account: ACCOUNT.into(),
        repository: REPO.into(),
        issuer: "http://127.0.0.1:9".into(),
        audience: AUDIENCE.into(),
        jwks_url: "http://127.0.0.1:9/jwks".into(),
        subject: SUBJECT.into(),
        claims: BTreeMap::from([
            ("repository".to_string(), "acme/app".to_string()),
            ("ref".to_string(), "refs/heads/main".to_string()),
            ("workflow".to_string(), "release.yml".to_string()),
        ]),
        resource_hrn: String::new(),
        created_by: ADMIN.into(),
        created_at: "2026-01-01T00:00:00Z".into(),
    };
    // The pre-HSP-574 canonical: exactly these 8 elements, in this form.
    let base = json!([
        legacy.id,
        legacy.account,
        legacy.repository,
        legacy.issuer,
        legacy.audience,
        legacy.jwks_url,
        legacy.subject,
        legacy.claims,
    ]);
    assert_eq!(
        base.to_string(),
        "[\"ci-main\",\"acme\",\"releases\",\"http://127.0.0.1:9\",\"hodei-artifacts\",\
         \"http://127.0.0.1:9/jwks\",\"repo:acme/app:ref:refs/heads/main\",\
         {\"ref\":\"refs/heads/main\",\"repository\":\"acme/app\",\"workflow\":\"release.yml\"}]"
    );
    let base_fp: String = Sha256::digest(base.to_string().as_bytes())
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();
    assert_eq!(legacy.fingerprint(), base_fp);
    // A pin joins the digest (and must rotate it).
    let pinned = TrustedPublisher {
        resource_hrn: RESOURCE_HRN.into(),
        ..legacy
    };
    assert_ne!(pinned.fingerprint(), base_fp);
}

// ---- Review F2: the pin must correspond to the verified binding ----------------

#[tokio::test]
async fn a_pin_naming_another_account_or_repository_never_issues() {
    for pin in [
        "hrn:hodei:artifacts:eu:other:repository/releases",
        "hrn:hodei:artifacts:eu:acme:repository/other",
    ] {
        let rig = rig_with_hrn(pin).await;
        // Even a role whose ceiling allows the mismatched resource
        // must not issue: the pin does not name this binding.
        let admin = context_of(ADMIN).await;
        let pin_ceiling = AuthorityBoundary::new([actions::upload_asset()], [pin]).unwrap();
        let _rev = seed_role(
            &rig.iam,
            &admin,
            BTreeSet::from([sa_principal()]),
            BTreeSet::from([rig.issuer.url()]),
            pin_ceiling,
        )
        .await;
        // The legacy exchange still ignores the pin…
        let legacy_token = sign(&claims(&rig.issuer.url()));
        rig.service
            .exchange(&legacy_token, ACCOUNT, REPO)
            .await
            .expect("the legacy exchange ignores the pin");
        // …but the role adapter refuses a pin that does not name this
        // binding, and creates no session.
        let token = sign(&claims(&rig.issuer.url()));
        denied(
            rig.service
                .exchange_with_role(&token, ACCOUNT, REPO, ROLE, &rig.iam)
                .await,
            "binding_resource_unpinned",
        );
        assert!(rig.iam.role_sessions_of(&sa_principal()).is_empty());
    }
}
