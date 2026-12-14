//! IAM Policy Management Handlers
//!
//! This module provides HTTP handlers for IAM policy management operations.
//! All handlers are fully implemented with proper use case calls and error mapping.

use crate::app_state::AppState;
use axum::{
    Extension, Json,
    extract::{Query, State},
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Response},
};

use hodei_authz::VerifiedContext;

use crate::audit::AuditResult;
use crate::handlers::{correlation_id, record_audit};
use serde::{Deserialize, Serialize};

// ============================================================================
// HTTP DTOs (Request/Response types for the HTTP API)
// ============================================================================

/// Request to create a new IAM policy
#[derive(Debug, Clone, Serialize, Deserialize, utoipa::ToSchema)]
pub struct CreatePolicyRequest {
    pub policy_id: String,
    pub policy_content: String,
    #[serde(default)]
    pub description: Option<String>,
    /// The principals the policy is attached to
    ///
    /// The attachment is what makes the policy effective for a principal: the
    /// IAM evaluation only consults the policies attached to the principal it
    /// is deciding about. A policy created without attachment is never
    /// consulted, and therefore never grants anything.
    #[serde(default)]
    pub attached_principals: Vec<String>,
}

/// Response from policy creation
#[derive(Debug, Clone, Serialize, Deserialize, utoipa::ToSchema)]
pub struct CreatePolicyResponse {
    pub hrn: String,
    pub content: String,
    pub description: Option<String>,
    /// The canonical HRNs the policy is attached to
    pub attached_principals: Vec<String>,
    /// When the policy was created, as it was persisted
    pub created_at: Option<chrono::DateTime<chrono::Utc>>,
    /// When the policy was updated, as it was persisted
    pub updated_at: Option<chrono::DateTime<chrono::Utc>>,
}

/// Request to get a policy by HRN
#[derive(Debug, Clone, Serialize, Deserialize, utoipa::ToSchema)]
pub struct GetPolicyRequest {
    pub policy_hrn: String,
}

/// Response from getting a policy
#[derive(Debug, Clone, Serialize, Deserialize, utoipa::ToSchema)]
pub struct GetPolicyResponse {
    pub hrn: String,
    pub name: String,
    pub content: String,
    pub description: Option<String>,
    /// The canonical HRNs the policy is attached to
    pub attached_principals: Vec<String>,
    /// When the policy was created, as it was persisted
    pub created_at: Option<chrono::DateTime<chrono::Utc>>,
    /// When the policy was updated, as it was persisted
    pub updated_at: Option<chrono::DateTime<chrono::Utc>>,
}

/// Query parameters for listing policies
#[derive(Debug, Clone, Serialize, Deserialize, utoipa::ToSchema)]
pub struct ListPoliciesQueryParams {
    #[serde(default = "default_limit")]
    pub limit: usize,
    #[serde(default)]
    pub offset: usize,
}

fn default_limit() -> usize {
    50
}

/// Response from listing policies
#[derive(Debug, Clone, Serialize, Deserialize, utoipa::ToSchema)]
pub struct ListPoliciesResponse {
    pub policies: Vec<PolicySummary>,
    pub page_info: PageInfo,
}

/// Policy summary for listing
#[derive(Debug, Clone, Serialize, Deserialize, utoipa::ToSchema)]
pub struct PolicySummary {
    pub hrn: String,
    pub name: String,
    pub description: Option<String>,
    /// When the policy was created, as it was persisted
    pub created_at: Option<chrono::DateTime<chrono::Utc>>,
    /// When the policy was updated, as it was persisted
    pub updated_at: Option<chrono::DateTime<chrono::Utc>>,
}

/// Pagination information
#[derive(Debug, Clone, Serialize, Deserialize, utoipa::ToSchema)]
pub struct PageInfo {
    pub total_count: usize,
    pub has_next_page: bool,
    pub has_previous_page: bool,
}

/// Request to update an existing policy
#[derive(Debug, Clone, Serialize, Deserialize, utoipa::ToSchema)]
pub struct UpdatePolicyRequest {
    pub policy_hrn: String,
    pub policy_content: String,
    #[serde(default)]
    pub description: Option<String>,
}

/// Response from policy update
#[derive(Debug, Clone, Serialize, Deserialize, utoipa::ToSchema)]
pub struct UpdatePolicyResponse {
    pub hrn: String,
    pub content: String,
    pub description: Option<String>,
    /// When the policy was created, as it was persisted
    pub created_at: Option<chrono::DateTime<chrono::Utc>>,
    /// When the policy was updated, as it was persisted
    pub updated_at: Option<chrono::DateTime<chrono::Utc>>,
}

/// Request to delete a policy
#[derive(Debug, Clone, Serialize, Deserialize, utoipa::ToSchema)]
pub struct DeletePolicyRequest {
    pub policy_hrn: String,
}

/// Request to evaluate the IAM policies of a principal
#[derive(Debug, Clone, Serialize, Deserialize, utoipa::ToSchema)]
pub struct EvaluateIamPoliciesRequest {
    /// The principal the decision is about
    pub principal_hrn: String,
    /// The verb being requested
    pub action: String,
    /// The resource the verb is requested on
    pub resource_hrn: String,
}

/// Response of an IAM policy evaluation
#[derive(Debug, Clone, Serialize, Deserialize, utoipa::ToSchema)]
pub struct EvaluateIamPoliciesResponse {
    /// Whether the request is allowed
    pub decision: bool,
    /// Why the decision was reached
    pub reason: String,
    /// The ids of the policies that determined the decision
    pub determining_policies: Vec<String>,
    /// The ids of the policies that were consulted
    pub policy_ids_evaluated: Vec<String>,
    /// The version of the schema that governed the evaluation, when there was
    /// one
    pub schema_version: Option<String>,
}
/// Response from policy deletion
#[derive(Debug, Clone, Serialize, Deserialize, utoipa::ToSchema)]
pub struct DeletePolicyResponse {
    pub deleted_hrn: String,
    pub message: String,
}

// ============================================================================
// HRN RESOLUTION
// ============================================================================

/// Canonical resource type for IAM policies.
///
/// The domain uses PascalCase for resource types (`User`, `Group`, `Policy`),
/// and `GetPolicyUseCase` rejects any HRN whose resource type is not
/// `Policy`. Keeping one spelling is what makes the HRN returned by one
/// endpoint usable as the identifier of another.
const POLICY_RESOURCE_TYPE: &str = "Policy";

/// Resolve an incoming policy HRN into the short policy id and the canonical
/// HRN of that policy.
///
/// The HTTP contract addresses policies by HRN, but the domain use cases and
/// the persistence adapter address them by the short policy id. Forwarding the
/// raw HRN as an id made the lookup miss the stored record, so `PUT
/// /api/v1/iam/policies/update` and `DELETE /api/v1/iam/policies/delete`
/// answered `404` for policies that had just been created.
fn valid_policy_id(policy_id: &str) -> bool {
    !policy_id.is_empty()
        && policy_id.len() <= 128
        && policy_id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_'))
}

/// Record a security event for a policy operation.
///
/// The event identifies the principal that acted, the verified account it
/// acted in, the operation, the policy it was about and how it ended. It
/// never carries the token or the content of the policy.
fn audit_policy(
    state: &AppState,
    context: &VerifiedContext,
    action: &str,
    resource: &str,
    result: AuditResult,
    correlation_id: &str,
) {
    record_audit(
        state,
        context.principal().subject().as_str(),
        context.account().as_str(),
        action,
        resource,
        result,
        correlation_id,
    );
}

/// How a failed policy operation shows up in the trail.
///
/// A conflict and a refusal are not the same thing, and the trail has to tell
/// them apart: a conflict means the state was already there, and a refusal
/// means the operation was not allowed.
fn policy_result(
    error: &hodei_iam::features::create_policy::error::CreatePolicyError,
) -> AuditResult {
    use hodei_iam::features::create_policy::error::CreatePolicyError;
    match error {
        CreatePolicyError::PolicyAlreadyExists(_) => AuditResult::Conflict,
        CreatePolicyError::Unauthorized => AuditResult::Denied,
        _ => AuditResult::Failed,
    }
}

fn scoped_policy_id(account: &str, policy_id: &str) -> String {
    format!("{account}~{policy_id}")
}

fn account_policy_hrn(account: &str, policy_id: &str) -> kernel::Hrn {
    kernel::Hrn::new(
        "hodei".to_string(),
        "iam".to_string(),
        account.to_string(),
        POLICY_RESOURCE_TYPE.to_string(),
        policy_id.to_string(),
    )
}

// ============================================================================
// HANDLER IMPLEMENTATIONS
// ============================================================================

/// Handler to create a new IAM policy
#[utoipa::path(
    post,
    path = "/api/v1/iam/policies",
    tag = "iam",
    request_body = CreatePolicyRequest,
    responses(
        (status = 200, description = "Policy created successfully", body = CreatePolicyResponse),
        (status = 400, description = "Invalid policy content"),
        (status = 409, description = "La política ya existe.", body = IamErrorBody, content_type = "application/json"),
        (status = 500, description = "Internal server error")
    )
)]
pub async fn create_policy(
    State(state): State<AppState>,
    Extension(context): Extension<VerifiedContext>,
    headers: HeaderMap,
    Json(request): Json<CreatePolicyRequest>,
) -> Result<Json<CreatePolicyResponse>, IamApiError> {
    let correlation = correlation_id(&headers, &state.identity);
    let account = context.account().as_str().to_string();
    let short_id = request.policy_id.trim().to_string();
    // The resource of the event is the policy the operation is about, even
    // when the operation fails: a refused creation is part of the trail.
    let resource = account_policy_hrn(&account, &short_id).to_string();
    if !valid_policy_id(&short_id) {
        audit_policy(
            &state,
            &context,
            "CreatePolicy",
            &resource,
            AuditResult::Failed,
            &correlation,
        );
        return Err(IamApiError::BadRequest(
            "policy_id must be non-empty and contain only letters, digits, '-' or '_'".to_string(),
        ));
    }
    for principal in &request.attached_principals {
        let parsed = kernel::Hrn::from_string(principal).ok_or_else(|| {
            audit_policy(
                &state,
                &context,
                "CreatePolicy",
                &resource,
                AuditResult::Failed,
                &correlation,
            );
            IamApiError::BadRequest("Invalid attached principal HRN".to_string())
        })?;
        if parsed.account_id() != account {
            audit_policy(
                &state,
                &context,
                "CreatePolicy",
                &resource,
                AuditResult::Denied,
                &correlation,
            );
            return Err(IamApiError::Forbidden(
                "Attached principal belongs to another account".to_string(),
            ));
        }
    }
    let command = hodei_iam::features::create_policy::dto::CreatePolicyCommand {
        policy_id: scoped_policy_id(&account, &short_id),
        policy_content: request.policy_content,
        description: request.description,
        attached_principals: request.attached_principals,
    };

    let policy_view = state.create_policy.execute(command).await.map_err(|e| {
        audit_policy(
            &state,
            &context,
            "CreatePolicy",
            &resource,
            policy_result(&e),
            &correlation,
        );
        match e {
            hodei_iam::features::create_policy::error::CreatePolicyError::EmptyPolicyContent => {
                IamApiError::BadRequest("Policy content cannot be empty".to_string())
            }
            hodei_iam::features::create_policy::error::CreatePolicyError::InvalidPolicyId(msg) => {
                IamApiError::BadRequest(format!("Invalid policy ID: {}", msg))
            }
            hodei_iam::features::create_policy::error::CreatePolicyError::InvalidPolicyContent(
                msg,
            ) => IamApiError::BadRequest(format!("Invalid policy content: {}", msg)),
            hodei_iam::features::create_policy::error::CreatePolicyError::PolicyAlreadyExists(
                id,
            ) => IamApiError::Conflict(format!("Policy already exists: {}", id)),
            hodei_iam::features::create_policy::error::CreatePolicyError::ValidationFailed(msg) => {
                IamApiError::InternalServerError(format!("Validation service error: {}", msg))
            }
            hodei_iam::features::create_policy::error::CreatePolicyError::StorageError(msg) => {
                IamApiError::InternalServerError(format!("Storage error: {}", msg))
            }
            hodei_iam::features::create_policy::error::CreatePolicyError::InvalidHrn(msg) => {
                IamApiError::BadRequest(format!("Invalid HRN: {}", msg))
            }
            hodei_iam::features::create_policy::error::CreatePolicyError::Unauthorized => {
                IamApiError::Unauthorized("Insufficient permissions".to_string())
            }
        }
    })?;

    audit_policy(
        &state,
        &context,
        "CreatePolicy",
        &resource,
        AuditResult::Allowed,
        &correlation,
    );

    Ok(Json(CreatePolicyResponse {
        hrn: account_policy_hrn(&account, &short_id).to_string(),
        content: policy_view.content,
        description: policy_view.description,
        attached_principals: policy_view.attached_principals,
        created_at: policy_view.created_at,
        updated_at: policy_view.updated_at,
    }))
}

/// Handler to get a policy by HRN
#[utoipa::path(
    post,
    path = "/api/v1/iam/policies/get",
    tag = "iam",
    request_body = GetPolicyRequest,
    responses(
        (status = 200, description = "Policy retrieved successfully", body = GetPolicyResponse),
        (status = 400, description = "Invalid HRN format"),
        (status = 404, description = "Policy not found"),
        (status = 500, description = "Internal server error")
    )
)]
pub async fn get_policy(
    State(state): State<AppState>,
    Extension(context): Extension<VerifiedContext>,
    Json(request): Json<GetPolicyRequest>,
) -> Result<Json<GetPolicyResponse>, IamApiError> {
    let account = context.account().as_str().to_string();
    let requested = kernel::Hrn::from_string(&request.policy_hrn)
        .ok_or_else(|| IamApiError::BadRequest("Invalid HRN format".to_string()))?;
    if requested.account_id() != account {
        return Err(IamApiError::NotFound("Policy not found".to_string()));
    }
    let canonical_hrn = account_policy_hrn(
        &account,
        &scoped_policy_id(&account, requested.resource_id()),
    );

    let policy_view = state
        .get_policy
        .get_by_hrn(&canonical_hrn)
        .await
        .map_err(|e| match e {
            hodei_iam::features::get_policy::error::GetPolicyError::PolicyNotFound(msg) => {
                IamApiError::NotFound(format!("Policy not found: {}", msg))
            }
            hodei_iam::features::get_policy::error::GetPolicyError::InvalidHrn(msg) => {
                IamApiError::BadRequest(format!("Invalid HRN: {}", msg))
            }
            hodei_iam::features::get_policy::error::GetPolicyError::RepositoryError(msg) => {
                IamApiError::InternalServerError(format!("Repository error: {}", msg))
            }
        })?;

    Ok(Json(GetPolicyResponse {
        hrn: account_policy_hrn(&account, requested.resource_id()).to_string(),
        name: requested.resource_id().to_string(),
        content: policy_view.content,
        description: policy_view.description,
        attached_principals: policy_view.attached_principals,
        created_at: policy_view.created_at,
        updated_at: policy_view.updated_at,
    }))
}

/// Handler to list policies with pagination
#[utoipa::path(
    get,
    path = "/api/v1/iam/policies",
    tag = "iam",
    params(
        ("limit" = Option<usize>, Query, description = "Maximum number of policies to return"),
        ("offset" = Option<usize>, Query, description = "Number of policies to skip")
    ),
    responses(
        (status = 200, description = "Policies listed successfully", body = ListPoliciesResponse),
        (status = 500, description = "Internal server error")
    )
)]
pub async fn list_policies(
    State(state): State<AppState>,
    Extension(context): Extension<VerifiedContext>,
    Query(query): Query<ListPoliciesQueryParams>,
) -> Result<Json<ListPoliciesResponse>, IamApiError> {
    let account = context.account().as_str().to_string();
    let list_query = hodei_iam::features::list_policies::dto::ListPoliciesQuery {
        limit: query.limit,
        offset: query.offset,
    };

    let list_result = state
        .list_policies
        .list_for_account(&account, list_query)
        .await
        .map_err(|e| match e {
            hodei_iam::features::list_policies::error::ListPoliciesError::Database(msg) => {
                IamApiError::InternalServerError(format!("Database error: {}", msg))
            }
            hodei_iam::features::list_policies::error::ListPoliciesError::InvalidQuery(msg) => {
                IamApiError::BadRequest(format!("Invalid query: {}", msg))
            }
            hodei_iam::features::list_policies::error::ListPoliciesError::InvalidPagination(
                msg,
            ) => IamApiError::BadRequest(format!("Invalid pagination: {}", msg)),
            hodei_iam::features::list_policies::error::ListPoliciesError::RepositoryError(msg) => {
                IamApiError::InternalServerError(format!("Repository error: {}", msg))
            }
            hodei_iam::features::list_policies::error::ListPoliciesError::Internal(msg) => {
                IamApiError::InternalServerError(format!("Internal error: {}", msg))
            }
        })?;

    // Map domain PolicySummary to HTTP PolicySummary
    //
    // The marks are the ones the store holds, not a reading of the clock: a
    // listing that says when each policy was created has to say what the
    // database holds.
    let policies: Vec<PolicySummary> = list_result
        .policies
        .into_iter()
        .map(|p| PolicySummary {
            hrn: p.hrn.to_string(),
            name: p.name,
            description: p.description,
            created_at: p.created_at,
            updated_at: p.updated_at,
        })
        .collect();

    Ok(Json(ListPoliciesResponse {
        policies,
        page_info: PageInfo {
            total_count: list_result.total_count,
            has_next_page: list_result.has_next_page,
            has_previous_page: list_result.has_previous_page,
        },
    }))
}

/// Handler to update an existing policy
#[utoipa::path(
    put,
    path = "/api/v1/iam/policies/update",
    tag = "iam",
    request_body = UpdatePolicyRequest,
    responses(
        (status = 200, description = "Policy updated successfully", body = UpdatePolicyResponse),
        (status = 400, description = "Invalid policy content"),
        (status = 404, description = "Policy not found"),
        (status = 500, description = "Internal server error")
    )
)]
pub async fn update_policy(
    State(state): State<AppState>,
    Extension(context): Extension<VerifiedContext>,
    headers: HeaderMap,
    Json(request): Json<UpdatePolicyRequest>,
) -> Result<Json<UpdatePolicyResponse>, IamApiError> {
    let correlation = correlation_id(&headers, &state.identity);
    let account = context.account().as_str().to_string();
    let requested = kernel::Hrn::from_string(&request.policy_hrn).ok_or_else(|| {
        audit_policy(
            &state,
            &context,
            "UpdatePolicy",
            &request.policy_hrn,
            AuditResult::Failed,
            &correlation,
        );
        IamApiError::BadRequest("Invalid HRN format".to_string())
    })?;
    if requested.account_id() != account {
        audit_policy(
            &state,
            &context,
            "UpdatePolicy",
            &request.policy_hrn,
            AuditResult::Denied,
            &correlation,
        );
        return Err(IamApiError::NotFound("Policy not found".to_string()));
    }
    let short_id = requested.resource_id().to_string();
    let resource = account_policy_hrn(&account, &short_id).to_string();

    let command = hodei_iam::features::update_policy::dto::UpdatePolicyCommand {
        policy_id: scoped_policy_id(&account, &short_id),
        policy_content: Some(request.policy_content),
        description: request.description,
    };

    let policy_view = state.update_policy.update(command).await.map_err(|e| {
        audit_policy(
            &state,
            &context,
            "UpdatePolicy",
            &resource,
            AuditResult::Failed,
            &correlation,
        );
        match e {
            hodei_iam::features::update_policy::error::UpdatePolicyError::PolicyNotFound(msg) => {
                IamApiError::NotFound(format!("Policy not found: {}", msg))
            }
            hodei_iam::features::update_policy::error::UpdatePolicyError::InvalidPolicyContent(
                msg,
            ) => IamApiError::BadRequest(format!("Invalid policy content: {}", msg)),
            hodei_iam::features::update_policy::error::UpdatePolicyError::InvalidPolicyId(msg) => {
                IamApiError::BadRequest(format!("Invalid policy ID: {}", msg))
            }
            hodei_iam::features::update_policy::error::UpdatePolicyError::InvalidHrn(msg) => {
                IamApiError::BadRequest(format!("Invalid HRN: {}", msg))
            }
            hodei_iam::features::update_policy::error::UpdatePolicyError::NoUpdatesProvided => {
                IamApiError::BadRequest("No updates provided".to_string())
            }
            hodei_iam::features::update_policy::error::UpdatePolicyError::EmptyPolicyContent => {
                IamApiError::BadRequest("Policy content cannot be empty".to_string())
            }
            hodei_iam::features::update_policy::error::UpdatePolicyError::VersionConflict => {
                IamApiError::Conflict("Policy was modified by another process".to_string())
            }
            hodei_iam::features::update_policy::error::UpdatePolicyError::PolicyInUseConflict(
                msg,
            ) => IamApiError::Conflict(format!("Policy in use: {}", msg)),
            hodei_iam::features::update_policy::error::UpdatePolicyError::SystemPolicyProtected(
                msg,
            ) => IamApiError::BadRequest(format!("System policy protected: {}", msg)),
            hodei_iam::features::update_policy::error::UpdatePolicyError::ValidationFailed(msg) => {
                IamApiError::InternalServerError(format!("Validation service error: {}", msg))
            }
            hodei_iam::features::update_policy::error::UpdatePolicyError::StorageError(msg) => {
                IamApiError::InternalServerError(format!("Storage error: {}", msg))
            }
            hodei_iam::features::update_policy::error::UpdatePolicyError::Unauthorized => {
                IamApiError::Unauthorized("Insufficient permissions".to_string())
            }
        }
    })?;

    audit_policy(
        &state,
        &context,
        "UpdatePolicy",
        &resource,
        AuditResult::Allowed,
        &correlation,
    );

    Ok(Json(UpdatePolicyResponse {
        hrn: account_policy_hrn(&account, &short_id).to_string(),
        content: policy_view.content,
        description: policy_view.description,
        created_at: policy_view.created_at,
        updated_at: policy_view.updated_at,
    }))
}

/// Handler to delete a policy by HRN
#[utoipa::path(
    delete,
    path = "/api/v1/iam/policies/delete",
    tag = "iam",
    request_body = DeletePolicyRequest,
    responses(
        (status = 200, description = "Policy deleted successfully", body = DeletePolicyResponse),
        (status = 404, description = "Policy not found"),
        (status = 500, description = "Internal server error")
    )
)]
pub async fn delete_policy(
    State(state): State<AppState>,
    Extension(context): Extension<VerifiedContext>,
    headers: HeaderMap,
    Json(request): Json<DeletePolicyRequest>,
) -> Result<Json<DeletePolicyResponse>, IamApiError> {
    let correlation = correlation_id(&headers, &state.identity);
    let account = context.account().as_str().to_string();
    let requested = kernel::Hrn::from_string(&request.policy_hrn).ok_or_else(|| {
        audit_policy(
            &state,
            &context,
            "DeletePolicy",
            &request.policy_hrn,
            AuditResult::Failed,
            &correlation,
        );
        IamApiError::BadRequest("Invalid HRN format".to_string())
    })?;
    if requested.account_id() != account {
        audit_policy(
            &state,
            &context,
            "DeletePolicy",
            &request.policy_hrn,
            AuditResult::Denied,
            &correlation,
        );
        return Err(IamApiError::NotFound("Policy not found".to_string()));
    }
    let short_id = requested.resource_id().to_string();
    let resource = account_policy_hrn(&account, &short_id).to_string();

    let command = hodei_iam::features::delete_policy::dto::DeletePolicyCommand {
        policy_id: scoped_policy_id(&account, &short_id),
    };

    state
        .delete_policy
        .delete(&command.policy_id)
        .await
        .map_err(|e| {
            audit_policy(
                &state,
                &context,
                "DeletePolicy",
                &resource,
                AuditResult::Failed,
                &correlation,
            );
            match e {
            hodei_iam::features::delete_policy::error::DeletePolicyError::PolicyNotFound(msg) => {
                IamApiError::NotFound(format!("Policy not found: {}", msg))
            }
            hodei_iam::features::delete_policy::error::DeletePolicyError::InvalidPolicyId(msg) => {
                IamApiError::BadRequest(format!("Invalid policy ID: {}", msg))
            }
            hodei_iam::features::delete_policy::error::DeletePolicyError::InvalidHrn(msg) => {
                IamApiError::BadRequest(format!("Invalid HRN: {}", msg))
            }
            hodei_iam::features::delete_policy::error::DeletePolicyError::PolicyInUse(msg) => {
                IamApiError::Conflict(format!("Policy in use: {}", msg))
            }
            hodei_iam::features::delete_policy::error::DeletePolicyError::SystemPolicyProtected(
                msg,
            ) => IamApiError::BadRequest(format!("System policy protected: {}", msg)),
            hodei_iam::features::delete_policy::error::DeletePolicyError::StorageError(msg) => {
                IamApiError::InternalServerError(format!("Storage error: {}", msg))
            }
            hodei_iam::features::delete_policy::error::DeletePolicyError::Unauthorized => {
                IamApiError::Unauthorized("Insufficient permissions".to_string())
            }
        }
        })?;

    audit_policy(
        &state,
        &context,
        "DeletePolicy",
        &resource,
        AuditResult::Allowed,
        &correlation,
    );

    Ok(Json(DeletePolicyResponse {
        deleted_hrn: account_policy_hrn(&account, &short_id).to_string(),
        message: "Policy deleted successfully".to_string(),
    }))
}

/// Handler to evaluate the IAM policies of a principal
///
/// The decision is made from the policies **persisted** in the store: the
/// evaluation consults the policies attached to the principal it is deciding
/// about, and no other.
#[utoipa::path(
    post,
    path = "/api/v1/iam/evaluate",
    tag = "iam",
    request_body = EvaluateIamPoliciesRequest,
    responses(
        (status = 200, description = "Evaluation completed", body = EvaluateIamPoliciesResponse),
        (status = 400, description = "Invalid HRN format"),
        (status = 500, description = "Evaluation failed")
    )
)]
pub async fn evaluate_iam_policies(
    State(state): State<AppState>,
    Extension(context): Extension<VerifiedContext>,
    Json(request): Json<EvaluateIamPoliciesRequest>,
) -> Result<Json<EvaluateIamPoliciesResponse>, IamApiError> {
    let account = context.account().as_str().to_string();
    let principal_hrn = kernel::Hrn::from_string(&request.principal_hrn)
        .ok_or_else(|| IamApiError::BadRequest("Invalid principal HRN format".to_string()))?;
    if principal_hrn.account_id() != account {
        return Err(IamApiError::NotFound("Policy not found".to_string()));
    }
    let resource_hrn = kernel::Hrn::from_string(&request.resource_hrn)
        .ok_or_else(|| IamApiError::BadRequest("Invalid resource HRN format".to_string()))?;
    if resource_hrn.account_id() != account {
        return Err(IamApiError::NotFound("Policy not found".to_string()));
    }

    let command = hodei_iam::features::evaluate_iam_policies::dto::EvaluateIamPoliciesCommand {
        principal_hrn,
        action_name: request.action,
        resource_hrn,
    };

    let result = state
        .evaluate_iam_policies
        .evaluate(command)
        .await
        .map_err(|e| match e {
            kernel::application::ports::authorization::AuthorizationError::EvaluationFailed(
                msg,
            ) => IamApiError::InternalServerError(format!("Evaluation failed: {}", msg)),
            kernel::application::ports::authorization::AuthorizationError::PolicyNotFound => {
                IamApiError::NotFound("Policy not found".to_string())
            }
            kernel::application::ports::authorization::AuthorizationError::InvalidPolicyFormat => {
                IamApiError::BadRequest("Invalid policy format".to_string())
            }
        })?;

    let strip = |values: Vec<String>| {
        let prefix = format!("{account}~");
        values
            .into_iter()
            .filter_map(|value| value.strip_prefix(&prefix).map(str::to_string))
            .collect()
    };
    Ok(Json(EvaluateIamPoliciesResponse {
        decision: result.decision,
        schema_version: result.schema_version,
        reason: result.reason,
        determining_policies: strip(result.determining_policies),
        policy_ids_evaluated: strip(result.policy_ids_evaluated),
    }))
}

// ============================================================================
// ERROR HANDLING
// ============================================================================

/// The JSON payload serialized by IAM handler errors.
#[derive(Debug, Serialize, utoipa::ToSchema)]
pub struct IamErrorBody {
    /// The existing error message supplied by the handler.
    pub error: String,
    /// The numeric HTTP status of the response carrying this body.
    pub status: u16,
}

/// IAM API Error type for handler responses
#[derive(Debug)]
pub enum IamApiError {
    BadRequest(String),
    Unauthorized(String),
    Forbidden(String),
    NotFound(String),
    Conflict(String),
    InternalServerError(String),
}

impl IntoResponse for IamApiError {
    fn into_response(self) -> Response {
        let (status, message) = match self {
            IamApiError::BadRequest(msg) => (StatusCode::BAD_REQUEST, msg),
            IamApiError::Unauthorized(msg) => (StatusCode::UNAUTHORIZED, msg),
            IamApiError::Forbidden(msg) => (StatusCode::FORBIDDEN, msg),
            IamApiError::NotFound(msg) => (StatusCode::NOT_FOUND, msg),
            IamApiError::Conflict(msg) => (StatusCode::CONFLICT, msg),
            IamApiError::InternalServerError(msg) => (StatusCode::INTERNAL_SERVER_ERROR, msg),
        };

        let body = Json(IamErrorBody {
            error: message,
            status: status.as_u16(),
        });

        (status, body).into_response()
    }
}

// ============================================================================
// TESTS
// ============================================================================

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_create_policy_request_serialization() {
        let request = CreatePolicyRequest {
            policy_id: "test-policy".to_string(),
            policy_content: "permit(principal, action, resource);".to_string(),
            description: Some("Test policy".to_string()),
            attached_principals: vec!["hrn:aws:iam::account-a:User/alice".to_string()],
        };

        let json = serde_json::to_string(&request).unwrap();
        assert!(json.contains("test-policy"));
        assert!(json.contains("permit"));
    }

    #[test]
    fn test_list_policies_query_defaults() {
        let query: ListPoliciesQueryParams = serde_json::from_str("{}").unwrap();
        assert_eq!(query.limit, 50);
        assert_eq!(query.offset, 0);
    }

    #[cfg(target_pointer_width = "64")]
    #[tokio::test]
    async fn policy_list_query_extracts_offset_beyond_u32() {
        use axum::extract::FromRequestParts;

        let offset_beyond_u32 = u64::from(u32::MAX) + 1;
        let request = axum::http::Request::builder()
            .uri(format!("/api/v1/iam/policies?offset={offset_beyond_u32}"))
            .body(())
            .unwrap();
        let (mut parts, ()) = request.into_parts();
        let Query(query) = Query::<ListPoliciesQueryParams>::from_request_parts(&mut parts, &())
            .await
            .expect("the runtime query extractor accepts a 64-bit offset");

        assert_eq!(query.limit, default_limit());
        assert_eq!(query.offset, usize::try_from(offset_beyond_u32).unwrap());
    }

    #[tokio::test]
    async fn iam_error_variants_preserve_status_headers_and_body_bytes() {
        use axum::{body::to_bytes, http::header};

        let cases: [(IamApiError, StatusCode, &[u8]); 6] = [
            (
                IamApiError::BadRequest("invalid \"quoted\"\ninput".into()),
                StatusCode::BAD_REQUEST,
                br#"{"error":"invalid \"quoted\"\ninput","status":400}"#,
            ),
            (
                IamApiError::Unauthorized("expired".into()),
                StatusCode::UNAUTHORIZED,
                br#"{"error":"expired","status":401}"#,
            ),
            (
                IamApiError::Forbidden("denied".into()),
                StatusCode::FORBIDDEN,
                br#"{"error":"denied","status":403}"#,
            ),
            (
                IamApiError::NotFound("missing".into()),
                StatusCode::NOT_FOUND,
                br#"{"error":"missing","status":404}"#,
            ),
            (
                IamApiError::Conflict("already exists".into()),
                StatusCode::CONFLICT,
                br#"{"error":"already exists","status":409}"#,
            ),
            (
                IamApiError::InternalServerError("unavailable".into()),
                StatusCode::INTERNAL_SERVER_ERROR,
                br#"{"error":"unavailable","status":500}"#,
            ),
        ];
        for (error, expected_status, expected_bytes) in cases {
            let response = error.into_response();
            assert_eq!(response.status(), expected_status);
            assert_eq!(
                response.headers().len(),
                1,
                "the serializer adds no challenge or other headers"
            );
            assert_eq!(response.headers()[header::CONTENT_TYPE], "application/json");
            assert!(response.headers().get(header::WWW_AUTHENTICATE).is_none());
            let bytes = to_bytes(response.into_body(), 64 * 1024)
                .await
                .expect("readable error body");
            assert_eq!(bytes.as_ref(), expected_bytes);
        }
    }

    // This captures the formatter, not a mounted route or a live backend.
    async fn iam_bad_request_wire() -> String {
        let response =
            IamApiError::BadRequest("Policy content cannot be empty".into()).into_response();
        let status = response.status().as_u16();
        let headers: std::collections::BTreeMap<_, _> = response
            .headers()
            .iter()
            .map(|(name, value)| {
                (
                    name.as_str().to_string(),
                    value.to_str().expect("text response header").to_string(),
                )
            })
            .collect();
        let body = axum::body::to_bytes(response.into_body(), 64 * 1024)
            .await
            .expect("readable IAM error body");
        let wire = serde_json::json!({
            "status": status,
            "headers": headers,
            "body": String::from_utf8(body.to_vec()).expect("UTF-8 JSON body"),
        });
        format!("{}\n", serde_json::to_string_pretty(&wire).unwrap())
    }

    // Check (read-only): cargo test -p hodei-artifacts-api --lib handlers::iam::tests::iam_bad_request_wire_fixture -- --exact
    // Update: UPDATE_IAM_WIRE_FIXTURE=1 followed by the same command.
    #[tokio::test]
    async fn iam_bad_request_wire_fixture() {
        let generated = iam_bad_request_wire().await;
        assert_eq!(
            generated,
            iam_bad_request_wire().await,
            "deterministic wire fixture"
        );
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("frontend/src/shared/api/__tests__/fixtures/iam-bad-request.wire.json");
        match std::env::var("UPDATE_IAM_WIRE_FIXTURE") {
            Ok(value) if value == "1" => {
                std::fs::write(&path, generated).expect("write IAM wire fixture");
            }
            Err(std::env::VarError::NotPresent) => {
                let fixture = std::fs::read_to_string(&path)
                    .expect("read IAM wire fixture; regenerate with UPDATE_IAM_WIRE_FIXTURE=1");
                assert_eq!(
                    fixture, generated,
                    "IAM formatter drift; regenerate with UPDATE_IAM_WIRE_FIXTURE=1"
                );
            }
            _ => panic!("UPDATE_IAM_WIRE_FIXTURE must be unset (check) or 1 (update)"),
        }
    }

    #[test]
    fn test_iam_api_error_response() {
        let error = IamApiError::BadRequest("Invalid input".to_string());
        let response = error.into_response();
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    }
}
