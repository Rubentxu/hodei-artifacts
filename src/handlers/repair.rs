//! Self-healing of one blob (HSP-164, slice): `POST /api/v1/repair`.
//!
//! The scrub finds a corrupt or missing blob; this gives it its bytes back from
//! the **repair source the deployment configured**. The request never names a
//! source. The rules:
//!
//! - Cedar decides **who** with the dedicated action `ManageStorageRepair` on
//!   the repository; no other action implies it, and a denial is audited;
//! - the repository belongs to the caller's account, and the digest must be
//!   referenced by a row of **that repository**: anything else is a 404,
//!   indistinguishable from absence, so the route cannot probe other accounts;
//! - the bytes are hashed before they are written and a blob that verifies is
//!   never touched (see [`crate::recovery::repair`]);
//! - repeating the request is harmless: the second answer is `already_sound`;
//! - every failure is closed: no copy in the source is a 409, a source whose
//!   bytes do not hash to the digest a 422 (nothing written), an unreadable
//!   source or store a 503. Each attempt is audited.

use axum::{
    Json,
    body::Body,
    extract::State,
    http::{HeaderMap, Request, StatusCode},
    response::{IntoResponse, Response},
};
use hodei_catalog::RepositoryFormat;
use hodei_evidence::ContentDigest;
use serde::Deserialize;

use crate::app_state::AppState;
use crate::audit::AuditResult;
use crate::handlers::correlation_id;
use crate::handlers::freezes::{FreezeFailure, audit, gate};
use crate::recovery::RepairError;
use crate::resolution::{ResolutionError, the_context, the_repository_in};

/// The body of `POST /api/v1/repair`.
#[derive(Debug, Deserialize, utoipa::ToSchema)]
#[serde(deny_unknown_fields)]
pub struct RepairBody {
    /// The repository whose blob is repaired.
    pub repository: String,
    /// The content, `sha256:<hex>`.
    pub digest: String,
}

/// Documentation-only schema of the JSON the repair answers with.
///
/// This is not a runtime response type: the handler serializes the typed
/// [`crate::recovery::RepairOutcome`] and adds the requested digest beside
/// it, which is exactly the composition this schema says.
#[derive(utoipa::ToSchema)]
pub struct RepairAnswer {
    /// What the repair did, tagged by `outcome`: `already_sound`, or
    /// `repaired` with what was wrong, the bytes written, whether the
    /// damaged bytes were kept under a quarantine name and how long the
    /// repair took.
    #[serde(flatten)]
    pub outcome: crate::recovery::RepairOutcome,
    /// The digest of the blob the repair named, `sha256:<hex>`.
    pub digest: String,
}

/// Documentation-only schema of the JSON the repair failures answer with.
///
/// This is not a runtime response type: the handler builds the body with
/// `serde_json::json!` as `{ "error": <code>, "message": <text>,
/// "digest": <sha256> }`.
#[derive(utoipa::ToSchema)]
pub struct RepairErrorBody {
    /// The stable code of the failure, e.g. `E_REPAIR_UNAVAILABLE`,
    /// `E_REPAIR_SOURCE_MISMATCH`, `E_REPAIR_TOO_LARGE`, `E_REPAIR_RACED`,
    /// `E_REPAIR_UNSUPPORTED`, `E_REPAIR_TIMEOUT`, `E_REPAIR_DEFERRED` or
    /// `E_REPAIR_FAILED`.
    pub error: String,
    /// The text that explains the failure.
    pub message: String,
    /// The digest of the blob the repair named, `sha256:<hex>`.
    pub digest: String,
}

/// Every format of the catalog: a blob is repaired whatever served it.
pub(crate) const ANY_FORMAT: [RepositoryFormat; 14] = [
    RepositoryFormat::Raw,
    RepositoryFormat::Oci,
    RepositoryFormat::Maven2,
    RepositoryFormat::Npm,
    RepositoryFormat::PyPi,
    RepositoryFormat::Cargo,
    RepositoryFormat::NuGet,
    RepositoryFormat::Go,
    RepositoryFormat::Helm,
    RepositoryFormat::Apt,
    RepositoryFormat::Rpm,
    RepositoryFormat::Terraform,
    RepositoryFormat::Conan,
    RepositoryFormat::Galaxy,
];

fn parse_digest(text: &str) -> Option<ContentDigest> {
    let hex = text.strip_prefix("sha256:")?;
    (hex.len() == 64
        && hex
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)))
    .then(|| ContentDigest::sha256(hex))
}

/// `POST /api/v1/repair`
#[utoipa::path(
    post,
    path = "/api/v1/repair",
    tag = "repair",
    request_body(content = RepairBody, content_type = "application/json"),
    security(("bearer_auth" = [])),
    responses(
        (status = 200, description = "El veredicto del autorreparo sobre ese blob, con el digest pedido: `already_sound` cuando el blob ya verificaba y no se leyó ni escribió nada, o `repaired` con qué estaba mal, cuántos bytes se escribieron, si los bytes dañados quedaron en cuarentena y cuánto tardó. Un blob que verifica nunca se toca y repetir el pedido es inocuo.", body = RepairAnswer, content_type = "application/json"),
        (status = 400, description = "El cuerpo supera 4 KiB, no es un pedido de reparación válido o el digest no es `sha256:` más 64 hexadecimales; texto plano de la superficie compartida.", body = String, content_type = "text/plain; charset=utf-8"),
        (status = 401, description = "Credencial ausente o inválida; texto plano de la superficie compartida.", body = String, content_type = "text/plain; charset=utf-8", headers(("WWW-Authenticate" = String, description = "Bearer"))),
        (status = 403, description = "Cedar deniega `ManageStorageRepair` sobre el repositorio; texto plano de la superficie compartida.", body = String, content_type = "text/plain; charset=utf-8"),
        (status = 404, description = "El repositorio no existe en la cuenta o ningún blob de ese repositorio referencia ese digest: la ruta no puede sondear otras cuentas; texto plano de la superficie compartida.", body = String, content_type = "text/plain; charset=utf-8"),
        (status = 409, description = "La fuente de reparo no guarda copia del contenido o el blob dañado cambió durante el reparo y otro escritor lo posee: nada se tocó; objeto JSON con error `E_REPAIR_UNAVAILABLE` o `E_REPAIR_RACED`.", body = RepairErrorBody, content_type = "application/json"),
        (status = 413, description = "El contenido supera el techo de un reparo; objeto JSON con error `E_REPAIR_TOO_LARGE`.", body = RepairErrorBody, content_type = "application/json"),
        (status = 422, description = "La fuente devolvió bytes que no hashéan al digest: nada se escribió; objeto JSON con error `E_REPAIR_SOURCE_MISMATCH`.", body = RepairErrorBody, content_type = "application/json"),
        (status = 500, description = "El autorizador no pudo decidir sobre el repositorio; texto plano de la superficie compartida.", body = String, content_type = "text/plain; charset=utf-8"),
        (status = 501, description = "El almacén no puede reemplazar un blob dañado de forma segura; objeto JSON con error `E_REPAIR_UNSUPPORTED`. El deployment sin fuente de reparo o sin catálogo durable no ofrece el autorreparo y responde texto plano de la superficie compartida.", body = RepairErrorBody, content_type = "application/json"),
        (status = 503, description = "El presupuesto de mantenimiento no admitió el reparo o la fuente o el almacén fallaron; objeto JSON con error `E_REPAIR_DEFERRED` o `E_REPAIR_FAILED`. Las referencias no se pudieron leer o la superficie no está disponible: texto plano de la superficie compartida.", body = RepairErrorBody, content_type = "application/json"),
        (status = 504, description = "La fuente de reparo o el almacén no contestaron a tiempo; nada se reclama; objeto JSON con error `E_REPAIR_TIMEOUT`.", body = RepairErrorBody, content_type = "application/json")
    )
)]
pub async fn repair(
    State(state): State<AppState>,
    headers: HeaderMap,
    request: Request<Body>,
) -> Result<Response, FreezeFailure> {
    let context = the_context(&state, &headers).await?;
    let correlation = correlation_id(&headers, &state.identity);
    let bytes = axum::body::to_bytes(request.into_body(), 4 * 1024)
        .await
        .map_err(|_| ResolutionError::BadRequest("the body is too large"))?;
    let body: RepairBody = serde_json::from_slice(&bytes)
        .map_err(|_| ResolutionError::BadRequest("the body is not a valid repair request"))?;
    let digest = parse_digest(&body.digest).ok_or(ResolutionError::BadRequest(
        "the digest is not sha256:<64 hex>",
    ))?;
    // The repository is the caller's own or it does not exist; Cedar decides
    // afterwards and a denial never degrades to a 404.
    let origin = the_repository_in(&state, &context, &body.repository, &ANY_FORMAT).await?;
    let action = crate::actions::manage_storage_repair();
    gate(&state, &context, &origin, action.clone(), &correlation)?;

    // Past the gate every outcome is audited: what was refused, what failed
    // and what was done.
    let audited = action.to_string();
    let account = context.account().as_str().to_string();
    let resource = format!("{}@{}", body.repository, digest);
    let record = |result: AuditResult| {
        audit(&state, &context, &audited, &resource, result, &correlation);
    };
    let (Some(repairer), Some(gc)) = (state.repairer.clone(), state.gc.clone()) else {
        record(AuditResult::Failed);
        return Err(ResolutionError::NotImplemented(
            "self-healing needs a configured repair source and the durable catalog: a repair that cannot verify its bytes is not offered",
        )
        .into());
    };

    // Only what this repository references can be repaired through it.
    let referenced = match gc
        .references_digest(&account, &body.repository, &digest)
        .await
    {
        Ok(referenced) => referenced,
        Err(error) => {
            tracing::error!(%error, "the repair could not read the references");
            record(AuditResult::Failed);
            return Err(ResolutionError::Unavailable.into());
        }
    };
    if !referenced {
        record(AuditResult::Denied);
        return Err(ResolutionError::NotFound.into());
    }

    match repairer.repair(&digest).await {
        Ok(outcome) => {
            record(AuditResult::Allowed);
            let mut answer = serde_json::to_value(&outcome).unwrap_or_default();
            answer["digest"] = serde_json::Value::String(digest.to_string());
            Ok((StatusCode::OK, Json(answer)).into_response())
        }
        Err(error) => {
            record(AuditResult::Failed);
            let (status, code) = match error {
                RepairError::SourceUnavailable => (StatusCode::CONFLICT, "E_REPAIR_UNAVAILABLE"),
                RepairError::SourceMismatch => {
                    (StatusCode::UNPROCESSABLE_ENTITY, "E_REPAIR_SOURCE_MISMATCH")
                }
                RepairError::TooLarge { .. } => {
                    (StatusCode::PAYLOAD_TOO_LARGE, "E_REPAIR_TOO_LARGE")
                }
                RepairError::Raced => (StatusCode::CONFLICT, "E_REPAIR_RACED"),
                RepairError::Unsupported => (StatusCode::NOT_IMPLEMENTED, "E_REPAIR_UNSUPPORTED"),
                RepairError::TimedOut => (StatusCode::GATEWAY_TIMEOUT, "E_REPAIR_TIMEOUT"),
                RepairError::Deferred => (StatusCode::SERVICE_UNAVAILABLE, "E_REPAIR_DEFERRED"),
                RepairError::SourceFailed | RepairError::StoreFailed => {
                    (StatusCode::SERVICE_UNAVAILABLE, "E_REPAIR_FAILED")
                }
            };
            let payload = serde_json::json!({
                "error": code,
                "message": error.to_string(),
                "digest": digest.to_string(),
            });
            Ok((status, Json(payload)).into_response())
        }
    }
}
