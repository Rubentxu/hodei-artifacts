//! The durable audit history and the state of its source, read by their owner.
//!
//! Two reads, one store: the outbox the catalog writes inside its
//! transactions and the delivery worker drains. This surface reads that
//! same handle; it never reads the diagnostic sink, so what it answers
//! is the durable history and not a log line that happened to survive.
//!
//! # Whose history, and whose it is not
//!
//! The account is the verified principal's, always: there is no
//! parameter to name another account, and the tenant is a condition of
//! the store read itself, so an event of another account is not
//! filtered out of an answer after the fact — it is never selected.
//! What a caller cannot see, this surface does not confirm exists.
//!
//! # Authorization within the account (HSP-498)
//!
//! Tenant scoping is not the whole contract. In the least-privilege
//! profile — a Cedar bundle wired — this read also requires a permit
//! for the `Investigate` action on the synthetic account resource
//! `hrn:hodei:artifacts:global:{account}:artifact/audit-history`,
//! decided before the outbox is consulted, so two identities of the
//! same account can receive different answers; a deny and an
//! indeterminate evaluation both refuse with 403. Without a wired
//! bundle the read keeps the tenant contract above — every verified
//! identity of the account reads — which is the declared default of
//! that profile, not a silent fallback (see
//! `knowledge::authorize_observability_read`): wiring a bundle is the
//! transition for existing deployments, and the permit above is the
//! grant to add to it. This gate was never about leakage between
//! accounts: the tenant condition already prevents that, in both
//! profiles.
//!
//! # States are read as they are
//!
//! An entry is `pending`, `claimed` or `delivered`, exactly the state
//! the outbox holds. A claimed event is being carried; it is not
//! delivered, and no verdict of a delivery round — least of all the
//! transient one in which the sink said yes and the mark could not be
//! written — is ever presented here as a stored state. The attempts
//! and the last error travel with the entry, so a failure stays
//! inspectable.
//!
//! # What is declared instead of invented
//!
//! The outbox applies no retention: nothing is purged, and the answer
//! says so (`retention`) instead of promising an expiry nobody
//! enforces. The sources read says the same about its signals: the
//! audit queue is counted for real, but no producer stamps a heartbeat
//! or a checkpoint yet, so those fields are `null` — unknown declared,
//! never a healthy zero.

use axum::{
    Json,
    extract::{Query, State},
    http::{HeaderMap, StatusCode, header},
    response::{IntoResponse, Response},
};
use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use chrono::{DateTime, SecondsFormat, Utc};
use hodei_audit::AuditEntry;
use hodei_audit::outbox::HistoryCursor;

use kernel::Hrn;

use crate::app_state::AppState;
use crate::handlers::knowledge::{ObservabilityReadAuthorization, authorize_observability_read};
use crate::handlers::{Authentication, error_body, the_context};

/// The page size when the caller does not name one.
const DEFAULT_LIMIT: usize = 50;
/// The most entries one page may carry, however much is asked for.
const MAX_LIMIT: usize = 100;

/// What can fail in an audit read.
#[derive(Debug)]
pub enum AuditApiError {
    /// The request could not be authenticated.
    Unauthorized,
    /// The request was not coherent.
    BadRequest(String),
    /// The principal is authenticated and of the account, but Cedar
    /// did not permit this read (deny, or a decision that could not
    /// be taken): in the least-privilege profile only a permit
    /// reads. In tenant mode this answer is unreachable.
    Forbidden,
    /// The durable outbox is not wired, or it could not answer.
    Unavailable,
}

impl IntoResponse for AuditApiError {
    fn into_response(self) -> Response {
        let (status, body) = match self {
            Self::Unauthorized => (
                StatusCode::UNAUTHORIZED,
                error_body("unauthenticated", "unauthorized"),
            ),
            Self::BadRequest(reason) => (StatusCode::BAD_REQUEST, error_body("invalid", &reason)),
            Self::Forbidden => (
                StatusCode::FORBIDDEN,
                error_body("permission", "the principal may not read the audit history"),
            ),
            Self::Unavailable => (
                StatusCode::SERVICE_UNAVAILABLE,
                error_body("unavailable", "the audit history is not available"),
            ),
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

impl From<Authentication> for AuditApiError {
    fn from(error: Authentication) -> Self {
        match error {
            Authentication::Unauthorized => Self::Unauthorized,
            Authentication::Unavailable => Self::Unavailable,
        }
    }
}

/// How the page of the history is asked for.
#[derive(Debug, serde::Deserialize, utoipa::IntoParams)]
pub struct AuditEventsQuery {
    /// How many entries at most. Default 50, capped at 100; zero is refused.
    #[serde(default)]
    pub limit: Option<usize>,
    /// The opaque continuation of a previous page: bring back the
    /// `next_cursor` of the page before and the walk continues where
    /// it ended. A cursor that does not decode is refused, never
    /// silently restarted from the top.
    #[serde(default)]
    pub cursor: Option<String>,
}

/// One stated event, with the state the outbox holds for it.
#[derive(Debug, serde::Serialize, utoipa::ToSchema)]
pub struct AuditEventView {
    /// The identifier of the event: its idempotency key.
    pub event_id: String,
    /// Who acted: the actor the event states.
    pub actor: String,
    /// The account the event belongs to: always the caller's own.
    pub tenant: String,
    /// The correlation of the request that caused it.
    pub correlation_id: String,
    /// When it occurred, RFC 3339.
    pub occurred_at: String,
    /// What was done.
    pub action: String,
    /// On what it was done.
    pub resource: String,
    /// The digest of the content, when the operation dealt with content.
    #[schema(required = true)]
    pub digest: Option<String>,
    /// How the operation ended: `allowed`, `denied`, `conflict` or `failed`.
    pub result: String,
    /// The delivery state the outbox holds: `pending`, `claimed` or
    /// `delivered`. `claimed` means a worker is carrying it; it is
    /// never presented as delivered.
    pub delivery_state: String,
    /// How many deliveries were attempted and returned to the market.
    pub attempts: u32,
    /// Why the last attempt did not deliver, when it did not.
    #[schema(required = true)]
    pub last_error: Option<String>,
    /// When the sink said it was delivered and the mark was written.
    #[schema(required = true)]
    pub delivered_at: Option<String>,
}

impl From<&AuditEntry> for AuditEventView {
    fn from(entry: &AuditEntry) -> Self {
        let event = &entry.event;
        Self {
            event_id: event.event_id.clone(),
            actor: event.context.actor.clone(),
            tenant: event.context.tenant.clone(),
            correlation_id: event.context.correlation_id.clone(),
            occurred_at: event.timestamp.to_rfc3339_opts(SecondsFormat::Millis, true),
            action: event.action.clone(),
            resource: event.resource.clone(),
            digest: event.digest.clone(),
            result: event.result.to_string(),
            delivery_state: entry.state.as_str().to_string(),
            attempts: entry.attempts,
            last_error: entry.last_error.clone(),
            delivered_at: entry
                .delivered_at
                .map(|at| at.to_rfc3339_opts(SecondsFormat::Millis, true)),
        }
    }
}

/// One page of the caller's durable history.
#[derive(Debug, serde::Serialize, utoipa::ToSchema)]
pub struct AuditEventsPage {
    /// The entries of the page, newest first.
    pub events: Vec<AuditEventView>,
    /// The continuation of the walk, when the history continues past
    /// this page; `null` when it does not.
    #[schema(required = true)]
    pub next_cursor: Option<String>,
    /// What this page is: the durable outbox history. The diagnostic
    /// best-effort trail of the HTTP surface is not in it and is never
    /// presented as history.
    pub coverage: &'static str,
    /// The retention the outbox applies: none. Entries are not purged;
    /// the absence is declared, not an expiry invented.
    pub retention: &'static str,
}

/// `GET /api/v1/audit/events`
///
/// The durable history of the caller's own account: every event the
/// catalog stated in its outbox for that account, newest first, with
/// the state the outbox holds for each. The account comes from the
/// verified credential and there is no parameter to name another one.
/// Diagnostic best-effort events are not part of this history.
#[utoipa::path(
    get,
    path = "/api/v1/audit/events",
    tag = "audit",
    summary = "Consultar el historial durable de auditoría de la cuenta del solicitante",
    description = "Requiere una credencial Bearer verificada; la cuenta procede del principal verificado y no hay parámetro para nombrar otra. Autorización dentro de la cuenta: con un bundle Cedar cableado (perfil de mínimo privilegio) exige además el permiso `Investigate` del servicio Artifacts sobre el recurso sintético de la cuenta `hrn:hodei:artifacts:global:{cuenta}:artifact/audit-history`, resuelto antes de consultar el outbox —denegación o decisión indeterminada: 403, y dos identidades de la misma cuenta pueden recibir respuestas distintas—; sin bundle cableado rige el modo tenant (solo autenticación y alcance de cuenta: cualquier identidad verificada de la cuenta lee), que es el comportamiento por defecto declarado de ese perfil: cablear un bundle es la transición, y ese permiso es el grant que hay que añadir. Lee el outbox durable que el catálogo escribe en su transacción (no el rastro diagnóstico best-effort de la superficie HTTP): cada entrada con su estado real (`pending`, `claimed` o `delivered`; claimed jamás se presenta como entregado), intentos y último error. La paginación es por cursor opaco, de más nuevo a más viejo, acotada a 100 por página, sin repetir ni saltar entradas aunque muchas compartan el mismo instante: el grupo del instante del borde se lee entero antes de cortar, y un grupo mayor que la cota declarada de 10000 se rechaza en vez de caminarlo saltando filas. La retención declarada es ninguna: el outbox no purga.",
    security(("bearer_auth" = [])),
    params(AuditEventsQuery),
    responses(
        (status = 200, description = "La página del historial durable de la cuenta del solicitante, de más nuevo a más viejo, con el cursor siguiente cuando la historia continúa.", body = AuditEventsPage, content_type = "application/json"),
        (status = 400, description = "El límite pedido es cero o el cursor no decodifica como continuación de este historial; texto plano de la superficie compartida.", body = String, content_type = "text/plain; charset=utf-8"),
        (status = 401, description = "Credencial ausente o inválida; texto plano de la superficie compartida.", body = String, content_type = "text/plain; charset=utf-8", headers(("WWW-Authenticate" = String, description = "Bearer"))),
        (status = 403, description = "Con bundle Cedar cableado, el permiso `Investigate` sobre el recurso sintético de auditoría de la cuenta no fue concedido (denegación o decisión indeterminada), resuelto antes de consultar el outbox; en modo tenant sin bundle esta respuesta no se produce; texto plano de la superficie compartida.", body = String, content_type = "text/plain; charset=utf-8"),
        (status = 503, description = "El outbox durable no está cableado en este deployment o el almacén no respondió; texto plano de la superficie compartida.", body = String, content_type = "text/plain; charset=utf-8")
    )
)]
pub async fn list_audit_events(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(query): Query<AuditEventsQuery>,
) -> Result<Json<AuditEventsPage>, AuditApiError> {
    let context = the_context(&state, &headers).await?;
    // Authorization within the account (HSP-498) is decided before
    // the outbox is touched: in the least-privilege profile only a
    // permit for `Investigate` on this account's synthetic audit
    // resource reads; tenant mode keeps the contract above.
    let audit_resource = Hrn::with_region(
        "hodei".to_string(),
        "artifacts".to_string(),
        "global".to_string(),
        context.account().as_str().to_string(),
        "artifact".to_string(),
        "audit-history".to_string(),
    );
    if authorize_observability_read(
        &state,
        &context,
        crate::actions::investigate(),
        &audit_resource,
    ) == ObservabilityReadAuthorization::Refused
    {
        return Err(AuditApiError::Forbidden);
    }
    let outbox = state
        .audit_outbox
        .as_ref()
        .ok_or(AuditApiError::Unavailable)?;
    let limit = match query.limit {
        None => DEFAULT_LIMIT,
        Some(0) => {
            return Err(AuditApiError::BadRequest(
                "the limit must be positive".to_string(),
            ));
        }
        Some(asked) => asked.min(MAX_LIMIT),
    };
    let after = match query.cursor.as_deref() {
        None => None,
        Some(cursor) => Some(decode_cursor(cursor)?),
    };
    let page = outbox
        .history(context.account().as_str(), after, limit)
        .await
        .map_err(|_| AuditApiError::Unavailable)?;
    let next_cursor = if page.has_more {
        page.entries
            .last()
            .map(|entry| encode_cursor(&entry.event.event_id, entry.event.timestamp))
    } else {
        None
    };
    Ok(Json(AuditEventsPage {
        events: page.entries.iter().map(AuditEventView::from).collect(),
        next_cursor,
        coverage: "durable_outbox",
        retention: "none_applied",
    }))
}

/// One source of the deployment's audit delivery, with the signals
/// that exist for it and `null` for the ones nobody stamps yet.
#[derive(Debug, serde::Serialize, utoipa::ToSchema)]
pub struct AuditSourceView {
    /// The name of the source.
    pub name: &'static str,
    /// What the numbers count: the whole deployment's queue, said as
    /// counts only — no entry and no payload of any account travels.
    pub scope: &'static str,
    /// The last heartbeat of the source. No producer stamps one yet:
    /// always `null`, unknown declared instead of a healthy instant.
    #[schema(required = true)]
    pub heartbeat_at: Option<String>,
    /// The last checkpoint of the source. No producer stamps one yet:
    /// always `null`, unknown declared instead of a healthy mark.
    #[schema(required = true)]
    pub checkpoint: Option<String>,
    /// The age in seconds of the oldest waiting event, from the real
    /// queue. `null` when nothing waits: an empty queue has no lag,
    /// and a missing frontier is not a zero.
    #[schema(required = true)]
    pub lag_secs: Option<i64>,
    /// How many events are waiting now, counted by the store.
    pub waiting: u64,
    /// The largest attempt count among the waiting events.
    pub max_attempts: u32,
    /// `observed` when the queue answered; the heartbeat and the
    /// checkpoint above stay `unknown` either way until a producer
    /// stamps them.
    pub status: &'static str,
}

/// The state of the audit source, for the caller who operates.
#[derive(Debug, serde::Serialize, utoipa::ToSchema)]
pub struct AuditSourcesView {
    /// The sources there are to state, each with its real signals and
    /// its declared unknowns.
    pub sources: Vec<AuditSourceView>,
}

/// `GET /api/v1/observability/sources`
///
/// The audit delivery source as it is: the queue counted by the store
/// (waiting, oldest waiting age, worst attempts) and, for the signals
/// no producer stamps yet — heartbeat and checkpoint — `null`,
/// unknown declared. An empty queue reads as a real zero waiting and
/// a `null` lag, never as a lag of zero.
///
/// These are counts of the **whole deployment**, not of one account:
/// any verified principal who could read them would learn the queue
/// of every account. The route therefore lives on the administrative
/// surface, behind the same gate as the process metrics and the
/// operation consultation (the configuration switch, the credential
/// and the `AccessAdminApi` Cedar decision on the route's resource),
/// and this handler asks for nothing of its own: the gate already
/// proved who is calling and that it may operate the deployment.
#[utoipa::path(
    get,
    path = "/api/v1/observability/sources",
    tag = "observability",
    summary = "Consultar el estado de la fuente de auditoría",
    description = "Requiere la superficie administrativa habilitada, una credencial Bearer verificada y el permiso Cedar de la ruta sobre su recurso administrativo. Lee la cola real del outbox durable: eventos en espera, edad del más viejo (el lag) y peor número de intentos, como conteos del deployment sin ninguna entrada. Heartbeat y checkpoint no tienen productor todavía: se declaran `null` (desconocido), nunca como señal sana. Sin eventos en espera el lag es `null` y el conteo es el cero real de la cola vacía.",
    security(("bearer_auth" = [])),
    responses(
        (status = 200, description = "La fuente de auditoría con su lag real desde la cola del outbox y heartbeat/checkpoint declarados desconocidos.", body = AuditSourcesView, content_type = "application/json"),
        (status = 401, description = "Credencial ausente o inválida: la puerta administrativa de la ruta la produce antes de que el handler decida nada; texto plano.", body = String, content_type = "text/plain; charset=utf-8", headers(("WWW-Authenticate" = String, description = "Bearer"))),
        (status = 403, description = "La superficie administrativa está deshabilitada, no tiene autenticador/autorizador configurados, o el permiso Cedar de la ruta no fue concedido; texto plano de la puerta administrativa.", body = String, content_type = "text/plain; charset=utf-8"),
        (status = 503, description = "El outbox durable no está cableado en este deployment o el almacén no respondió; texto plano de la superficie compartida.", body = String, content_type = "text/plain; charset=utf-8")
    )
)]
pub async fn list_audit_sources(
    State(state): State<AppState>,
) -> Result<Json<AuditSourcesView>, AuditApiError> {
    let outbox = state
        .audit_outbox
        .as_ref()
        .ok_or(AuditApiError::Unavailable)?;
    let queue = outbox
        .queue(Utc::now())
        .await
        .map_err(|_| AuditApiError::Unavailable)?;
    Ok(Json(AuditSourcesView {
        sources: vec![AuditSourceView {
            name: "audit_delivery",
            scope: "deployment",
            heartbeat_at: None,
            checkpoint: None,
            lag_secs: queue.oldest_waiting_secs,
            waiting: queue.waiting,
            max_attempts: queue.max_attempts,
            status: "observed",
        }],
    }))
}

/// The opaque continuation: the instant and the identifier of the last
/// entry of a page, base64url without padding. Opaque to the caller —
/// it carries no account, and bringing one back only continues the
/// walk of the caller's own history.
///
/// The instant travels at the **full precision of the port timestamp**
/// (nanoseconds, behind the `n` marker that names the unit): rounding
/// it to milliseconds here would name a different instant than the
/// entry holds, and every entry between that millisecond and the real
/// instant would fall out of the walk — skipped, never repeated.
fn encode_cursor(event_id: &str, occurred_at: DateTime<Utc>) -> String {
    let nanos = occurred_at
        .timestamp_nanos_opt()
        .unwrap_or_else(|| occurred_at.timestamp_millis().saturating_mul(1_000_000));
    let plain = format!("n{nanos}|{event_id}");
    URL_SAFE_NO_PAD.encode(plain.as_bytes())
}

/// A continuation that does not decode, or decodes to something that
/// is not an instant and an identifier, is refused: restarting the
/// walk in silence would present the first page as the continuation.
fn decode_cursor(cursor: &str) -> Result<HistoryCursor, AuditApiError> {
    let refuse =
        || AuditApiError::BadRequest("the cursor does not continue this history".to_string());
    let plain = URL_SAFE_NO_PAD.decode(cursor).map_err(|_| refuse())?;
    let text = String::from_utf8(plain).map_err(|_| refuse())?;
    let (nanos, event_id) = text.split_once('|').ok_or_else(refuse)?;
    let nanos: i64 = nanos
        .strip_prefix('n')
        .ok_or_else(refuse)?
        .parse()
        .map_err(|_| refuse())?;
    let occurred_at = DateTime::from_timestamp(
        nanos.div_euclid(1_000_000_000),
        u32::try_from(nanos.rem_euclid(1_000_000_000)).map_err(|_| refuse())?,
    )
    .ok_or_else(refuse)?;
    if event_id.is_empty() {
        return Err(refuse());
    }
    Ok(HistoryCursor {
        occurred_at,
        event_id: event_id.to_string(),
    })
}
