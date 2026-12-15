//! The status of the reactive effects (HSP-78 AC3, slice of HSP-323).
//!
//! `GET /api/v1/reactions/intents` answers what became of the effects the
//! reactive cycle said: which effect, for which tenant, caused by what, how
//! many times a worker took it, in which state it is and why it failed.
//!
//! It is a **read** and it sits on the administrative surface: the gate of
//! `/api/v1` authenticates the caller (401) and asks Cedar for the concrete
//! route (403), exactly as it does for the other operation views (`/gc/plan`,
//! `/scrub`). The tenant comes from the verified principal, never from the
//! request: an effect of another account is neither listed nor counted.
//!
//! # What the view does NOT expose
//!
//! - The payload of the effect: it is the one place where a value that is
//!   sensitive could travel, so no field of it is copied to the response.
//! - Secrets in the failure reason: the reason is free text written by an
//!   executor, so it is redacted and bounded before it leaves.
//!
//! # Known gaps
//!
//! - The execution records (the "runs") carry no tenant, so they cannot be
//!   attributed to a caller and are not exposed. The effect row carries the
//!   causation chain, which is the cause the run would have shown.
//! - `attempts` is the number of claims of the effect (the lease
//!   generation); the execution record's own attempt counter is not joined.
//! - The tenant of an intent is the owner derived from the HRN its payload
//!   names (see [`crate::trust::reaction::intent_owner_account`]); the scan
//!   is bounded, and a truncated answer says so.

use axum::{
    Extension, Json,
    body::Body,
    extract::{Query, State},
    http::{HeaderMap, Request, StatusCode},
    response::{IntoResponse, Response},
};
use hodei_authz::VerifiedContext;
use hodei_reactive::intent::{IntentStatus, Receipt};
use serde::{Deserialize, Serialize};

use crate::app_state::AppState;
use crate::handlers::correlation_id;
use crate::handlers::freezes::{FreezeFailure, gate};
use crate::handlers::repair::ANY_FORMAT;
use crate::resolution::{ResolutionError, the_context, the_repository_in};
use crate::trust::reaction::intent_owner_account;

/// How many effects of the outbox one request reads, owners included.
const MAX_SCAN: usize = 5000;
/// The default and the maximum size of the answer.
const DEFAULT_LIMIT: usize = 100;
const MAX_LIMIT: usize = 500;
/// The longest failure reason the view returns.
const MAX_REASON: usize = 240;

/// What the client may narrow.
#[derive(Debug, Deserialize)]
pub struct StatusQuery {
    /// Only the effects in this state.
    #[serde(default)]
    pub state: Option<String>,
    /// How many effects at most. It can only narrow the maximum.
    #[serde(default)]
    pub limit: Option<usize>,
}

/// Why a failed effect failed.
#[derive(Debug, Serialize, PartialEq, Eq, utoipa::ToSchema)]
pub struct FailureView {
    /// The reason, redacted and bounded.
    pub reason: String,
    /// Whether trying again can work (`null` when it is not known).
    pub retryable: Option<bool>,
}

/// One effect of the reactive cycle.
#[derive(Debug, Serialize, PartialEq, Eq, utoipa::ToSchema)]
pub struct EffectView {
    /// The stable identity of the effect.
    pub effect_id: String,
    /// The tenant: the verified account of the caller.
    pub tenant: String,
    /// What kind of effect it is.
    pub kind: String,
    /// The reaction that planned it.
    pub behavior: String,
    /// The event that set it off.
    pub cause_event: String,
    /// The chain of events that led to it, oldest first.
    pub causation: Vec<String>,
    /// How many times a worker took it.
    pub attempts: u64,
    /// `pending`, `claimed`, `applied`, `failed` or `unknown`.
    pub state: String,
    /// Why it failed, when a receipt says so.
    pub failure: Option<FailureView>,
}

/// The answer.
#[derive(Debug, Serialize, utoipa::ToSchema)]
pub struct StatusView {
    /// The effects of the caller's tenant, ordered by identity.
    pub items: Vec<EffectView>,
    /// Whether the outbox held more than the bounded read covered, or more
    /// than `limit` matched.
    pub truncated: bool,
}

/// Documentation-only schema of the JSON the view failures answer with.
///
/// This is not a runtime response type: `ReactionsApiError` builds the body
/// with `serde_json::json!` as `{ "error": <text>, "status": <code> }`.
#[derive(utoipa::ToSchema)]
pub struct ReactionsErrorBody {
    /// The text that explains the failure.
    pub error: String,
    /// The HTTP status the failure carries.
    pub status: u16,
}

/// How the view can fail.
pub struct ReactionsApiError {
    status: StatusCode,
    message: &'static str,
}

impl IntoResponse for ReactionsApiError {
    fn into_response(self) -> Response {
        let body = Json(serde_json::json!({
            "error": self.message,
            "status": self.status.as_u16(),
        }));
        (self.status, body).into_response()
    }
}

/// `GET /api/v1/reactions/intents`
#[utoipa::path(
    get,
    path = "/api/v1/reactions/intents",
    tag = "reactions",
    params(
        ("state" = Option<String>, Query, description = "Solo los efectos en este estado: `pending`, `claimed`, `applied`, `failed` o `unknown`."),
        ("limit" = Option<usize>, Query, description = "Cuántos efectos como máximo; solo puede estrechar el tope de 500."),
    ),
    security(("bearer_auth" = [])),
    responses(
        (status = 200, description = "Los efectos de la cuenta del principal verificado, ordenados por identidad, con su causa, su cadena de causación, cuántas veces un worker los tomó, su estado y el motivo de fallo redactado y acotado cuando lo hay; `truncated` dice si la lectura acotada o el límite dejaron efectos fuera.", body = StatusView, content_type = "application/json"),
        (status = 400, description = "La consulta no es interpretable, por ejemplo un `limit` que no es un número; texto plano del extractor.", body = String, content_type = "text/plain; charset=utf-8"),
        (status = 501, description = "El ciclo reactivo no está cableado en este deployment o el outbox de este deployment no se puede leer; objeto JSON con error y estado.", body = ReactionsErrorBody, content_type = "application/json"),
        (status = 503, description = "El estado de las reacciones no se pudo leer; el detalle va al registro, no al cliente; objeto JSON con error y estado.", body = ReactionsErrorBody, content_type = "application/json")
    )
)]
pub async fn list_intents(
    State(state): State<AppState>,
    Extension(context): Extension<VerifiedContext>,
    Query(query): Query<StatusQuery>,
) -> Result<Json<StatusView>, ReactionsApiError> {
    let account = context.account().as_str().to_string();
    let limit = query.limit.unwrap_or(DEFAULT_LIMIT).clamp(1, MAX_LIMIT);

    let reactor = state.reactor.as_ref().ok_or(ReactionsApiError {
        status: StatusCode::NOT_IMPLEMENTED,
        message: "the reactive cycle is not wired in this deployment",
    })?;
    let scan = match reactor.scan_intents(MAX_SCAN).await {
        Some(Ok(scan)) => scan,
        Some(Err(error)) => {
            // The detail belongs to the log, not to the client.
            tracing::warn!(%error, "the reaction status could not be read");
            return Err(ReactionsApiError {
                status: StatusCode::SERVICE_UNAVAILABLE,
                message: "the reaction status is not available",
            });
        }
        None => {
            return Err(ReactionsApiError {
                status: StatusCode::NOT_IMPLEMENTED,
                message: "the outbox of this deployment cannot be read",
            });
        }
    };

    let mut items: Vec<EffectView> = scan
        .rows
        .iter()
        // The tenant filter: only what the caller's account owns.
        .filter(|row| intent_owner_account(&row.intent).as_deref() == Some(account.as_str()))
        .filter(|row| {
            query
                .state
                .as_deref()
                .is_none_or(|wanted| row.state == wanted)
        })
        .map(|row| view_of(row, &account))
        .collect();
    let mut truncated = scan.truncated;
    if items.len() > limit {
        items.truncate(limit);
        truncated = true;
    }
    Ok(Json(StatusView { items, truncated }))
}

/// The view of one effect. The payload is not read.
fn view_of(row: &IntentStatus, account: &str) -> EffectView {
    let failure = match &row.receipt {
        Some(Receipt::Failed { reason, retryable }) => Some(FailureView {
            reason: redact(reason),
            retryable: Some(*retryable),
        }),
        Some(Receipt::Unknown { reason }) => Some(FailureView {
            reason: redact(reason),
            retryable: None,
        }),
        Some(Receipt::Applied) | None => None,
    };
    EffectView {
        effect_id: row.intent.identity.clone(),
        tenant: account.to_string(),
        kind: row.intent.kind.clone(),
        behavior: row.intent.origin.behavior.clone(),
        cause_event: row.intent.origin.event.event_id.clone(),
        causation: row.intent.origin.event.causation.clone(),
        attempts: row.attempts,
        state: row.state.clone(),
        failure,
    }
}

/// Words that say the next value is a secret.
const SENSITIVE: [&str; 8] = [
    "secret",
    "token",
    "password",
    "passwd",
    "authorization",
    "bearer",
    "apikey",
    "credential",
];

fn is_sensitive_key(word: &str) -> bool {
    let key: String = word
        .chars()
        .filter(|c| c.is_ascii_alphanumeric())
        .collect::<String>()
        .to_ascii_lowercase();
    SENSITIVE.iter().any(|needle| key.contains(needle)) || key.contains("apikey")
}

/// Removes what looks like a secret from a free-text reason and bounds it.
///
/// A word that names a sensitive key and carries a value (`key=value`,
/// `key:value`) loses the value; a sensitive key that ends a word (`key:` or
/// `key =`) or the word `Bearer` loses the NEXT word. It is conservative on
/// purpose: a reason with a redaction too many is a nuisance, a reason with
/// a secret is an incident.
pub(crate) fn redact(reason: &str) -> String {
    const MASK: &str = "[redacted]";
    let mut out: Vec<String> = Vec::new();
    let mut mask_next = false;
    for word in reason.split_whitespace() {
        if mask_next {
            // `=` or `:` alone between key and value.
            if word == "=" || word == ":" {
                out.push(word.to_string());
            } else {
                out.push(MASK.to_string());
                // `Authorization: Bearer <token>`: the scheme is masked and
                // the credential after it is the real secret.
                mask_next = matches!(word.to_ascii_lowercase().as_str(), "bearer" | "basic");
            }
            continue;
        }
        if let Some(position) = word.find(['=', ':']) {
            let (key, value) = word.split_at(position);
            if is_sensitive_key(key) {
                if value.len() > 1 {
                    out.push(format!("{key}{}{MASK}", &value[..1]));
                } else {
                    out.push(word.to_string());
                    mask_next = true;
                }
                continue;
            }
        }
        if is_sensitive_key(word) {
            out.push(word.to_string());
            mask_next = true;
            continue;
        }
        out.push(word.to_string());
    }
    let joined = out.join(" ");
    if joined.chars().count() > MAX_REASON {
        let cut: String = joined.chars().take(MAX_REASON).collect();
        format!("{cut}...")
    } else {
        joined
    }
}

#[cfg(test)]
mod tests {
    use super::redact;

    #[test]
    fn a_value_after_a_sensitive_key_is_masked() {
        assert_eq!(
            redact("call failed: password=hunter2 on host"),
            "call failed: password=[redacted] on host"
        );
        assert_eq!(
            redact("sent Authorization: Bearer abc.def.ghi"),
            "sent Authorization: [redacted] [redacted]"
        );
        assert_eq!(redact("api_key : s3cr3t rest"), "api_key : [redacted] rest");
    }

    #[test]
    fn a_plain_reason_is_kept_and_a_long_one_is_bounded() {
        assert_eq!(redact("the graph timed out"), "the graph timed out");
        assert!(redact(&"x ".repeat(400)).chars().count() <= 243);
    }
}

// ---------------------------------------------------------------------------
// The operations the surface starts and consults: the selective
// reevaluation of a repository's trust, and the read of any operation by
// its durable identity. The reevaluation reuses the reactive cycle (the
// same selective criteria, the same intents, the same outbox) and
// explains its selection: which subjects and why, and why nobody else.
// ---------------------------------------------------------------------------

use crate::operations::{
    AffectedSubjectView, OperationKind, OperationView, ReevaluationEffectView,
    ReevaluationResultView,
};

/// The body of `POST /api/v1/reevaluations`.
#[derive(Debug, Deserialize, Serialize, utoipa::ToSchema)]
#[serde(deny_unknown_fields)]
pub struct ReevaluationBody {
    /// The repository whose trust is reevaluated selectively.
    pub repository: String,
}

/// Documentation-only schema of the JSON a refused reevaluation answers
/// with.
#[derive(utoipa::ToSchema)]
pub struct ReevaluationRefusal {
    /// The stable code of the refusal, e.g. `E_REEVALUATION_UNAVAILABLE`.
    pub error: String,
    /// The text that explains the refusal.
    pub message: String,
}

/// `POST /api/v1/reevaluations`
#[utoipa::path(
    post,
    path = "/api/v1/reevaluations",
    operation_id = "trust_reevaluation",
    tag = "reactions",
    summary = "Reevaluar de forma selectiva la confianza de un repositorio",
    description = "Requiere Bearer verificado y permiso Cedar ManageTrustReevaluation sobre el repositorio. La SELECCIÓN es del repositorio llamado: las concesiones del repositorio cuya versión declarada ya no es la activa (el cambio de las versiones de evaluación que 478 declaró dependencia) y las cuya validez expiró; el resto del repositorio se REUTILIZA y el resultado lo cuenta. La selección se EXPLICA: cada sujeto afectado lleva el motivo con lo que declaró y lo que el deployment ejecuta ahora. El EFECTO cabalga el ciclo reactivo del deployment: el pase selectivo del reactor barre las concesiones no revocadas del deployment en un lote acotado, de modo que puede reevaluar concesiones fuera del repositorio llamado; sus contadores son la contabilidad del pase, van aparte de los de la selección y no se suman entre sí. El pase dice los mismos intents que el ciclo siempre dice, por el mismo outbox durable -- un reinicio los retoma o los deja declarados, nunca los pierde. La identidad de la operación es persistida: repetir el mismo cuerpo devuelve la MISMA operación.",
    security(("bearer_auth" = [])),
    request_body(content = ReevaluationBody, content_type = "application/json", description = "El repositorio de la cuenta verificada cuya confianza se reevalúa."),
    responses(
        (status = 200, description = "La reevaluación quedó dicha y ejecutada: el cuerpo es la operación con la selección explicada del repositorio (afectados con su motivo, reutilizados con su recuento) y los contadores del pase del ciclo, que son del deployment y no de este repositorio. Repetir el mismo cuerpo devuelve la misma operación.", body = crate::operations::OperationView, content_type = "application/json"),
        (status = 400, description = "El cuerpo no es un pedido interpretable (rechazo del extractor) o supera el tamaño; texto plano.", body = String, content_type = "text/plain; charset=utf-8"),
        (status = 401, description = "Credencial ausente o inválida; la verificación de identidad corre en el propio handler; texto plano.", body = String, content_type = "text/plain; charset=utf-8", headers(("WWW-Authenticate" = String, description = "Desafío Bearer"))),
        (status = 403, description = "Cedar denegó ManageTrustReevaluation sobre el repositorio; la denegación queda auditada; texto plano.", body = String, content_type = "text/plain; charset=utf-8"),
        (status = 404, description = "El repositorio no existe en la cuenta verificada o no se sirve en esta entrega; texto plano.", body = String, content_type = "text/plain; charset=utf-8"),
        (status = 500, description = "Cedar no pudo evaluar la decisión (resultado indeterminado o fallo del autorizador); texto plano.", body = String, content_type = "text/plain; charset=utf-8"),
        (status = 501, description = "El ciclo reactivo, el plano de confianza o el registro de operaciones no están cableados en este deployment: una reevaluación que nadie puede decidir no se ofrece; texto plano.", body = String, content_type = "text/plain; charset=utf-8"),
        (status = 503, description = "El libro de concesiones, el plano de confianza o el registro de operaciones fallaron antes de empezar; texto plano.", body = String, content_type = "text/plain; charset=utf-8")
    )
)]
pub async fn reevaluations(
    State(state): State<AppState>,
    headers: HeaderMap,
    request: Request<Body>,
) -> Result<Response, FreezeFailure> {
    let context = the_context(&state, &headers).await?;
    let correlation = correlation_id(&headers, &state.identity);
    let bytes = axum::body::to_bytes(request.into_body(), 4 * 1024)
        .await
        .map_err(|_| ResolutionError::BadRequest("the body is too large"))?;
    let body: ReevaluationBody = serde_json::from_slice(&bytes)
        .map_err(|_| ResolutionError::BadRequest("the body is not a valid reevaluation request"))?;
    let origin = the_repository_in(&state, &context, &body.repository, &ANY_FORMAT).await?;
    let action = crate::actions::manage_trust_reevaluation();
    gate(&state, &context, &origin, action.clone(), &correlation)?;

    // The cycle is the one that reevaluates: without it there is nothing
    // to say, and a surface that decided on its own would be a second
    // trust plane in disguise.
    if state.reactor.is_none() || state.trust_plane.is_none() || state.trust_ledger.is_none() {
        return Err(ResolutionError::NotImplemented(
            "the reactive cycle is not wired in this deployment",
        )
        .into());
    }
    crate::handlers::storage_tiering::resume_operations(&state).await;
    let authority = state.operations.clone().ok_or_else(|| {
        ResolutionError::NotImplemented("the operations registry is not wired in this deployment")
    })?;
    let account = context.account().as_str().to_string();
    let principal = context.principal().subject().as_str().to_string();
    let payload = serde_json::to_value(&body).map_err(|error| {
        ResolutionError::runtime(StatusCode::INTERNAL_SERVER_ERROR, error.to_string())
    })?;

    let (record, fresh) = authority
        .start(
            OperationKind::Reevaluation,
            &account,
            &principal,
            payload,
            chrono::Utc::now(),
        )
        .await
        .map_err(crate::handlers::storage_tiering::the_ledger_failure)?;
    if !fresh {
        crate::handlers::storage_tiering::audit_operation(
            &state,
            &context,
            action.to_string(),
            &record,
            &correlation,
        );
        return Ok((StatusCode::OK, Json(OperationView::of(&record))).into_response());
    }
    let repository = body.repository.clone();
    let work_state = state.clone();
    let closed = authority
        .run(&record.identity, move |taken| {
            Box::pin(
                async move { run_reevaluation(&work_state, &taken.account, &repository).await },
            )
        })
        .await
        .map_err(crate::handlers::storage_tiering::the_ledger_failure)?;
    crate::handlers::storage_tiering::audit_operation(
        &state,
        &context,
        action.to_string(),
        &closed,
        &correlation,
    );
    Ok((StatusCode::OK, Json(OperationView::of(&closed))).into_response())
}

/// The selective criterion, said ONCE and pure: which subjects of the
/// repository's grants are affected and why, and how many are REUSED.
///
/// A subject is affected when the version it declared is no longer the
/// active one (the versioned trust evaluation moved under it), or when
/// the validity it carried lapsed. A grant without a canonical subject
/// HRN belongs to a subject this cycle cannot name and is skipped, the
/// same way the cycle's own sweep skips it. Each affected subject carries
/// the reason that named it: what it declared, what the deployment runs
/// now, or when its validity ended. The selection names only these; what
/// the pass that rides the cycle touches beyond them is the pass's own
/// deployment-wide accounting, said apart.
pub(crate) fn the_selection(
    grants: &[hodei_catalog::TrustGrant],
    active: &str,
    now: chrono::DateTime<chrono::Utc>,
) -> (Vec<AffectedSubjectView>, usize) {
    let mut affected: Vec<AffectedSubjectView> = Vec::new();
    let mut reused = 0usize;
    let mut seen = std::collections::BTreeSet::new();
    for grant in grants {
        let Some(subject) = grant.subject.as_deref() else {
            continue;
        };
        if kernel::Hrn::from_string(subject).is_none() {
            continue;
        }
        if !seen.insert(subject.to_string()) {
            continue;
        }
        let lapsed = grant.valid_until.is_some_and(|until| until <= now);
        let drifted = grant
            .policy_version
            .as_deref()
            .is_some_and(|declared| !active.is_empty() && declared != active);
        if lapsed || drifted {
            let (what, declared, active_version, lapsed_at) = if drifted {
                (
                    "policy_version",
                    grant.policy_version.clone(),
                    (!active.is_empty()).then(|| active.to_string()),
                    None,
                )
            } else {
                (
                    "validity",
                    grant.policy_version.clone(),
                    None,
                    grant.valid_until.map(|until| until.to_rfc3339()),
                )
            };
            affected.push(AffectedSubjectView {
                subject: subject.to_string(),
                what: what.into(),
                declared,
                active: active_version,
                lapsed_at,
            });
        } else {
            reused += 1;
        }
    }
    (affected, reused)
}

/// The work of a reevaluation: the explained selection, then the
/// reactor's own selective pass. The selection says which subjects of
/// THIS repository are affected and why; the pass is the cycle's own
/// deployment-wide sweep, bounded, and its counters travel apart from
/// the selection's.
async fn run_reevaluation(
    state: &AppState,
    account: &str,
    repository: &str,
) -> Result<serde_json::Value, crate::operations::OperationFailure> {
    let ledger = state
        .trust_ledger
        .clone()
        .ok_or_else(|| crate::operations::OperationFailure {
            reason: "the book of concessions is not wired in this deployment".into(),
            retryable: None,
        })?;
    let plane = state
        .trust_plane
        .clone()
        .ok_or_else(|| crate::operations::OperationFailure {
            reason: "the trust plane is not wired in this deployment".into(),
            retryable: None,
        })?;
    let reactor = state
        .reactor
        .clone()
        .ok_or_else(|| crate::operations::OperationFailure {
            reason: "the reactive cycle is not wired in this deployment".into(),
            retryable: None,
        })?;
    let grants = ledger
        .grants_of(account, repository)
        .await
        .map_err(|error| crate::operations::OperationFailure {
            reason: format!("the concessions of the repository could not be read: {error}"),
            retryable: Some(true),
        })?;
    let active = plane
        .active_policy_version_for(account)
        .await
        .unwrap_or_default();
    let now = chrono::Utc::now();

    // The selection: a subject is affected when the version it declared
    // is no longer the active one, or when the validity it carried
    // lapsed. Everything else is REUSED: its analysis is still current.
    let (affected, reused) = the_selection(&grants, &active, now);

    // The effect: the cycle's own selective pass. It says the same
    // intents the cycle always says for the affected subjects, through
    // the same durable outbox -- a restart retakes what it left behind.
    let counters = reactor.sweep_stale_grants(now).await.map_err(|error| {
        crate::operations::OperationFailure {
            reason: format!("the selective pass could not run: {error}"),
            retryable: Some(true),
        }
    })?;
    Ok(serde_json::to_value(ReevaluationResultView {
        repository: repository.to_string(),
        criterion: "of this repository: the concessions whose declared version is no longer the active one, and the ones whose validity lapsed; the rest of the repository is reused. The effect is the deployment's own bounded sweep, which may name concessions beyond this repository".into(),
        affected,
        reused,
        effect: ReevaluationEffectView {
            expired_reevaluated: counters.expired_reevaluated,
            superseded_reevaluated: counters.superseded_reevaluated,
            regenerated: counters.regenerated,
            already_said: counters.already_said,
        },
    })
    .map_err(|error| crate::operations::OperationFailure {
        reason: error.to_string(),
        retryable: Some(false),
    })?)
}

/// `GET /api/v1/operations/{id}`
#[utoipa::path(
    get,
    path = "/api/v1/operations/{id}",
    operation_id = "operations_show",
    tag = "reactions",
    summary = "Consultar una operación por su identidad durable",
    description = "Requiere Bearer verificado y el permiso de la superficie administrativa sobre la ruta. Responde con la operación que la identidad nombra: su estado (accepted, running, completed, failed, interrupted), su resultado tipado y la retención declarada. La consulta es de la cuenta del principal verificado: la operación de otra cuenta es la MISMA ausencia que una que no existe. Una operación que el reinicio dejó a medias se lee `interrupted`, nunca como un éxito ni como un fallo.",
    security(("bearer_auth" = [])),
    params(("id" = String, Path, description = "La identidad durable de la operación.")),
    responses(
        (status = 200, description = "La operación, con su estado, su resultado y su retención declarada.", body = crate::operations::OperationView, content_type = "application/json"),
        (status = 401, description = "Credencial ausente o inválida: la puerta administrativa de la ruta la produce antes de que el handler decida nada; texto plano.", body = String, content_type = "text/plain; charset=utf-8"),
        (status = 404, description = "La operación no existe, ya expiró su retención, o pertenece a otra cuenta: la ausencia es indistinguible; texto plano.", body = String, content_type = "text/plain; charset=utf-8"),
        (status = 501, description = "El registro de operaciones no está cableado en este deployment; objeto JSON con error y estado.", body = ReactionsErrorBody, content_type = "application/json"),
        (status = 503, description = "El registro de operaciones no se pudo leer; el detalle va al registro, no al cliente; objeto JSON con error y estado.", body = ReactionsErrorBody, content_type = "application/json")
    )
)]
pub async fn operations_show(
    State(state): State<AppState>,
    Extension(context): Extension<VerifiedContext>,
    axum::extract::Path(id): axum::extract::Path<String>,
) -> Result<Json<OperationView>, ReactionsApiError> {
    let Some(authority) = state.operations.clone() else {
        return Err(ReactionsApiError {
            status: StatusCode::NOT_IMPLEMENTED,
            message: "the operations registry is not wired in this deployment",
        });
    };
    crate::handlers::storage_tiering::resume_operations(&state).await;
    let account = context.account().as_str().to_string();
    let record = authority.read(&id).await.map_err(|error| {
        tracing::warn!(%error, "the operation could not be read");
        ReactionsApiError {
            status: StatusCode::SERVICE_UNAVAILABLE,
            message: "the operation is not available",
        }
    })?;
    // The account filter: the operation of another account is the same
    // absence as one that does not exist.
    match record {
        Some(record) if record.account == account => Ok(Json(OperationView::of(&record))),
        _ => Err(ReactionsApiError {
            status: StatusCode::NOT_FOUND,
            message: "the operation does not exist in this account",
        }),
    }
}

/// The work a retaken operation runs, by kind: the recovery pass of the
/// registry calls this for every row a restart left behind. A kind this
/// deployment cannot retake answers nothing, and the row stays declared.
pub(crate) fn resume_work_of(
    state: &AppState,
    record: &crate::operations::OperationRecord,
) -> Option<crate::operations::OperationWork> {
    let state = state.clone();
    let account = record.account.clone();
    match record.kind {
        OperationKind::Reevaluation => {
            let repository = record
                .payload
                .get("repository")
                .and_then(|value| value.as_str())?
                .to_string();
            Some(Box::pin(async move {
                run_reevaluation(&state, &account, &repository).await
            }))
        }
        OperationKind::Placement => {
            let body: crate::handlers::storage_tiering::PlacementBody =
                serde_json::from_value(record.payload.clone()).ok()?;
            let repository = body.repository.clone();
            let plan_id = body.plan.clone();
            let plan_version = body.plan_version;
            Some(Box::pin(async move {
                // The plan the retaken placement confirms is read again,
                // asynchronously: a plan the registry does not hold
                // anymore stops the retake and the row stays declared.
                let Some(authority) = state.operations.clone() else {
                    return Err(crate::operations::OperationFailure {
                        reason: "the operations registry is not wired".into(),
                        retryable: None,
                    });
                };
                let plan_record = authority
                    .read(&plan_id)
                    .await
                    .map_err(|error| crate::operations::OperationFailure {
                        reason: format!("the plan could not be read: {error}"),
                        retryable: Some(true),
                    })?
                    .filter(|record| {
                        record.kind == OperationKind::TieringPlan
                            && record.state == crate::operations::OperationState::Completed
                            && record.account == account
                    })
                    .ok_or(crate::operations::OperationFailure {
                        reason: "the plan of the retaken placement is gone".into(),
                        retryable: Some(false),
                    })?;
                let plan_result: crate::operations::PlanResultView =
                    serde_json::from_value(plan_record.result.ok_or(
                        crate::operations::OperationFailure {
                            reason: "the plan of the retaken placement carries no result".into(),
                            retryable: Some(false),
                        },
                    )?)
                    .map_err(|_| crate::operations::OperationFailure {
                        reason: "the plan result does not parse".into(),
                        retryable: Some(false),
                    })?;
                crate::handlers::storage_tiering::judge_and_run_placement(
                    &state,
                    &account,
                    &repository,
                    &plan_id,
                    plan_version,
                    plan_result,
                )
                .await
            }))
        }
        OperationKind::TieringPlan => {
            // The plan is a judgment: a retaken one re-judges against
            // the facts it named, in the account its row carries.
            let body: crate::handlers::storage_tiering::PlanBody =
                serde_json::from_value(record.payload.clone()).ok()?;
            let decisions: Vec<(hodei_evidence::ContentDigest, String)> = body
                .decisions
                .iter()
                .filter_map(|decision| {
                    Some((
                        crate::handlers::storage_tiering::parse_digest(&decision.digest)?,
                        decision.tier.clone(),
                    ))
                })
                .collect();
            let repository = body.repository.clone();
            let decided_by = body.decided_by.clone();
            Some(Box::pin(async move {
                crate::handlers::storage_tiering::judge_plan(
                    &state,
                    &account,
                    &repository,
                    &decisions,
                    &decided_by,
                )
                .await
            }))
        }
    }
}

#[cfg(test)]
mod selection_tests {
    use super::the_selection;
    use hodei_catalog::TrustGrant;

    /// A grant of the laboratory, with the validity contract the reactor
    /// writes.
    fn grant(
        subject: &str,
        policy_version: Option<&str>,
        valid_until: Option<chrono::DateTime<chrono::Utc>>,
    ) -> TrustGrant {
        TrustGrant {
            account: "acme".to_string(),
            repository: "repo".to_string(),
            digest: hodei_evidence::ContentDigest::of_bytes(b"aa"),
            decision_id: "decision".to_string(),
            actor: "reactor".to_string(),
            granted_at: chrono::Utc::now(),
            revoked_at: None,
            revoked_by: None,
            revoke_reason: None,
            subject: Some(subject.to_string()),
            policy_version: policy_version.map(str::to_string),
            capsule_hash: None,
            risk_version: None,
            valid_until,
        }
    }

    const NOW: chrono::DateTime<chrono::Utc> =
        chrono::DateTime::from_timestamp(1_800_000_000, 0).expect("the now");

    /// The version the deployment runs now.
    const ACTIVE: &str = "v2";

    /// Only the subjects whose declared version is no longer the active
    /// one are affected, with the reason that names both versions; the
    /// ones that declare the active version are reused.
    #[test]
    fn a_version_that_moved_under_a_subject_affects_only_it() {
        let grants = [
            grant(
                "hrn:hodei:artifacts:eu:acme:artifact/old",
                Some("v1"),
                Some(NOW + chrono::Duration::days(30)),
            ),
            grant(
                "hrn:hodei:artifacts:eu:acme:artifact/current",
                Some("v2"),
                Some(NOW + chrono::Duration::days(30)),
            ),
        ];
        let (affected, reused) = the_selection(&grants, ACTIVE, NOW);
        assert_eq!(affected.len(), 1, "only the subject that declared v1");
        assert_eq!(
            affected[0].subject,
            "hrn:hodei:artifacts:eu:acme:artifact/old"
        );
        assert_eq!(affected[0].what, "policy_version");
        assert_eq!(affected[0].declared.as_deref(), Some("v1"));
        assert_eq!(affected[0].active.as_deref(), Some("v2"));
        assert_eq!(
            reused, 1,
            "the subject that declares the active version is reused"
        );
    }

    /// A lapsed validity affects its subject, with the instant it ended;
    /// the ones that hold are reused.
    #[test]
    fn a_lapsed_validity_affects_only_its_subject() {
        let grants = [
            grant(
                "hrn:hodei:artifacts:eu:acme:artifact/lapsed",
                Some("v2"),
                Some(NOW - chrono::Duration::days(1)),
            ),
            grant(
                "hrn:hodei:artifacts:eu:acme:artifact/valid",
                Some("v2"),
                Some(NOW + chrono::Duration::days(1)),
            ),
        ];
        let (affected, reused) = the_selection(&grants, ACTIVE, NOW);
        assert_eq!(affected.len(), 1);
        assert_eq!(
            affected[0].subject,
            "hrn:hodei:artifacts:eu:acme:artifact/lapsed"
        );
        assert_eq!(affected[0].what, "validity");
        assert!(affected[0].lapsed_at.is_some());
        assert_eq!(reused, 1);
    }

    /// A subject that is affected twice (drift and lapse) is named once,
    /// and a subject nobody declared (a grant without a canonical HRN)
    /// is not touched: what the cycle cannot name, the selection does
    /// not invent.
    #[test]
    fn a_subject_is_named_once_and_the_undeclared_are_skipped() {
        let mut drifted = grant(
            "hrn:hodei:artifacts:eu:acme:artifact/both",
            Some("v1"),
            Some(NOW - chrono::Duration::days(1)),
        );
        let mut lapsed = drifted.clone();
        drifted.repository = "repo".to_string();
        lapsed.policy_version = Some("v2".to_string());
        let grants = [
            drifted,
            lapsed,
            grant(
                "not-an-hrn",
                Some("v1"),
                Some(NOW - chrono::Duration::days(1)),
            ),
        ];
        let (affected, _reused) = the_selection(&grants, ACTIVE, NOW);
        assert_eq!(affected.len(), 1, "the same subject is named once");
        assert_eq!(
            affected[0].what, "policy_version",
            "the drift is named before the lapse"
        );
    }

    /// An empty active version (the deployment could not answer) is NOT
    /// a drift for anybody: a version nobody runs now cannot move under
    /// a declaration.
    #[test]
    fn an_unreadable_active_version_is_not_a_drift() {
        let grants = [grant(
            "hrn:hodei:artifacts:eu:acme:artifact/a",
            Some("v1"),
            Some(NOW + chrono::Duration::days(30)),
        )];
        let (affected, reused) = the_selection(&grants, "", NOW);
        assert!(
            affected.is_empty(),
            "nobody drifted: the active version could not be read"
        );
        assert_eq!(reused, 1);
    }
}
