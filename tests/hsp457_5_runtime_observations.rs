//! The admitted runtime observations, over the real router in
//! memory: the gates this surface owes before any store is read.
//!
//! The account is the verified principal's and the selector is the
//! artifact HRN, exactly like the risk assessment beside this route:
//! an anonymous caller is the house 401 before the query is even
//! looked at, a missing, empty, malformed or non-artifact selector
//! is the house 400, and a deployment that did not wire the evidence
//! context answers unavailable — for a foreign artifact exactly as
//! for an own one, so the status itself carries no existence oracle.
//!
//! The projected happy paths (an observed entry with its digest,
//! instants, deployment and TTL; an expired entry declared expired,
//! never withdrawn; a withdrawn entry out of the list; no configured
//! inventory never complete; a foreign artifact's honest empty) read
//! `GraphQuery` and the evidence store, whose production adapters
//! are Dgraph-backed and whose `KnowledgeStores` are concrete: they
//! are covered by the projection unit tests in the handler module
//! and by `hsp457_5_runtime_observations_dgraph_it` against a real
//! Dgraph, gated on `HODEI_GRAPH_IT_ENDPOINT`.

use std::sync::Arc;

use async_trait::async_trait;
use axum::body::Body;
use axum::http::{Request, StatusCode};
use cedar_policy::Entities;
use hodei_artifacts_api::app_state::AppState;
use hodei_artifacts_api::authorization::AuthorizerPort;
use hodei_artifacts_api::composition_root::CompositionRoot;
use hodei_artifacts_api::{AppConfig, router::build_router};
use hodei_authz::cedar::CedarAuthorizer;
use hodei_authz::hrn_mapper::HrnCedarMapper;
use hodei_authz::{
    AccountId, AuthenticationError, Credentials, PrincipalAuthenticator, PrincipalClaims,
    PrincipalId,
};
use hodei_policies::build_schema::error::BuildSchemaError;
use hodei_policies::build_schema::ports::SchemaStoragePort;
use serde_json::{Value, json};
use tower::ServiceExt;

const ACME: &str = "acme";
const GLOBEX: &str = "globex";

fn hex64(c: char) -> String {
    c.to_string().repeat(64)
}

fn own_subject() -> String {
    format!(
        "hrn:hodei:artifacts:eu:{ACME}:artifact/widgets-sha256-{}",
        hex64('a')
    )
}

fn foreign_subject() -> String {
    format!(
        "hrn:hodei:artifacts:eu:{GLOBEX}:artifact/widgets-sha256-{}",
        hex64('a')
    )
}

/// The credential verifier of the test: the token is the name of the person.
struct TestAuthenticator;

#[async_trait]
impl PrincipalAuthenticator for TestAuthenticator {
    async fn authenticate(
        &self,
        credentials: &Credentials,
    ) -> Result<PrincipalClaims, AuthenticationError> {
        let token = match credentials {
            Credentials::Bearer(token) => token.as_str(),
            _ => return Err(AuthenticationError::InvalidCredentials),
        };
        let account = match token {
            "alice" => ACME,
            "bob" => GLOBEX,
            _ => return Err(AuthenticationError::InvalidCredentials),
        };
        Ok(PrincipalClaims::new(
            PrincipalId::new(format!("hrn:hodei:iam::{account}:User/{token}")).unwrap(),
            AccountId::new(account).unwrap(),
        ))
    }
}

/// The schema storage of the test: this surface does not touch it.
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

/// The policy adapter of the test: this surface does not touch the policies.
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

fn permit_all() -> Arc<dyn AuthorizerPort> {
    Arc::new(hodei_artifacts_api::authorization::SharedAuthorizer::new(
        Arc::new(
            CedarAuthorizer::from_policies_unchecked(
                "permit(principal, action, resource);",
                Entities::empty(),
                Arc::new(HrnCedarMapper),
            )
            .expect("the authorizer of the test"),
        ),
    ))
}

/// The router of the test, with NO knowledge stores wired: the
/// surface must say unavailable, never an invented empty.
fn the_router() -> axum::Router {
    let root =
        CompositionRoot::production(Arc::new(StubSchemaStorage), Arc::new(StubPolicyAdapter));
    let state = AppState::from_composition_root("test".to_string(), root)
        .with_authorization(permit_all())
        .with_authenticator(Arc::new(TestAuthenticator));
    let mut config = AppConfig::default();
    config.security.admin_api_enabled = true;
    build_router(state, &config)
}

async fn get(
    router: &axum::Router,
    path: &str,
    token: Option<&str>,
) -> (StatusCode, Value, String) {
    let mut builder = Request::builder().method("GET").uri(path);
    if let Some(token) = token {
        builder = builder.header("authorization", format!("Bearer {token}"));
    }
    let response = router
        .clone()
        .oneshot(builder.body(Body::empty()).expect("request"))
        .await
        .expect("the router answers");
    let status = response.status();
    let challenge = response
        .headers()
        .get(axum::http::header::WWW_AUTHENTICATE)
        .and_then(|value| value.to_str().ok())
        .unwrap_or_default()
        .to_string();
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .expect("body");
    let text = String::from_utf8(bytes.to_vec()).expect("utf8");
    let value = serde_json::from_str(&text).unwrap_or(Value::Null);
    (status, value, challenge)
}

fn observations_uri(subject: Option<&str>) -> String {
    match subject {
        Some(subject) => {
            let encoded = subject.replace(':', "%3A").replace('/', "%2F");
            format!("/api/v1/runtime/observations?artifact_hrn={encoded}")
        }
        None => "/api/v1/runtime/observations".to_string(),
    }
}

#[tokio::test]
async fn anonymous_is_401_before_the_selector_is_looked_at() {
    let router = the_router();
    // Even with a malformed selector, authentication decides first:
    // the answer must not describe a path the caller may not know.
    let (status, body, challenge) = get(
        &router,
        "/api/v1/runtime/observations?artifact_hrn=garbage",
        None,
    )
    .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED, "{body}");
    assert_eq!(body["error"], json!("unauthenticated"), "{body}");
    assert!(challenge.contains("Bearer"), "challenge: {challenge}");

    let (status, _, challenge) = get(
        &router,
        &observations_uri(Some(&own_subject())),
        Some("mallory"),
    )
    .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    assert!(challenge.contains("Bearer"), "challenge: {challenge}");
}

#[tokio::test]
async fn a_missing_empty_malformed_or_non_artifact_selector_is_400() {
    let router = the_router();
    let cases: Vec<Option<String>> = vec![
        None,
        Some(String::new()),
        Some("not-a-hrn".to_string()),
        Some("hrn:hodei:iam:eu:acme:User/alice".to_string()),
        Some("hrn:hodei:artifacts:eu:acme:repository/widgets".to_string()),
        Some(format!(
            "hrn:other:artifacts:eu:{ACME}:artifact/widgets-sha256-{}",
            hex64('a')
        )),
    ];
    for case in &cases {
        let uri = observations_uri(case.as_deref());
        let (status, body, _) = get(&router, &uri, Some("alice")).await;
        assert_eq!(
            status,
            StatusCode::BAD_REQUEST,
            "selector {case:?} at {uri} must be the house 400: {body}"
        );
        assert_eq!(body["error"], json!("invalid"), "{body}");
    }
}

#[tokio::test]
async fn without_the_evidence_context_the_surface_is_unavailable_never_empty() {
    let router = the_router();
    // Own artifact: unavailable, because nothing is wired to read.
    let (status, body, _) = get(
        &router,
        &observations_uri(Some(&own_subject())),
        Some("alice"),
    )
    .await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{body}");
    assert_eq!(body["error"], json!("unavailable"), "{body}");

    // Foreign artifact: the same unavailable. The status must not
    // distinguish whose artifact was asked about.
    let (foreign_status, foreign_body, _) = get(
        &router,
        &observations_uri(Some(&foreign_subject())),
        Some("alice"),
    )
    .await;
    assert_eq!(
        foreign_status,
        StatusCode::SERVICE_UNAVAILABLE,
        "{foreign_body}"
    );
    assert_eq!(foreign_body, body, "no oracle through the unwired surface");
}
