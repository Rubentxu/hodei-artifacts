//! Promotion to the trusted channel and its revocation.
//!
//! Two tenant routes (not platform administration):
//!
//! - `POST /api/v1/promotions`: requests promoting a digest of a repository.
//!   Cedar decides **who** (`PromoteAsset` on the repository) and the
//!   trust policy decides whether the **software** deserves it; only if
//!   both say yes is the digest granted, and it is granted with the
//!   identifier of the decision that backed it.
//! - `POST /api/v1/promotions/revoke`: withdraws a grant by digest or
//!   by decision (`RevokePromotion`). It takes effect on the next
//!   request: there is no cache.
//!
//! The account always comes from the verified principal. No body field
//! or header confers an account or a permission.

use axum::{
    Json,
    body::{Body, to_bytes},
    extract::State,
    http::{HeaderMap, Request, StatusCode, header},
    response::{IntoResponse, Response},
};
use chrono::Utc;
use hodei_authz::{AuthorizationOutcome, Credentials, VerifiedContext, verify_principal};
use hodei_catalog::{CatalogError, TrustGrant};
use hodei_evidence::ContentDigest;
use hodei_evidence::application::capsule::CapsuleAssembler;
use hodei_trust_policy::{
    AuthorizationResult, DecisionId, PromotionFailure, PromotionOutcome, PromotionRequest,
    TrustContext,
};
use serde::{Deserialize, Serialize};

use crate::app_state::AppState;
use crate::audit::AuditResult;
use crate::handlers::{bearer_token, correlation_id, error_body, record_audit};
use crate::trust::hrn::artifact_hrn;
use crate::trust::promotion::{TRUSTED_DISTRIBUTION, digests_covered};

/// The error of a promotion or revocation request.
#[derive(Debug)]
pub enum PromotionApiError {
    Unauthorized,
    Forbidden,
    NotFound,
    BadRequest,
    Conflict,
    NotImplemented,
    Unavailable,
    Corrupt,
    /// The policy rejected the promotion; it carries the reasons and the risk
    /// version against which it was measured.
    Refused(Vec<String>, u64),
}

impl IntoResponse for PromotionApiError {
    fn into_response(self) -> Response {
        let (status, body) = match self {
            Self::Unauthorized => (
                StatusCode::UNAUTHORIZED,
                error_body("unauthenticated", "unauthorized"),
            ),
            Self::Forbidden => (StatusCode::FORBIDDEN, error_body("permission", "forbidden")),
            Self::NotFound => (StatusCode::NOT_FOUND, error_body("absence", "not found")),
            Self::BadRequest => (
                StatusCode::BAD_REQUEST,
                error_body("invalid", "the request is not valid"),
            ),
            Self::Conflict => (StatusCode::CONFLICT, error_body("conflict", "conflict")),
            Self::NotImplemented => (
                StatusCode::NOT_IMPLEMENTED,
                error_body("unavailable", "this deployment does not serve promotions"),
            ),
            Self::Unavailable => (
                StatusCode::SERVICE_UNAVAILABLE,
                error_body("unavailable", "the promotions are not available"),
            ),
            Self::Corrupt => (
                StatusCode::INTERNAL_SERVER_ERROR,
                error_body("corruption", "what is stored cannot be read"),
            ),
            Self::Refused(reasons, risk_version) => {
                let body = serde_json::json!({
                    "promoted": false,
                    "reasons": reasons,
                    "risk_version": risk_version,
                });
                return (StatusCode::UNPROCESSABLE_ENTITY, Json(body)).into_response();
            }
        };
        let mut response = (status, body).into_response();
        if status == StatusCode::UNAUTHORIZED {
            response.headers_mut().insert(
                header::WWW_AUTHENTICATE,
                header::HeaderValue::from_static("Bearer"),
            );
        }
        response
    }
}

/// Repository, asset path and canonical digest selected for promotion.
#[derive(Debug, Deserialize, utoipa::ToSchema)]
#[serde(deny_unknown_fields)]
pub struct PromoteRequestBody {
    /// Repository in the verified caller's account.
    pub repository: String,
    /// Existing asset path inside the repository.
    pub path: String,
    /// Canonical lowercase `sha256:<hex>` digest matching the asset.
    pub digest: String,
}

/// The decision and digests granted to the trusted channel.
#[derive(Debug, Serialize, utoipa::ToSchema)]
pub struct PromoteResponse {
    pub promoted: bool,
    pub decision_id: String,
    pub digest: String,
    pub granted: Vec<String>,
    /// The version of the risk feed the decision was measured against.
    pub risk_version: u64,
}

/// Documentation-only schema for the JSON object constructed by the refusal branch.
///
/// This is not a runtime response DTO: the existing handler continues to build
/// the 422 body with `serde_json::json!`. The HTTP contract test compares it.
#[derive(utoipa::ToSchema)]
pub struct PromotionRefusalContract {
    /// Always false in the existing refusal response.
    pub promoted: bool,
    /// Debug-formatted reasons from the stored decision, possibly empty.
    pub reasons: Vec<String>,
    /// Version of the risk facts used by the request.
    pub risk_version: u64,
}

/// Repository-scoped revocation; exactly one of digest and decision_id must be non-null.
#[derive(Debug, Deserialize, utoipa::ToSchema)]
#[serde(deny_unknown_fields)]
pub struct RevokeRequestBody {
    /// Repository in the verified caller's account.
    pub repository: String,
    /// Canonical lowercase sha256:<hex> digest; mutually exclusive with decision_id.
    #[serde(default)]
    pub digest: Option<String>,
    /// Decision identifier; mutually exclusive with digest.
    #[serde(default)]
    pub decision_id: Option<String>,
    /// Nonempty revocation reason recorded with the verified actor.
    pub reason: String,
}

/// The number of grants withdrawn by the configured trust ledger.
#[derive(Debug, Serialize, utoipa::ToSchema)]
pub struct RevokeResponse {
    /// Actual ledger count, including zero when no grants were withdrawn.
    pub revoked: u64,
}

/// The `sha256:<hex>` digest of a request, or nothing.
///
/// Only the canonical form is accepted: lowercase and the length the
/// algorithm dictates. A digest that is not the one the catalog stores is not an
/// alternative way of naming it, it is something else.
fn parse_digest(text: &str) -> Option<ContentDigest> {
    let value = text.strip_prefix("sha256:")?;
    if value.chars().any(|c| c.is_ascii_uppercase()) {
        return None;
    }
    let digest = ContentDigest::sha256(value);
    digest.is_well_formed().then_some(digest)
}

/// A repository name or a path that does not exceed what is reasonable.
fn sane(text: &str, max: usize) -> bool {
    !text.is_empty() && text.len() <= max && !text.chars().any(char::is_control)
}

async fn authenticate(
    state: &AppState,
    headers: &HeaderMap,
) -> Result<VerifiedContext, PromotionApiError> {
    let token = bearer_token(headers).ok_or(PromotionApiError::Unauthorized)?;
    match verify_principal(state.authenticator.as_ref(), &Credentials::bearer(token)).await {
        Ok(principal) => Ok(VerifiedContext::from_principal(principal)),
        Err(hodei_authz::AuthenticationError::ProviderUnavailable(_)) => {
            Err(PromotionApiError::Unavailable)
        }
        Err(_) => Err(PromotionApiError::Unauthorized),
    }
}

async fn body_of<T: serde::de::DeserializeOwned>(
    request: Request<Body>,
) -> Result<T, PromotionApiError> {
    let body = to_bytes(request.into_body(), 64 * 1024)
        .await
        .map_err(|_| PromotionApiError::BadRequest)?;
    serde_json::from_slice(&body).map_err(|_| PromotionApiError::BadRequest)
}

fn catalog_error(error: &CatalogError) -> PromotionApiError {
    match error {
        CatalogError::Missing { .. } => PromotionApiError::NotFound,
        CatalogError::Corrupt { .. } => PromotionApiError::Corrupt,
        _ => PromotionApiError::Unavailable,
    }
}

/// Request promotion of a repository asset to the trusted channel.
#[utoipa::path(
    post,
    path = "/api/v1/promotions",
    tag = "promotions",
    summary = "Promover un asset al canal de confianza",
    description = "Ruta de tenant, no de administración. Requiere Bearer verificado y permiso Cedar PromoteAsset sobre el repositorio de la cuenta autenticada; cuenta y actor proceden del principal verificado. La autenticación precede a la lectura del cuerpo, limitado a 64 KiB. Se describe contenido application/json, pero el parser no valida Content-Type y también acepta JSON enviado como text/plain. Rechaza campos desconocidos: repository y path no pueden estar vacíos, contener caracteres de control ni superar 128 y 1024 bytes respectivamente; digest debe ser sha256 canónico en minúsculas y coincidir con el asset. Además de Cedar, la política de confianza decide si se concede el canal; la decisión se guarda también si se deniega. Un 200 refleja los grants persistidos de los digests efectivamente identificados y concedidos; la cobertura de un manifiesto puede ser parcial por límites o lecturas fallidas. Un 422 es un objeto JSON generado por la rama de rechazo, no un DTO serializado de Rust; sus razones pueden estar vacías si no se recupera la decisión. Los demás errores son texto plano que contiene JSON.",
    security(("bearer_auth" = [])),
    request_body(content = PromoteRequestBody, content_type = "application/json"),
    responses(
        (status = 200, description = "Decisión y digests efectivamente identificados y concedidos; la cobertura puede ser parcial.", body = PromoteResponse, content_type = "application/json"),
        (status = 400, description = "Cuerpo, campos o digest inválidos.", body = String, content_type = "text/plain; charset=utf-8"),
        (status = 401, description = "Credencial ausente o inválida; se responde antes de leer el cuerpo.", body = String, content_type = "text/plain; charset=utf-8", headers(("WWW-Authenticate" = String, description = "Desafío Bearer"))),
        (status = 403, description = "Cedar deniega o no puede determinar el permiso. Puede persistirse la decisión denegada; no se concede el grant.", body = String, content_type = "text/plain; charset=utf-8"),
        (status = 404, description = "Repositorio no encontrado en la cuenta verificada o asset ausente cuando Cedar permite la promoción.", body = String, content_type = "text/plain; charset=utf-8"),
        (status = 409, description = "El digest del asset cambió o la política activa cambió antes de conceder.", body = String, content_type = "text/plain; charset=utf-8"),
        (status = 422, description = "La política de confianza rechazó la promoción; el objeto JSON tiene promoted false, reasons y risk_version. Se describe el objeto construido por el handler, no un DTO runtime.", body = PromotionRefusalContract, content_type = "application/json"),
        (status = 500, description = "El catálogo almacenado está corrupto.", body = String, content_type = "text/plain; charset=utf-8"),
        (status = 501, description = "Faltan componentes requeridos o no hay destino para la promoción.", body = String, content_type = "text/plain; charset=utf-8"),
        (status = 503, description = "Proveedor de autenticación, catálogo, evidencia, decisiones o ledger no disponible.", body = String, content_type = "text/plain; charset=utf-8")
    )
)]
pub async fn promote(
    State(state): State<AppState>,
    headers: HeaderMap,
    request: Request<Body>,
) -> Result<Json<PromoteResponse>, PromotionApiError> {
    let context = authenticate(&state, &headers).await?;
    let correlation = correlation_id(&headers, &state.identity);
    // The body is read after authenticating: without a credential it is always 401.
    let body: PromoteRequestBody = body_of(request).await?;
    if !sane(&body.repository, 128) || !sane(&body.path, 1024) {
        return Err(PromotionApiError::BadRequest);
    }
    let digest = parse_digest(&body.digest).ok_or(PromotionApiError::BadRequest)?;

    let plane = state
        .trust_plane
        .as_ref()
        .ok_or(PromotionApiError::NotImplemented)?;
    let (reader, _) = match (&state.catalog_reader, &state.catalog_writer) {
        (Some(reader), Some(writer)) => (reader, writer),
        _ => return Err(PromotionApiError::NotImplemented),
    };
    let ledger = state
        .trust_ledger
        .as_ref()
        .ok_or(PromotionApiError::NotImplemented)?;
    let content = state
        .content_store
        .as_ref()
        .ok_or(PromotionApiError::NotImplemented)?;

    let account = context.account().as_str().to_string();
    let actor = context.principal().subject().as_str().to_string();

    // A repository of another account or one that does not exist is the same 404: the
    // query is already scoped to the verified account.
    let repository = reader
        .repository(&account, &body.repository)
        .await
        .map_err(|error| catalog_error(&error))?;
    let action = crate::actions::promote_asset();
    let authorization = match state.authorize_resource.execute_repository(
        context.clone(),
        action.clone(),
        &repository,
    ) {
        Ok(AuthorizationOutcome::Permit) => AuthorizationResult::Permit,
        Ok(AuthorizationOutcome::Deny(_)) => AuthorizationResult::Deny,
        // An engine that does not respond is not a permission.
        Ok(AuthorizationOutcome::Indeterminate(_)) | Err(_) => AuthorizationResult::Indeterminate,
    };
    let permitted = authorization == AuthorizationResult::Permit;

    // Whoever cannot promote does not find out whether the path exists: without permission,
    // an absent or different asset answers the same as a present one (403).
    let asset = match reader.asset(&account, &body.repository, &body.path).await {
        Ok(asset) => asset,
        Err(_) if !permitted => {
            record_audit(
                &state,
                &actor,
                &account,
                &action.to_string(),
                &repository.hrn.to_string(),
                AuditResult::Denied,
                &correlation,
            );
            return Err(PromotionApiError::Forbidden);
        }
        Err(error) => return Err(catalog_error(&error)),
    };
    // The promotion is for a digest, not a name. If the path already points
    // to other content (a tag that moved), what the client did not see
    // is not promoted.
    if asset.digest != digest {
        return Err(if permitted {
            PromotionApiError::Conflict
        } else {
            PromotionApiError::Forbidden
        });
    }

    // The subject's HRN: the one that the evidence and the capsule use.
    let subject = artifact_hrn(repository.hrn.region(), &account, &body.repository, &digest);
    // The fence is captured before the evidence and the risk are read: a
    // revision observed after those reads would bless a snapshot that
    // predates an invalidation. The commit below refuses unless the digest
    // aggregate still sits at this revision, so an invalidation that lands
    // while the decision reads cannot be outrun by the grant.
    let fence = ledger
        .grant_fence(&account, &body.repository, &digest)
        .await
        .map_err(|_| PromotionApiError::Unavailable)?;
    let evidence = state
        .evidence_reader
        .evidence_of_subject(&account, &subject)
        .await
        .map_err(|_| PromotionApiError::Unavailable)?;
    let now = Utc::now();
    let capsule = CapsuleAssembler::new().assemble(&subject, &evidence, now);
    // The risk facts come from the impact graph: what reaches this
    // subject and up to which registry version. If the graph cannot
    // establish them --no coverage, stale view, unknown severity
    // or read failure-- the answer is UNKNOWN, and a policy that
    // requires the risk does not grant on UNKNOWN.
    let risk_facts = match state.investigation_limits.the_graph_tenant(&subject) {
        Some(tenant) => match state.risk_facts.risk_facts(&tenant, &subject).await {
            Ok(facts) => facts,
            Err(error) => {
                tracing::warn!(%error, "the risk facts could not be read: the decision will say UNKNOWN");
                hodei_risk_storage::subject_risk::SubjectFacts::unknown()
            }
        },
        None => hodei_risk_storage::subject_risk::SubjectFacts::unknown(),
    };
    let trust_context = TrustContext::builder(&capsule)
        .with_digest(digest.to_string())
        .with_risk(crate::risk_facts::to_trust_facts(&risk_facts))
        .assembled_at(now)
        .build();

    let decision_id = DecisionId::new(state.identity.new_id());
    let promotion = PromotionRequest::new(
        correlation.clone(),
        actor.clone(),
        account.clone(),
        subject.to_string(),
        TRUSTED_DISTRIBUTION,
        now,
    );
    // The service is called **always**, also with a Cedar Deny: the
    // decision, whatever it is, is written down.
    let outcome = plane
        .service()
        .request_promotion(
            decision_id.clone(),
            promotion,
            authorization,
            trust_context,
            plane.policy_id(),
        )
        .await;

    let audit = |result: AuditResult| {
        record_audit(
            &state,
            &actor,
            &account,
            &action.to_string(),
            &subject.to_string(),
            result,
            &correlation,
        );
    };

    let outcome = match outcome {
        Ok(outcome) => outcome,
        Err(_) => {
            audit(AuditResult::Failed);
            return Err(PromotionApiError::Unavailable);
        }
    };

    if !permitted {
        audit(AuditResult::Denied);
        return Err(PromotionApiError::Forbidden);
    }
    match outcome {
        PromotionOutcome::Promoted => {}
        PromotionOutcome::Failed(PromotionFailure::NoTarget) => {
            audit(AuditResult::Failed);
            return Err(PromotionApiError::NotImplemented);
        }
        PromotionOutcome::Failed(PromotionFailure::Refused) => {
            audit(AuditResult::Denied);
            let reasons = plane
                .service()
                .decision(&decision_id)
                .await
                .ok()
                .flatten()
                .map(|decision| {
                    decision
                        .reasons
                        .iter()
                        .map(|reason| format!("{reason:?}"))
                        .collect()
                })
                .unwrap_or_default();
            return Err(PromotionApiError::Refused(reasons, risk_facts.version));
        }
    }

    // What it covers: the digest and what a manifest names.
    let covered = covered_by(
        reader.as_ref(),
        content.as_ref(),
        &account,
        &body.repository,
        &digest,
        &body.path,
    )
    .await;

    // AC1 and AC3: the grant is issued from the authorized and
    // persisted decision, and is only published if its snapshot is still current. If
    // another policy version was activated between the decision and here, the
    // decision is stale and no grant is published. And as it is
    // issued from it, what the grant promises as subject,
    // policy, evidence and risk is what was actually decided, not
    // what the client brought.
    let decision = plane
        .service()
        .decision(&decision_id)
        .await
        .map_err(|_| {
            audit(AuditResult::Failed);
            PromotionApiError::Unavailable
        })?
        .ok_or_else(|| {
            audit(AuditResult::Failed);
            PromotionApiError::Unavailable
        })?;
    if !plane.decision_is_current(&account, &decision).await {
        audit(AuditResult::Failed);
        return Err(PromotionApiError::Conflict);
    }
    let valid_until = plane.validity_of(&decision, now);

    let grants: Vec<TrustGrant> = covered
        .iter()
        .map(|covered| TrustGrant {
            account: account.clone(),
            repository: body.repository.clone(),
            digest: covered.clone(),
            decision_id: decision.id.as_str().to_string(),
            actor: actor.clone(),
            granted_at: now,
            revoked_at: None,
            revoked_by: None,
            revoke_reason: None,
            subject: Some(decision.request.subject.clone()),
            policy_version: Some(decision.trust.policy_version.clone()),
            capsule_hash: decision.trust.capsule_hash.clone(),
            risk_version: Some(decision.trust.risk_version),
            valid_until: Some(valid_until),
        })
        .collect();
    // The grants commit only over the fence captured before the reads: if
    // the aggregate moved (a revocation, an advisory publication, a
    // snapshot invalidation), the decision answered a snapshot that no
    // longer holds and nothing is published. The caller retries against
    // the world as it is now.
    if ledger.grant_fenced(&grants, &fence).await.is_err() {
        audit(AuditResult::Failed);
        return Err(PromotionApiError::Unavailable);
    }

    audit(AuditResult::Allowed);
    Ok(Json(PromoteResponse {
        promoted: true,
        decision_id: decision_id.as_str().to_string(),
        digest: body.digest,
        granted: covered
            .iter()
            .map(|digest| format!("{}:{}", digest.algorithm, digest.value))
            .collect(),
        risk_version: risk_facts.version,
    }))
}

/// Withdraw repository grants using the verified account and actor.
#[utoipa::path(
    post,
    path = "/api/v1/promotions/revoke",
    tag = "promotions",
    summary = "Revocar grants de confianza de un repositorio",
    description = "Ruta de tenant, no de administración de plataforma. Requiere Bearer verificado y permiso Cedar RevokePromotion sobre el repositorio de la cuenta autenticada. La cuenta y el actor proceden del principal verificado, nunca del cuerpo ni de cabeceras auxiliares. El cuerpo rechaza campos desconocidos y exige exactamente uno de digest (sha256 canónico en minúsculas) o decision_id; repository y decision_id admiten hasta 128 bytes y reason hasta 1024, sin caracteres de control ni valores vacíos. La revocación por digest incluye los digests cubiertos por el manifiesto cuando están disponibles. Devuelve el número real de grants revocados, también cero. Los errores existentes son texto plano que contiene JSON, no respuestas application/json.",
    security(("bearer_auth" = [])),
    request_body(content = RevokeRequestBody, content_type = "application/json"),
    responses(
        (status = 200, description = "Número de grants revocados por el ledger.", body = RevokeResponse, content_type = "application/json"),
        (status = 400, description = "Cuerpo inválido, campos desconocidos o selección de destino inválida.", body = String, content_type = "text/plain; charset=utf-8"),
        (status = 401, description = "Credencial ausente o inválida.", body = String, content_type = "text/plain; charset=utf-8", headers(("WWW-Authenticate" = String, description = "Desafío Bearer"))),
        (status = 403, description = "Cedar deniega o no puede determinar el permiso; no se revocan grants.", body = String, content_type = "text/plain; charset=utf-8"),
        (status = 404, description = "Repositorio no encontrado en la cuenta verificada.", body = String, content_type = "text/plain; charset=utf-8"),
        (status = 500, description = "El catálogo almacenado está corrupto.", body = String, content_type = "text/plain; charset=utf-8"),
        (status = 501, description = "El despliegue no tiene los componentes de promociones requeridos.", body = String, content_type = "text/plain; charset=utf-8"),
        (status = 503, description = "Autenticación, catálogo o ledger no disponibles. Una revocación por digest puede haber retirado grants antes del fallo; no se promete atomicidad.", body = String, content_type = "text/plain; charset=utf-8")
    )
)]
pub async fn revoke(
    State(state): State<AppState>,
    headers: HeaderMap,
    request: Request<Body>,
) -> Result<Json<RevokeResponse>, PromotionApiError> {
    let context = authenticate(&state, &headers).await?;
    let correlation = correlation_id(&headers, &state.identity);
    let body: RevokeRequestBody = body_of(request).await?;
    if !sane(&body.repository, 128) || !sane(&body.reason, 1024) {
        return Err(PromotionApiError::BadRequest);
    }
    // Exactly one: by digest or by decision.
    let target = match (&body.digest, &body.decision_id) {
        (Some(digest), None) => {
            Target::Digest(parse_digest(digest).ok_or(PromotionApiError::BadRequest)?)
        }
        (None, Some(decision)) if sane(decision, 128) => Target::Decision(decision.clone()),
        _ => return Err(PromotionApiError::BadRequest),
    };

    let reader = state
        .catalog_reader
        .as_ref()
        .ok_or(PromotionApiError::NotImplemented)?;
    let ledger = state
        .trust_ledger
        .as_ref()
        .ok_or(PromotionApiError::NotImplemented)?;
    if state.trust_plane.is_none() {
        return Err(PromotionApiError::NotImplemented);
    }

    let account = context.account().as_str().to_string();
    let actor = context.principal().subject().as_str().to_string();
    let repository = reader
        .repository(&account, &body.repository)
        .await
        .map_err(|error| catalog_error(&error))?;

    let action = crate::actions::revoke_promotion();
    let resource = repository.hrn.to_string();
    let audit = |result: AuditResult| {
        record_audit(
            &state,
            &actor,
            &account,
            &action.to_string(),
            &resource,
            result,
            &correlation,
        );
    };
    match state
        .authorize_resource
        .execute_repository(context.clone(), action.clone(), &repository)
    {
        Ok(AuthorizationOutcome::Permit) => {}
        Ok(AuthorizationOutcome::Deny(_)) => {
            audit(AuditResult::Denied);
            return Err(PromotionApiError::Forbidden);
        }
        Ok(AuthorizationOutcome::Indeterminate(_)) | Err(_) => {
            audit(AuditResult::Failed);
            return Err(PromotionApiError::Forbidden);
        }
    }

    let now = Utc::now();
    let revoked = match &target {
        Target::Digest(digest) => {
            // Revoking a manifest withdraws what its promotion granted
            // with it: its config, its layers and the children of an
            // index. Otherwise, withdrawing the image would leave its layers
            // being served. It is the same accounting as when promoting.
            let covered = match state.content_store.as_ref() {
                Some(content) => {
                    covered_by(
                        reader.as_ref(),
                        content.as_ref(),
                        &account,
                        &body.repository,
                        digest,
                        &format!("manifests/{}", digest.value),
                    )
                    .await
                }
                None => vec![digest.clone()],
            };
            let mut total = 0u64;
            let mut failed = None;
            for covered in &covered {
                match ledger
                    .revoke_digest(
                        &account,
                        &body.repository,
                        covered,
                        &actor,
                        &body.reason,
                        now,
                    )
                    .await
                {
                    Ok(count) => total += count,
                    Err(error) => {
                        failed = Some(error);
                        break;
                    }
                }
            }
            match failed {
                Some(error) => Err(error),
                None => Ok(total),
            }
        }
        Target::Decision(decision) => {
            ledger
                .revoke_decision(
                    &account,
                    &body.repository,
                    decision,
                    &actor,
                    &body.reason,
                    now,
                )
                .await
        }
    };
    match revoked {
        Ok(revoked) => {
            audit(AuditResult::Allowed);
            Ok(Json(RevokeResponse { revoked }))
        }
        Err(_) => {
            audit(AuditResult::Failed);
            Err(PromotionApiError::Unavailable)
        }
    }
}

/// The digests covered by a digest of the repository: itself and, if it is a
/// manifest, what it names. It works equally for granting and for withdrawing.
///
/// A digest the repository does not have as a manifest covers itself
/// and nothing else.
async fn covered_by(
    reader: &dyn hodei_catalog::CatalogReader,
    content: &dyn hodei_hub::BlobStore,
    account: &str,
    repository: &str,
    digest: &ContentDigest,
    path: &str,
) -> Vec<ContentDigest> {
    digests_covered(content, digest, path, |candidate| async move {
        reader
            .asset(
                account,
                repository,
                &format!("manifests/{}", candidate.value),
            )
            .await
            .map(|asset| asset.digest == candidate)
            .unwrap_or(false)
    })
    .await
}

enum Target {
    Digest(ContentDigest),
    Decision(String),
}

#[cfg(test)]
mod tests {
    use super::*;

    use crate::upload_budget::{UploadBudgetLimits, test_support::UploadTestHarness};
    use hodei_catalog::TrustLedger;
    use hodei_trust_policy::{
        DecisionStore, DecisionStoreError, PolicyRegistry, PromotionDecision,
    };
    use serde_json::{Value, json};
    use std::sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering},
    };
    use tower::ServiceExt;

    const TEST_KEY: &[u8] = b"revoke-contract-test-key-at-least-thirty-two-bytes";
    const SUBJECT: &str = "hrn:hodei:iam::acme:User/alice";
    const PERMIT: &str = r#"permit(principal == Iam::User::"hrn:hodei:iam::acme:User/alice", action == Artifacts::Action::"RevokePromotion", resource == Artifacts::Repository::"hrn:hodei:artifacts:eu:acme:repository/releases");"#;
    const OTHER_ACTION: &str =
        r#"permit(principal, action == Artifacts::Action::"PromoteAsset", resource);"#;

    struct UnusedDecisions;

    #[async_trait::async_trait]
    impl DecisionStore for UnusedDecisions {
        async fn put(&self, _: &PromotionDecision) -> Result<(), DecisionStoreError> {
            panic!("revocation must not write a promotion decision")
        }
        async fn get(
            &self,
            _: &DecisionId,
        ) -> Result<Option<PromotionDecision>, DecisionStoreError> {
            panic!("revocation must not read a promotion decision")
        }
        async fn list_for_subject(
            &self,
            _: &str,
            _: &str,
        ) -> Result<Vec<PromotionDecision>, DecisionStoreError> {
            panic!("revocation must not list promotion decisions")
        }
        async fn find_by_correlation(
            &self,
            _: &str,
        ) -> Result<Option<PromotionDecision>, DecisionStoreError> {
            panic!("revocation must not look up a promotion decision")
        }
    }

    struct MemoryGrants {
        rows: Mutex<Vec<TrustGrant>>,
        revocations: AtomicUsize,
    }

    impl MemoryGrants {
        fn seeded() -> Self {
            let now = Utc::now();
            Self {
                rows: Mutex::new(
                    ["a", "b"]
                        .into_iter()
                        .map(|hex| TrustGrant {
                            account: "acme".into(),
                            repository: "releases".into(),
                            digest: ContentDigest::sha256(hex.repeat(64)),
                            decision_id: "decision-one".into(),
                            actor: "original-operator".into(),
                            granted_at: now,
                            revoked_at: None,
                            revoked_by: None,
                            revoke_reason: None,
                            subject: None,
                            policy_version: None,
                            capsule_hash: None,
                            risk_version: None,
                            valid_until: Some(now + chrono::Duration::hours(1)),
                        })
                        .collect(),
                ),
                revocations: AtomicUsize::new(0),
            }
        }
    }

    #[async_trait::async_trait]
    impl TrustLedger for MemoryGrants {
        async fn grant(&self, _: &[TrustGrant]) -> Result<(), CatalogError> {
            panic!("the seeded grants must not be rewritten")
        }
        async fn revoke_decision(
            &self,
            account: &str,
            repository: &str,
            decision: &str,
            actor: &str,
            reason: &str,
            at: chrono::DateTime<Utc>,
        ) -> Result<u64, CatalogError> {
            self.revocations.fetch_add(1, Ordering::SeqCst);
            let mut rows = self.rows.lock().unwrap();
            let mut count = 0;
            for row in rows.iter_mut().filter(|row| {
                row.account == account
                    && row.repository == repository
                    && row.decision_id == decision
                    && row.revoked_at.is_none()
            }) {
                row.revoked_at = Some(at);
                row.revoked_by = Some(actor.into());
                row.revoke_reason = Some(reason.into());
                count += 1;
            }
            Ok(count)
        }
        async fn revoke_decision_for_account(
            &self,
            _: &str,
            _: &str,
            _: &str,
            _: &str,
            _: chrono::DateTime<Utc>,
        ) -> Result<u64, CatalogError> {
            panic!("the HTTP request must stay repository scoped")
        }
        async fn revoke_digest(
            &self,
            _: &str,
            _: &str,
            _: &ContentDigest,
            _: &str,
            _: &str,
            _: chrono::DateTime<Utc>,
        ) -> Result<u64, CatalogError> {
            panic!("the request selects a decision, not a digest")
        }
        async fn active_grant(
            &self,
            _: &str,
            _: &str,
            _: &ContentDigest,
            _: chrono::DateTime<Utc>,
        ) -> Result<Option<TrustGrant>, CatalogError> {
            panic!("revoking a decision must not read blob grants individually")
        }
        async fn grants_of(&self, _: &str, _: &str) -> Result<Vec<TrustGrant>, CatalogError> {
            panic!("the handler must not list grants")
        }
    }

    fn revoke_fixture(policy: &str, ledger: Arc<MemoryGrants>) -> UploadTestHarness {
        let cedar = hodei_authz::cedar::CedarAuthorizer::from_policies(
            policy,
            cedar_policy::Entities::empty(),
            Arc::new(hodei_authz::hrn_mapper::HrnCedarMapper),
            cedar_policy::Schema::from_json_str(include_str!("../../config/examples/schema.json"))
                .unwrap(),
        )
        .unwrap();
        let auth = crate::auth::JwtAuthenticator::new(
            TEST_KEY,
            "revoke-fixture".into(),
            "revoke-contract".into(),
        )
        .unwrap();
        let plane = crate::trust::promotion::TrustPlane::new(
            Arc::new(UnusedDecisions),
            PolicyRegistry::empty(),
            "unused-for-revocation",
            chrono::Duration::hours(1),
        );
        // Reuse the production router harness; replace both permissive identity doubles.
        UploadTestHarness::new_wired(
            hodei_catalog::RepositoryFormat::Raw,
            "releases",
            json!({}),
            UploadBudgetLimits::for_body_limit(1024),
            crate::quota::QuotaLimits::default(),
            |state| {
                state
                    .with_authenticator(Arc::new(auth))
                    .with_authorization(Arc::new(crate::authorization::SharedAuthorizer::new(
                        Arc::new(cedar),
                    )))
                    .with_trust_plane(Arc::new(plane))
                    .with_trust_ledger(ledger)
            },
        )
    }

    fn revoke_token() -> String {
        jsonwebtoken::encode(&jsonwebtoken::Header::new(jsonwebtoken::Algorithm::HS256),
            &json!({"sub": SUBJECT, "account":"acme", "iss":"revoke-fixture", "aud":"revoke-contract", "exp":4000000000u64}),
            &jsonwebtoken::EncodingKey::from_secret(TEST_KEY)).unwrap()
    }

    async fn revoke_call(harness: &UploadTestHarness, token: Option<&str>) -> Response {
        let mut request = Request::builder()
            .method("POST")
            .uri("/api/v1/promotions/revoke")
            .header(header::CONTENT_TYPE, "application/json")
            .header("x-account-id", "untrusted-account")
            .header("x-actor", "untrusted-actor");
        if let Some(token) = token {
            request = request.header(header::AUTHORIZATION, format!("Bearer {token}"));
        }
        harness.router.clone().oneshot(request.body(Body::from(json!({
            "repository":"releases", "decision_id":"decision-one", "reason":"operator withdrew approval"
        }).to_string())).unwrap()).await.unwrap()
    }

    fn resolve_contract<'a>(document: &'a Value, schema: &'a Value) -> &'a Value {
        match schema["$ref"].as_str() {
            Some(reference) => document
                .pointer(reference.strip_prefix('#').unwrap())
                .unwrap(),
            None => schema,
        }
    }

    #[tokio::test]
    async fn revoke_http_response_matches_the_served_contract() {
        let ledger = Arc::new(MemoryGrants::seeded());
        let denied = revoke_fixture(OTHER_ACTION, ledger.clone());
        let token = revoke_token();
        assert_eq!(
            revoke_call(&denied, Some(&token)).await.status(),
            StatusCode::FORBIDDEN
        );
        assert_eq!(ledger.revocations.load(Ordering::SeqCst), 0);
        assert!(
            ledger
                .rows
                .lock()
                .unwrap()
                .iter()
                .all(|row| row.revoked_at.is_none())
        );
        let permitted = revoke_fixture(PERMIT, ledger.clone());
        let unauthorized = revoke_call(&permitted, None).await;
        assert_eq!(unauthorized.status(), StatusCode::UNAUTHORIZED);
        assert_eq!(unauthorized.headers()[header::WWW_AUTHENTICATE], "Bearer");
        assert_eq!(ledger.revocations.load(Ordering::SeqCst), 0);
        let response = revoke_call(&permitted, Some(&token)).await;
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(response.headers()[header::CONTENT_TYPE], "application/json");
        let body: Value =
            serde_json::from_slice(&to_bytes(response.into_body(), 4096).await.unwrap()).unwrap();
        assert_eq!(ledger.revocations.load(Ordering::SeqCst), 1);
        {
            let rows = ledger.rows.lock().unwrap();
            assert_eq!(rows.len(), 2);
            for row in rows.iter() {
                assert_eq!(row.account, "acme");
                assert_eq!(row.repository, "releases");
                assert_eq!(row.decision_id, "decision-one");
                assert!(row.revoked_at.is_some());
                assert_eq!(row.revoked_by.as_deref(), Some(SUBJECT));
                assert_eq!(
                    row.revoke_reason.as_deref(),
                    Some("operator withdrew approval")
                );
            }
        }
        eprintln!(
            "real revoke HTTP 200 body={body}; both in-memory grants revoked after one ledger call"
        );
        assert_eq!(body, json!({"revoked":2}));
        let response = permitted
            .router
            .clone()
            .oneshot(
                Request::builder()
                    .uri(crate::openapi::DOCUMENT_URL)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let document: Value =
            serde_json::from_slice(&to_bytes(response.into_body(), 1024 * 1024).await.unwrap())
                .unwrap();
        let operation = document["paths"]["/api/v1/promotions/revoke"]["post"]
            .as_object()
            .expect("the served OpenAPI must describe the real revoke operation");
        assert_eq!(operation["security"], json!([{"bearer_auth":[]}]));
        assert_eq!(operation["requestBody"]["required"], true);
        let request = resolve_contract(
            &document,
            &operation["requestBody"]["content"]["application/json"]["schema"],
        );
        assert_eq!(request["type"], "object");
        let mut required: Vec<_> = request["required"]
            .as_array()
            .unwrap()
            .iter()
            .map(|v| v.as_str().unwrap())
            .collect();
        required.sort_unstable();
        assert_eq!(required, ["reason", "repository"]);
        let mut properties: Vec<_> = request["properties"]
            .as_object()
            .unwrap()
            .keys()
            .map(String::as_str)
            .collect();
        properties.sort_unstable();
        assert_eq!(
            properties,
            ["decision_id", "digest", "reason", "repository"]
        );
        let response = resolve_contract(
            &document,
            &operation["responses"]["200"]["content"]["application/json"]["schema"],
        );
        assert_eq!(response["type"], "object");
        assert_eq!(response["required"], json!(["revoked"]));
        assert_eq!(response["properties"].as_object().unwrap().len(), 1);
        assert_eq!(response["properties"]["revoked"]["type"], "integer");
        assert_eq!(
            response["properties"]["revoked"]["minimum"].as_f64(),
            Some(0.0)
        );
        assert!(body["revoked"].as_u64().is_some());
    }

    #[derive(Default)]
    struct PromotionDecisions(Mutex<Vec<PromotionDecision>>);

    #[async_trait::async_trait]
    impl DecisionStore for PromotionDecisions {
        async fn put(&self, decision: &PromotionDecision) -> Result<(), DecisionStoreError> {
            let mut rows = self.0.lock().unwrap();
            assert!(!rows.iter().any(|row| row.id == decision.id));
            rows.push(decision.clone());
            Ok(())
        }
        async fn get(&self, id: &DecisionId) -> Result<Option<PromotionDecision>, DecisionStoreError> {
            Ok(self.0.lock().unwrap().iter().find(|row| &row.id == id).cloned())
        }
        async fn list_for_subject(&self, _: &str, _: &str) -> Result<Vec<PromotionDecision>, DecisionStoreError> {
            panic!("promotion must not list decisions")
        }
        async fn find_by_correlation(&self, _: &str) -> Result<Option<PromotionDecision>, DecisionStoreError> {
            panic!("promotion must not query by correlation")
        }
    }

    #[derive(Default)]
    struct PromotionGrants(Mutex<Vec<TrustGrant>>);

    #[async_trait::async_trait]
    impl TrustLedger for PromotionGrants {
        async fn grant(&self, grants: &[TrustGrant]) -> Result<(), CatalogError> {
            self.0.lock().unwrap().extend_from_slice(grants);
            Ok(())
        }
        async fn grant_fence(
            &self,
            account: &str,
            repository: &str,
            digest: &ContentDigest,
        ) -> Result<hodei_catalog::trust::GrantFence, CatalogError> {
            Ok(hodei_catalog::trust::GrantFence {
                account: account.into(),
                repository: repository.into(),
                digest: digest.clone(),
                revision: 0,
            })
        }
        async fn grant_fenced(
            &self,
            grants: &[TrustGrant],
            fence: &hodei_catalog::trust::GrantFence,
        ) -> Result<(), CatalogError> {
            if fence.revision != 0 {
                return Err(CatalogError::unavailable("the grant snapshot fence is stale"));
            }
            self.0.lock().unwrap().extend_from_slice(grants);
            Ok(())
        }
        async fn revoke_decision(&self, _: &str, _: &str, _: &str, _: &str, _: &str, _: chrono::DateTime<Utc>) -> Result<u64, CatalogError> { panic!("promotion must not revoke") }
        async fn revoke_decision_for_account(&self, _: &str, _: &str, _: &str, _: &str, _: chrono::DateTime<Utc>) -> Result<u64, CatalogError> { panic!("promotion must not revoke") }
        async fn revoke_digest(&self, _: &str, _: &str, _: &ContentDigest, _: &str, _: &str, _: chrono::DateTime<Utc>) -> Result<u64, CatalogError> { panic!("promotion must not revoke") }
        async fn active_grant(&self, _: &str, _: &str, _: &ContentDigest, _: chrono::DateTime<Utc>) -> Result<Option<TrustGrant>, CatalogError> { panic!("promotion must not query grants") }
        async fn grants_of(&self, _: &str, _: &str) -> Result<Vec<TrustGrant>, CatalogError> { panic!("promotion must not list grants") }
    }

    async fn promotion_fixture_on(
        cedar_policy_text: &str,
        require_risk: bool,
        ledger: Arc<dyn TrustLedger>,
        evidence: Arc<dyn crate::evidence::EvidenceReader>,
    ) -> (UploadTestHarness, Arc<PromotionDecisions>, ContentDigest) {
        use hodei_catalog::{CatalogWriter, PackageCoordinates, Publication};
        use hodei_trust_policy::{Requirement, RequirementKind, TrustPolicy};
        let decisions = Arc::new(PromotionDecisions::default());
        let registry = PolicyRegistry::empty();
        let requirements = if require_risk { vec![Requirement::denying(RequirementKind::RiskEstablished)] } else { Vec::new() };
        registry.activate(TrustPolicy::new("fixture", "1", requirements), "operator", "fixture", Utc::now());
        let plane = crate::trust::promotion::TrustPlane::new(decisions.clone(), registry, "fixture", chrono::Duration::hours(1));
        let cedar = hodei_authz::cedar::CedarAuthorizer::from_policies(cedar_policy_text, cedar_policy::Entities::empty(), Arc::new(hodei_authz::hrn_mapper::HrnCedarMapper), cedar_policy::Schema::from_json_str(include_str!("../../config/examples/schema.json")).unwrap()).unwrap();
        let auth = crate::auth::JwtAuthenticator::new(TEST_KEY, "revoke-fixture".into(), "revoke-contract".into()).unwrap();
        let harness = UploadTestHarness::new_wired(hodei_catalog::RepositoryFormat::Raw, "releases", json!({}), UploadBudgetLimits::for_body_limit(1024), crate::quota::QuotaLimits::default(), |state| state.with_authenticator(Arc::new(auth)).with_authorization(Arc::new(crate::authorization::SharedAuthorizer::new(Arc::new(cedar)))).with_trust_plane(Arc::new(plane)).with_trust_ledger(ledger).with_evidence_store(evidence));
        let digest = ContentDigest::sha256("a".repeat(64));
        harness.catalog.publish("acme", Publication { repository: "releases".into(), asset_path: "blobs/example".into(), coordinates: PackageCoordinates { package_name: "example".into(), package_version: "1".into() }, digest: digest.clone(), size_bytes: 10, tags: vec![], actor: "seeder".into(), correlation_id: "seed".into(), overwrite: false, precondition: None, subject: None }).await.unwrap();
        (harness, decisions, digest)
    }

    async fn promotion_fixture(cedar_policy_text: &str, require_risk: bool) -> (UploadTestHarness, Arc<PromotionDecisions>, Arc<PromotionGrants>, ContentDigest) {
        let grants = Arc::new(PromotionGrants::default());
        let (harness, decisions, digest) = promotion_fixture_on(cedar_policy_text, require_risk, grants.clone(), Arc::new(crate::evidence::EmptyEvidenceReader)).await;
        (harness, decisions, grants, digest)
    }

    async fn promotion_call(harness: &UploadTestHarness, token: Option<&str>, body: String) -> Response {
        let mut request = Request::builder().method("POST").uri("/api/v1/promotions").header(header::CONTENT_TYPE, "application/json").header("x-account-id", "untrusted-account").header("x-actor", "untrusted-actor");
        if let Some(token) = token { request = request.header(header::AUTHORIZATION, format!("Bearer {token}")); }
        harness.router.clone().oneshot(request.body(Body::from(body)).unwrap()).await.unwrap()
    }

    /// The ledger of the window test: a revision the promotion fences on,
    /// and an invalidation that commits right after the capture. Whatever
    /// the handler does between the capture and the commit, the revision
    /// the fence holds is no longer the one the aggregate has.
    struct FencedPromotionGrants {
        rows: Mutex<Vec<TrustGrant>>,
        events: Arc<Mutex<Vec<&'static str>>>,
        revision: std::sync::atomic::AtomicU64,
        invalidate_after_capture: std::sync::atomic::AtomicBool,
        invalidation_landed: std::sync::atomic::AtomicBool,
        fence_calls: AtomicUsize,
        fenced_commits: AtomicUsize,
        plain_commits: AtomicUsize,
    }

    impl FencedPromotionGrants {
        fn with_events(events: Arc<Mutex<Vec<&'static str>>>) -> Self {
            Self {
                rows: Mutex::new(Vec::new()),
                events,
                revision: std::sync::atomic::AtomicU64::new(0),
                invalidate_after_capture: std::sync::atomic::AtomicBool::new(true),
                invalidation_landed: std::sync::atomic::AtomicBool::new(false),
                fence_calls: AtomicUsize::new(0),
                fenced_commits: AtomicUsize::new(0),
                plain_commits: AtomicUsize::new(0),
            }
        }

        fn racing(events: Arc<Mutex<Vec<&'static str>>>) -> Self {
            Self::with_events(events)
        }

        fn quiet(events: Arc<Mutex<Vec<&'static str>>>) -> Self {
            Self {
                invalidate_after_capture: std::sync::atomic::AtomicBool::new(false),
                ..Self::with_events(events)
            }
        }
    }

    #[async_trait::async_trait]
    impl TrustLedger for FencedPromotionGrants {
        async fn grant_fence(
            &self,
            account: &str,
            repository: &str,
            digest: &ContentDigest,
        ) -> Result<hodei_catalog::trust::GrantFence, CatalogError> {
            self.fence_calls.fetch_add(1, Ordering::SeqCst);
            self.events.lock().unwrap().push("fence");
            let revision = self.revision.load(Ordering::SeqCst);
            // The invalidation lands after the capture: this is the race
            // the promotion must lose.
            if self.invalidate_after_capture.load(Ordering::SeqCst)
                && !self.invalidation_landed.swap(true, Ordering::SeqCst)
            {
                self.revision.fetch_add(1, Ordering::SeqCst);
            }
            Ok(hodei_catalog::trust::GrantFence {
                account: account.into(),
                repository: repository.into(),
                digest: digest.clone(),
                revision,
            })
        }

        async fn grant_fenced(
            &self,
            grants: &[TrustGrant],
            fence: &hodei_catalog::trust::GrantFence,
        ) -> Result<(), CatalogError> {
            self.fenced_commits.fetch_add(1, Ordering::SeqCst);
            if self.revision.load(Ordering::SeqCst) != fence.revision {
                return Err(CatalogError::unavailable("the grant snapshot fence is stale"));
            }
            self.rows.lock().unwrap().extend_from_slice(grants);
            Ok(())
        }

        async fn grant(&self, grants: &[TrustGrant]) -> Result<(), CatalogError> {
            self.plain_commits.fetch_add(1, Ordering::SeqCst);
            self.rows.lock().unwrap().extend_from_slice(grants);
            Ok(())
        }

        async fn revoke_decision(&self, _: &str, _: &str, _: &str, _: &str, _: &str, _: chrono::DateTime<Utc>) -> Result<u64, CatalogError> { panic!("promotion must not revoke") }
        async fn revoke_decision_for_account(&self, _: &str, _: &str, _: &str, _: &str, _: chrono::DateTime<Utc>) -> Result<u64, CatalogError> { panic!("promotion must not revoke") }
        async fn revoke_digest(&self, _: &str, _: &str, _: &ContentDigest, _: &str, _: &str, _: chrono::DateTime<Utc>) -> Result<u64, CatalogError> { panic!("promotion must not revoke") }
        async fn active_grant(&self, _: &str, _: &str, _: &ContentDigest, _: chrono::DateTime<Utc>) -> Result<Option<TrustGrant>, CatalogError> { panic!("promotion must not query grants") }
        async fn grants_of(&self, _: &str, _: &str) -> Result<Vec<TrustGrant>, CatalogError> { panic!("promotion must not list grants") }
    }

    /// The reader that records when the evidence was read, next to the
    /// fence capture, so the order of the reads is asserted and not
    /// assumed.
    struct RecordingEvidenceReader {
        events: Arc<Mutex<Vec<&'static str>>>,
    }

    #[async_trait::async_trait]
    impl crate::evidence::EvidenceReader for RecordingEvidenceReader {
        async fn evidence_of_subject(
            &self,
            _: &str,
            _: &kernel::Hrn,
        ) -> Result<Vec<hodei_evidence::domain::evidence::EvidenceRecord>, crate::evidence::EvidenceStoreError> {
            self.events.lock().unwrap().push("evidence");
            Ok(Vec::new())
        }
    }

    #[tokio::test]
    async fn promotion_http_effects_and_json_match_the_served_contract() {
        let token = revoke_token();
        let permit = OTHER_ACTION;
        let deny = PERMIT;
        let (ok_fixture, ok_decisions, ok_grants, digest) = promotion_fixture(permit, false).await;
        let body = json!({"repository":"releases", "path":"blobs/example", "digest":format!("sha256:{}", digest.value)}).to_string();
        let unauthorized = promotion_call(&ok_fixture, None, "not-json".into()).await;
        assert_eq!(unauthorized.status(), StatusCode::UNAUTHORIZED);
        assert_eq!(unauthorized.headers()[header::WWW_AUTHENTICATE], "Bearer");
        assert!(ok_decisions.0.lock().unwrap().is_empty());
        assert!(ok_grants.0.lock().unwrap().is_empty());
        let response = promotion_call(&ok_fixture, Some(&token), body.clone()).await;
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(response.headers()[header::CONTENT_TYPE], "application/json");
        let ok: Value = serde_json::from_slice(&to_bytes(response.into_body(), 4096).await.unwrap()).unwrap();
        {
            let decisions = ok_decisions.0.lock().unwrap();
            let grants = ok_grants.0.lock().unwrap();
            assert_eq!(decisions.len(), 1);
            assert_eq!(grants.len(), 1);
            assert_eq!(decisions[0].request.account, "acme");
            assert_eq!(decisions[0].request.principal, SUBJECT);
            assert_eq!(grants[0].account, "acme");
            assert_eq!(grants[0].repository, "releases");
            assert_eq!(grants[0].actor, SUBJECT);
            assert_eq!(grants[0].digest, digest);
            assert_eq!(grants[0].decision_id, decisions[0].id.as_str());
            assert_eq!(ok, json!({"promoted":true, "decision_id": decisions[0].id.as_str(), "digest": format!("sha256:{}", digest.value), "granted":[format!("sha256:{}", digest.value)], "risk_version": decisions[0].trust.risk_version}));
        }
        let (refused_fixture, refused_decisions, refused_grants, _) = promotion_fixture(permit, true).await;
        let response = promotion_call(&refused_fixture, Some(&token), body.clone()).await;
        assert_eq!(response.status(), StatusCode::UNPROCESSABLE_ENTITY);
        assert_eq!(response.headers()[header::CONTENT_TYPE], "application/json");
        let refused: Value = serde_json::from_slice(&to_bytes(response.into_body(), 4096).await.unwrap()).unwrap();
        {
            let rows = refused_decisions.0.lock().unwrap();
            assert_eq!(rows.len(), 1);
            assert!(refused_grants.0.lock().unwrap().is_empty());
            assert_eq!(refused, json!({"promoted":false, "reasons":rows[0].reasons.iter().map(|reason| format!("{reason:?}")).collect::<Vec<_>>(), "risk_version":rows[0].trust.risk_version}));
            assert!(!refused["reasons"].as_array().unwrap().is_empty());
        }
        let (denied_fixture, denied_decisions, denied_grants, _) = promotion_fixture(deny, false).await;
        let denied = promotion_call(&denied_fixture, Some(&token), body).await;
        assert_eq!(denied.status(), StatusCode::FORBIDDEN);
        assert_eq!(denied.headers()[header::CONTENT_TYPE], "text/plain; charset=utf-8");
        assert_eq!(denied_decisions.0.lock().unwrap().len(), 1);
        assert!(denied_grants.0.lock().unwrap().is_empty());
        eprintln!("promotion HTTP 200 decision and grant stored; HTTP 422 decision stored without grant; HTTP 403 stores denied decision without grant; 401 precedes body parsing");
        let document_response = ok_fixture.router.clone().oneshot(Request::builder().uri(crate::openapi::DOCUMENT_URL).body(Body::empty()).unwrap()).await.unwrap();
        assert_eq!(document_response.status(), StatusCode::OK);
        let document: Value = serde_json::from_slice(&to_bytes(document_response.into_body(), 1024 * 1024).await.unwrap()).unwrap();
        let operation = document["paths"]["/api/v1/promotions"]["post"].as_object().expect("the served OpenAPI must describe the real promotion operation");
        assert_eq!(operation["security"], json!([{"bearer_auth":[]}]));
        assert_eq!(operation["requestBody"]["required"], true);
        let request = resolve_contract(&document, &operation["requestBody"]["content"]["application/json"]["schema"]);
        assert_eq!(request["type"], "object");
        let mut required: Vec<_> = request["required"].as_array().unwrap().iter().map(|v| v.as_str().unwrap()).collect(); required.sort_unstable();
        assert_eq!(required, ["digest", "path", "repository"]);
        for (status, sample, fields) in [("200", &ok, vec!["decision_id", "digest", "granted", "promoted", "risk_version"]), ("422", &refused, vec!["promoted", "reasons", "risk_version"])] {
            let schema = resolve_contract(&document, &operation["responses"][status]["content"]["application/json"]["schema"]);
            assert_eq!(schema["type"], "object");
            let mut required: Vec<_> = schema["required"].as_array().unwrap().iter().map(|v| v.as_str().unwrap()).collect(); required.sort_unstable();
            assert_eq!(required, fields);
            assert_eq!(sample.as_object().unwrap().len(), fields.len());
            for field in &fields { assert!(schema["properties"][*field].is_object()); assert!(!sample[*field].is_null()); }
            assert_eq!(schema["properties"]["promoted"]["type"], "boolean");
            assert_eq!(schema["properties"]["risk_version"]["type"], "integer");
            let array = if status == "200" { "granted" } else { "reasons" };
            assert_eq!(schema["properties"][array]["type"], "array");
            assert_eq!(schema["properties"][array]["items"]["type"], "string");
        }
        for status in ["400", "401", "403", "404", "409", "500", "501", "503"] { assert!(operation["responses"][status]["content"]["text/plain; charset=utf-8"].is_object()); }
        assert!(operation["responses"]["401"]["headers"]["WWW-Authenticate"].is_object());
    }

    /// The window the fence closes: an invalidation commits after the
    /// fence was captured and before the grants commit. The promotion must
    /// capture the fence before the evidence is read, refuse the stale
    /// commit with 503 and publish nothing.
    #[tokio::test]
    async fn promotion_refuses_to_grant_over_a_fence_the_invalidation_moved() {
        let token = revoke_token();
        let events = Arc::new(Mutex::new(Vec::new()));
        let grants = Arc::new(FencedPromotionGrants::racing(events.clone()));
        let (harness, decisions, digest) = promotion_fixture_on(
            OTHER_ACTION,
            false,
            grants.clone(),
            Arc::new(RecordingEvidenceReader { events: events.clone() }),
        )
        .await;
        let body = json!({"repository":"releases", "path":"blobs/example", "digest":format!("sha256:{}", digest.value)}).to_string();
        let response = promotion_call(&harness, Some(&token), body).await;
        assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
        // The fence was captured before the evidence was read: a revision
        // observed after those reads would bless a snapshot that predates
        // the invalidation.
        assert_eq!(*events.lock().unwrap(), vec!["fence", "evidence"]);
        assert_eq!(grants.fence_calls.load(Ordering::SeqCst), 1);
        assert_eq!(grants.fenced_commits.load(Ordering::SeqCst), 1);
        assert_eq!(grants.plain_commits.load(Ordering::SeqCst), 0);
        assert!(grants.rows.lock().unwrap().is_empty());
        // The decision is on record: the promotion happened and lost, and
        // what it did not publish is a grant nobody can serve.
        assert_eq!(decisions.0.lock().unwrap().len(), 1);
    }

    /// Without a race the fenced commit is the happy path: the fence is
    /// captured, the aggregate stays at its revision and the grants land
    /// through the fenced commit, never through the unfenced one.
    #[tokio::test]
    async fn promotion_grants_through_the_fenced_commit_when_nothing_moves() {
        let token = revoke_token();
        let events = Arc::new(Mutex::new(Vec::new()));
        let grants = Arc::new(FencedPromotionGrants::quiet(events.clone()));
        let (harness, decisions, digest) = promotion_fixture_on(
            OTHER_ACTION,
            false,
            grants.clone(),
            Arc::new(RecordingEvidenceReader { events: events.clone() }),
        )
        .await;
        let body = json!({"repository":"releases", "path":"blobs/example", "digest":format!("sha256:{}", digest.value)}).to_string();
        let response = promotion_call(&harness, Some(&token), body).await;
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(*events.lock().unwrap(), vec!["fence", "evidence"]);
        assert_eq!(grants.plain_commits.load(Ordering::SeqCst), 0);
        let rows = grants.rows.lock().unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].account, "acme");
        assert_eq!(rows[0].repository, "releases");
        assert_eq!(rows[0].digest, digest);
        assert_eq!(rows[0].decision_id, decisions.0.lock().unwrap()[0].id.as_str());
    }

    #[test]
    fn only_the_canonical_digest_form_is_accepted() {
        let hex = "a".repeat(64);
        assert!(parse_digest(&format!("sha256:{hex}")).is_some());
        for bad in [
            hex.clone(),
            format!("sha256:{}", hex.to_uppercase()),
            format!("sha256:{}", &hex[..63]),
            format!("sha512:{hex}"),
            "sha256:".to_string(),
            format!("sha256:{}g", &hex[..63]),
        ] {
            assert!(parse_digest(&bad).is_none(), "{bad}");
        }
    }
}
