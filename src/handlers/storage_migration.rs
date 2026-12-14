//! Verified migration of blobs to the configured destination (HSP-163, slice):
//! `POST /api/v1/storage/migrate`.
//!
//! It copies the named blobs of a repository from the content store to the
//! destination store the **deployment** configured; the request never names a
//! destination. The rules:
//!
//! - Cedar decides **who** with the dedicated action `ManageStorageMigration`
//!   on the repository; no other action implies it, and a denial is audited;
//! - the repository belongs to the caller's account and **every** digest named
//!   must be referenced by a row of that repository: otherwise the whole
//!   request is a 404, indistinguishable from absence, and nothing is moved, so
//!   the route cannot probe other accounts;
//! - bytes are hashed before they are written and verified after (see
//!   [`crate::recovery::migrate`]); the origin is never written or deleted;
//! - repeating the request is harmless and resumes what was left (`deferred`,
//!   a destination that failed): verified digests are reported
//!   `already_present`;
//! - the cost is bounded (digests per request, bytes per blob and per request,
//!   concurrent migrations -> 429) and every failure is closed: nothing is ever
//!   reported verified that was not read back.
//!
//! Answers: `200` everything named is verified in the destination; `207` some
//! is and some is not (the report says which); `504` the deadline of the request
//! passed (what was done is reported, the rest is `deferred`); `503` nothing is verified and a
//! store failed; `409` nothing is verified for another reason (absent or
//! corrupt origin, blob too large). The body is always the report.

use axum::{
    Json,
    body::Body,
    extract::State,
    http::{HeaderMap, Request, StatusCode},
    response::{IntoResponse, Response},
};
use hodei_evidence::ContentDigest;
use serde::Deserialize;
use tracing::{Instrument, instrument::WithSubscriber};

use crate::app_state::AppState;
use crate::audit::AuditResult;
use crate::handlers::correlation_id;
use crate::handlers::freezes::{FreezeFailure, audit, gate};
use crate::handlers::repair::ANY_FORMAT;
use crate::recovery::{MigrateError, Moved};
use crate::resolution::{ResolutionError, the_context, the_repository_in};

/// The body of `POST /api/v1/storage/migrate`.
#[derive(Debug, Deserialize, utoipa::ToSchema)]
#[serde(deny_unknown_fields)]
pub struct MigrateBody {
    /// The repository whose blobs are migrated.
    pub repository: String,
    /// The contents, each `sha256:<hex>`.
    pub digests: Vec<String>,
}

/// Documentation-only schema of the JSON a refused migration answers with.
///
/// This is not a runtime response type: `refused` builds the body with
/// `serde_json::json!` as `{ "error": <code>, "message": <text> }`.
#[derive(utoipa::ToSchema)]
pub struct MigrationRefusal {
    /// The stable code of the refusal, e.g. `E_MIGRATE_BUSY`.
    pub error: String,
    /// The text that explains the refusal.
    pub message: String,
}

fn parse_digest(text: &str) -> Option<ContentDigest> {
    let hex = text.strip_prefix("sha256:")?;
    (hex.len() == 64
        && hex
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)))
    .then(|| ContentDigest::sha256(hex))
}

/// `POST /api/v1/storage/migrate`
#[utoipa::path(
    post,
    path = "/api/v1/storage/migrate",
    operation_id = "storage_migrate",
    tag = "storage",
    summary = "Migrar blobs verificados al almacén destino configurado",
    description = "Requiere Bearer verificado y permiso Cedar ManageStorageMigration sobre el repositorio. El destino lo configura el deployment: la petición nunca nombra uno. Copia los blobs nombrados del almacén de contenido al destino verificando los bytes por hash antes de escribirlos y releyéndolos después; el origen nunca se escribe ni se borra. Repetir la petición es inocuo y reanuda lo que quedó (deferred o un destino que falló): lo ya verificado se reporta como already_present. La petición nombra entre 1 y 64 digests, cada uno referenciado por una fila del propio repositorio, y el cuerpo se limita a 32 KiB. El trabajo corre en una tarea propia y auditada: un cliente que corta deja traza y ningún puesto tomado.",
    security(("bearer_auth" = [])),
    request_body(content = MigrateBody, content_type = "application/json", description = "Repositorio de la cuenta verificada y digests a migrar, cada uno como sha256:<64 hex>."),
    responses(
        (status = 200, description = "Todo lo pedido quedó verificado en el destino; el cuerpo es siempre el informe: entradas por digest con su resultado, recuentos, bytes copiados y source_retained a true.", body = crate::recovery::MigrationReport, content_type = "application/json"),
        (status = 207, description = "Algunos digests quedaron verificados y otros no; el informe dice cuáles, entrada por entrada.", body = crate::recovery::MigrationReport, content_type = "application/json"),
        (status = 400, description = "El cuerpo no es un pedido interpretable (rechazo del extractor), supera los 32 KiB, no nombra entre 1 y 64 digests, o algún digest no es sha256:<64 hex>; texto plano.", body = String, content_type = "text/plain; charset=utf-8"),
        (status = 401, description = "Credencial ausente o inválida; la verificación de identidad corre en el propio handler; texto plano.", body = String, content_type = "text/plain; charset=utf-8", headers(("WWW-Authenticate" = String, description = "Desafío Bearer"))),
        (status = 403, description = "Cedar denegó ManageStorageMigration sobre el repositorio; la denegación queda auditada; texto plano.", body = String, content_type = "text/plain; charset=utf-8"),
        (status = 404, description = "El repositorio no existe en la cuenta verificada o no se sirve en esta entrega, o algún digest no está referenciado por ninguna fila del repositorio: la ausencia es indistinguible y nada se mueve, así que la ruta no puede sondear otras cuentas; texto plano.", body = String, content_type = "text/plain; charset=utf-8"),
        (status = 409, description = "Ningún digest quedó verificado por una razón que no es un fallo de almacén (origen ausente o corrupto, blob por encima del techo); el informe dice qué pasó con cada uno.", body = crate::recovery::MigrationReport, content_type = "application/json"),
        (status = 429, description = "Ya corren las migraciones concurrentes máximas o la cuenta ya tiene una: se rechaza sin empezar nada.", body = MigrationRefusal, content_type = "application/json"),
        (status = 500, description = "Cedar no pudo evaluar la decisión (resultado indeterminado o fallo del autorizador); texto plano.", body = String, content_type = "text/plain; charset=utf-8"),
        (status = 501, description = "El deployment no tiene destino configurado ni catálogo durable: una migración que no puede verificar sus bytes no se ofrece; texto plano.", body = String, content_type = "text/plain; charset=utf-8"),
        (status = 503, description = "Ningún digest quedó verificado y un almacén falló; el informe dice qué quedó pendiente. Si el fallo es de la tarea o de la superficie compartida (autenticación o catálogo no disponibles), el cuerpo puede ser {error, message} o texto plano.", body = crate::recovery::MigrationReport, content_type = "application/json"),
        (status = 504, description = "El plazo de la petición se agotó: lo verificado queda así, el resto se reporta deferred y la petición puede repetirse; el cuerpo es el informe.", body = crate::recovery::MigrationReport, content_type = "application/json")
    )
)]
pub async fn migrate(
    State(state): State<AppState>,
    headers: HeaderMap,
    request: Request<Body>,
) -> Result<Response, FreezeFailure> {
    let context = the_context(&state, &headers).await?;
    let correlation = correlation_id(&headers, &state.identity);
    let bytes = axum::body::to_bytes(request.into_body(), 32 * 1024)
        .await
        .map_err(|_| ResolutionError::BadRequest("the body is too large"))?;
    let body: MigrateBody = serde_json::from_slice(&bytes)
        .map_err(|_| ResolutionError::BadRequest("the body is not a valid migration request"))?;
    if body.digests.is_empty()
        || body.digests.len() > crate::recovery::migrate::MAX_BLOBS_PER_REQUEST
    {
        return Err(
            ResolutionError::BadRequest("a migration names between 1 and 64 digests").into(),
        );
    }
    let mut digests = Vec::with_capacity(body.digests.len());
    for text in &body.digests {
        digests.push(parse_digest(text).ok_or(ResolutionError::BadRequest(
            "a digest is not sha256:<64 hex>",
        ))?);
    }
    // The repository is the caller's own or it does not exist; Cedar decides
    // afterwards and a denial never degrades to a 404.
    let origin = the_repository_in(&state, &context, &body.repository, &ANY_FORMAT).await?;
    let action = crate::actions::manage_storage_migration();
    gate(&state, &context, &origin, action.clone(), &correlation)?;

    // Past the gate everything runs in a task of its own: a client that hangs
    // up neither leaves the migration without a trace (the audit is written
    // here, not after the response) nor keeps a place of the migrator.
    let account = context.account().as_str().to_string();
    let repository = body.repository.clone();
    let migration = async move {
        let audited = action.to_string();
        let record = |resource: &str, result: AuditResult| {
            audit(&state, &context, &audited, resource, result, &correlation);
        };
        let count = digests.len();
        let resource = format!("{repository}[{count}]");
        let (Some(migrator), Some(gc)) = (state.migrator.clone(), state.gc.clone()) else {
            record(&resource, AuditResult::Failed);
            return Err(ResolutionError::NotImplemented(
                "storage migration needs a configured destination and the durable catalog: a migration that cannot verify its bytes is not offered",
            )
            .into());
        };
        // The place comes first: the reads of the ledger are bounded by it too.
        let place = match migrator.reserve(&account) {
            Ok(place) => place,
            Err(error) => {
                record(&resource, AuditResult::Failed);
                return Ok(refused(error));
            }
        };

        // Only what this repository references can be migrated through it, and
        // one stranger digest refuses the whole request before anything moves.
        // One pass over the roots, under a timeout.
        let referenced = tokio::time::timeout(
            REFERENCES_TIMEOUT,
            gc.references_all(&account, &repository, &digests),
        )
        .await;
        match referenced {
            Ok(Ok(true)) => {}
            Ok(Ok(false)) => {
                record(&resource, AuditResult::Denied);
                return Err(ResolutionError::NotFound.into());
            }
            Ok(Err(error)) => {
                tracing::error!(%error, "the migration could not read the references");
                record(&resource, AuditResult::Failed);
                return Err(ResolutionError::Unavailable.into());
            }
            Err(_) => {
                tracing::error!("the migration timed out reading the references");
                record(&resource, AuditResult::Failed);
                return Err(ResolutionError::Unavailable.into());
            }
        }

        match migrator.migrate(&place, &digests).await {
            Ok(report) => {
                let any_failed = report.entries.iter().any(|entry| {
                    matches!(entry.moved, Moved::SourceFailed | Moved::DestinationFailed)
                });
                let verified = report.migrated + report.already_present;
                let status = if report.pending == 0 {
                    StatusCode::OK
                } else if report.deadline_exceeded {
                    StatusCode::GATEWAY_TIMEOUT
                } else if verified > 0 {
                    StatusCode::MULTI_STATUS
                } else if any_failed {
                    StatusCode::SERVICE_UNAVAILABLE
                } else {
                    StatusCode::CONFLICT
                };
                // Complete is `Allowed`, partial is `Conflict` and nothing
                // verified is `Failed`; the resource carries the counts.
                let result = if report.pending == 0 {
                    AuditResult::Allowed
                } else if verified > 0 {
                    AuditResult::Conflict
                } else {
                    AuditResult::Failed
                };
                // The audit field is bounded (256 chars): the counts by state come
                // first and the digests are bound by a hash of the set.
                let mut states: std::collections::BTreeMap<String, usize> = Default::default();
                for entry in &report.entries {
                    let name = serde_json::to_value(&entry.moved)
                        .ok()
                        .and_then(|v| v["outcome"].as_str().map(str::to_string))
                        .unwrap_or_default();
                    *states.entry(name).or_default() += 1;
                }
                let states = states
                    .iter()
                    .map(|(name, count)| format!("{name}={count}"))
                    .collect::<Vec<_>>()
                    .join(",");
                let set = ContentDigest::of_bytes(
                    digests
                        .iter()
                        .map(ToString::to_string)
                        .collect::<Vec<_>>()
                        .join(",")
                        .as_bytes(),
                );
                record(
                    &format!(
                        "{resource} {states} bytes={} set={}",
                        report.bytes_copied,
                        &set.value[..16]
                    ),
                    result,
                );
                Ok((status, Json(report)).into_response())
            }
            Err(error) => {
                record(&resource, AuditResult::Failed);
                Ok(refused(error))
            }
        }
    };
    // Carry both the parent span and its scoped dispatcher across runtime threads.
    let task = tokio::spawn(
        migration
            .instrument(tracing::Span::current())
            .with_current_subscriber(),
    );
    task.await.unwrap_or_else(|error| {
        tracing::error!(%error, "the migration task failed");
        Ok(refused(MigrateError::Failed))
    })
}

/// How long the single pass over the references may take.
const REFERENCES_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);

fn refused(error: MigrateError) -> Response {
    let (status, code) = match error {
        MigrateError::TooMany { .. } => (StatusCode::BAD_REQUEST, "E_MIGRATE_TOO_MANY"),
        MigrateError::Busy => (StatusCode::TOO_MANY_REQUESTS, "E_MIGRATE_BUSY"),
        MigrateError::Failed => (StatusCode::SERVICE_UNAVAILABLE, "E_MIGRATE_FAILED"),
    };
    let payload = serde_json::json!({"error": code, "message": error.to_string()});
    (status, Json(payload)).into_response()
}
