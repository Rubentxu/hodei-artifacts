//! Read-only tiering advice (HSP-326): `GET /api/v1/storage/tiering/advice`.
//!
//! `?repository=<key>[&after=sha256:<hex>][&limit=<n>]`. For each digest the
//! repository references, the answer recommends a tier from the ladder the
//! deployment configured and cites every fact it used (size, age, references,
//! cost). Process-local observations are cited separately with partial coverage;
//! global access frequency and recency remain missing. An optional, explicitly
//! configured usage guard can defer cold advice or declare it unknown; absent
//! that guard the legacy eligibility rules are unchanged. Nothing is placed. The rules:
//!
//! - Cedar decides **who** with the dedicated action `ExploreStorageTiering` on
//!   the repository, **before** the ledger or the store are read; no other
//!   action implies it;
//! - the repository belongs to the caller's account, otherwise 404, and only
//!   digests that repository references are listed, so another account's
//!   blobs cannot be probed;
//! - the work runs in a task of its own and is audited there (`Allowed`,
//!   `Denied`, `Failed`), so a client that hangs up leaves a trace;
//! - everything fails closed: no ladder configured or no paging ledger is a
//!   501, a ledger or store failure a 503, a deadline a 504, no free place a
//!   429; never a partial answer that reads as complete;
//! - the cost is bounded: digests per answer, ledger rows per request, bytes
//!   of the answer, a deadline and a semaphore, all from validated config.

use std::time::Duration;

use axum::{
    Json,
    body::Body,
    extract::{Query, State},
    http::{HeaderMap, Request, StatusCode},
    response::{IntoResponse, Response},
};
use hodei_evidence::ContentDigest;
use hodei_hub::blob::BlobError;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tracing::{Instrument, instrument::WithSubscriber};

use crate::app_state::AppState;
use crate::audit::AuditResult;
use crate::handlers::correlation_id;
use crate::handlers::freezes::{FreezeFailure, audit, gate};
use crate::handlers::repair::ANY_FORMAT;
use crate::resolution::{ResolutionError, the_context, the_repository_in};
use crate::tiering::{Facts, advice_entry, advice_envelope};

/// The query of `GET /api/v1/storage/tiering/advice`.
#[derive(Debug, Deserialize, utoipa::IntoParams)]
#[serde(deny_unknown_fields)]
pub struct AdviceQuery {
    /// The repository to advise on.
    pub repository: String,
    /// Resume after this digest (the `next_after` of a truncated answer).
    pub after: Option<String>,
    /// At most this many digests (never above the configured bound).
    pub limit: Option<usize>,
}

/// Documentation-only schema of the JSON a refused advice answers with.
///
/// This is not a runtime response type: `refusal` builds the body with
/// `serde_json::json!` as `{ "error": <code>, "message": <text> }`.
#[derive(utoipa::ToSchema)]
pub struct TieringRefusal {
    /// The stable code of the refusal, e.g. `E_TIERING_BUSY`.
    pub error: String,
    /// The text that explains the refusal.
    pub message: String,
}

pub(crate) fn parse_digest(text: &str) -> Option<ContentDigest> {
    let hex = text.strip_prefix("sha256:")?;
    (hex.len() == 64
        && hex
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)))
    .then(|| ContentDigest::sha256(hex))
}

fn refusal(status: StatusCode, code: &str, message: &str) -> Response {
    (status, Json(json!({"error": code, "message": message}))).into_response()
}

/// `GET /api/v1/storage/tiering/advice`
#[utoipa::path(
    get,
    path = "/api/v1/storage/tiering/advice",
    operation_id = "storage_tiering_advice",
    tag = "storage",
    summary = "Consejo de asignación de niveles, de solo lectura",
    description = "Requiere Bearer verificado y permiso Cedar ExploreStorageTiering sobre el repositorio, decidido antes de leer el diario o el almacén. Para cada digest que el repositorio referencia recomienda el nivel de la escalera que el deployment configuró y cita todo hecho usado (tamaño, edad, referencias y coste). Las observaciones de uso locales del proceso se citan aparte con cobertura parcial; la frecuencia global de acceso y la recencia siguen faltando (missing_facts). Un guard de uso configurado explícitamente puede diferir el consejo frío o declararlo desconocido; sin él, las reglas de elegibilidad legacy no cambian. Nada se coloca. La escalera, el catálogo durable y el almacén tienen que estar configurados; el coste queda acotado (digests por respuesta, filas por petición, bytes de la respuesta y plazo).",
    security(("bearer_auth" = [])),
    params(AdviceQuery),
    responses(
        (status = 200, description = "El sobre del consejo: repositorio, escalera de niveles con su unidad de coste, entrada por digest con el nivel recomendado y los hechos citados (read_facts, observed_usage), truncated y su causa, next_after para reanudar, rows_read y missing_facts; una entrada cuyo blob falta en el almacén se reporta blob_missing en vez de un nivel.", body = Value, content_type = "application/json"),
        (status = 400, description = "El after no es sha256:<64 hex> o el limit es 0; texto plano.", body = String, content_type = "text/plain; charset=utf-8"),
        (status = 401, description = "Credencial ausente o inválida; la verificación de identidad corre en el propio handler; texto plano.", body = String, content_type = "text/plain; charset=utf-8", headers(("WWW-Authenticate" = String, description = "Desafío Bearer"))),
        (status = 403, description = "Cedar denegó ExploreStorageTiering sobre el repositorio; la denegación queda auditada; texto plano.", body = String, content_type = "text/plain; charset=utf-8"),
        (status = 404, description = "El repositorio no existe en la cuenta verificada o no se sirve en esta entrega; texto plano.", body = String, content_type = "text/plain; charset=utf-8"),
        (status = 413, description = "Una sola entrada no cabe en el max_response_bytes configurado.", body = TieringRefusal, content_type = "application/json"),
        (status = 429, description = "Ya corren los consejos concurrentes máximos; se rechaza sin leer nada.", body = TieringRefusal, content_type = "application/json"),
        (status = 500, description = "Cedar no pudo evaluar la decisión (resultado indeterminado o fallo del autorizador); texto plano.", body = String, content_type = "text/plain; charset=utf-8"),
        (status = 501, description = "El deployment no tiene escalera de niveles, catálogo durable y almacén configurados, o el diario no se puede leer página a página.", body = TieringRefusal, content_type = "application/json"),
        (status = 503, description = "Las referencias, el almacén o la escalera fallaron y el consejo no se puede dar.", body = TieringRefusal, content_type = "application/json"),
        (status = 504, description = "El consejo no terminó dentro de su plazo configurado.", body = TieringRefusal, content_type = "application/json")
    )
)]
pub async fn advice(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(query): Query<AdviceQuery>,
) -> Result<Response, FreezeFailure> {
    let context = the_context(&state, &headers).await?;
    let correlation = correlation_id(&headers, &state.identity);
    let after = match query.after.as_deref() {
        Some(text) => Some(
            parse_digest(text)
                .ok_or(ResolutionError::BadRequest("after is not sha256:<64 hex>"))?,
        ),
        None => None,
    };
    if query.limit == Some(0) {
        return Err(ResolutionError::BadRequest("limit must be at least 1").into());
    }
    // The repository is the caller's own or it does not exist (404); Cedar
    // decides next and a denial never degrades to a 404.
    let origin = the_repository_in(&state, &context, &query.repository, &ANY_FORMAT).await?;
    let repository = query.repository.clone();
    let limit = query.limit;

    let advice = async move {
        let action = crate::actions::explore_storage_tiering();
        // Cedar first: nothing below runs for a caller without the action, and
        // the gate audits the denial.
        gate(&state, &context, &origin, action.clone(), &correlation)?;
        let audited = action.to_string();
        let account = context.account().as_str().to_string();
        let record = |result: AuditResult, detail: &str| {
            let resource = format!("{repository} {detail}");
            audit(&state, &context, &audited, &resource, result, &correlation);
        };
        let failed = |status: StatusCode, code: &str, message: &str| {
            record(AuditResult::Failed, code);
            Ok(refusal(status, code, message))
        };
        let (Some(advisor), Some(gc), Some(store)) = (
            state.tiering.clone(),
            state.gc.clone(),
            state.content_store.clone(),
        ) else {
            return failed(
                StatusCode::NOT_IMPLEMENTED,
                "E_TIERING_UNAVAILABLE",
                "tiering advice needs a configured ladder of tiers, the durable catalog and the content store",
            );
        };
        let Some(_permit) = advisor.try_reserve() else {
            return failed(
                StatusCode::TOO_MANY_REQUESTS,
                "E_TIERING_BUSY",
                "too many advice requests are running; retry later",
            );
        };
        let config = advisor.config();
        let max_digests = limit.unwrap_or(config.max_digests).min(config.max_digests);

        let work = async {
            let scan = match gc
                .repository_references(
                    &account,
                    &repository,
                    after.as_ref(),
                    max_digests,
                    config.max_rows,
                )
                .await
            {
                Ok(scan) => scan,
                Err(crate::gc::GcError::Unsupported) => {
                    return Err((
                        StatusCode::NOT_IMPLEMENTED,
                        "E_TIERING_UNAVAILABLE",
                        "the ledger cannot be read page by page, and advice never reads the whole census",
                    ));
                }
                Err(error) => {
                    tracing::error!(%error, "the tiering advice could not read the references");
                    return Err((
                        StatusCode::SERVICE_UNAVAILABLE,
                        "E_TIERING_FAILED",
                        "the references could not be read",
                    ));
                }
            };
            let mut entries: Vec<Value> = Vec::new();
            let mut used = 0usize;
            let mut next_after = scan.next_after.clone();
            let mut cut_by = next_after.as_ref().map(|_| {
                if scan.digests.len() >= max_digests {
                    "digests"
                } else {
                    "rows"
                }
            });
            // Reserve the complete envelope and a worst-case digest cursor.
            let cursor_len = scan
                .digests
                .iter()
                .map(|(digest, _)| digest.to_string().len())
                .chain(scan.next_after.iter().map(String::len))
                .max()
                .unwrap_or(0)
                .max(71);
            let needs_cursor = scan.digests.len() > 1 || scan.next_after.is_some();
            let reserved_cursor = needs_cursor.then(|| "f".repeat(cursor_len));
            let mut envelope = advice_envelope(
                &repository,
                config,
                Vec::new(),
                scan.rows_read,
                reserved_cursor.as_deref(),
                needs_cursor.then_some("digests"),
            );
            envelope["truncated"] = json!(false);
            let budget = config.max_response_bytes.saturating_sub(
                serde_json::to_vec(&envelope)
                    .map(|v| v.len())
                    .unwrap_or(usize::MAX),
            );
            for (digest, references) in &scan.digests {
                let mut entry = {
                    let facts = async {
                        let size = store.length(digest).await?;
                        let age = store.age(digest).await?;
                        Ok::<_, BlobError>((size, age))
                    }
                    .await;
                    match facts {
                        Ok((size_bytes, age)) => {
                            let facts = Facts {
                                size_bytes,
                                age_secs: age.map(|age| age.as_secs()),
                                references: *references,
                            };
                            let windows =
                                state
                                    .usage
                                    .snapshot(&account, &repository, &digest.to_string());
                            let now = std::time::SystemTime::now()
                                .duration_since(std::time::UNIX_EPOCH)
                                .ok()
                                .map(|time| time.as_secs());
                            let Some(entry) =
                                advice_entry(config, facts, &windows, now, &digest.to_string())
                            else {
                                return Err((
                                    StatusCode::SERVICE_UNAVAILABLE,
                                    "E_TIERING_FAILED",
                                    "the configured ladder gave no advice",
                                ));
                            };
                            entry
                        }
                        // The ledger names bytes the store does not have: that is a
                        // finding for the scrub, not a tier.
                        Err(BlobError::NotFound) => json!({
                            "digest": digest.to_string(),
                            "status": "blob_missing",
                            "recommended_tier": null,
                            "references": references,
                            "missing_facts": ["size_bytes", "age_secs"],
                        }),
                        Err(error) => {
                            tracing::error!(%error, "the tiering advice could not read the store");
                            return Err((
                                StatusCode::SERVICE_UNAVAILABLE,
                                "E_TIERING_FAILED",
                                "the content store could not be read",
                            ));
                        }
                    }
                };
                let mut size = serde_json::to_vec(&entry)
                    .map(|bytes| bytes.len() + 1)
                    .unwrap_or(usize::MAX);
                if entries.is_empty() && size > budget && entry.get("observed_usage").is_some() {
                    let window_count = entry["observed_usage"]["window_count"].clone();
                    let totals = entry["observed_usage"]["totals"].clone();
                    if let Some(fields) = entry.as_object_mut() {
                        fields.remove("read_facts");
                    }
                    entry["observed_usage"] = json!({
                        "window_count": window_count,
                        "totals": totals,
                        "coverage": "partial; process/repo; server only"
                    });
                    size = serde_json::to_vec(&entry)
                        .map(|bytes| bytes.len() + 1)
                        .unwrap_or(usize::MAX);
                }
                if used.saturating_add(size) > budget {
                    if entries.is_empty() {
                        return Err((
                            StatusCode::PAYLOAD_TOO_LARGE,
                            "E_TIERING_RESPONSE_TOO_LARGE",
                            "one entry does not fit in max_response_bytes",
                        ));
                    }
                    next_after = entries
                        .last()
                        .and_then(|last| last["digest"].as_str().map(str::to_string));
                    cut_by = Some("bytes");
                    break;
                }
                used += size;
                entries.push(entry);
            }
            Ok((entries, scan.rows_read, next_after, cut_by))
        };

        match tokio::time::timeout(Duration::from_secs(config.timeout_secs), work).await {
            Err(_) => failed(
                StatusCode::GATEWAY_TIMEOUT,
                "E_TIERING_TIMEOUT",
                "the advice did not finish before its deadline",
            ),
            Ok(Err((status, code, message))) => failed(status, code, message),
            Ok(Ok((entries, rows_read, next_after, cut_by))) => {
                record(
                    AuditResult::Allowed,
                    &format!("entries={} rows={rows_read}", entries.len()),
                );
                let body = advice_envelope(
                    &repository,
                    config,
                    entries,
                    rows_read,
                    next_after.as_deref(),
                    cut_by,
                );
                Ok((StatusCode::OK, Json(body)).into_response())
            }
        }
    };
    let task = tokio::spawn(
        advice
            .instrument(tracing::Span::current())
            .with_current_subscriber(),
    );
    task.await.unwrap_or_else(|error| {
        tracing::error!(%error, "the tiering advice task failed");
        Ok(refusal(
            StatusCode::SERVICE_UNAVAILABLE,
            "E_TIERING_FAILED",
            "the advice could not be completed",
        ))
    })
}

// ---------------------------------------------------------------------------
// The plans the operator fixes and the placements that confirm them:
// the operator decides which digest goes to which tier; the placement
// executes that decision through the tiering executor, which is the
// deployment's own migration and relocation machinery. The request never
// names a destination or a credential: the tier resolves to the
// destination the deployment configured, and a placement copies, verifies
// and switches -- it never retires the origin and never deletes.
// ---------------------------------------------------------------------------

use crate::operations::{
    OperationKind, OperationState, OperationView, PlacementEntryView, PlacementResultView,
    PlanEntryView, PlanResultView,
};
use crate::recovery::{Moved, Relocated};
use crate::tiering::{PlacementDecision, PlacementError, TieringExecutor};
use std::sync::Arc;

/// The body of `POST /api/v1/storage/tiering/plans`.
#[derive(Debug, Deserialize, Serialize, utoipa::ToSchema)]
#[serde(deny_unknown_fields)]
pub struct PlanBody {
    /// The repository the plan is about.
    pub repository: String,
    /// The decisions the operator made: which digest goes to which tier.
    /// A plan names between 1 and 64 digests, each once.
    pub decisions: Vec<PlanDecisionBody>,
    /// Who decided (the operator or the ticket that speaks for one). A
    /// plan with no decider is refused: an unnamed decision is a
    /// decision nobody made.
    pub decided_by: String,
}

/// One decision of a plan body.
#[derive(Debug, Clone, Deserialize, Serialize, utoipa::ToSchema)]
#[serde(deny_unknown_fields)]
pub struct PlanDecisionBody {
    /// The content, `sha256:<hex>`.
    pub digest: String,
    /// The tier it goes to. It must exist in the ladder and the blob's
    /// facts must satisfy it: the decision is the operator choosing
    /// among the tiers the facts allow, never a license to break the
    /// policy.
    pub tier: String,
}

/// Documentation-only schema of the JSON a refused plan answers with.
#[derive(utoipa::ToSchema)]
pub struct PlanRefusal {
    /// The stable code of the refusal, e.g. `E_TIERING_PLAN_UNAVAILABLE`.
    pub error: String,
    /// The text that explains the refusal.
    pub message: String,
}

/// Documentation-only schema of the JSON a refused placement answers
/// with.
#[derive(utoipa::ToSchema)]
pub struct PlacementRefusal {
    /// The stable code of the refusal, e.g. `E_PLACEMENT_UNAVAILABLE`.
    pub error: String,
    /// The text that explains the refusal.
    pub message: String,
}

/// The body of `POST /api/v1/placements`.
#[derive(Debug, Deserialize, Serialize, utoipa::ToSchema)]
#[serde(deny_unknown_fields)]
pub struct PlacementBody {
    /// The repository whose digests are placed.
    pub repository: String,
    /// The plan the caller confirms: the identifier the plan operation
    /// answered with.
    pub plan: String,
    /// The version of the plan the caller read. A placement that
    /// confirms a version the plan does not carry anymore is refused:
    /// the plan moved under it.
    pub plan_version: u64,
}

/// The query of `GET /api/v1/storage/tiering/plans`.
#[derive(Debug, Deserialize, utoipa::IntoParams)]
#[serde(deny_unknown_fields)]
pub struct PlansQuery {
    /// The repository whose plans are listed.
    pub repository: String,
}

/// How many plans one answer lists at most.
const PLANS_LIST_LIMIT: usize = 25;

/// `GET /api/v1/storage/tiering/plans`
#[utoipa::path(
    get,
    path = "/api/v1/storage/tiering/plans",
    operation_id = "storage_tiering_plans",
    tag = "storage",
    summary = "Leer los planes de niveles fijados de un repositorio",
    description = "Requiere Bearer verificado y permiso Cedar ExploreStorageTiering sobre el repositorio. Es la lectura descubrible del plan que el operador fijó: el cliente que confirma plan y versión no necesita conocer el identificador de la operación para leerlo. Devuelve los planes de la cuenta verificada para ese repositorio, del más reciente al más viejo, acotados: cada uno con su identidad durable, su estado con camino real (accepted, running, completed, failed, interrupted), su versión, quién decidió y sus decisiones digest a nivel con el veredicto del executor. Los planes de otra cuenta no aparecen; un lote que vuelve lleno dice `truncated`, porque el acote pudo dejar planes más viejos fuera.",
    security(("bearer_auth" = [])),
    params(PlansQuery),
    responses(
        (status = 200, description = "Los planes del repositorio en la cuenta verificada, del más reciente al más viejo, con su identidad, estado, versión, quién decidió y decisiones juzgadas; `truncated` dice si el acote pudo dejar fuera planes más viejos.", body = PlansView, content_type = "application/json"),
        (status = 400, description = "La consulta no es interpretable; texto plano del extractor.", body = String, content_type = "text/plain; charset=utf-8"),
        (status = 401, description = "Credencial ausente o inválida; la verificación de identidad corre en el propio handler; texto plano.", body = String, content_type = "text/plain; charset=utf-8", headers(("WWW-Authenticate" = String, description = "Desafío Bearer"))),
        (status = 403, description = "Cedar denegó ExploreStorageTiering sobre el repositorio; la denegación queda auditada; texto plano.", body = String, content_type = "text/plain; charset=utf-8"),
        (status = 404, description = "El repositorio no existe en la cuenta verificada o no se sirve en esta entrega; texto plano.", body = String, content_type = "text/plain; charset=utf-8"),
        (status = 500, description = "Cedar no pudo evaluar la decisión (resultado indeterminado o fallo del autorizador); texto plano.", body = String, content_type = "text/plain; charset=utf-8"),
        (status = 501, description = "El registro de operaciones no está cableado en este deployment; texto plano.", body = String, content_type = "text/plain; charset=utf-8"),
        (status = 503, description = "El catálogo durable o el registro de operaciones fallaron; texto plano.", body = String, content_type = "text/plain; charset=utf-8")
    )
)]
pub async fn plans(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(query): Query<PlansQuery>,
) -> Result<Response, FreezeFailure> {
    let context = the_context(&state, &headers).await?;
    let correlation = correlation_id(&headers, &state.identity);
    // The repository is the caller's own or it does not exist; Cedar
    // decides afterwards and a denial never degrades to a 404.
    let origin = the_repository_in(&state, &context, &query.repository, &ANY_FORMAT).await?;
    let action = crate::actions::explore_storage_tiering();
    gate(&state, &context, &origin, action.clone(), &correlation)?;

    // The recovery pass runs before the answer, like in every handler of
    // the resource: a row a restart left behind is retaken or stays
    // declared before anybody reads it here.
    resume_operations(&state).await;
    let authority = the_operations(&state)?;
    let account = context.account().as_str().to_string();
    let batch = authority
        .list_by_kind(&account, OperationKind::TieringPlan, PLANS_LIST_LIMIT)
        .await
        .map_err(the_ledger_failure)?;
    // The repository filter runs in code: the payload travels as data.
    let mut items: Vec<OperationView> = batch
        .iter()
        .filter(|record| {
            record
                .payload
                .get("repository")
                .and_then(|value| value.as_str())
                == Some(query.repository.as_str())
        })
        .map(OperationView::of)
        .collect();
    // A full batch may have hidden older rows behind the filter: the
    // answer says so instead of reading as complete.
    let truncated = batch.len() >= PLANS_LIST_LIMIT;
    items.truncate(PLANS_LIST_LIMIT);
    crate::handlers::freezes::audit(
        &state,
        &context,
        &action.to_string(),
        &format!("{} plans={}", query.repository, items.len()),
        crate::audit::AuditResult::Allowed,
        &correlation,
    );
    Ok((StatusCode::OK, Json(PlansView { items, truncated })).into_response())
}

/// The answer of the plans read: the operations of one repository, in
/// the shapes the operations resource already serves.
#[derive(Debug, serde::Serialize, utoipa::ToSchema)]
pub struct PlansView {
    /// The plans of the caller's account for the repository, newest
    /// first, each in the shape of one operation.
    pub items: Vec<OperationView>,
    /// Whether the bounded read may have left plans out.
    pub truncated: bool,
}

/// How many digests one plan or one placement names at most.
const MAX_DECISIONS: usize = 64;

/// How long the single pass over the references of a plan may take.
const PLAN_REFERENCES_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);

/// `POST /api/v1/storage/tiering/plans`
#[utoipa::path(
    post,
    path = "/api/v1/storage/tiering/plans",
    operation_id = "storage_tiering_plan",
    tag = "storage",
    summary = "Fijar el plan de niveles de un repositorio",
    description = "Requiere Bearer verificado y permiso Cedar ManageStorageTieringPlans sobre el repositorio. El operador fija qué digest va a qué nivel; el executor juzga cada decisión contra los hechos del blob (tamaño, edad, referencias) y cita las reglas que usó. El plan NO coloca nada: mueve cero bytes y no conmuta ninguna lectura. Un hecho que nadie pudo leer (la edad, las referencias) deja la decisión en `unknown` cuando el nivel lo exige, nunca en una negación disfrazada. El destino nunca lo nombra la petición: cada nivel resuelve al destino que el deployment configuró, y el plan no lleva credenciales. La identidad del plan es persistida: repetir el mismo cuerpo devuelve el MISMO plan, no uno nuevo.",
    security(("bearer_auth" = [])),
    request_body(content = PlanBody, content_type = "application/json", description = "Repositorio de la cuenta verificada, las decisiones (digest y nivel) y quién decidió."),
    responses(
        (status = 200, description = "El plan quedó fijado y juzgado; el cuerpo es la operación: su identidad, su estado y las entradas por digest con el veredicto, el nivel recomendado y los hechos que faltaron. Repetir el mismo cuerpo devuelve la misma operación.", body = crate::operations::OperationView, content_type = "application/json"),
        (status = 400, description = "El cuerpo no es un pedido interpretable: supera el tamaño, no nombra entre 1 y 64 decisiones, un digest no es sha256:<64 hex>, el nivel excede el nombre de un nivel, o `decided_by` está vacío; texto plano.", body = String, content_type = "text/plain; charset=utf-8"),
        (status = 401, description = "Credencial ausente o inválida; la verificación de identidad corre en el propio handler; texto plano.", body = String, content_type = "text/plain; charset=utf-8", headers(("WWW-Authenticate" = String, description = "Desafío Bearer"))),
        (status = 403, description = "Cedar denegó ManageStorageTieringPlans sobre el repositorio; la denegación queda auditada; texto plano.", body = String, content_type = "text/plain; charset=utf-8"),
        (status = 404, description = "El repositorio no existe en la cuenta verificada o no se sirve en esta entrega, o algún digest no está referenciado por ninguna fila del repositorio: la ausencia es indistinguible y nada se juzga; texto plano.", body = String, content_type = "text/plain; charset=utf-8"),
        (status = 500, description = "Cedar no pudo evaluar la decisión (resultado indeterminado o fallo del autorizador); texto plano.", body = String, content_type = "text/plain; charset=utf-8"),
        (status = 501, description = "El deployment no tiene escalera de niveles, maquinaria de colocación con el opt-in explícito, catálogo durable o registro de operaciones: un plan que nunca podría colocarse no se ofrece; texto plano.", body = String, content_type = "text/plain; charset=utf-8"),
        (status = 503, description = "El almacén de contenido, el catálogo durable o el registro de operaciones fallaron antes de juzgar; texto plano.", body = String, content_type = "text/plain; charset=utf-8")
    )
)]
pub async fn plan(
    State(state): State<AppState>,
    headers: HeaderMap,
    request: Request<Body>,
) -> Result<Response, FreezeFailure> {
    let context = the_context(&state, &headers).await?;
    let correlation = correlation_id(&headers, &state.identity);
    let bytes = axum::body::to_bytes(request.into_body(), 32 * 1024)
        .await
        .map_err(|_| ResolutionError::BadRequest("the body is too large"))?;
    let body: PlanBody = serde_json::from_slice(&bytes)
        .map_err(|_| ResolutionError::BadRequest("the body is not a valid plan request"))?;
    if body.decisions.is_empty() || body.decisions.len() > MAX_DECISIONS {
        return Err(ResolutionError::BadRequest("a plan names between 1 and 64 decisions").into());
    }
    if body.decided_by.trim().is_empty() {
        return Err(ResolutionError::BadRequest("a plan names who decided it").into());
    }
    for decision in &body.decisions {
        parse_digest(&decision.digest).ok_or(ResolutionError::BadRequest(
            "a digest is not sha256:<64 hex>",
        ))?;
        if decision.tier.len() > 32 {
            return Err(ResolutionError::BadRequest("a tier name is too long").into());
        }
    }
    // The repository is the caller's own or it does not exist; Cedar
    // decides afterwards and a denial never degrades to a 404.
    let origin = the_repository_in(&state, &context, &body.repository, &ANY_FORMAT).await?;
    let action = crate::actions::manage_storage_tiering_plans();
    gate(&state, &context, &origin, action.clone(), &correlation)?;

    let authority = the_operations(&state)?;
    resume_operations(&state).await;
    let account = context.account().as_str().to_string();
    let principal = context.principal().subject().as_str().to_string();
    let payload = serde_json::to_value(&body).map_err(|error| internal(error.to_string()))?;

    // The judgment runs in the operation's own work, so a repeat of the
    // same body reads the row that already stands instead of judging
    // again. The account the work uses is the one the row carries.
    let repository = body.repository.clone();
    let decisions: Vec<(ContentDigest, String)> = body
        .decisions
        .iter()
        .map(|decision| {
            (
                parse_digest(&decision.digest).expect("parsed above"),
                decision.tier.clone(),
            )
        })
        .collect();
    let decided_by = body.decided_by.clone();
    let work_state = state.clone();

    // One stranger digest refuses the whole plan BEFORE the identity of
    // the plan exists: the absence is indistinguishable and nothing is
    // said, exactly as a migration refuses it before anything moves. The
    // work re-checks on a retake.
    {
        let gc = the_gc(&state).map_err(|failure| {
            ResolutionError::runtime(StatusCode::SERVICE_UNAVAILABLE, failure.reason)
        })?;
        let digests: Vec<ContentDigest> =
            decisions.iter().map(|(digest, _)| digest.clone()).collect();
        let referenced = tokio::time::timeout(
            PLAN_REFERENCES_TIMEOUT,
            gc.references_all(&account, &repository, &digests),
        )
        .await;
        match referenced {
            Ok(Ok(true)) => {}
            Ok(Ok(false)) => return Err(ResolutionError::NotFound.into()),
            Ok(Err(error)) => {
                tracing::error!(%error, "the plan could not read the references");
                return Err(ResolutionError::Unavailable.into());
            }
            Err(_) => {
                tracing::error!("the plan timed out reading the references");
                return Err(ResolutionError::Unavailable.into());
            }
        }
    }

    let (record, fresh) = authority
        .start(
            OperationKind::TieringPlan,
            &account,
            &principal,
            payload,
            chrono::Utc::now(),
        )
        .await
        .map_err(the_ledger_failure)?;
    if !fresh {
        audit_operation(&state, &context, action.to_string(), &record, &correlation);
        return Ok((StatusCode::OK, Json(OperationView::of(&record))).into_response());
    }
    let closed = authority
        .run(&record.identity, move |taken| {
            Box::pin(async move {
                judge_plan(
                    &work_state,
                    &taken.account,
                    &repository,
                    &decisions,
                    &decided_by,
                )
                .await
            })
        })
        .await
        .map_err(the_ledger_failure)?;
    audit_operation(&state, &context, action.to_string(), &closed, &correlation);
    Ok((StatusCode::OK, Json(OperationView::of(&closed))).into_response())
}

/// The judgment of a plan: membership first (one stranger digest refuses
/// the whole plan before anything is judged), then the facts of every
/// digest, then the executor's own verdict per decision. Nothing is
/// placed: this work moves no byte and switches no read.
pub(crate) async fn judge_plan(
    state: &AppState,
    account: &str,
    repository: &str,
    decisions: &[(ContentDigest, String)],
    decided_by: &str,
) -> Result<serde_json::Value, crate::operations::OperationFailure> {
    let executor = the_executor(state)?;
    let gc = the_gc(state)?;
    let store = the_store(state)?;

    // One stranger digest refuses the whole plan, exactly as a migration
    // refuses it before anything moves.
    let digests: Vec<ContentDigest> = decisions.iter().map(|(digest, _)| digest.clone()).collect();
    let referenced = tokio::time::timeout(
        PLAN_REFERENCES_TIMEOUT,
        gc.references_all(account, repository, &digests),
    )
    .await;
    match referenced {
        Ok(Ok(true)) => {}
        Ok(Ok(false)) => {
            return Err(crate::operations::OperationFailure {
                reason: "a digest of the plan is not referenced by the repository".into(),
                retryable: Some(false),
            });
        }
        Ok(Err(error)) => {
            tracing::error!(%error, "the plan could not read the references");
            return Err(crate::operations::OperationFailure {
                reason: "the references of the repository could not be read".into(),
                retryable: Some(true),
            });
        }
        Err(_) => {
            tracing::error!("the plan timed out reading the references");
            return Err(crate::operations::OperationFailure {
                reason: "the references of the repository could not be read".into(),
                retryable: Some(true),
            });
        }
    }

    // The logical reference count of every digest, from one bounded
    // pass. A count the bound did not reach is UNKNOWN, and a tier that
    // needs it is answered `unknown`, never refused.
    let counts = reference_counts(&gc, account, repository, &digests).await;

    let mut entries = Vec::with_capacity(decisions.len());
    for (digest, tier) in decisions {
        let Some(decision) = PlacementDecision::explicit(digest.clone(), tier, decided_by) else {
            return Err(crate::operations::OperationFailure {
                reason: "a decision of the plan carries an unusable tier or decider".into(),
                retryable: Some(false),
            });
        };
        let size = store.length(digest).await;
        let age = store.age(digest).await;
        let count = counts.get(&digest.to_string()).copied();
        let (Ok(size_bytes), Ok(age_secs)) = (size, age) else {
            tracing::error!("the plan could not read the store facts of a digest");
            return Err(crate::operations::OperationFailure {
                reason: "the content store could not be read".into(),
                retryable: Some(true),
            });
        };
        let mut unknown_facts: Vec<String> = Vec::new();
        let age_value = match age_secs {
            Some(age) => Some(age.as_secs()),
            None => {
                unknown_facts.push("age_secs".to_string());
                None
            }
        };
        let count_value = match count {
            Some(count) => count,
            None => {
                unknown_facts.push("references".to_string());
                0
            }
        };
        // A verdict that rests on a fact the tier restricts and nobody
        // could read is an UNKNOWN, never an answer derived from a fact
        // that was substituted. The placement answers the same fact
        // `unknown`; the plan says the same truth.
        let unknown = !unknown_facts.is_empty()
            && tier_requires_unknown(state, tier, age_value.is_none(), count.is_none());
        let entry = match executor.plan(
            &decision,
            Facts {
                size_bytes,
                age_secs: age_value,
                references: count_value,
            },
        ) {
            Ok((recommended_tier, _citations)) => {
                let matches = recommended_tier == decision.tier;
                PlanEntryView {
                    digest: digest.to_string(),
                    tier: tier.clone(),
                    decision: if unknown { "unknown" } else { "eligible" }.into(),
                    recommended_tier: (!unknown).then_some(recommended_tier),
                    matches_recommendation: (!unknown).then_some(matches),
                    blocked_by: None,
                    unknown_facts,
                }
            }
            Err(PlacementError::NotEligible { blocked, .. }) => PlanEntryView {
                digest: digest.to_string(),
                tier: tier.clone(),
                decision: if unknown { "unknown" } else { "not_eligible" }.into(),
                recommended_tier: None,
                matches_recommendation: None,
                blocked_by: (!unknown).then_some(blocked),
                unknown_facts,
            },
            Err(error) => {
                return Err(crate::operations::OperationFailure {
                    reason: error.to_string(),
                    retryable: Some(false),
                });
            }
        };
        entries.push(entry);
    }
    let version = plan_version_of(decisions, decided_by);
    Ok(serde_json::to_value(PlanResultView {
        repository: repository.to_string(),
        version,
        decided_by: decided_by.to_string(),
        entries,
    })
    .map_err(|error| crate::operations::OperationFailure {
        reason: error.to_string(),
        retryable: Some(false),
    })?)
}

/// Whether the tier named actually requires the fact that nobody could
/// read: an unknown fact a tier does not need is cited, not a verdict.
fn tier_requires_unknown(
    state: &AppState,
    tier: &str,
    age_unknown: bool,
    references_unknown: bool,
) -> bool {
    let Some(advisor) = state.tiering.as_ref() else {
        return false;
    };
    let Some(found) = advisor
        .config()
        .tiers
        .iter()
        .find(|named| named.name == tier)
    else {
        return false;
    };
    (age_unknown && found.min_age_secs > 0)
        || (references_unknown && found.max_references.is_some())
}

/// The version of a plan: derived from the exact decisions and decider,
/// so the same plan is the same version and the placement confirms it
/// verbatim.
fn plan_version_of(decisions: &[(ContentDigest, String)], decided_by: &str) -> u64 {
    let canonical = serde_json::to_vec(&(decisions, decided_by)).unwrap_or_default();
    let digest = ContentDigest::of_bytes(&canonical);
    u64::from_str_radix(&digest.value[..16], 16).unwrap_or(0)
}

/// The reference count of every digest, from one bounded pass. The
/// answer carries only the digests the bound reached; the rest are
/// unknown.
async fn reference_counts(
    gc: &Arc<crate::gc::GcService>,
    account: &str,
    repository: &str,
    digests: &[ContentDigest],
) -> std::collections::HashMap<String, u32> {
    let wanted: std::collections::HashSet<String> =
        digests.iter().map(|digest| digest.to_string()).collect();
    let mut counts = std::collections::HashMap::new();
    let mut after: Option<ContentDigest> = None;
    loop {
        let scan = match gc
            .repository_references(account, repository, after.as_ref(), 256, 20_000)
            .await
        {
            Ok(scan) => scan,
            Err(error) => {
                tracing::warn!(%error, "the reference counts could not be read");
                return counts;
            }
        };
        for (digest, references) in scan.digests {
            if wanted.contains(&digest.to_string()) {
                counts.insert(digest.to_string(), references);
            }
        }
        let more = scan.next_after.clone();
        if more.is_none() || counts.len() == wanted.len() {
            return counts;
        }
        // The cursor of the scan is the digest text; the next pass
        // resumes from it through the digest it names.
        match more {
            Some(text) => match parse_digest(&text) {
                Some(digest) => after = Some(digest),
                None => return counts,
            },
            None => return counts,
        }
    }
}

/// `POST /api/v1/placements`
#[utoipa::path(
    post,
    path = "/api/v1/placements",
    operation_id = "storage_placement",
    tag = "storage",
    summary = "Colocar los digests de un plan confirmado",
    description = "Requiere Bearer verificado y permiso Cedar PlaceStorageTiering sobre el repositorio. El cliente confirma plan y versión, y NUNCA elige credenciales ni destino físico: el plan nombra los niveles, y cada nivel resuelve al destino que el deployment configuró. La colocación va por el TieringExecutor y su maquinaria de migración y reubicación: copia verificada por re-hash y conmutación de lecturas por el diario de localizaciones. Respeta las retenciones: un digest con una retención activa (sobre el digest, sobre el repositorio o sobre la cuenta) no se conmuta y la entrada lo dice. Jamás implica retire: la copia de origen queda intacta y `origin_retained` es siempre true. El resultado distingue las fases (copiar, verificar, conmutar) y deja el desconocido declarado en vez de convertirlo en un false. La identidad de la operación es persistida: repetir el mismo cuerpo devuelve la MISMA operación, y una operación que el reinicio dejó a medias se retoma o queda declarada.",
    security(("bearer_auth" = [])),
    request_body(content = PlacementBody, content_type = "application/json", description = "Repositorio de la cuenta verificada, el plan confirmado y su versión."),
    responses(
        (status = 200, description = "La colocación quedó ejecutada (o ya lo estaba): el cuerpo es la operación con sus fases por digest. Repetir el mismo cuerpo devuelve la misma operación, no una nueva.", body = crate::operations::OperationView, content_type = "application/json"),
        (status = 400, description = "El cuerpo no es un pedido interpretable (rechazo del extractor) o supera el tamaño; texto plano.", body = String, content_type = "text/plain; charset=utf-8"),
        (status = 401, description = "Credencial ausente o inválida; la verificación de identidad corre en el propio handler; texto plano.", body = String, content_type = "text/plain; charset=utf-8", headers(("WWW-Authenticate" = String, description = "Desafío Bearer"))),
        (status = 403, description = "Cedar denegó PlaceStorageTiering sobre el repositorio; la denegación queda auditada; texto plano.", body = String, content_type = "text/plain; charset=utf-8"),
        (status = 404, description = "El repositorio no existe en la cuenta verificada, o el plan confirmado no existe, o no es de la cuenta verificada, o no está terminado: la ausencia es indistinguible; texto plano.", body = String, content_type = "text/plain; charset=utf-8"),
        (status = 409, description = "La versión confirmada no es la que el plan lleva (el plan se movió bajo la confirmación) o el executor falló antes de colocar nada; texto plano.", body = String, content_type = "text/plain; charset=utf-8"),
        (status = 500, description = "Cedar no pudo evaluar la decisión (resultado indeterminado o fallo del autorizador); texto plano.", body = String, content_type = "text/plain; charset=utf-8"),
        (status = 501, description = "El deployment no tiene el placement habilitado (opt-in), la maquinaria de migración/reubicación, la escalera, el registro de operaciones o el catálogo durable; texto plano.", body = String, content_type = "text/plain; charset=utf-8"),
        (status = 503, description = "El almacén, el catálogo o el registro de operaciones fallaron antes de empezar; texto plano.", body = String, content_type = "text/plain; charset=utf-8")
    )
)]
pub async fn placements(
    State(state): State<AppState>,
    headers: HeaderMap,
    request: Request<Body>,
) -> Result<Response, FreezeFailure> {
    let context = the_context(&state, &headers).await?;
    let correlation = correlation_id(&headers, &state.identity);
    let bytes = axum::body::to_bytes(request.into_body(), 8 * 1024)
        .await
        .map_err(|_| ResolutionError::BadRequest("the body is too large"))?;
    let body: PlacementBody = serde_json::from_slice(&bytes)
        .map_err(|_| ResolutionError::BadRequest("the body is not a valid placement request"))?;
    let origin = the_repository_in(&state, &context, &body.repository, &ANY_FORMAT).await?;
    let action = crate::actions::place_storage_tiering();
    gate(&state, &context, &origin, action.clone(), &correlation)?;

    let authority = the_operations(&state)?;
    resume_operations(&state).await;
    let account = context.account().as_str().to_string();
    let principal = context.principal().subject().as_str().to_string();

    // The plan is read BEFORE the placement identity exists: a plan that
    // is not the caller's own, not finished, or whose version moved,
    // answers without saying an operation.
    let plan_record = authority
        .read(&body.plan)
        .await
        .map_err(the_ledger_failure)?
        .filter(|record| record.account == account && record.kind == OperationKind::TieringPlan)
        .filter(|record| record.state == OperationState::Completed)
        .ok_or(ResolutionError::NotFound)?;
    let plan_result: PlanResultView = serde_json::from_value(
        plan_record
            .result
            .clone()
            .ok_or(ResolutionError::NotFound)?,
    )
    .map_err(|_| ResolutionError::NotFound)?;
    if plan_result.version != body.plan_version {
        return Err(ResolutionError::runtime(
            StatusCode::CONFLICT,
            "the plan moved: confirm the version the plan carries now",
        )
        .into());
    }

    let payload = serde_json::to_value(&body).map_err(|error| internal(error.to_string()))?;
    let (record, fresh) = authority
        .start(
            OperationKind::Placement,
            &account,
            &principal,
            payload,
            chrono::Utc::now(),
        )
        .await
        .map_err(the_ledger_failure)?;
    if !fresh {
        return Ok((StatusCode::OK, Json(OperationView::of(&record))).into_response());
    }
    let repository = body.repository.clone();
    let plan_id = body.plan.clone();
    let plan_version = body.plan_version;
    let work_state = state.clone();
    let closed = authority
        .run(&record.identity, move |taken| {
            Box::pin(async move {
                run_placement(
                    &work_state,
                    &taken.account,
                    &repository,
                    &plan_id,
                    plan_version,
                    plan_result,
                )
                .await
            })
        })
        .await
        .map_err(the_ledger_failure)?;
    audit_operation(&state, &context, action.to_string(), &closed, &correlation);
    Ok((StatusCode::OK, Json(OperationView::of(&closed))).into_response())
}

/// The work of a placement: the hold gate, the facts, and the
/// executor's own copy-verify-switch per decision. The origin copy is
/// never retired: `origin_retained` is always true.
pub(crate) async fn run_placement(
    state: &AppState,
    account: &str,
    repository: &str,
    plan_id: &str,
    plan_version: u64,
    plan: PlanResultView,
) -> Result<serde_json::Value, crate::operations::OperationFailure> {
    let executor = the_executor(state)?;
    let gc = the_gc(state)?;
    let store = the_store(state)?;

    // The holds in force: a digest a hold reaches is not switched, and
    // the entry says which hold reached it (its identifier only when the
    // caller's account owns it). The check runs before any byte moves.
    let holds = gc
        .holds()
        .await
        .map_err(|error| crate::operations::OperationFailure {
            reason: format!("the holds could not be read: {error}"),
            retryable: Some(true),
        })?;
    let now = chrono::Utc::now();
    let counts = reference_counts(
        &gc,
        account,
        repository,
        &plan
            .entries
            .iter()
            .filter_map(|entry| parse_digest(&entry.digest))
            .collect::<Vec<_>>(),
    )
    .await;

    let mut entries = Vec::with_capacity(plan.entries.len());
    let mut bytes_copied = 0u64;
    for entry in &plan.entries {
        let Some(digest) = parse_digest(&entry.digest) else {
            return Err(crate::operations::OperationFailure {
                reason: "the plan carries a digest that does not parse".into(),
                retryable: Some(false),
            });
        };
        let Some(decision) =
            PlacementDecision::explicit(digest.clone(), &entry.tier, &plan.decided_by)
        else {
            return Err(crate::operations::OperationFailure {
                reason: "the plan carries a decision with an unusable tier or decider".into(),
                retryable: Some(false),
            });
        };
        if let Some(hold) = holds
            .iter()
            .find(|hold| hold.is_active(now) && hold_reaches(hold, &digest, account, repository))
        {
            entries.push(PlacementEntryView {
                digest: digest.to_string(),
                tier: entry.tier.clone(),
                outcome: "held".into(),
                copy: "not_attempted".into(),
                verify: "not_attempted".into(),
                switch: "held".into(),
                hold: visible_hold(hold, account),
            });
            continue;
        }
        let size = store.length(&digest).await;
        let age = store.age(&digest).await;
        let count = counts.get(&digest.to_string()).copied();
        let (Ok(size_bytes), Ok(age_secs)) = (size, age) else {
            entries.push(PlacementEntryView {
                digest: digest.to_string(),
                tier: entry.tier.clone(),
                outcome: "unknown".into(),
                copy: "unknown".into(),
                verify: "unknown".into(),
                switch: "not_attempted".into(),
                hold: None,
            });
            continue;
        };
        // A tier that requires a fact nobody could read is answered
        // UNKNOWN: nothing is placed, and nothing reads as refused.
        if tier_needs_unread_facts(state, &entry.tier, age_secs.is_none(), count.is_none()) {
            entries.push(PlacementEntryView {
                digest: digest.to_string(),
                tier: entry.tier.clone(),
                outcome: "unknown".into(),
                copy: "not_attempted".into(),
                verify: "not_attempted".into(),
                switch: "not_attempted".into(),
                hold: None,
            });
            continue;
        }
        let facts = Facts {
            size_bytes,
            age_secs: age_secs.map(|age| age.as_secs()),
            references: count.unwrap_or(0),
        };
        match executor.place(&decision, facts, account).await {
            Ok(report) => {
                bytes_copied += report.bytes_copied;
                let (outcome, copy, verify, switch) = phases_of(&report.copy, report.switched);
                entries.push(PlacementEntryView {
                    digest: digest.to_string(),
                    tier: entry.tier.clone(),
                    outcome: outcome.to_string(),
                    copy: copy.to_string(),
                    verify: verify.to_string(),
                    switch: switch.to_string(),
                    hold: None,
                });
            }
            Err(PlacementError::TransferFailed(moved)) => {
                let (outcome, copy, verify, switch) = phases_of(&moved, false);
                entries.push(PlacementEntryView {
                    digest: digest.to_string(),
                    tier: entry.tier.clone(),
                    outcome: outcome.to_string(),
                    copy: copy.to_string(),
                    verify: verify.to_string(),
                    switch: switch.to_string(),
                    hold: None,
                });
            }
            Err(PlacementError::SwitchFailed(relocated)) => {
                entries.push(PlacementEntryView {
                    digest: digest.to_string(),
                    tier: entry.tier.clone(),
                    outcome: outcome_of_switch(&relocated).to_string(),
                    copy: "copied".to_string(),
                    verify: "verified".to_string(),
                    switch: switch_of(&relocated).to_string(),
                    hold: hold_id_of(&relocated),
                });
            }
            Err(PlacementError::Busy) => {
                entries.push(PlacementEntryView {
                    digest: digest.to_string(),
                    tier: entry.tier.clone(),
                    outcome: "deferred".into(),
                    copy: "not_attempted".into(),
                    verify: "not_attempted".into(),
                    switch: "not_attempted".into(),
                    hold: None,
                });
            }
            Err(error) => {
                let _ = error;
                entries.push(PlacementEntryView {
                    digest: digest.to_string(),
                    tier: entry.tier.clone(),
                    outcome: "unknown".into(),
                    copy: "not_attempted".into(),
                    verify: "not_attempted".into(),
                    switch: "not_attempted".into(),
                    hold: None,
                });
            }
        }
    }
    Ok(serde_json::to_value(PlacementResultView {
        repository: repository.to_string(),
        plan: plan_id.to_string(),
        plan_version,
        entries,
        bytes_copied,
        origin_retained: true,
    })
    .map_err(|error| crate::operations::OperationFailure {
        reason: error.to_string(),
        retryable: Some(false),
    })?)
}

/// The work a retaken placement runs: the plan is re-read by the
/// caller of this function; here the version is checked and the
/// placement runs.
pub(crate) async fn judge_and_run_placement(
    state: &AppState,
    account: &str,
    repository: &str,
    plan_id: &str,
    plan_version: u64,
    plan: PlanResultView,
) -> Result<serde_json::Value, crate::operations::OperationFailure> {
    if plan.version != plan_version {
        return Err(crate::operations::OperationFailure {
            reason: "the plan moved under the placement it was confirmed in".into(),
            retryable: Some(false),
        });
    }
    run_placement(state, account, repository, plan_id, plan_version, plan).await
}

/// The phases of one digest, said apart, from the verdicts the
/// machinery itself gave.
fn phases_of(
    moved: &Moved,
    switched: bool,
) -> (&'static str, &'static str, &'static str, &'static str) {
    let (outcome, copy, verify) = match moved {
        Moved::Migrated { .. } => ("placed", "copied", "verified"),
        Moved::AlreadyPresent => ("placed", "already_in_destination", "verified"),
        Moved::Deferred => ("deferred", "deferred", "deferred"),
        Moved::SourceAbsent
        | Moved::SourceCorrupt
        | Moved::SourceFailed
        | Moved::TooLarge { .. }
        | Moved::DestinationDamaged
        | Moved::DestinationFailed => ("failed", "failed", "not_attempted"),
    };
    let switch = if switched { "switched" } else { "not_switched" };
    (outcome, copy, verify, switch)
}

/// The switch phase a relocation verdict names.
fn switch_of(relocated: &Relocated) -> &'static str {
    match relocated {
        Relocated::Switched => "switched",
        Relocated::Unchanged => "already_switched",
        Relocated::Held { .. } => "held",
        Relocated::Deferred | Relocated::Busy | Relocated::Fenced => "deferred",
        _ => "failed",
    }
}

/// The outcome a switch verdict closes the entry with.
fn outcome_of_switch(relocated: &Relocated) -> &'static str {
    match relocated {
        Relocated::Switched | Relocated::Unchanged => "placed",
        Relocated::Held { .. } => "held",
        Relocated::Deferred | Relocated::Busy | Relocated::Fenced => "deferred",
        _ => "failed",
    }
}

/// The identifier of the hold a verdict carried, when the caller's
/// account owns it.
fn hold_id_of(relocated: &Relocated) -> Option<String> {
    match relocated {
        Relocated::Held { hold } | Relocated::HeldOriginAside { hold } => hold.clone(),
        _ => None,
    }
}

/// Whether a hold reaches the digest of THIS placement: a digest hold
/// that names it, a hold of the placement's repository, or a hold of its
/// account. Holds of other accounts do not reach here.
fn hold_reaches(
    hold: &hodei_catalog::ContentHold,
    digest: &ContentDigest,
    account: &str,
    repository: &str,
) -> bool {
    match &hold.scope {
        hodei_catalog::HoldScope::Digest { digest: held } => held == digest,
        hodei_catalog::HoldScope::Repository {
            account: held_account,
            repository: held_repository,
        } => held_account == account && held_repository == repository,
        hodei_catalog::HoldScope::Account {
            account: held_account,
        } => held_account == account,
    }
}

/// The identifier of a hold the caller's account owns; a hold of another
/// account, or a digest hold (which names no account), is reported
/// without its identifier.
fn visible_hold(hold: &hodei_catalog::ContentHold, account: &str) -> Option<String> {
    let own = match &hold.scope {
        hodei_catalog::HoldScope::Repository {
            account: held_account,
            ..
        }
        | hodei_catalog::HoldScope::Account {
            account: held_account,
        } => held_account == account,
        hodei_catalog::HoldScope::Digest { .. } => false,
    };
    own.then(|| hold.id.clone())
}

/// Whether the tier named requires a fact nobody could read.
fn tier_needs_unread_facts(
    state: &AppState,
    tier: &str,
    age_unknown: bool,
    references_unknown: bool,
) -> bool {
    let Some(advisor) = state.tiering.as_ref() else {
        return false;
    };
    let Some(found) = advisor
        .config()
        .tiers
        .iter()
        .find(|named| named.name == tier)
    else {
        return false;
    };
    (age_unknown && found.min_age_secs > 0)
        || (references_unknown && found.max_references.is_some())
}

/// The executor of the deployment, or the failure of not having it: the
/// opt-in is explicit and a placement machinery that cannot verify its
/// bytes is not offered.
fn the_executor(state: &AppState) -> Result<TieringExecutor, crate::operations::OperationFailure> {
    let advisor = state
        .tiering
        .clone()
        .ok_or(crate::operations::OperationFailure {
            reason: "the tiering ladder is not configured in this deployment".into(),
            retryable: None,
        })?;
    let migrator = state
        .migrator
        .clone()
        .ok_or(crate::operations::OperationFailure {
            reason: "the migration machinery is not configured in this deployment".into(),
            retryable: None,
        })?;
    let relocator = state
        .relocator
        .clone()
        .ok_or(crate::operations::OperationFailure {
            reason: "the relocation machinery is not configured in this deployment".into(),
            retryable: None,
        })?;
    TieringExecutor::new(advisor, migrator, relocator).map_err(|error| {
        crate::operations::OperationFailure {
            reason: error.to_string(),
            retryable: None,
        }
    })
}

fn the_gc(
    state: &AppState,
) -> Result<Arc<crate::gc::GcService>, crate::operations::OperationFailure> {
    state.gc.clone().ok_or(crate::operations::OperationFailure {
        reason: "the durable catalog is not configured in this deployment".into(),
        retryable: None,
    })
}

fn the_store(
    state: &AppState,
) -> Result<Arc<dyn hodei_hub::blob::BlobStore>, crate::operations::OperationFailure> {
    state
        .content_store
        .clone()
        .ok_or(crate::operations::OperationFailure {
            reason: "the content store is not configured in this deployment".into(),
            retryable: None,
        })
}

fn the_operations(
    state: &AppState,
) -> Result<Arc<crate::operations::OperationsAuthority>, ResolutionError> {
    state
        .operations
        .clone()
        .ok_or(ResolutionError::NotImplemented(
            "the operations registry is not wired in this deployment",
        ))
}

fn internal(message: String) -> ResolutionError {
    ResolutionError::runtime(StatusCode::INTERNAL_SERVER_ERROR, message)
}

pub(crate) fn the_ledger_failure(error: crate::operations::LedgerFailure) -> ResolutionError {
    ResolutionError::runtime(StatusCode::SERVICE_UNAVAILABLE, error.to_string())
}

/// The audit of one operation of this resource, with the state it
/// closed on.
pub(crate) fn audit_operation(
    state: &AppState,
    context: &hodei_authz::VerifiedContext,
    action: String,
    record: &crate::operations::OperationRecord,
    correlation: &str,
) {
    let result = match record.state {
        OperationState::Completed => crate::audit::AuditResult::Allowed,
        OperationState::Failed => crate::audit::AuditResult::Failed,
        _ => crate::audit::AuditResult::Conflict,
    };
    let resource = format!(
        "{} kind={} state={}",
        record
            .payload
            .get("repository")
            .and_then(|value| value.as_str())
            .unwrap_or("?"),
        record.kind.as_str(),
        record.state.as_str()
    );
    crate::handlers::freezes::audit(state, context, &action, &resource, result, correlation);
}

/// The recovery pass of the operations the surface starts: called by
/// every handler of the resource before it answers, so the rows a
/// restart left behind are retaken or stay declared before anybody
/// reads them.
pub(crate) async fn resume_operations(state: &AppState) {
    let Some(authority) = state.operations.clone() else {
        return;
    };
    let state = state.clone();
    let retaken = authority
        .resume_once(|record| crate::handlers::reactions::resume_work_of(&state, record))
        .await;
    if retaken > 0 {
        tracing::info!(retaken, "the operations left behind were retaken");
    }
}
