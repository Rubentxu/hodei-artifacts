//! Registered artifact transfer use, read by its owner.
//!
//! The producer already exists: the raw download route records, per
//! account, repository, digest and hourly window, the transfers this
//! server process emitted (`UsageObservations` in `crate::tiering`),
//! and the tiering advice cites a summary of the same registry. This
//! surface only publishes that registry for the caller's own triple:
//! it adds no counter, changes no retention and invents no traversal
//! of the registry map, which stays private.
//!
//! # Whose use, and whose it is not
//!
//! The account is the verified principal's, always, exactly like the
//! account usage ledger and the audit history beside this route: there
//! is no parameter to name another account, and the snapshot is read
//! for the exact (account, repository, digest) triple, so the use of
//! another account is never selected — not even filtered out after
//! the fact. A caller with no observations for its triple reads an
//! honest empty: no windows, zero totals, and the coverage below
//! declared all the same. Absence in this process is not proof that
//! nothing happened anywhere.
//!
//! # Authorization within the account (HSP-498, HSP-508)
//!
//! Tenant scoping is not the whole contract. In the least-privilege
//! profile — a Cedar bundle wired — this read also requires a permit
//! for the `ReadRepository` action on the catalog repository: the
//! descriptor resolved for the caller's account supplies the decided
//! resource — its real HRN, region included — together with its
//! trusted `namespace` and `tags` scope, the same identity every
//! other repository decision sees. The registry stays keyed without
//! a region; only the authorization identity is the catalog one, so
//! a grant by HRN and a policy by namespace/tags decide this read
//! the same way they decide the rest of the catalog. The decision
//! is taken before the registry snapshot, so two identities of the
//! same account can receive different answers; a deny, an
//! indeterminate evaluation, and a repository the catalog cannot
//! resolve for this account (no trusted identity to permit on) all
//! refuse with 403. Without a wired bundle the read keeps the
//! tenant contract above — every verified identity of the account
//! reads — which is the declared default of that profile, not a
//! silent fallback (see `knowledge::authorize_repository_usage_read`):
//! wiring a bundle is the transition for existing deployments, and
//! the permit above is the grant to add to it. Transition note
//! (HSP-508): this read formerly decided on a synthetic region-less
//! HRN (`...:global:{account}:repository/{repository}`); grants
//! written against that identity no longer permit here — re-grant
//! on the repository HRN or on its scope. This gate was never about
//! leakage between accounts: the exact-triple read already prevents
//! that, in both profiles.
//!
//! # What the counters are, and are not
//!
//! `authorized` counts download authorizations the raw route granted;
//! `started`, `completed`, `failed` and `cancelled` count what the
//! server then did with the body, and are exposed apart from
//! `authorized`, never summed with it: authorization is not delivery.
//! `completed` means the server emitted the whole body — never that a
//! client received it or installed it. A `HEAD` adds `heads` and the
//! last-access instant, never a start. A transfer that crosses the
//! hour splits its counters across the windows it touches, because
//! each counter is stamped in the window of the poll that moved it.
//!
//! # Coverage, declared with the producer's own limits
//!
//! The registry is partial by construction (see `limitations`): one
//! process, the raw route only, volatile 24h retention, and a silent
//! discard at the registry bound that this surface inherits and does
//! not fix. Nothing here dresses the numbers up as a deployment-wide
//! measurement.

use axum::{
    Json,
    extract::{Query, State},
    http::{HeaderMap, StatusCode, header},
    response::{IntoResponse, Response},
};

use crate::app_state::AppState;
use crate::handlers::knowledge::{ObservabilityReadAuthorization, authorize_repository_usage_read};
use crate::handlers::storage_tiering::parse_digest;
use crate::handlers::{Authentication, error_body, the_context};
use crate::tiering::{USAGE_MAX_WINDOWS, USAGE_RETENTION_SECS, USAGE_WINDOW_SECS, UsageWindow};

/// The producer's coverage literal for a non-empty summary
/// (`tiering::summarize_usage`), quoted verbatim: the same words the
/// tiering advice already answers with.
const COVERAGE: &str = "partial; one process/repository asset route; loss or restart possible";

/// The producer's completion literal (`tiering::summarize_usage`):
/// completion is the server body, never the client's receipt.
const COMPLETION: &str = "server body only";

/// What can fail in an artifact-use read.
#[derive(Debug)]
pub enum ArtifactUsageApiError {
    /// The request could not be authenticated.
    Unauthorized,
    /// The request was not coherent: repository or digest missing or
    /// malformed.
    BadRequest(String),
    /// The principal is authenticated and of the account, but Cedar
    /// did not permit this read (deny, or a decision that could not
    /// be taken): in the least-privilege profile only a permit
    /// reads. In tenant mode this answer is unreachable.
    Forbidden,
    /// The credential verifier could not answer.
    Unavailable,
}

impl IntoResponse for ArtifactUsageApiError {
    fn into_response(self) -> Response {
        let (status, body) = match self {
            Self::Unauthorized => (
                StatusCode::UNAUTHORIZED,
                error_body("unauthenticated", "unauthorized"),
            ),
            Self::BadRequest(reason) => (StatusCode::BAD_REQUEST, error_body("invalid", &reason)),
            Self::Forbidden => (
                StatusCode::FORBIDDEN,
                error_body("permission", "the principal may not read the artifact usage"),
            ),
            Self::Unavailable => (
                StatusCode::SERVICE_UNAVAILABLE,
                error_body("unavailable", "the artifact usage is not available"),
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

impl From<Authentication> for ArtifactUsageApiError {
    fn from(error: Authentication) -> Self {
        match error {
            Authentication::Unauthorized => Self::Unauthorized,
            Authentication::Unavailable => Self::Unavailable,
        }
    }
}

/// The exact triple whose registered use is asked for. The account is
/// deliberately absent: it comes from the verified principal, and a
/// query naming another one cannot redirect the read.
#[derive(Debug, serde::Deserialize, utoipa::IntoParams)]
pub struct ArtifactUsageQuery {
    /// The repository of the triple. Required: absent or empty is a
    /// 400. It names no account and enumerates nothing — a repository
    /// without observations in this process answers empty, declared.
    #[serde(default)]
    pub repository: Option<String>,
    /// The digest of the triple, `sha256:<64 lowercase hex>`.
    /// Required: absent, empty or malformed is a 400.
    #[serde(default)]
    pub digest: Option<String>,
}

/// One hourly window of registered use, as the producer counted it.
#[derive(Debug, serde::Serialize, utoipa::ToSchema)]
pub struct ArtifactUsageWindowView {
    /// Start of the window, unix seconds, aligned to the hour.
    pub window_start: u64,
    /// Download authorizations granted in the window. Not deliveries:
    /// see `started`/`completed`/`failed`/`cancelled`.
    pub authorized: u64,
    /// `HEAD` requests served in the window.
    pub heads: u64,
    /// Transfers whose first body poll the server emitted.
    pub started: u64,
    /// Range requests answered in the window.
    pub ranges: u64,
    /// Transfers served wholly from the hot cache in the window.
    pub cache_hits: u64,
    /// Transfers served wholly from the underlying store.
    pub cache_misses: u64,
    /// Transfers served from both origins mixed.
    pub cache_mixed: u64,
    /// Transfers whose serving origin stayed unknown.
    pub cache_unknown: u64,
    /// Transfers whose whole body the server emitted. Never client
    /// receipt or installation.
    pub completed: u64,
    /// Transfers the server failed.
    pub failed: u64,
    /// Transfers the server dropped before emitting the whole body.
    pub cancelled: u64,
    /// Bytes the server emitted in the window, per emitted chunk.
    pub bytes_emitted: u64,
    /// Last access in the window, unix seconds: a successful `HEAD`
    /// or the first server-side body poll, never completion. `null`
    /// when the window holds only authorizations or failures before
    /// any access.
    #[schema(required = true)]
    pub last_access: Option<u64>,
}

impl From<&UsageWindow> for ArtifactUsageWindowView {
    fn from(window: &UsageWindow) -> Self {
        Self {
            window_start: window.window_start,
            authorized: window.authorized,
            heads: window.heads,
            started: window.started,
            ranges: window.ranges,
            cache_hits: window.cache_hits,
            cache_misses: window.cache_misses,
            cache_mixed: window.cache_mixed,
            cache_unknown: window.cache_unknown,
            completed: window.completed,
            failed: window.failed,
            cancelled: window.cancelled,
            bytes_emitted: window.bytes_emitted,
            last_access: window.last_access,
        }
    }
}

/// The counters of every returned window summed: the same window
/// fields without the window start, added with saturation exactly as
/// the producer's summary adds them. `authorized` is summed apart
/// from `started`/`completed`/`failed`/`cancelled`, never into them.
#[derive(Debug, serde::Serialize, utoipa::ToSchema)]
pub struct ArtifactUsageTotalsView {
    /// Download authorizations across the returned windows.
    pub authorized: u64,
    /// `HEAD` requests across the returned windows.
    pub heads: u64,
    /// Started transfers across the returned windows.
    pub started: u64,
    /// Range requests across the returned windows.
    pub ranges: u64,
    /// Hot-cache servings across the returned windows.
    pub cache_hits: u64,
    /// Underlying-store servings across the returned windows.
    pub cache_misses: u64,
    /// Mixed-origin servings across the returned windows.
    pub cache_mixed: u64,
    /// Unknown-origin servings across the returned windows.
    pub cache_unknown: u64,
    /// Completed transfers across the returned windows: whole body
    /// emitted by the server, never client receipt or installation.
    pub completed: u64,
    /// Failed transfers across the returned windows.
    pub failed: u64,
    /// Cancelled transfers across the returned windows.
    pub cancelled: u64,
    /// Bytes emitted across the returned windows.
    pub bytes_emitted: u64,
    /// Latest last-access across the returned windows, unix seconds;
    /// `null` when no window holds an access.
    #[schema(required = true)]
    pub last_access: Option<u64>,
}

impl ArtifactUsageTotalsView {
    fn of(windows: &[UsageWindow]) -> Self {
        let mut totals = Self {
            authorized: 0,
            heads: 0,
            started: 0,
            ranges: 0,
            cache_hits: 0,
            cache_misses: 0,
            cache_mixed: 0,
            cache_unknown: 0,
            completed: 0,
            failed: 0,
            cancelled: 0,
            bytes_emitted: 0,
            last_access: None,
        };
        for window in windows {
            totals.authorized = totals.authorized.saturating_add(window.authorized);
            totals.heads = totals.heads.saturating_add(window.heads);
            totals.started = totals.started.saturating_add(window.started);
            totals.ranges = totals.ranges.saturating_add(window.ranges);
            totals.cache_hits = totals.cache_hits.saturating_add(window.cache_hits);
            totals.cache_misses = totals.cache_misses.saturating_add(window.cache_misses);
            totals.cache_mixed = totals.cache_mixed.saturating_add(window.cache_mixed);
            totals.cache_unknown = totals.cache_unknown.saturating_add(window.cache_unknown);
            totals.completed = totals.completed.saturating_add(window.completed);
            totals.failed = totals.failed.saturating_add(window.failed);
            totals.cancelled = totals.cancelled.saturating_add(window.cancelled);
            totals.bytes_emitted = totals.bytes_emitted.saturating_add(window.bytes_emitted);
            totals.last_access = totals.last_access.max(window.last_access);
        }
        totals
    }
}

/// The registered use of one exact triple of the caller's account,
/// with the coverage of the registry declared beside the numbers.
#[derive(Debug, serde::Serialize, utoipa::ToSchema)]
pub struct ArtifactUsageView {
    /// The account taken from the verified principal, never from
    /// request parameters.
    pub account: String,
    /// The repository of the triple, as asked.
    pub repository: String,
    /// The digest of the triple, canonical `sha256:<64 hex>`.
    pub digest: String,
    /// The retained hourly windows of the triple, oldest first.
    pub windows: Vec<ArtifactUsageWindowView>,
    /// How many windows the answer carries.
    pub window_count: usize,
    /// The counters of the returned windows summed.
    pub totals: ArtifactUsageTotalsView,
    /// The length of one window in seconds.
    pub window_seconds: u64,
    /// The retention of the registry in seconds: volatile, in this
    /// process only.
    pub retention_seconds: u64,
    /// The coverage of the registry, in the producer's own literal:
    /// partial, one process and one asset route, losable to a restart.
    pub coverage: &'static str,
    /// What `completed` means, in the producer's own literal: the
    /// server body only — never client receipt or installation.
    pub completion: &'static str,
    /// The limits of the registry, declared one by one. Numbers are
    /// formatted from the producer's own bounds, so the declaration
    /// cannot drift from the registry it describes.
    pub limitations: Vec<String>,
}

/// The declared limits of the registry, each formatted from the
/// producer's bounds where it has one.
fn coverage_limitations() -> Vec<String> {
    vec![
        format!(
            "volatile retention of {USAGE_RETENTION_SECS}s (24h): windows older than the retention are dropped"
        ),
        format!(
            "silent discard at {USAGE_MAX_WINDOWS} windows: once the registry holds the bound, further observations are dropped without a signal; inherited producer limit, not fixed here"
        ),
        "one process only: a restart forgets the registry and other replicas keep their own".to_string(),
        "raw route only: other formats and routes are not observed here".to_string(),
        "a transfer crossing the hour splits its counters across the windows it touches".to_string(),
        "completion means the server emitted the whole body; never client receipt or installation".to_string(),
        "authorized counts download authorizations, apart from started, completed, failed and cancelled: authorization is not delivery".to_string(),
    ]
}

/// `GET /api/v1/observability/artifact-usage`
///
/// The transfer use this process registered for one exact triple of
/// the caller's own account: the hourly windows the raw route counted
/// and their totals, with the registry's coverage declared beside the
/// numbers. The account comes from the verified credential and there
/// is no parameter to name another one.
#[utoipa::path(
    get,
    path = "/api/v1/observability/artifact-usage",
    tag = "observability",
    summary = "Consultar el uso de transferencias registrado de un artefacto de la cuenta del solicitante",
    description = "Requiere una credencial Bearer verificada; la cuenta procede del principal verificado y no hay parámetro para nombrar otra: uno inventado en la consulta no redirige la lectura. `repository` y `digest` son obligatorios: sin ellos, vacíos, o con un digest que no es `sha256:<64 hex>`, responde 400 con la forma de la casa. Lee el triple exacto (cuenta, repositorio, digest) del registro en proceso que solo alimenta la ruta Raw: ventanas horarias retenidas, de la más vieja a la más nueva, y sus totales sumados. `authorized` cuenta autorizaciones de descarga y va separado de `started`, `completed`, `failed` y `cancelled`: autorización de descarga no es entrega. `completed` significa que el servidor emitió el cuerpo entero, explícitamente nunca recepción ni instalación en el cliente. Cobertura honesta y parcial, declarada en la respuesta: un solo proceso (un reinicio lo olvida y cada réplica lleva el suyo), solo la ruta Raw, retención volátil de 24 horas, descarte silencioso del productor al llenar 10000 ventanas (limitación heredada del registro, no corregida aquí), y una transferencia que cruza el cambio de hora reparte sus contadores entre las ventanas que toca. Un HEAD suma `heads` y último acceso, nunca `started`. Sin observaciones para el triple exacto devuelve ventanas vacías y totales a cero, con la cobertura declarada: ausencia en este proceso, no prueba de que nada ocurrió en ningún sitio. Autorización dentro de la cuenta: con un bundle Cedar cableado (perfil de mínimo privilegio) exige además el permiso `ReadRepository` del servicio Artifacts sobre el repositorio de catálogo de la cuenta —su HRN real, con región, y sus atributos confiables `namespace` y `tags`—, resuelto desde el catálogo para la cuenta del solicitante antes de tomar la instantánea del registro (un repositorio que el catálogo no resuelve para esta cuenta se deniega: no hay identidad confiable sobre la que conceder; denegación o decisión indeterminada: 403, y dos identidades de la misma cuenta pueden recibir respuestas distintas); sin bundle cableado rige el modo tenant (solo autenticación y alcance de cuenta: cualquier identidad verificada de la cuenta lee), que es el comportamiento por defecto declarado de ese perfil: cablear un bundle es la transición, y ese permiso es el grant que hay que añadir sobre el HRN o el scope del repositorio (los grants sobre el antiguo recurso sintético global ya no conceden esta lectura).",
    security(("bearer_auth" = [])),
    params(ArtifactUsageQuery),
    responses(
        (status = 200, description = "Las ventanas horarias retenidas del triple exacto de la cuenta del solicitante y sus totales, con la cobertura y las limitaciones del registro declaradas; vacío honesto con cobertura cuando el triple no tiene observaciones en este proceso.", body = ArtifactUsageView, content_type = "application/json"),
        (status = 400, description = "Falta `repository` o `digest`, alguno viene vacío, o el digest no es `sha256:<64 hex>`; texto plano de la superficie compartida.", body = String, content_type = "text/plain; charset=utf-8"),
        (status = 401, description = "Credencial ausente o inválida; texto plano de la superficie compartida.", body = String, content_type = "text/plain; charset=utf-8", headers(("WWW-Authenticate" = String, description = "Bearer"))),
        (status = 403, description = "Con bundle Cedar cableado, el permiso `ReadRepository` sobre el repositorio de catálogo no fue concedido (denegación, decisión indeterminada o repositorio no resoluble para la cuenta), resuelto antes de leer el registro; en modo tenant sin bundle esta respuesta no se produce; texto plano de la superficie compartida.", body = String, content_type = "text/plain; charset=utf-8"),
        (status = 503, description = "El verificador de credenciales no respondió; texto plano de la superficie compartida.", body = String, content_type = "text/plain; charset=utf-8")
    )
)]
pub async fn get_artifact_usage(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(query): Query<ArtifactUsageQuery>,
) -> Result<Json<ArtifactUsageView>, ArtifactUsageApiError> {
    let context = the_context(&state, &headers).await?;
    let repository = query
        .repository
        .filter(|repository| !repository.is_empty())
        .ok_or_else(|| {
            ArtifactUsageApiError::BadRequest("the repository is required".to_string())
        })?;
    // Authorization within the account (HSP-498, HSP-508) is decided
    // before the registry is read: in the least-privilege profile
    // only a permit for `ReadRepository` on the catalog repository —
    // its real HRN and trusted scope, resolved for this account —
    // reads; tenant mode keeps the contract above. A repository the
    // catalog cannot resolve for this account refuses the same way
    // (fail closed): there is no trusted identity to permit on.
    if authorize_repository_usage_read(&state, &context, &repository).await
        == ObservabilityReadAuthorization::Refused
    {
        return Err(ArtifactUsageApiError::Forbidden);
    }
    let digest_text = query
        .digest
        .filter(|digest| !digest.is_empty())
        .ok_or_else(|| ArtifactUsageApiError::BadRequest("the digest is required".to_string()))?;
    let digest = parse_digest(&digest_text).ok_or_else(|| {
        ArtifactUsageApiError::BadRequest("the digest is not sha256:<64 hex>".to_string())
    })?;
    let account = context.account().as_str().to_owned();
    let windows = state
        .usage
        .snapshot(&account, &repository, &digest.to_string());
    let totals = ArtifactUsageTotalsView::of(&windows);
    let window_count = windows.len();
    Ok(Json(ArtifactUsageView {
        account,
        repository,
        digest: digest.to_string(),
        windows: windows.iter().map(ArtifactUsageWindowView::from).collect(),
        window_count,
        totals,
        window_seconds: USAGE_WINDOW_SECS,
        retention_seconds: USAGE_RETENTION_SECS,
        coverage: COVERAGE,
        completion: COMPLETION,
        limitations: coverage_limitations(),
    }))
}
