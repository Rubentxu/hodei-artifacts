//! Policy validation and evaluation handlers
//!
//! This module provides HTTP handlers for policy-related operations:
//! - Validating Cedar policies (syntax and schema checking)
//! - Evaluating policies against authorization requests

use crate::app_state::AppState;
use axum::{
    Json,
    extract::State,
    http::StatusCode,
    response::{IntoResponse, Response},
};

use hodei_policies::evaluate_policies::dto::{
    AuthorizationRequest, Decision, DiagnosticLevel, EvaluatePoliciesCommand, EvaluationMode,
};
use kernel::domain::policy::{HodeiPolicy, HodeiPolicySet, PolicyId};
use kernel::{AttributeName, AttributeValue, HodeiEntity, Hrn};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;

/// Request to validate a policy
#[derive(Debug, Clone, Serialize, Deserialize, utoipa::ToSchema)]
pub struct ValidatePolicyRequest {
    /// Cedar policy content to validate
    pub content: String,
    /// Use the configured schema policy (default: true). False checks Cedar
    /// syntax only, without reading schema storage or asserting compatibility.
    /// With true, no ordinary schema preserves syntax-only validation; an
    /// explicitly authoritative schema that cannot be loaded remains an error.
    #[serde(default = "default_use_schema")]
    pub use_schema: bool,
}

fn default_use_schema() -> bool {
    true
}

/// Response from policy validation
#[derive(Debug, Clone, Serialize, Deserialize, utoipa::ToSchema)]
pub struct ValidatePolicyResponse {
    /// Whether the policy is valid
    pub is_valid: bool,
    /// Validation errors (if any)
    pub errors: Vec<String>,
}

/// Request to evaluate policies
#[derive(Debug, Clone, Serialize, Deserialize, utoipa::ToSchema)]
pub struct EvaluatePoliciesRequest {
    /// Principal HRN (e.g., "hrn:aws:iam::123:user/alice")
    pub principal_hrn: String,
    /// Action being performed (e.g., "CreateUser")
    pub action: String,
    /// Resource HRN (e.g., "hrn:aws:iam::123:user/bob")
    pub resource_hrn: String,
    /// Cedar policy content (inline policies)
    pub policies: Vec<String>,
    /// Optional context for the evaluation
    #[serde(default)]
    pub context: serde_json::Value,
    /// Optional schema version to use
    pub schema_version: Option<String>,
    /// Evaluation mode
    #[serde(default)]
    pub evaluation_mode: String,
}

/// Response from policy evaluation
#[derive(Debug, Clone, Serialize, Deserialize, utoipa::ToSchema)]
pub struct EvaluatePoliciesResponse {
    /// Decision: "Allow" or "Deny"
    pub decision: String,
    /// Policies that determined the decision
    pub determining_policies: Vec<String>,
    /// Reasons for the decision
    pub reasons: Vec<String>,
    /// Schema version used (if any)
    pub used_schema_version: Option<String>,
    /// Policy IDs that were evaluated
    pub policy_ids_evaluated: Vec<String>,
    /// Diagnostic information
    pub diagnostics: Vec<DiagnosticInfo>,
}

/// Diagnostic information from policy evaluation
#[derive(Debug, Clone, Serialize, Deserialize, utoipa::ToSchema)]
pub struct DiagnosticInfo {
    /// Diagnostic level: "info", "warning", "error"
    pub level: String,
    /// Diagnostic message
    pub message: String,
    /// Optional policy ID related to this diagnostic
    pub policy_id: Option<String>,
}

/// Handler to validate a policy
///
/// This endpoint validates a Cedar policy for syntax correctness
/// and optionally checks it against the active schema.
///
/// # Arguments
///
/// * `state` - Application state containing use cases
/// * `request` - Policy validation request
///
/// # Returns
///
/// A JSON response with validation results or an error
///
/// # Example Request
///
/// ```json
/// {
///   "content": "permit(principal, action, resource);",
///   "use_schema": true
/// }
/// ```
///
/// # Example Response
///
/// ```json
/// {
///   "is_valid": true,
///   "errors": [],
///   "warnings": []
/// }
/// ```
#[utoipa::path(
    post,
    path = "/api/v1/policies/validate",
    tag = "policies",
    request_body = ValidatePolicyRequest,
    responses(
        (status = 200, description = "Policy validated successfully", body = ValidatePolicyResponse),
        (status = 400, description = "Invalid policy content"),
        (status = 500, description = "Internal server error")
    )
)]
pub async fn validate_policy(
    State(state): State<AppState>,
    Json(request): Json<ValidatePolicyRequest>,
) -> Result<Json<ValidatePolicyResponse>, ApiError> {
    let command = hodei_policies::validate_policy::dto::ValidatePolicyCommand {
        content: request.content,
    };

    let result = if request.use_schema {
        state.validate_policy.validate(command).await
    } else {
        state.validate_policy.validate_syntax(command).await
    }
    .map_err(|e| ApiError::InternalServerError(format!("Failed to validate policy: {}", e)))?;

    Ok(Json(ValidatePolicyResponse {
        is_valid: result.is_valid,
        errors: result.errors,
        // Note: ValidationResult from hodei-policies doesn't include warnings field
    }))
}

/// Handler to evaluate policies
///
/// This endpoint evaluates an authorization request against a set of policies.
///
/// The evaluation is real: the request is translated to the internal
/// authorization model and evaluated against the supplied policies. The
/// decision follows Cedar's rules, so an explicit `forbid` prevails over a
/// `permit` and the default is deny.
///
/// # Arguments
///
/// * `state` - Application state containing use cases
/// * `request` - Policy evaluation request
///
/// # Returns
///
/// A JSON response with the evaluation decision or an error
///
/// # Example Request
///
/// ```json
/// {
///   "principal_hrn": "hrn:aws:iam::123:user/alice",
///   "action": "CreateUser",
///   "resource_hrn": "hrn:aws:iam::123:user/bob",
///   "policies": [
///     "permit(principal, action, resource);"
///   ],
///   "context": {},
///   "evaluation_mode": "BestEffortNoSchema"
/// }
/// ```
///
/// # Example Response
///
/// ```json
/// {
///   "decision": "Allow",
///   "determining_policies": ["policy_0"],
///   "reasons": ["Access granted"],
///   "used_schema_version": null,
///   "policy_ids_evaluated": ["policy_0"],
///   "diagnostics": []
/// }
/// ```
#[utoipa::path(
    post,
    path = "/api/v1/policies/evaluate",
    tag = "policies",
    request_body = EvaluatePoliciesRequest,
    responses(
        (status = 200, description = "Policies evaluated successfully", body = EvaluatePoliciesResponse),
        (status = 400, description = "Invalid evaluation request"),
        (status = 500, description = "Internal server error")
    )
)]
pub async fn evaluate_policies(
    State(state): State<AppState>,
    Json(request): Json<EvaluatePoliciesRequest>,
) -> Result<Json<EvaluatePoliciesResponse>, ApiError> {
    // 1. Parse the HRNs of the request
    let principal_hrn = Hrn::from_string(&request.principal_hrn).ok_or_else(|| {
        ApiError::BadRequest(format!(
            "Invalid principal HRN: '{}'",
            request.principal_hrn
        ))
    })?;

    let resource_hrn = Hrn::from_string(&request.resource_hrn).ok_or_else(|| {
        ApiError::BadRequest(format!("Invalid resource HRN: '{}'", request.resource_hrn))
    })?;

    if request.action.trim().is_empty() {
        return Err(ApiError::BadRequest(
            "The action must not be empty".to_string(),
        ));
    }

    // 2. Parse the evaluation mode and the context
    let evaluation_mode = parse_evaluation_mode(&request.evaluation_mode)?;
    let context = parse_context(request.context)?;

    // 3. Build the policy set; the inline policies are identified by their
    //    position, so the decision can point at the one that determined it.
    let policy_set = build_policy_set(&request.policies)?;

    // 4. Build the entities of the request
    let principal = HrnEntity::new(principal_hrn);
    let resource = HrnEntity::new(resource_hrn);
    let entities: [&dyn HodeiEntity; 2] = [&principal, &resource];

    // 5. Evaluate
    let command = EvaluatePoliciesCommand {
        request: AuthorizationRequest {
            principal: &principal,
            action: &request.action,
            resource: &resource,
            context: Some(context),
        },
        policies: &policy_set,
        entities: &entities,
        schema_version: request.schema_version,
        evaluation_mode,
    };

    let result = state
        .evaluate_policies
        .evaluate(command)
        .await
        .map_err(|e| ApiError::InternalServerError(format!("Policy evaluation failed: {}", e)))?;

    // 6. Map the result to the response
    let decision = match result.decision {
        Decision::Allow => "Allow",
        Decision::Deny => "Deny",
    };

    Ok(Json(EvaluatePoliciesResponse {
        decision: decision.to_string(),
        determining_policies: result.determining_policies,
        reasons: result.reasons,
        used_schema_version: result.used_schema_version,
        policy_ids_evaluated: result.policy_ids_evaluated,
        diagnostics: result
            .diagnostics
            .iter()
            .map(|diagnostic| DiagnosticInfo {
                level: diagnostic_level_name(&diagnostic.level).to_string(),
                message: diagnostic.message.clone(),
                policy_id: diagnostic.policy_id.clone(),
            })
            .collect(),
    }))
}

/// An entity built from an HRN supplied by the caller
///
/// The endpoint receives identities as HRN strings, so the entities it
/// evaluates carry no attributes: their identity is the HRN itself, which
/// includes the whole scope (partition, service, region, account, type and
/// id).
#[derive(Debug)]
struct HrnEntity {
    hrn: Hrn,
}

impl HrnEntity {
    fn new(hrn: Hrn) -> Self {
        Self { hrn }
    }
}

impl HodeiEntity for HrnEntity {
    fn hrn(&self) -> &Hrn {
        &self.hrn
    }

    fn attributes(&self) -> HashMap<AttributeName, AttributeValue> {
        HashMap::new()
    }
}

/// Build the policy set from the inline policies of the request
///
/// The identifier of each policy is its position in the request, so the
/// decision can name the policy that determined it. Syntax is checked here
/// because later snapshot failures can also come from internal entity errors.
fn build_policy_set(policies: &[String]) -> Result<HodeiPolicySet, ApiError> {
    let policies = policies
        .iter()
        .enumerate()
        .map(|(index, content)| {
            let id = format!("policy_{index}");
            cedar_policy::Policy::parse(Some(cedar_policy::PolicyId::new(id.clone())), content)
                .map_err(|error| {
                    ApiError::BadRequest(format!("Invalid inline policy {id}: {error}"))
                })?;
            Ok(HodeiPolicy::new(PolicyId::new(id), content.clone()))
        })
        .collect::<Result<Vec<_>, ApiError>>()?;

    Ok(HodeiPolicySet::new(policies))
}

/// Parse the evaluation mode of the request
///
/// An absent mode means the default: best effort without schema.
fn parse_evaluation_mode(mode: &str) -> Result<EvaluationMode, ApiError> {
    match mode.trim() {
        "" => Ok(EvaluationMode::BestEffortNoSchema),
        "Strict" => Ok(EvaluationMode::Strict),
        "BestEffortNoSchema" => Ok(EvaluationMode::BestEffortNoSchema),
        "NoSchema" => Ok(EvaluationMode::NoSchema),
        other => Err(ApiError::BadRequest(format!(
            "Unknown evaluation mode: '{}'. Valid modes are Strict, BestEffortNoSchema and NoSchema",
            other
        ))),
    }
}

/// Parse the context of the request
///
/// The context must be a JSON object; anything else is a malformed request.
fn parse_context(
    context: serde_json::Value,
) -> Result<HashMap<String, serde_json::Value>, ApiError> {
    match context {
        serde_json::Value::Null => Ok(HashMap::new()),
        serde_json::Value::Object(map) => Ok(map.into_iter().collect()),
        other => Err(ApiError::BadRequest(format!(
            "The context must be a JSON object, got: {}",
            other
        ))),
    }
}

/// The wire name of a diagnostic level
fn diagnostic_level_name(level: &DiagnosticLevel) -> &'static str {
    match level {
        DiagnosticLevel::Info => "info",
        DiagnosticLevel::Warning => "warning",
        DiagnosticLevel::Error => "error",
    }
}

/// API Error type for handler responses
#[derive(Debug)]
pub enum ApiError {
    BadRequest(String),
    InternalServerError(String),
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        let (status, message) = match self {
            ApiError::BadRequest(msg) => (StatusCode::BAD_REQUEST, msg),
            ApiError::InternalServerError(msg) => (StatusCode::INTERNAL_SERVER_ERROR, msg),
        };

        let body = Json(serde_json::json!({
            "error": message,
            "status": status.as_u16(),
        }));

        (status, body).into_response()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use async_trait::async_trait;
    use hodei_policies::build_schema::error::BuildSchemaError;
    use hodei_policies::load_schema::ports::SchemaStoragePort;
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    };

    #[derive(Clone)]
    struct SchemaSpy {
        content: Option<String>,
        unavailable: bool,
        latest_reads: Arc<AtomicUsize>,
        named_reads: Arc<AtomicUsize>,
    }

    impl SchemaSpy {
        fn answer(&self) -> Result<Option<String>, BuildSchemaError> {
            if self.unavailable {
                Err(BuildSchemaError::SchemaStorageError(
                    "storage unavailable".into(),
                ))
            } else {
                Ok(self.content.clone())
            }
        }
    }

    #[async_trait]
    impl SchemaStoragePort for SchemaSpy {
        async fn save_schema(
            &self,
            _: String,
            _: Option<String>,
        ) -> Result<String, BuildSchemaError> {
            panic!("validation must not save a schema")
        }
        async fn get_latest_schema(&self) -> Result<Option<String>, BuildSchemaError> {
            self.latest_reads.fetch_add(1, Ordering::SeqCst);
            self.answer()
        }
        async fn get_schema_by_version(
            &self,
            version: &str,
        ) -> Result<Option<String>, BuildSchemaError> {
            assert_eq!(version, "active");
            self.named_reads.fetch_add(1, Ordering::SeqCst);
            self.answer()
        }
        async fn delete_schema(&self, _: &str) -> Result<bool, BuildSchemaError> {
            panic!("validation must not delete a schema")
        }
        async fn list_schema_versions(&self) -> Result<Vec<String>, BuildSchemaError> {
            panic!("validation must not list schema versions")
        }
    }

    #[tokio::test]
    async fn validation_http_honors_schema_mode_without_changing_default_or_authority() {
        use crate::config::AppConfig;
        use crate::quota::QuotaLimits;
        use crate::upload_budget::{UploadBudgetLimits, test_support::UploadTestHarness};
        use axum::{
            body::{Body, to_bytes},
            http::{Request, header},
        };
        use hodei_catalog::RepositoryFormat;
        use hodei_policies::features::validate_policy::use_case::ValidatePolicyUseCase;
        use tower::ServiceExt;

        let fragment = cedar_policy::SchemaFragment::from_cedarschema_str(
            "namespace Iam { entity User; } action \"CreateUser\" appliesTo { principal: [Iam::User], resource: [Iam::User] };"
        ).unwrap().0.to_json_value().unwrap();
        let stored_schema = serde_json::json!({
            "format": "cedar-schema-fragments-v1",
            "fragments": [fragment],
        })
        .to_string();
        for authoritative in [false, true] {
            for schema_state in ["valid", "absent", "invalid", "unavailable"] {
                let spy = Arc::new(SchemaSpy {
                    content: match schema_state {
                        "valid" => Some(stored_schema.clone()),
                        "invalid" => Some("not a schema".into()),
                        _ => None,
                    },
                    unavailable: schema_state == "unavailable",
                    latest_reads: Arc::new(AtomicUsize::new(0)),
                    named_reads: Arc::new(AtomicUsize::new(0)),
                });
                let validator = if authoritative {
                    ValidatePolicyUseCase::with_authoritative_schema(spy.clone(), "active")
                } else {
                    ValidatePolicyUseCase::with_schema_storage(spy.clone())
                };
                let harness = UploadTestHarness::new_wired(
                    RepositoryFormat::Raw,
                    "validation-fixture",
                    serde_json::json!({}),
                    UploadBudgetLimits::for_body_limit(64 * 1024),
                    QuotaLimits::default(),
                    |mut state| {
                        state.validate_policy = Arc::new(validator);
                        state
                    },
                );
                let mut config = AppConfig::default();
                config.security.admin_api_enabled = true;
                let router = crate::router::build_router(harness.state.clone(), &config);
                for use_schema in [None, Some(true), Some(false)] {
                    for (content, syntax_valid, schema_valid) in [
                        (
                            "permit(principal == Iam::User::\"alice\", action == Action::\"CreateUser\", resource == Iam::User::\"bob\");",
                            true,
                            true,
                        ),
                        (
                            "permit(principal == Nope::Ghost::\"alice\", action, resource);",
                            true,
                            false,
                        ),
                        ("permit(principal, action);", false, false),
                        ("   ", false, false),
                    ] {
                        spy.latest_reads.store(0, Ordering::SeqCst);
                        spy.named_reads.store(0, Ordering::SeqCst);
                        let mut payload = serde_json::json!({ "content": content });
                        if let Some(flag) = use_schema {
                            payload["use_schema"] = flag.into();
                        }
                        let response = router
                            .clone()
                            .oneshot(
                                Request::builder()
                                    .method("POST")
                                    .uri("/api/v1/policies/validate")
                                    .header(header::AUTHORIZATION, "Bearer test-token")
                                    .header(header::CONTENT_TYPE, "application/json")
                                    .body(Body::from(payload.to_string()))
                                    .unwrap(),
                            )
                            .await
                            .unwrap();
                        let enabled = use_schema.unwrap_or(true);
                        let schema_error = enabled
                            && syntax_valid
                            && (matches!(schema_state, "invalid" | "unavailable")
                                || authoritative && schema_state == "absent");
                        assert_eq!(
                            response.status(),
                            if schema_error {
                                StatusCode::INTERNAL_SERVER_ERROR
                            } else {
                                StatusCode::OK
                            },
                            "authoritative={authoritative} schema={schema_state} flag={use_schema:?} policy={content}"
                        );
                        let body: serde_json::Value = serde_json::from_slice(
                            &to_bytes(response.into_body(), 16 * 1024).await.unwrap(),
                        )
                        .unwrap();
                        if schema_error {
                            assert!(
                                body["error"]
                                    .as_str()
                                    .unwrap()
                                    .contains("Failed to validate policy")
                            );
                        } else {
                            let expected = syntax_valid
                                && (!enabled || schema_state == "absent" || schema_valid);
                            assert_eq!(
                                body["is_valid"], expected,
                                "authoritative={authoritative} schema={schema_state} flag={use_schema:?} policy={content}"
                            );
                            assert_eq!(body["errors"].as_array().unwrap().is_empty(), expected);
                        }
                        let reads = usize::from(enabled && syntax_valid);
                        assert_eq!(
                            spy.latest_reads.load(Ordering::SeqCst),
                            if authoritative { 0 } else { reads },
                            "latest schema flag={use_schema:?}"
                        );
                        assert_eq!(
                            spy.named_reads.load(Ordering::SeqCst),
                            if authoritative { reads } else { 0 },
                            "authoritative schema flag={use_schema:?}"
                        );
                    }
                }
            }
        }
    }

    fn evaluation_router(
        evaluator: Arc<dyn hodei_policies::evaluate_policies::ports::EvaluatePoliciesPort>,
    ) -> (
        axum::Router,
        crate::upload_budget::test_support::UploadTestHarness,
    ) {
        use crate::config::AppConfig;
        use crate::quota::QuotaLimits;
        use crate::upload_budget::{UploadBudgetLimits, test_support::UploadTestHarness};
        use hodei_catalog::RepositoryFormat;

        // Authentication, authorization and catalog are local harness doubles.
        let harness = UploadTestHarness::new_wired(
            RepositoryFormat::Raw,
            "evaluation-fixture",
            serde_json::json!({}),
            UploadBudgetLimits::for_body_limit(64 * 1024),
            QuotaLimits::default(),
            |mut state| {
                state.evaluate_policies = evaluator;
                state
            },
        );
        let mut config = AppConfig::default();
        config.security.admin_api_enabled = true;
        let router = crate::router::build_router(harness.state.clone(), &config);
        (router, harness)
    }

    fn real_evaluation_router() -> (
        axum::Router,
        crate::upload_budget::test_support::UploadTestHarness,
    ) {
        use hodei_policies::evaluate_policies::EvaluatePoliciesUseCase;
        let storage = Arc::new(SchemaSpy {
            content: None,
            unavailable: false,
            latest_reads: Arc::new(AtomicUsize::new(0)),
            named_reads: Arc::new(AtomicUsize::new(0)),
        });
        evaluation_router(Arc::new(EvaluatePoliciesUseCase::new(storage)))
    }

    async fn evaluation_http(
        router: axum::Router,
        policies: &[&str],
    ) -> (StatusCode, serde_json::Value) {
        use axum::{
            body::{Body, to_bytes},
            http::{Request, header},
        };
        use tower::ServiceExt;
        let payload = serde_json::json!({
            "principal_hrn": "hrn:hodei:iam::default:User/alice",
            "action": "CreateUser",
            "resource_hrn": "hrn:hodei:iam::default:User/bob",
            "policies": policies,
            "evaluation_mode": "NoSchema"
        });
        let response = router
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/v1/policies/evaluate")
                    .header(header::AUTHORIZATION, "Bearer test-token")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(payload.to_string()))
                    .unwrap(),
            )
            .await
            .unwrap();
        let status = response.status();
        let body =
            serde_json::from_slice(&to_bytes(response.into_body(), 16 * 1024).await.unwrap())
                .unwrap();
        (status, body)
    }

    #[tokio::test]
    async fn evaluation_http_rejects_invalid_inline_policy_syntax() {
        let (router, _harness) = real_evaluation_router();
        for (policies, index) in [
            (vec!["permit(principal, action);"], 0),
            (
                vec![
                    "permit(principal, action, resource);",
                    "permit(principal, action);",
                ],
                1,
            ),
        ] {
            let (status, body) = evaluation_http(router.clone(), &policies).await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
            assert_eq!(body["status"], 400);
            let message = body["error"].as_str().unwrap();
            let prefix = format!("Invalid inline policy policy_{index}: ");
            assert!(message.starts_with(&prefix), "{message}");
            assert!(
                message.len() > prefix.len(),
                "parser diagnostic is required"
            );
            assert_eq!(body.as_object().unwrap().len(), 2);
        }
    }

    #[tokio::test]
    async fn evaluation_http_preserves_valid_policy_decisions() {
        let (router, _harness) = real_evaluation_router();
        for (policies, decision, determining) in [
            (
                vec!["permit(principal, action, resource);"],
                "Allow",
                vec!["policy_0"],
            ),
            (
                vec![
                    "permit(principal, action, resource);",
                    "forbid(principal, action, resource);",
                ],
                "Deny",
                vec!["policy_1"],
            ),
            (vec![], "Deny", vec![]),
        ] {
            let (status, body) = evaluation_http(router.clone(), &policies).await;
            assert_eq!(status, StatusCode::OK, "{body}");
            assert_eq!(body["decision"], decision);
            assert_eq!(body["determining_policies"], serde_json::json!(determining));
            let ids: Vec<_> = (0..policies.len())
                .map(|index| format!("policy_{index}"))
                .collect();
            assert_eq!(body["policy_ids_evaluated"], serde_json::json!(ids));
            assert!(body["used_schema_version"].is_null());
            assert!(!body["diagnostics"].as_array().unwrap().is_empty());
        }
    }

    struct InternalEvaluationFailure;

    #[async_trait]
    impl hodei_policies::evaluate_policies::ports::EvaluatePoliciesPort for InternalEvaluationFailure {
        async fn evaluate(
            &self,
            _: EvaluatePoliciesCommand<'_>,
        ) -> Result<
            hodei_policies::evaluate_policies::dto::EvaluationDecision,
            hodei_policies::evaluate_policies::EvaluatePoliciesError,
        > {
            Err(
                hodei_policies::evaluate_policies::EvaluatePoliciesError::PolicyLoadError(
                    "injected internal snapshot failure".into(),
                ),
            )
        }

        async fn clear_cache(
            &self,
        ) -> Result<(), hodei_policies::evaluate_policies::EvaluatePoliciesError> {
            panic!("evaluation must not clear the cache")
        }
    }

    #[tokio::test]
    async fn evaluation_http_preserves_internal_policy_load_failure() {
        let (router, _harness) = evaluation_router(Arc::new(InternalEvaluationFailure));
        let (status, body) =
            evaluation_http(router, &["permit(principal, action, resource);"]).await;
        assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
        assert_eq!(body["status"], 500);
        assert!(
            body["error"]
                .as_str()
                .unwrap()
                .contains("injected internal snapshot failure")
        );
        assert_eq!(body.as_object().unwrap().len(), 2);
    }

    #[test]
    fn test_validate_policy_request_default_use_schema() {
        let json = r#"{"content": "permit(principal, action, resource);"}"#;
        let request: ValidatePolicyRequest = serde_json::from_str(json).unwrap();
        assert!(request.use_schema);
    }

    #[test]
    fn test_evaluate_policies_request_serialization() {
        let request = EvaluatePoliciesRequest {
            principal_hrn: "hrn:aws:iam::123:user/alice".to_string(),
            action: "CreateUser".to_string(),
            resource_hrn: "hrn:aws:iam::123:user/bob".to_string(),
            policies: vec!["permit(principal, action, resource);".to_string()],
            context: serde_json::json!({}),
            schema_version: None,
            evaluation_mode: "NoSchema".to_string(),
        };

        let json = serde_json::to_string(&request).unwrap();
        assert!(json.contains("alice"));
        assert!(json.contains("CreateUser"));
    }

    #[test]
    fn test_validate_policy_response_serialization() {
        let response = ValidatePolicyResponse {
            is_valid: true,
            errors: vec![],
        };

        let json = serde_json::to_string(&response).unwrap();
        assert!(json.contains("true"));
    }
}
