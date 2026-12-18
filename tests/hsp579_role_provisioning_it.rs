//! HSP-579 (PROP-I-09): HTTP role provisioning in Artifacts.
//!
//! Over the real production router (`build_router` + `oneshot`):
//! an authorized administrator defines a role and assigns it to a
//! workload over HTTP; the workload assumes it through the IAM
//! service with a bounded session; deactivating the role over
//! HTTP denies the next validation and the next assumption.
//! Negatives: unwired authority mounts nothing (404) and
//! announces no `iam_admin` capability; a caller without the IAM
//! permission is refused (403) without mutating; a delegated
//! (on-behalf-of) context cannot administer (403, inherited from
//! the service guard, not reimplemented); an idempotent replay
//! returns the stored result with no double effect; a stale
//! expected revision conflicts (409).

use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use async_trait::async_trait;
use axum::body::Body;
use axum::http::{Request, StatusCode, header};
use hodei_artifacts_api::authorization::AuthorizerPort;
use hodei_artifacts_api::composition_root::CompositionRoot;
use hodei_artifacts_api::iam_admin::IamAdminService;
use hodei_artifacts_api::{AppConfig, AppState, build_router};
use hodei_authz::{
    AccountId, AuthenticationError, AuthorizationOutcome, AuthorizationRequest, Credentials,
    DenyReason, ExternalIdentity, FreshnessPolicy, PrincipalAuthenticator, PrincipalClaims,
    PrincipalId, RoleId, VerifiedContext, verify_principal,
};
use hodei_iam::features::create_policy::dto::{CreatePolicyCommand, CreatedPolicy};
use hodei_iam::features::create_policy::error::CreatePolicyError;
use hodei_iam::features::create_policy::ports::CreatePolicyPort;
use hodei_iam::features::delete_policy::error::DeletePolicyError;
use hodei_iam::features::delete_policy::ports::DeletePolicyPort;
use hodei_iam::features::evaluate_iam_policies::ports::{PolicyFinderError, PolicyFinderPort};
use hodei_iam::features::get_policy::dto::PolicyView;
use hodei_iam::features::get_policy::error::GetPolicyError;
use hodei_iam::features::get_policy::ports::PolicyReader;
use hodei_iam::features::list_policies::dto::{ListPoliciesQuery, ListPoliciesResponse};
use hodei_iam::features::list_policies::error::ListPoliciesError;
use hodei_iam::features::list_policies::ports::PolicyLister;
use hodei_iam::features::update_policy::dto::UpdatePolicyCommand;
use hodei_iam::features::update_policy::error::UpdatePolicyError;
use hodei_iam::features::update_policy::ports::UpdatePolicyPort;
use hodei_iam_admin::{AdminError, IdempotencyKey, RoleSessionError};
use hodei_policies::build_schema::error::BuildSchemaError;
use hodei_policies::build_schema::ports::SchemaStoragePort;
use kernel::Hrn;
use serde_json::{Value, json};
use tower::ServiceExt;

const ACCOUNT: &str = "acme";
const ADMIN: &str = "hrn:hodei:iam::acme:User/admin";
const MALLORY: &str = "hrn:hodei:iam::acme:User/mallory";
const WORKLOAD: &str = "hrn:hodei:iam::acme:ServiceAccount/ci";
const ORIGIN: &str = "https://ci.example.test";
const ROLE: &str = "publisher";
const RESOURCE_HRN: &str = "hrn:hodei:artifacts:eu:acme:repository/releases";

fn now_secs() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs() as i64
}

fn account() -> AccountId {
    AccountId::new(ACCOUNT).unwrap()
}

fn principal(subject: &str) -> PrincipalId {
    PrincipalId::new(subject).unwrap()
}

/// Synchronous gate stub: the administrator may administer and
/// reach the admin API; mallory reaches the admin API only; the
/// workload may only assume roles.
struct GateStub;

impl AuthorizerPort for GateStub {
    fn authorize(&self, request: &AuthorizationRequest) -> AuthorizationOutcome {
        let subject = request.context().principal().subject().as_str();
        let action = request.action().name();
        let allowed = match action {
            "AccessAdminApi" => subject == ADMIN || subject == MALLORY,
            "AssumeRole" => subject == WORKLOAD,
            _ => subject == ADMIN,
        };
        if allowed {
            AuthorizationOutcome::Permit
        } else {
            AuthorizationOutcome::deny(DenyReason::NoMatchingPolicy)
        }
    }
}

struct TokenAuthenticator;

#[async_trait]
impl PrincipalAuthenticator for TokenAuthenticator {
    async fn authenticate(
        &self,
        credentials: &Credentials,
    ) -> Result<PrincipalClaims, AuthenticationError> {
        let Credentials::Bearer(token) = credentials else {
            return Err(AuthenticationError::InvalidCredentials);
        };
        match token.as_str() {
            "admin-token" => Ok(PrincipalClaims::new(principal(ADMIN), account())),
            "mallory-token" => Ok(PrincipalClaims::new(principal(MALLORY), account())),
            "delegated-token" => Ok(
                PrincipalClaims::new(principal(ADMIN), account()).with_actor(principal(MALLORY))
            ),
            _ => Err(AuthenticationError::InvalidCredentials),
        }
    }
}

struct StaticClaims(PrincipalClaims);

#[async_trait]
impl PrincipalAuthenticator for StaticClaims {
    async fn authenticate(
        &self,
        _credentials: &Credentials,
    ) -> Result<PrincipalClaims, AuthenticationError> {
        Ok(self.0.clone())
    }
}

async fn workload_context() -> VerifiedContext {
    let external = ExternalIdentity::new(ORIGIN, principal("ci-sub")).unwrap();
    let claims =
        PrincipalClaims::new(principal(WORKLOAD), account()).with_external_identity(external);
    VerifiedContext::from_principal(
        verify_principal(&StaticClaims(claims), &Credentials::bearer("stub"))
            .await
            .unwrap(),
    )
}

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
impl CreatePolicyPort for StubPolicyAdapter {
    async fn create(
        &self,
        _command: CreatePolicyCommand,
    ) -> Result<CreatedPolicy, CreatePolicyError> {
        Err(CreatePolicyError::StorageError("stub".into()))
    }
}

#[async_trait]
impl PolicyReader for StubPolicyAdapter {
    async fn get_by_hrn(&self, _hrn: &Hrn) -> Result<PolicyView, GetPolicyError> {
        Err(GetPolicyError::PolicyNotFound("stub".into()))
    }
}

#[async_trait]
impl PolicyLister for StubPolicyAdapter {
    async fn list(
        &self,
        _query: ListPoliciesQuery,
    ) -> Result<ListPoliciesResponse, ListPoliciesError> {
        Ok(ListPoliciesResponse {
            policies: vec![],
            total_count: 0,
            has_next_page: false,
            has_previous_page: false,
        })
    }
}

#[async_trait]
impl UpdatePolicyPort for StubPolicyAdapter {
    async fn update(
        &self,
        _command: UpdatePolicyCommand,
    ) -> Result<hodei_iam::features::update_policy::dto::PolicyView, UpdatePolicyError> {
        Err(UpdatePolicyError::PolicyNotFound("stub".into()))
    }
}

#[async_trait]
impl DeletePolicyPort for StubPolicyAdapter {
    async fn delete(&self, _policy_id: &str) -> Result<(), DeletePolicyError> {
        Ok(())
    }
}

#[async_trait]
impl PolicyFinderPort for StubPolicyAdapter {
    async fn get_effective_policies(
        &self,
        _principal_hrn: &Hrn,
    ) -> Result<kernel::domain::policy::HodeiPolicySet, PolicyFinderError> {
        Ok(kernel::domain::policy::HodeiPolicySet::new(Vec::new()))
    }
}

fn http_state(service: Option<Arc<IamAdminService>>) -> AppState {
    let shared: Arc<dyn AuthorizerPort> = Arc::new(GateStub);
    let root =
        CompositionRoot::production(Arc::new(StubSchemaStorage), Arc::new(StubPolicyAdapter));
    let state = AppState::from_composition_root("test".to_string(), root)
        .with_authenticator(Arc::new(TokenAuthenticator))
        .with_authorization(shared);
    match service {
        Some(service) => state.with_iam_admin(service),
        None => state,
    }
}

fn wired_service() -> Arc<IamAdminService> {
    let shared: Arc<dyn AuthorizerPort> = Arc::new(GateStub);
    Arc::new(IamAdminService::with_in_memory_store(
        hodei_artifacts_api::iam_admin::authorization_port(shared),
    ))
}

async fn post(
    app: &axum::Router,
    uri: &str,
    token: &str,
    key: &str,
    revision: u64,
    body: Value,
) -> (StatusCode, Value) {
    let response = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri(uri)
                .header(header::AUTHORIZATION, format!("Bearer {token}"))
                .header(header::CONTENT_TYPE, "application/json")
                .header("Idempotency-Key", key)
                .header("X-Expected-Revision", revision.to_string())
                .body(Body::from(body.to_string()))
                .expect("request"),
        )
        .await
        .expect("response");
    let status = response.status();
    let bytes = axum::body::to_bytes(response.into_body(), 1 << 20)
        .await
        .expect("body");
    let value = serde_json::from_slice(&bytes)
        .unwrap_or_else(|_| Value::String(String::from_utf8_lossy(&bytes).into_owned()));
    (status, value)
}

fn define_body() -> Value {
    json!({
        "role": ROLE,
        "trust_principals": [ADMIN],
        "trust_groups": [],
        "trust_origins": [ORIGIN],
        "ceiling_actions": ["artifacts/UploadAsset"],
        "ceiling_resource_prefixes": [RESOURCE_HRN],
        "max_duration_secs": 900
    })
}

#[tokio::test]
async fn http_define_assign_assume_and_deactivate_denies_next_validation() {
    let service = wired_service();
    let mut config = AppConfig::default();
    config.security.admin_api_enabled = true;
    let app = build_router(http_state(Some(service.clone())), &config);

    // The workload identity exists (created over HTTP like every
    // other administration mutation).
    let (status, created) = post(
        &app,
        "/api/v1/iam-admin/identities",
        "admin-token",
        "hsp579-create-workload",
        service.current_revision(),
        json!({"subject": WORKLOAD, "status": "active"}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "create workload: {created}");
    let revision = created["revision"].as_u64().expect("revision");

    // Define the role over HTTP: trust initially names only the
    // administrator; assignment to the workload is separate.
    let (status, defined) = post(
        &app,
        "/api/v1/iam-admin/roles",
        "admin-token",
        "hsp579-define-role",
        revision,
        define_body(),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "define role: {defined}");
    let defined_revision = defined["revision"].as_u64().expect("revision");

    // Idempotent replay: same key and payload returns the stored
    // result; the revision does not advance a second time.
    let (status, replayed) = post(
        &app,
        "/api/v1/iam-admin/roles",
        "admin-token",
        "hsp579-define-role",
        revision,
        define_body(),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "replay define: {replayed}");
    assert_eq!(replayed["revision"], defined["revision"]);
    assert_eq!(service.current_revision(), defined_revision);

    // Assign the role to the workload over HTTP.
    let (status, assigned) = post(
        &app,
        "/api/v1/iam-admin/roles/assign",
        "admin-token",
        "hsp579-assign-role",
        defined_revision,
        json!({"role": ROLE, "target": WORKLOAD}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "assign role: {assigned}");
    assert_eq!(service.role_sessions_of(&principal(WORKLOAD)).len(), 0);

    // The workload assumes the role through the service: bounded
    // by the ceiling defined over HTTP.
    let workload = workload_context().await;
    let ceiling = hodei_authz::AuthorityBoundary::new(
        [hodei_artifacts_api::actions::upload_asset()],
        [RESOURCE_HRN],
    )
    .unwrap();
    let assumed = service
        .assume_role(
            &workload,
            IdempotencyKey::new("hsp579-assume").unwrap(),
            service.current_revision(),
            RoleId::new(ROLE).unwrap(),
            ceiling,
            300,
            now_secs(),
            None,
        )
        .await
        .expect("workload assumes its assigned role");
    assert!(assumed.session.boundary.allows(
        &hodei_artifacts_api::actions::upload_asset(),
        &RESOURCE_HRN.parse().unwrap(),
    ));

    // Validation passes under the authoritative profile.
    let validated = service
        .validate_role_session(
            assumed.session.id(),
            now_secs(),
            &FreshnessPolicy::authoritative(),
        )
        .expect("live session validates");
    assert_eq!(validated.effective_role(), &RoleId::new(ROLE).unwrap());

    // Deactivate the role over HTTP: the next validation denies.
    let (status, deactivated) = post(
        &app,
        "/api/v1/iam-admin/roles/deactivate",
        "admin-token",
        "hsp579-deactivate-role",
        service.current_revision(),
        json!({"role": ROLE}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "deactivate role: {deactivated}");
    let denied = service.validate_role_session(
        assumed.session.id(),
        now_secs(),
        &FreshnessPolicy::authoritative(),
    );
    assert!(
        matches!(denied, Err(RoleSessionError::Revoked(_))),
        "deactivation must deny the next validation, got {denied:?}"
    );

    // And the next assumption is refused as inactive.
    let reassumed = service
        .assume_role(
            &workload,
            IdempotencyKey::new("hsp579-assume-again").unwrap(),
            service.current_revision(),
            RoleId::new(ROLE).unwrap(),
            hodei_authz::AuthorityBoundary::new(
                [hodei_artifacts_api::actions::upload_asset()],
                [RESOURCE_HRN],
            )
            .unwrap(),
            300,
            now_secs(),
            None,
        )
        .await;
    assert!(
        matches!(reassumed, Err(AdminError::RoleInactive(_))),
        "deactivated role must refuse assumption, got {reassumed:?}"
    );
}

#[tokio::test]
async fn unwired_mount_answers_404_and_announces_no_capability() {
    let service = wired_service();
    let mut config = AppConfig::default();
    config.security.admin_api_enabled = true;

    let unwired = build_router(http_state(None), &config);
    let (status, _) = post(
        &unwired,
        "/api/v1/iam-admin/roles",
        "admin-token",
        "hsp579-unwired-define",
        0,
        define_body(),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    let capabilities = unwired
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/v1/capabilities")
                .header(header::AUTHORIZATION, "Bearer admin-token")
                .body(Body::empty())
                .expect("request"),
        )
        .await
        .expect("response");
    assert_eq!(capabilities.status(), StatusCode::OK);
    let bytes = axum::body::to_bytes(capabilities.into_body(), 1 << 20)
        .await
        .expect("body");
    let value: Value = serde_json::from_slice(&bytes).expect("capabilities json");
    assert_eq!(
        value["deployment"]["iam_admin"]["available"],
        Value::Bool(false),
        "unwired deployment must not announce IAM administration: {value}"
    );

    // Wired: the same capability is announced.
    let wired = build_router(http_state(Some(service)), &config);
    let capabilities = wired
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/v1/capabilities")
                .header(header::AUTHORIZATION, "Bearer admin-token")
                .body(Body::empty())
                .expect("request"),
        )
        .await
        .expect("response");
    let bytes = axum::body::to_bytes(capabilities.into_body(), 1 << 20)
        .await
        .expect("body");
    let value: Value = serde_json::from_slice(&bytes).expect("capabilities json");
    assert_eq!(
        value["deployment"]["iam_admin"]["available"],
        Value::Bool(true)
    );
}

#[tokio::test]
async fn unauthorized_delegated_and_stale_revision_are_refused_without_mutation() {
    let service = wired_service();
    let mut config = AppConfig::default();
    config.security.admin_api_enabled = true;
    let app = build_router(http_state(Some(service.clone())), &config);
    let revision_before = service.current_revision();

    // No IAM permission: 403, no mutation.
    let (status, _) = post(
        &app,
        "/api/v1/iam-admin/roles",
        "mallory-token",
        "hsp579-mallory-define",
        revision_before,
        define_body(),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert_eq!(service.current_revision(), revision_before);

    // Delegated (on-behalf-of) context: refused by the service
    // guard before the gate, 403, no mutation.
    let (status, _) = post(
        &app,
        "/api/v1/iam-admin/roles",
        "delegated-token",
        "hsp579-delegated-define",
        revision_before,
        define_body(),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert_eq!(service.current_revision(), revision_before);

    // Stale expected revision: 409, no mutation.
    let (status, _) = post(
        &app,
        "/api/v1/iam-admin/roles",
        "admin-token",
        "hsp579-stale-define",
        revision_before + 99,
        define_body(),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(service.current_revision(), revision_before);
}
