//! The contextual risk assessment, over the real router in memory: a
//! read of what the impact graph measured of one subject of the
//! caller's own account, with the three dimensions separated and
//! every unknown declared.
//!
//! The honesty this surface owes, and that these cases pin:
//!
//! - A subject nobody measured says `unknown` in the three
//!   dimensions, with every count `null`: the absence of a measurement
//!   is not a zero, and a stray count under an unmeasured reading is
//!   never presented as one — `criticals`, `reaching` and
//!   `critical_known` included.
//! - A complete reading measures the dependency dimension and only
//!   it: code reachability and exposure have no wired producer in
//!   this cut, so they stay `unknown` and the observed exposure stays
//!   `null` — unknown is never dressed as `not_exposed`, and no
//!   `exposed`/`not_exposed` verdict is invented.
//! - A stale reading is `partial`, counts and all, with what it left
//!   out named: a partial answer never passes for a whole one.
//! - A subject of another account answers the same unknown as an
//!   unmeasured one, and its tenant is never read: no existence
//!   oracle, and none of its facts travel.
//! - The account comes from the verified credential; a malformed HRN
//!   is the house 400 and an anonymous caller the house 401 before
//!   the query is even looked at.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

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
use hodei_risk_storage::subject_risk::{
    FactsCoverage, RiskFactsError, RiskFactsReader, SubjectFacts,
};
use kernel::Hrn;
use serde_json::{Value, json};
use tower::ServiceExt;

const ACME: &str = "acme";
const GLOBEX: &str = "globex";
const ACME_SUBJECT: &str = "hrn:hodei:artifacts:eu:acme:artifact/web-1.0.0";
const GLOBEX_SUBJECT: &str = "hrn:hodei:artifacts:eu:globex:artifact/web-1.0.0";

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
    ) -> Result<hodei_iam::features::create_policy::dto::CreatedPolicy, hodei_iam::features::create_policy::error::CreatePolicyError>
    {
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
        Err(hodei_iam::features::update_policy::error::UpdatePolicyError::PolicyNotFound(
            "stub".into(),
        ))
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

/// The risk facts reader of the test: seeded facts per subject, an
/// unmeasured answer for anything not seeded, and every call recorded
/// so a case can prove whose tenant was read — or that none was.
#[derive(Default)]
struct StubRiskFacts {
    by_subject: HashMap<String, SubjectFacts>,
    failing: bool,
    calls: Mutex<Vec<(String, String)>>,
}

impl StubRiskFacts {
    fn seeded(facts: Vec<(&str, SubjectFacts)>) -> Arc<Self> {
        Arc::new(Self {
            by_subject: facts
                .into_iter()
                .map(|(subject, facts)| (subject.to_string(), facts))
                .collect(),
            failing: false,
            calls: Mutex::new(Vec::new()),
        })
    }

    fn failing() -> Arc<Self> {
        Arc::new(Self {
            failing: true,
            ..Self::default()
        })
    }

    fn calls(&self) -> Vec<(String, String)> {
        self.calls.lock().unwrap().clone()
    }
}

#[async_trait]
impl RiskFactsReader for StubRiskFacts {
    async fn risk_facts(
        &self,
        tenant: &Hrn,
        subject: &Hrn,
    ) -> Result<SubjectFacts, RiskFactsError> {
        self.calls
            .lock()
            .unwrap()
            .push((tenant.to_string(), subject.to_string()));
        if self.failing {
            return Err(RiskFactsError::Unavailable("stub".to_string()));
        }
        Ok(self
            .by_subject
            .get(&subject.to_string())
            .cloned()
            .unwrap_or_else(SubjectFacts::unknown))
    }
}

/// The router of the test, over the risk reader it is told to run.
fn the_router(risk_facts: Arc<StubRiskFacts>) -> axum::Router {
    let root =
        CompositionRoot::production(Arc::new(StubSchemaStorage), Arc::new(StubPolicyAdapter));
    let state = AppState::from_composition_root("test".to_string(), root)
        .with_authorization(permit_all())
        .with_authenticator(Arc::new(TestAuthenticator))
        .with_risk_facts(risk_facts);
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

fn assessment_uri(subject: &str) -> String {
    let encoded = subject.replace(':', "%3A").replace('/', "%2F");
    format!("/api/v1/risk/assessments?artifact_hrn={encoded}")
}

fn facts(
    coverage: FactsCoverage,
    critical_known: u32,
    critical_reachable: u32,
    advisories_reaching: u32,
    named: &[&str],
    version: u64,
) -> SubjectFacts {
    SubjectFacts {
        critical_known,
        critical_reachable,
        advisories_reaching,
        advisories_named: named.iter().map(|name| name.to_string()).collect(),
        criticals_named: Vec::new(),
        version,
        established: coverage == FactsCoverage::Complete,
        coverage,
    }
}

fn complete_facts() -> SubjectFacts {
    facts(
        FactsCoverage::Complete,
        3,
        2,
        4,
        &["GHSA-1", "GHSA-2", "GHSA-3", "GHSA-4"],
        41,
    )
}

/// The whole answer for a subject nobody measured: the three
/// dimensions unknown, every count `null`, the observed exposure
/// `null` — never a zero, never `not_exposed`.
fn assert_wholly_unknown(body: &Value) {
    let dependency = &body["dependency"];
    assert_eq!(dependency["state"], json!("unknown"), "{body}");
    assert_eq!(dependency["criticals"], Value::Null, "{body}");
    assert_eq!(dependency["reaching"], Value::Null, "{body}");
    assert_eq!(dependency["critical_known"], Value::Null, "{body}");
    assert_eq!(dependency["ledger_version"], Value::Null, "{body}");
    assert_eq!(dependency["advisories"], json!([]), "{body}");
    assert_eq!(dependency["coverage"], json!("unmeasured"), "{body}");

    let reachability = &body["code_reachability"];
    assert_eq!(reachability["state"], json!("unknown"), "{body}");
    assert_eq!(reachability["coverage"], json!("unmeasured"), "{body}");

    let exposure = &body["exposure"];
    assert_eq!(exposure["state"], json!("unknown"), "{body}");
    assert_eq!(exposure["observed"], Value::Null, "{body}");
    assert_eq!(exposure["coverage"], json!("unmeasured"), "{body}");
}

#[tokio::test]
async fn an_unmeasured_subject_says_unknown_in_the_three_dimensions() {
    // Even the rogue reading that carries counts under an Unmeasured
    // coverage (critical_known 7, criticals 5, nine reaching, a
    // ledger version) never presents any of them as measured: every
    // count is `null` while the state is unknown.
    let rogue = facts(
        FactsCoverage::Unmeasured,
        7,
        5,
        9,
        &["GHSA-rogue"],
        41,
    );
    let reader = StubRiskFacts::seeded(vec![(ACME_SUBJECT, rogue)]);
    let router = the_router(reader.clone());

    let (status, body, _) = get(&router, &assessment_uri(ACME_SUBJECT), Some("alice")).await;
    assert_eq!(status, StatusCode::OK, "body: {body}");
    assert_eq!(body["account"], json!(ACME), "{body}");
    assert_eq!(body["artifact_hrn"], json!(ACME_SUBJECT), "{body}");
    assert_eq!(
        body["version"],
        json!(hodei_trust_policy::risk_context::RISK_CONTEXT_VERSION),
        "{body}"
    );
    assert_wholly_unknown(&body);
    // The read went through the principal's graph tenant derivation.
    assert_eq!(
        reader.calls(),
        vec![(
            "hrn:hodei:artifacts:eu:acme:artifact/acme".to_string(),
            ACME_SUBJECT.to_string(),
        )]
    );

    // And a subject the reader has never heard of answers the same.
    let (status, body, _) = get(
        &router,
        &assessment_uri("hrn:hodei:artifacts:eu:acme:artifact/never-measured"),
        Some("alice"),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "body: {body}");
    assert_wholly_unknown(&body);
}

#[tokio::test]
async fn a_complete_reading_measures_the_dependency_dimension_only() {
    let reader = StubRiskFacts::seeded(vec![(ACME_SUBJECT, complete_facts())]);
    let router = the_router(reader);

    let (status, body, _) = get(&router, &assessment_uri(ACME_SUBJECT), Some("alice")).await;
    assert_eq!(status, StatusCode::OK, "body: {body}");

    let dependency = &body["dependency"];
    assert_eq!(dependency["state"], json!("measured"), "{body}");
    assert_eq!(dependency["criticals"], json!(2), "{body}");
    assert_eq!(dependency["reaching"], json!(4), "{body}");
    assert_eq!(dependency["critical_known"], json!(3), "{body}");
    assert_eq!(dependency["ledger_version"], json!(41), "{body}");
    assert_eq!(dependency["coverage"], json!("complete"), "{body}");
    assert_eq!(
        dependency["advisories"].as_array().expect("advisories").len(),
        4,
        "{body}"
    );

    // No producer is wired for the other two dimensions in this cut:
    // they stay unknown, and the exposure is never invented either
    // way — no `not_exposed` out of thin air.
    assert_eq!(body["code_reachability"]["state"], json!("unknown"), "{body}");
    assert_eq!(body["exposure"]["state"], json!("unknown"), "{body}");
    assert_eq!(body["exposure"]["observed"], Value::Null, "{body}");

    let reasons = body["reasons"].as_array().expect("the reasons");
    assert!(
        reasons
            .iter()
            .any(|reason| reason["detail"]
                .as_str()
                .unwrap_or_default()
                .contains("2 critical advisories of 4 reaching")),
        "the measured dependency answer is explained: {body}"
    );
}

#[tokio::test]
async fn a_stale_reading_is_partial_with_its_counts_and_its_reason() {
    let stale = facts(
        FactsCoverage::StaleView,
        1,
        1,
        2,
        &["GHSA-1", "GHSA-2"],
        40,
    );
    let reader = StubRiskFacts::seeded(vec![(ACME_SUBJECT, stale)]);
    let router = the_router(reader);

    let (status, body, _) = get(&router, &assessment_uri(ACME_SUBJECT), Some("alice")).await;
    assert_eq!(status, StatusCode::OK, "body: {body}");

    let dependency = &body["dependency"];
    assert_eq!(dependency["state"], json!("partial"), "{body}");
    assert_eq!(dependency["coverage"], json!("partial"), "{body}");
    assert_eq!(dependency["criticals"], json!(1), "{body}");
    assert_eq!(dependency["reaching"], json!(2), "{body}");
    assert_eq!(dependency["critical_known"], json!(1), "{body}");
    let missing = dependency["coverage_missing"]
        .as_array()
        .expect("the missing coverage");
    assert!(
        missing
            .iter()
            .any(|item| item.as_str().unwrap_or_default().contains("behind the ledger")),
        "a partial reading names what it left out: {body}"
    );
    assert_eq!(body["code_reachability"]["state"], json!("unknown"), "{body}");
    assert_eq!(body["exposure"]["observed"], Value::Null, "{body}");
}

#[tokio::test]
async fn a_foreign_subject_reads_unknown_and_its_tenant_is_never_read() {
    let reader = StubRiskFacts::seeded(vec![
        (ACME_SUBJECT, complete_facts()),
        (GLOBEX_SUBJECT, complete_facts()),
    ]);
    let router = the_router(reader.clone());

    // Alice asks for globex's subject: the same honest unknown as an
    // unmeasured subject, none of globex's counts, and the reader is
    // never even called for it.
    let (status, body, _) = get(&router, &assessment_uri(GLOBEX_SUBJECT), Some("alice")).await;
    assert_eq!(status, StatusCode::OK, "body: {body}");
    assert_eq!(body["account"], json!(ACME), "{body}");
    assert_eq!(body["artifact_hrn"], json!(GLOBEX_SUBJECT), "{body}");
    assert_wholly_unknown(&body);
    assert!(
        reader.calls().is_empty(),
        "the foreign tenant must never be read: {:?}",
        reader.calls()
    );

    // The owner reads the measured answer the foreign caller could not.
    let (status, body, _) = get(&router, &assessment_uri(GLOBEX_SUBJECT), Some("bob")).await;
    assert_eq!(status, StatusCode::OK, "body: {body}");
    assert_eq!(body["dependency"]["state"], json!("measured"), "{body}");
    assert_eq!(body["dependency"]["criticals"], json!(2), "{body}");
    assert_eq!(
        reader.calls(),
        vec![(
            "hrn:hodei:artifacts:eu:globex:artifact/globex".to_string(),
            GLOBEX_SUBJECT.to_string(),
        )]
    );
}

#[tokio::test]
async fn a_malformed_or_missing_hrn_is_the_house_400() {
    let router = the_router(StubRiskFacts::seeded(vec![]));

    for path in [
        "/api/v1/risk/assessments?artifact_hrn=not-an-hrn".to_string(),
        "/api/v1/risk/assessments?artifact_hrn=".to_string(),
        "/api/v1/risk/assessments".to_string(),
    ] {
        let (status, body, _) = get(&router, &path, Some("alice")).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{path}: {body}");
        assert_eq!(body["error"], json!("invalid"), "{path}: {body}");
    }
}

#[tokio::test]
async fn an_anonymous_caller_is_refused_before_the_query_is_looked_at() {
    let router = the_router(StubRiskFacts::seeded(vec![(ACME_SUBJECT, complete_facts())]));

    let (status, body, challenge) =
        get(&router, &assessment_uri(ACME_SUBJECT), None).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED, "body: {body}");
    assert_eq!(challenge, "Bearer");

    // Authentication precedes validation: even a malformed HRN is a
    // 401 to an anonymous caller, never a 400 that confirms the path.
    let (status, body, _) = get(
        &router,
        "/api/v1/risk/assessments?artifact_hrn=not-an-hrn",
        None,
    )
    .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED, "body: {body}");
}

#[tokio::test]
async fn a_reader_that_cannot_answer_is_unavailable_not_unknown() {
    let router = the_router(StubRiskFacts::failing());

    let (status, body, _) = get(&router, &assessment_uri(ACME_SUBJECT), Some("alice")).await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "body: {body}");
    assert_eq!(body["error"], json!("unavailable"), "{body}");
}
