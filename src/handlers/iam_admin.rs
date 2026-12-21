//! HTTP administration of IAM identities/memberships (HSP-572).
//!
//! These routes mount only when the IAM authority is wired
//! (`security.iam_admin_enabled` + bootstrap) and sit behind the
//! router's administrative gate like every `/iam/*` route; the
//! service then checks the `iam` action on the concrete target
//! through the same gate. There is deliberately no bootstrap
//! endpoint: the first administrator arrives by audited
//! configuration-time bootstrap, never over HTTP.
//!
//! Every mutation requires the `Idempotency-Key` and
//! `X-Expected-Revision` headers: the contract (expected revision,
//! caller/account/content-bound key, audit with the change) is not
//! optional per call.

use std::collections::BTreeMap;

use axum::{
    Extension, Json,
    extract::State,
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Response},
};
use hodei_authz::{
    ActionId, AttributeValue, Attributes, AuthorityBoundary, GroupId, PrincipalId, RoleId,
    VerifiedContext,
};
use serde::{Deserialize, Serialize};

use crate::app_state::AppState;
use crate::iam_admin::{
    AdminError, AssignmentTarget, AuditEvent, AuditOutcome, IdempotencyKey, IdentityStatus,
    RoleTrust, StoredMutation,
};

/// Shared error surface of the IAM administration endpoints.
#[derive(Debug)]
pub enum IamAdminApiError {
    BadRequest(String),
    Forbidden,
    NotFound(String),
    Conflict(String),
}

impl IntoResponse for IamAdminApiError {
    fn into_response(self) -> Response {
        let (status, message) = match &self {
            IamAdminApiError::BadRequest(message) => (StatusCode::BAD_REQUEST, message.clone()),
            IamAdminApiError::Forbidden => (
                StatusCode::FORBIDDEN,
                "administrative permission denied".to_string(),
            ),
            IamAdminApiError::NotFound(message) => (StatusCode::NOT_FOUND, message.clone()),
            IamAdminApiError::Conflict(message) => (StatusCode::CONFLICT, message.clone()),
        };
        (status, message).into_response()
    }
}

impl From<AdminError> for IamAdminApiError {
    fn from(error: AdminError) -> Self {
        match error {
            AdminError::NotAuthorized { .. }
            | AdminError::WrongAccount
            | AdminError::DelegatedContextCannotAdminister(_) => IamAdminApiError::Forbidden,
            AdminError::RevisionConflict { .. }
            | AdminError::KeyReuseWithDifferentPayload
            | AdminError::IdentityAlreadyExists(_)
            | AdminError::GroupAlreadyExists(_)
            | AdminError::RoleAlreadyExists(_)
            | AdminError::AlreadyBootstrapped => IamAdminApiError::Conflict(error.to_string()),
            AdminError::IdentityNotFound(_)
            | AdminError::GroupNotFound(_)
            | AdminError::MembershipNotFound { .. }
            | AdminError::RoleNotFound(_)
            | AdminError::RoleAssignmentNotFound { .. }
            | AdminError::AssignmentNotFound { .. } => {
                IamAdminApiError::NotFound(error.to_string())
            }
            AdminError::InvalidState(_) => IamAdminApiError::Conflict(error.to_string()),
            other => IamAdminApiError::BadRequest(other.to_string()),
        }
    }
}

/// Parse the two headers every mutation contract requires.
pub(crate) fn mutation_headers(
    headers: &HeaderMap,
) -> Result<(IdempotencyKey, u64), IamAdminApiError> {
    let key = headers
        .get("Idempotency-Key")
        .and_then(|value| value.to_str().ok())
        .ok_or_else(|| {
            IamAdminApiError::BadRequest("Idempotency-Key header is required".to_string())
        })?;
    let key = IdempotencyKey::new(key.to_string())?;
    let expected = headers
        .get("X-Expected-Revision")
        .and_then(|value| value.to_str().ok())
        .ok_or_else(|| {
            IamAdminApiError::BadRequest("X-Expected-Revision header is required".to_string())
        })?
        .trim()
        .parse::<u64>()
        .map_err(|_| {
            IamAdminApiError::BadRequest(
                "X-Expected-Revision must be a non-negative integer".to_string(),
            )
        })?;
    Ok((key, expected))
}

fn service(
    state: &AppState,
) -> Result<std::sync::Arc<crate::iam_admin::IamAdminService>, IamAdminApiError> {
    state.iam_admin().ok_or(IamAdminApiError::NotFound(
        "IAM administration is not configured in this deployment".to_string(),
    ))
}

fn subject(value: &str) -> Result<PrincipalId, IamAdminApiError> {
    PrincipalId::new(value.to_string())
        .map_err(|error| IamAdminApiError::BadRequest(format!("invalid subject: {error}")))
}

fn group_id(value: &str) -> Result<GroupId, IamAdminApiError> {
    GroupId::new(value.to_string())
        .map_err(|error| IamAdminApiError::BadRequest(format!("invalid group: {error}")))
}

/// Parse the `status` field of an identity creation. The published
/// crate's `IdentityStatus` carries no string form, so the HTTP
/// vocabulary lives here, at the edge that speaks it; the messages
/// are the ones the former interim parse produced through
/// `AdminError::InvalidInput`.
fn identity_status(value: &str) -> Result<IdentityStatus, IamAdminApiError> {
    match value {
        "invited" => Ok(IdentityStatus::Invited),
        "active" => Ok(IdentityStatus::Active),
        "suspended" => Ok(IdentityStatus::Suspended),
        other => Err(IamAdminApiError::BadRequest(format!(
            "invalid input: unknown identity status {other:?}: use invited, active or suspended"
        ))),
    }
}

/// Parse an assignment target from its HTTP kind/value pair, for
/// the same reason as [`identity_status`]: the kind vocabulary is
/// transport surface, not domain model.
fn assignment_target(kind: &str, value: &str) -> Result<AssignmentTarget, IamAdminApiError> {
    match kind {
        "principal" => PrincipalId::new(value.to_string())
            .map(AssignmentTarget::Principal)
            .map_err(|error| IamAdminApiError::BadRequest(format!("invalid input: {error}"))),
        "group" => GroupId::new(value.to_string())
            .map(AssignmentTarget::Group)
            .map_err(|error| IamAdminApiError::BadRequest(format!("invalid input: {error}"))),
        other => Err(IamAdminApiError::BadRequest(format!(
            "invalid input: unknown assignment target kind {other:?}: use principal or group"
        ))),
    }
}

/// The audit outcome vocabulary of the trail response. The crate's
/// `AuditOutcome` is `#[non_exhaustive]` with no string form, so
/// the wire words are matched here by equality, fail-closed to
/// `refused` for any future variant.
fn audit_outcome_word(outcome: AuditOutcome) -> &'static str {
    if outcome == AuditOutcome::Applied {
        "applied"
    } else {
        "refused"
    }
}

/// Response of one applied administration mutation.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MutationResponse {
    pub result: String,
    pub revision: u64,
}

fn mutation_response(stored: StoredMutation) -> Json<MutationResponse> {
    Json(MutationResponse {
        result: stored.result,
        revision: stored.result_revision,
    })
}

/// Create (or invite) an identity. `status` is `invited` or
/// `active`; an invited identity resolves to nothing until linked.
#[derive(Debug, Clone, Deserialize)]
pub struct CreateIdentityRequest {
    pub subject: String,
    #[serde(default = "default_active")]
    pub status: String,
    #[serde(default)]
    pub attributes: BTreeMap<String, String>,
}

fn default_active() -> String {
    "active".to_string()
}

pub async fn create_identity(
    State(state): State<AppState>,
    Extension(context): Extension<VerifiedContext>,
    headers: HeaderMap,
    Json(request): Json<CreateIdentityRequest>,
) -> Result<Json<MutationResponse>, IamAdminApiError> {
    let (key, expected) = mutation_headers(&headers)?;
    let status = identity_status(&request.status)?;
    let mut attributes = Attributes::new();
    for (name, value) in request.attributes {
        attributes.insert(name, AttributeValue::String(value));
    }
    let stored = service(&state)?
        .create_identity(
            &context,
            key,
            expected,
            subject(&request.subject)?,
            status,
            attributes,
        )
        .await?;
    Ok(mutation_response(stored))
}

/// Link a verified `(issuer, subject)` pair to an identity.
#[derive(Debug, Clone, Deserialize)]
pub struct LinkIdentityRequest {
    pub issuer: String,
    pub external_subject: String,
    pub subject: String,
}

pub async fn link_identity(
    State(state): State<AppState>,
    Extension(context): Extension<VerifiedContext>,
    headers: HeaderMap,
    Json(request): Json<LinkIdentityRequest>,
) -> Result<Json<MutationResponse>, IamAdminApiError> {
    let (key, expected) = mutation_headers(&headers)?;
    let stored = service(&state)?
        .link_identity(
            &context,
            key,
            expected,
            request.issuer,
            subject(&request.external_subject)?,
            subject(&request.subject)?,
        )
        .await?;
    Ok(mutation_response(stored))
}

/// Suspend or reinstate one identity.
#[derive(Debug, Clone, Deserialize)]
pub struct SetIdentityStatusRequest {
    pub subject: String,
}

pub async fn suspend_identity(
    State(state): State<AppState>,
    Extension(context): Extension<VerifiedContext>,
    headers: HeaderMap,
    Json(request): Json<SetIdentityStatusRequest>,
) -> Result<Json<MutationResponse>, IamAdminApiError> {
    let (key, expected) = mutation_headers(&headers)?;
    let stored = service(&state)?
        .suspend_identity(&context, key, expected, subject(&request.subject)?)
        .await?;
    Ok(mutation_response(stored))
}

pub async fn reinstate_identity(
    State(state): State<AppState>,
    Extension(context): Extension<VerifiedContext>,
    headers: HeaderMap,
    Json(request): Json<SetIdentityStatusRequest>,
) -> Result<Json<MutationResponse>, IamAdminApiError> {
    let (key, expected) = mutation_headers(&headers)?;
    let stored = service(&state)?
        .reinstate_identity(&context, key, expected, subject(&request.subject)?)
        .await?;
    Ok(mutation_response(stored))
}

/// Create a group in the administrator's account.
#[derive(Debug, Clone, Deserialize)]
pub struct CreateGroupRequest {
    pub group: String,
}

pub async fn create_group(
    State(state): State<AppState>,
    Extension(context): Extension<VerifiedContext>,
    headers: HeaderMap,
    Json(request): Json<CreateGroupRequest>,
) -> Result<Json<MutationResponse>, IamAdminApiError> {
    let (key, expected) = mutation_headers(&headers)?;
    let stored = service(&state)?
        .create_group(&context, key, expected, group_id(&request.group)?)
        .await?;
    Ok(mutation_response(stored))
}

/// Add or remove one membership.
#[derive(Debug, Clone, Deserialize)]
pub struct MembershipRequest {
    pub group: String,
    pub subject: String,
}

pub async fn add_membership(
    State(state): State<AppState>,
    Extension(context): Extension<VerifiedContext>,
    headers: HeaderMap,
    Json(request): Json<MembershipRequest>,
) -> Result<Json<MutationResponse>, IamAdminApiError> {
    let (key, expected) = mutation_headers(&headers)?;
    let stored = service(&state)?
        .add_membership(
            &context,
            key,
            expected,
            group_id(&request.group)?,
            subject(&request.subject)?,
        )
        .await?;
    Ok(mutation_response(stored))
}

pub async fn remove_membership(
    State(state): State<AppState>,
    Extension(context): Extension<VerifiedContext>,
    headers: HeaderMap,
    Json(request): Json<MembershipRequest>,
) -> Result<Json<MutationResponse>, IamAdminApiError> {
    let (key, expected) = mutation_headers(&headers)?;
    let stored = service(&state)?
        .remove_membership(
            &context,
            key,
            expected,
            group_id(&request.group)?,
            subject(&request.subject)?,
        )
        .await?;
    Ok(mutation_response(stored))
}

/// Attach or detach a policy document id to/from a principal or
/// group. The document stays with policies; only the attachment is
/// written here.
#[derive(Debug, Clone, Deserialize)]
pub struct AssignmentRequest {
    pub target_kind: String,
    pub target: String,
    pub policy_id: String,
}

pub async fn assign_policy(
    State(state): State<AppState>,
    Extension(context): Extension<VerifiedContext>,
    headers: HeaderMap,
    Json(request): Json<AssignmentRequest>,
) -> Result<Json<MutationResponse>, IamAdminApiError> {
    let (key, expected) = mutation_headers(&headers)?;
    let target = assignment_target(&request.target_kind, &request.target)?;
    let stored = service(&state)?
        .assign_policy(&context, key, expected, target, request.policy_id)
        .await?;
    Ok(mutation_response(stored))
}

pub async fn unassign_policy(
    State(state): State<AppState>,
    Extension(context): Extension<VerifiedContext>,
    headers: HeaderMap,
    Json(request): Json<AssignmentRequest>,
) -> Result<Json<MutationResponse>, IamAdminApiError> {
    let (key, expected) = mutation_headers(&headers)?;
    let target = assignment_target(&request.target_kind, &request.target)?;
    let stored = service(&state)?
        .unassign_policy(&context, key, expected, target, request.policy_id)
        .await?;
    Ok(mutation_response(stored))
}

/// Define a temporary role grant (HSP-579, PROP-I-09): who may
/// assume it (trust principals/groups, from which verified
/// origins), the authority ceiling a session can never exceed,
/// and the maximum session duration. Ceiling actions use the
/// `namespace/Name` spelling (`artifacts/UploadAsset`); resource
/// prefixes are HRN prefixes. Defining, assigning and assuming
/// stay three distinct gate actions in the service.
#[derive(Debug, Clone, Deserialize)]
pub struct DefineRoleRequest {
    pub role: String,
    #[serde(default)]
    pub trust_principals: Vec<String>,
    #[serde(default)]
    pub trust_groups: Vec<String>,
    #[serde(default)]
    pub trust_origins: Vec<String>,
    #[serde(default)]
    pub ceiling_actions: Vec<String>,
    #[serde(default)]
    pub ceiling_resource_prefixes: Vec<String>,
    pub max_duration_secs: i64,
}

fn role_id(value: &str) -> Result<RoleId, IamAdminApiError> {
    RoleId::new(value.to_string())
        .map_err(|error| IamAdminApiError::BadRequest(format!("invalid role: {error}")))
}

fn ceiling(
    actions: &[String],
    resource_prefixes: &[String],
) -> Result<AuthorityBoundary, IamAdminApiError> {
    let mut parsed = Vec::with_capacity(actions.len());
    for action in actions {
        let (namespace, name) = action.split_once('/').ok_or_else(|| {
            IamAdminApiError::BadRequest(format!(
                "invalid input: ceiling action {action:?} must have the form namespace/Name"
            ))
        })?;
        parsed.push(ActionId::new(namespace, name).map_err(|error| {
            IamAdminApiError::BadRequest(format!(
                "invalid input: ceiling action {action:?}: {error}"
            ))
        })?);
    }
    AuthorityBoundary::new(parsed, resource_prefixes.iter().cloned())
        .map_err(|error| IamAdminApiError::BadRequest(format!("invalid input: ceiling: {error}")))
}

pub async fn define_role(
    State(state): State<AppState>,
    Extension(context): Extension<VerifiedContext>,
    headers: HeaderMap,
    Json(request): Json<DefineRoleRequest>,
) -> Result<Json<MutationResponse>, IamAdminApiError> {
    let (key, expected) = mutation_headers(&headers)?;
    let mut trust = RoleTrust::default();
    for principal in &request.trust_principals {
        trust.principals.insert(subject(principal)?);
    }
    for group in &request.trust_groups {
        trust.groups.insert(group_id(group)?);
    }
    trust.origins = request.trust_origins.into_iter().collect();
    let stored = service(&state)?
        .define_role(
            &context,
            key,
            expected,
            role_id(&request.role)?,
            trust,
            ceiling(&request.ceiling_actions, &request.ceiling_resource_prefixes)?,
            request.max_duration_secs,
        )
        .await?;
    Ok(mutation_response(stored))
}

/// Assign a role to one principal, or withdraw the assignment.
/// Assignment adds the principal to the role's trust set under its
/// own gate action; it issues no session to anyone.
#[derive(Debug, Clone, Deserialize)]
pub struct RoleAssignmentRequest {
    pub role: String,
    pub target: String,
}

pub async fn assign_role(
    State(state): State<AppState>,
    Extension(context): Extension<VerifiedContext>,
    headers: HeaderMap,
    Json(request): Json<RoleAssignmentRequest>,
) -> Result<Json<MutationResponse>, IamAdminApiError> {
    let (key, expected) = mutation_headers(&headers)?;
    let stored = service(&state)?
        .assign_role(
            &context,
            key,
            expected,
            role_id(&request.role)?,
            subject(&request.target)?,
        )
        .await?;
    Ok(mutation_response(stored))
}

pub async fn unassign_role(
    State(state): State<AppState>,
    Extension(context): Extension<VerifiedContext>,
    headers: HeaderMap,
    Json(request): Json<RoleAssignmentRequest>,
) -> Result<Json<MutationResponse>, IamAdminApiError> {
    let (key, expected) = mutation_headers(&headers)?;
    let stored = service(&state)?
        .unassign_role(
            &context,
            key,
            expected,
            role_id(&request.role)?,
            subject(&request.target)?,
        )
        .await?;
    Ok(mutation_response(stored))
}

/// Deactivate a role: no new assumptions, and issued sessions deny
/// at their next due validation under the declared freshness
/// commitment (immediately under the authoritative profile).
#[derive(Debug, Clone, Deserialize)]
pub struct DeactivateRoleRequest {
    pub role: String,
}

pub async fn deactivate_role(
    State(state): State<AppState>,
    Extension(context): Extension<VerifiedContext>,
    headers: HeaderMap,
    Json(request): Json<DeactivateRoleRequest>,
) -> Result<Json<MutationResponse>, IamAdminApiError> {
    let (key, expected) = mutation_headers(&headers)?;
    let stored = service(&state)?
        .deactivate_role(&context, key, expected, role_id(&request.role)?)
        .await?;
    Ok(mutation_response(stored))
}

/// The IAM audit trail and current revision for the verified
/// caller. Read-only. The router's administrative gate is the
/// first control; the service then checks the specific
/// `iam/QueryAudit` permission on the caller's account audit
/// resource and returns only that account's events, so a denied
/// or indeterminate decision delivers nothing. The raw in-process
/// trail stays behind the service, never in this adapter.
#[derive(Debug, Clone, Serialize)]
pub struct AuditTrailResponse {
    pub revision: u64,
    pub events: Vec<AuditEventResponse>,
}

#[derive(Debug, Clone, Serialize)]
pub struct AuditEventResponse {
    pub sequence: u64,
    pub event: String,
    pub outcome: String,
    pub actor: Option<String>,
    pub account: Option<String>,
    pub result_revision: u64,
}

/// Attempts for one stable audit cut before falling back to the
/// last observed snapshot. Each attempt re-reads the snapshot, so
/// a writer cannot starve the read indefinitely.
const AUDIT_CUT_ATTEMPTS: usize = 8;

pub async fn audit_trail(
    State(state): State<AppState>,
    Extension(context): Extension<VerifiedContext>,
) -> Result<Json<AuditTrailResponse>, IamAdminApiError> {
    let service = service(&state)?;
    // Events and revision must come from the same cut: the store
    // exposes them separately, so bracket two snapshots with the
    // revision. Equal revisions rule out an applied mutation in
    // between; equal snapshots also rule out a refused append,
    // which records an event without advancing the revision. If
    // writers never settle (attempts exhausted), answer with the
    // last observed snapshot and the last revision this request
    // actually read from `current_revision()` — the `before` value
    // of the final attempt — never a default of 0 or a stamp
    // inferred from the events, so the client can only confirm a
    // revision it could observe.
    let mut observed: Vec<AuditEvent> = Vec::new();
    let mut revision: Option<u64> = None;
    for _ in 0..AUDIT_CUT_ATTEMPTS {
        let before = service.current_revision();
        let first = service.query_audit(&context).await?;
        let second = service.query_audit(&context).await?;
        let after = service.current_revision();
        let fingerprint = |events: &[AuditEvent]| {
            events
                .iter()
                .map(|event| (event.sequence, event.result_revision, event.event.clone()))
                .collect::<Vec<_>>()
        };
        let stable = before == after && fingerprint(&first) == fingerprint(&second);
        observed = second;
        revision = Some(if stable { after } else { before });
        if stable {
            break;
        }
    }
    let revision = revision.expect("at least one attempt reads the revision");
    Ok(Json(AuditTrailResponse {
        revision,
        events: observed
            .into_iter()
            .map(|event| AuditEventResponse {
                sequence: event.sequence,
                event: event.event,
                outcome: audit_outcome_word(event.outcome).to_string(),
                actor: event.actor.map(|actor| actor.to_string()),
                account: event.account.map(|account| account.to_string()),
                result_revision: event.result_revision,
            })
            .collect(),
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::http::HeaderValue;

    fn headers(pairs: &[(&'static str, &'static str)]) -> HeaderMap {
        let mut map = HeaderMap::new();
        for (name, value) in pairs {
            map.insert(*name, HeaderValue::from_static(value));
        }
        map
    }

    #[test]
    fn mutation_headers_are_required_and_typed() {
        assert!(matches!(
            mutation_headers(&headers(&[])),
            Err(IamAdminApiError::BadRequest(_))
        ));
        assert!(matches!(
            mutation_headers(&headers(&[("Idempotency-Key", "k")])),
            Err(IamAdminApiError::BadRequest(_))
        ));
        assert!(matches!(
            mutation_headers(&headers(&[
                ("Idempotency-Key", "k"),
                ("X-Expected-Revision", "soon"),
            ])),
            Err(IamAdminApiError::BadRequest(_))
        ));
        let (key, revision) = mutation_headers(&headers(&[
            ("Idempotency-Key", "k-1"),
            ("X-Expected-Revision", "7"),
        ]))
        .expect("both headers present");
        assert_eq!(key.as_str(), "k-1");
        assert_eq!(revision, 7);
    }
}
