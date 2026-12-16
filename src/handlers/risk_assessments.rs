//! The contextual risk assessment of one subject, read by its owner.
//!
//! The producer already exists: the separated contextual report
//! (`crate::risk_facts::contextual_report`) over what the impact graph
//! measured of the subject, beside what the code analyses observed and
//! what the in-force statements say about exposure. This surface only
//! publishes that report for the caller's own subject: it decides
//! nothing, grants nothing and changes no policy outcome — the
//! promotion, reaction and simulation paths keep reading the legacy
//! translation exactly as before.
//!
//! # Whose subject, and whose it is not
//!
//! The account is the verified principal's, always, exactly like the
//! audit history and the artifact usage beside this route: there is no
//! parameter to name another account. The subject arrives as the
//! `artifact_hrn` parameter, validated with the house HRN grammar, and
//! it is read through the graph tenant of the principal — the same
//! derivation the promotion makes (`investigation_limits.the_graph_tenant`),
//! which the promotion can apply because it builds the subject HRN from
//! the verified account itself. Here the subject is the caller's, so
//! the derivation runs only when the subject's account is the
//! principal's: a subject of another account is never read through its
//! own tenant, and it answers the same honest unknown as a subject
//! nobody measured. There is no existence oracle: foreign, missing and
//! unmeasured subjects are indistinguishable in this answer.
//!
//! # Authorization within the account (HSP-498)
//!
//! Tenant scoping is not the whole contract. For a subject of the
//! caller's own account, the least-privilege profile — a Cedar
//! bundle wired — also requires a permit for the `Investigate`
//! action on the subject itself (the same question the knowledge
//! query asks about a subject), decided before the risk facts are
//! read, so two identities of the same account can receive
//! different answers; a deny and an indeterminate evaluation both
//! refuse with 403. Without a wired bundle the read keeps the
//! tenant contract above — every verified identity of the account
//! reads its own subjects — which is the declared default of that
//! profile, not a silent fallback (see
//! `knowledge::authorize_observability_read`): wiring a bundle is
//! the transition for existing deployments, and the permit above
//! is the grant to add to it. A subject of another account never
//! reaches the Cedar question: the tenant gate answers the honest
//! unknown first, without consulting a store, because deciding on
//! a foreign HRN could only leak through its refusal. This gate
//! was never about leakage between accounts: the tenant gate
//! already prevents that, in both profiles.
//!
//! # What is measured, and what is declared unknown
//!
//! The three dimensions travel separated, each with its own state. The
//! dependency dimension carries counts only when its state sustains
//! them (`measured` or `partial`): an `unknown` dimension carries
//! `null` counts, never a zero dressed as a measurement. The
//! `critical_known` count — the criticals the graph knows of the
//! subject, reachable or not, which the contextual translation does
//! not carry — is projected from the subject facts under the same
//! gate: it is `null` whenever nothing was measured, so a placeholder
//! zero of an unmeasured reading never presents itself as a count.
//!
//! Code reachability and exposure have no wired producer in this cut:
//! no analyser's evidence is held here and no VEX acceptance is read,
//! so both dimensions always answer `unknown` with `null` observed
//! exposure. Unknown is never presented as `not_exposed`, and the
//! description of the operation declares the absence of both
//! producers out loud.

use axum::{
    Json,
    extract::{Query, State},
    http::{HeaderMap, StatusCode, header},
    response::{IntoResponse, Response},
};
use chrono::{SecondsFormat, Utc};
use hodei_risk_storage::subject_risk::SubjectFacts;
use hodei_trust_policy::risk_context::{
    ContextualRisk, DependencyDimension, DimensionState, ObservedExposure, RiskCoverage,
};
use kernel::Hrn;

use crate::app_state::AppState;
use crate::handlers::knowledge::{ObservabilityReadAuthorization, authorize_observability_read};
use crate::handlers::{Authentication, error_body, the_context};
use crate::risk_facts::{ContextualInputs, SignalTable, contextual_report};

/// What can fail in a risk assessment read.
#[derive(Debug)]
pub enum RiskAssessmentApiError {
    /// The request could not be authenticated.
    Unauthorized,
    /// The request was not coherent: the subject HRN is missing or
    /// malformed.
    BadRequest(String),
    /// The principal is authenticated and the subject is of its own
    /// account, but Cedar did not permit this read (deny, or a
    /// decision that could not be taken): in the least-privilege
    /// profile only a permit reads. In tenant mode, and for a
    /// subject of another account, this answer is unreachable.
    Forbidden,
    /// The risk facts could not be read.
    Unavailable,
}

impl IntoResponse for RiskAssessmentApiError {
    fn into_response(self) -> Response {
        let (status, body) = match self {
            Self::Unauthorized => (
                StatusCode::UNAUTHORIZED,
                error_body("unauthenticated", "unauthorized"),
            ),
            Self::BadRequest(reason) => (StatusCode::BAD_REQUEST, error_body("invalid", &reason)),
            Self::Forbidden => (
                StatusCode::FORBIDDEN,
                error_body("permission", "the principal may not read the risk assessment"),
            ),
            Self::Unavailable => (
                StatusCode::SERVICE_UNAVAILABLE,
                error_body("unavailable", "the risk assessment is not available"),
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

impl From<Authentication> for RiskAssessmentApiError {
    fn from(error: Authentication) -> Self {
        match error {
            Authentication::Unauthorized => Self::Unauthorized,
            Authentication::Unavailable => Self::Unavailable,
        }
    }
}

/// How the assessment is asked for. The account is deliberately
/// absent: it comes from the verified principal, and a query naming
/// another one cannot redirect the read.
#[derive(Debug, serde::Deserialize, utoipa::IntoParams)]
pub struct RiskAssessmentQuery {
    /// The artifact subject to assess, as a canonical HRN. Required:
    /// absent, empty or malformed is a 400. A well-formed HRN of
    /// another account is not refused: it reads as unmeasured.
    #[serde(default)]
    pub artifact_hrn: Option<String>,
}

/// The coverage of one dimension, in words, with what a partial
/// reading left out named beside it.
fn coverage_words(coverage: &RiskCoverage) -> (&'static str, Vec<String>) {
    match coverage {
        RiskCoverage::Complete => ("complete", Vec::new()),
        RiskCoverage::Partial { missing } => ("partial", missing.clone()),
        RiskCoverage::Unmeasured => ("unmeasured", Vec::new()),
    }
}

/// The dependency dimension of the report, projected for the wire.
///
/// The counts exist only when the state sustains them: `measured` and
/// `partial` carry the counts the view verified, `unknown` carries
/// `null` — the absence of a measurement is not a zero. The projection
/// re-applies the gate itself instead of trusting the producer's
/// `Option`s, so a count can never travel under an `unknown` state.
#[derive(Debug, serde::Serialize, utoipa::ToSchema)]
pub struct DependencyDimensionView {
    /// The state of the measurement: `measured`, `partial` or
    /// `unknown`.
    pub state: &'static str,
    /// The critical advisories the dependency paths bring, when the
    /// view measured them; `null` when the state is `unknown`.
    #[schema(required = true)]
    pub criticals: Option<u32>,
    /// The advisories that reach the subject at all, when measured;
    /// `null` when the state is `unknown`.
    #[schema(required = true)]
    pub reaching: Option<u32>,
    /// The critical advisories the graph knows of the subject,
    /// reachable or not, from the subject facts beside the report;
    /// `null` when nothing was measured — an unmeasured reading's
    /// zero is a placeholder, never presented as a count.
    #[schema(required = true)]
    pub critical_known: Option<u32>,
    /// The advisories that reach the subject, named, when measured;
    /// empty when the state is `unknown`.
    pub advisories: Vec<String>,
    /// The version of the ledger the answer is complete up to, when
    /// measured; `null` when the state is `unknown`.
    #[schema(required = true)]
    pub ledger_version: Option<u64>,
    /// How much of the question the reading covered: `complete`,
    /// `partial` or `unmeasured`.
    pub coverage: &'static str,
    /// What a partial reading left out, in the producer's own words;
    /// empty when the coverage is not partial.
    pub coverage_missing: Vec<String>,
}

impl DependencyDimensionView {
    fn of(dimension: &DependencyDimension, facts: &SubjectFacts) -> Self {
        let measured = dimension.state != DimensionState::Unknown;
        let (coverage, coverage_missing) = coverage_words(&dimension.coverage);
        Self {
            state: dimension.state.as_str(),
            criticals: measured.then_some(dimension.criticals).flatten(),
            reaching: measured.then_some(dimension.reaching).flatten(),
            critical_known: measured.then_some(facts.critical_known),
            advisories: if measured {
                dimension.advisories.clone()
            } else {
                Vec::new()
            },
            ledger_version: measured.then_some(dimension.ledger_version).flatten(),
            coverage,
            coverage_missing,
        }
    }
}

/// The code reachability dimension of the report, projected for the
/// wire. No code analyser is wired in this cut, so the dimension
/// always answers `unknown`: no analysis observed the subject, and
/// neither direction is claimed.
#[derive(Debug, serde::Serialize, utoipa::ToSchema)]
pub struct CodeReachabilityDimensionView {
    /// The state of the measurement: `measured`, `partial` or
    /// `unknown`.
    pub state: &'static str,
    /// How much of the question the reading covered: `complete`,
    /// `partial` or `unmeasured`.
    pub coverage: &'static str,
    /// What a partial reading left out, in the producer's own words;
    /// empty when the coverage is not partial.
    pub coverage_missing: Vec<String>,
}

/// The exposure dimension of the report, projected for the wire. No
/// VEX acceptance is read in this cut, so the dimension always answers
/// `unknown` with a `null` observed exposure: not known is never
/// dressed as `not_exposed`.
#[derive(Debug, serde::Serialize, utoipa::ToSchema)]
pub struct ExposureDimensionView {
    /// The state of the measurement: `measured`, `partial` or
    /// `unknown`.
    pub state: &'static str,
    /// What the in-force statements say: `exposed`, `not_exposed`, or
    /// `null` when nothing is in force and the exposure is unknown.
    #[schema(required = true)]
    pub observed: Option<&'static str>,
    /// How much of the question the reading covered: `complete`,
    /// `partial` or `unmeasured`.
    pub coverage: &'static str,
    /// What a partial reading left out, in the producer's own words;
    /// empty when the coverage is not partial.
    pub coverage_missing: Vec<String>,
}

/// One reason of the report: the dimension it speaks about and the
/// words that say what happened there.
#[derive(Debug, serde::Serialize, utoipa::ToSchema)]
pub struct RiskReasonView {
    /// The dimension the reason is about: `dependency`,
    /// `code_reachability` or `exposure`.
    pub dimension: String,
    /// The words of the reason.
    pub detail: String,
}

/// The contextual risk assessment of one subject of the caller's own
/// account: the three dimensions separated, each with its state, its
/// coverage and its counts only where the state sustains them.
#[derive(Debug, serde::Serialize, utoipa::ToSchema)]
pub struct RiskAssessmentView {
    /// The account taken from the verified principal, never from
    /// request parameters.
    pub account: String,
    /// The subject assessed, as the canonical HRN it was asked by.
    pub artifact_hrn: String,
    /// The version of the contextual risk contract the report speaks.
    pub version: String,
    /// When this assessment was read, RFC 3339.
    pub generated_at: String,
    /// What the dependency graph says reaches the subject.
    pub dependency: DependencyDimensionView,
    /// What code analyses observed. Always `unknown` in this cut: no
    /// analyser is wired.
    pub code_reachability: CodeReachabilityDimensionView,
    /// What the in-force statements say about exposure. Always
    /// `unknown` in this cut: no acceptance is read.
    pub exposure: ExposureDimensionView,
    /// The facts and motives of the result, in the report's attention
    /// order.
    pub reasons: Vec<RiskReasonView>,
}

impl RiskAssessmentView {
    fn of(account: String, subject: &Hrn, facts: &SubjectFacts, report: &ContextualRisk) -> Self {
        let (reach_coverage, reach_missing) =
            coverage_words(&report.code_reachability.coverage);
        let (exposure_coverage, exposure_missing) = coverage_words(&report.exposure.coverage);
        // An unknown exposure is `null`, projected as such: the
        // projection never dresses the absence of a statement as
        // `not_exposed`.
        let observed = match (&report.exposure.state, &report.exposure.observed) {
            (DimensionState::Unknown, _) => None,
            (_, Some(ObservedExposure::Exposed { .. })) => Some("exposed"),
            (_, Some(ObservedExposure::NotExposed { .. })) => Some("not_exposed"),
            (_, None) => None,
        };
        Self {
            account,
            artifact_hrn: subject.to_string(),
            version: report.version.clone(),
            generated_at: Utc::now().to_rfc3339_opts(SecondsFormat::Millis, true),
            dependency: DependencyDimensionView::of(&report.dependency, facts),
            code_reachability: CodeReachabilityDimensionView {
                state: report.code_reachability.state.as_str(),
                coverage: reach_coverage,
                coverage_missing: reach_missing,
            },
            exposure: ExposureDimensionView {
                state: report.exposure.state.as_str(),
                observed,
                coverage: exposure_coverage,
                coverage_missing: exposure_missing,
            },
            reasons: report
                .reasons
                .iter()
                .map(|reason| RiskReasonView {
                    dimension: reason.dimension.as_str().to_string(),
                    detail: reason.detail.clone(),
                })
                .collect(),
        }
    }
}

/// `GET /api/v1/risk/assessments`
///
/// The contextual risk assessment of one subject of the verified
/// caller's account: what the dependency graph says reaches it, with
/// the code reachability and exposure dimensions separated and their
/// unknowns declared. This is a read: it decides no promotion and
/// changes no policy outcome.
#[utoipa::path(
    get,
    path = "/api/v1/risk/assessments",
    tag = "risk",
    summary = "Consultar la valoración contextual de riesgo de un artefacto de la cuenta del solicitante",
    description = "Requiere una credencial Bearer verificada; la cuenta procede del principal verificado y no hay parámetro para nombrar otra: uno inventado en la consulta no redirige la lectura. `artifact_hrn` es obligatorio y se valida con la gramática HRN de la casa: ausente, vacío o malformado responde 400 con la forma de la casa. La lectura es solo lectura: publica la valoración contextual ya medida (las tres dimensiones separadas, cada una con su estado `measured`, `partial` o `unknown` y su cobertura) y no toca ninguna decisión de política: la promoción, la reacción y la simulación siguen decidiendo con la traducción heredada, exactamente como antes. Los contadores de la dimensión de dependencia (`criticals`, `reaching`, `critical_known`, la lista de advisories y la versión del ledger) solo viajan cuando el estado los sostiene: con estado `unknown` son `null`, porque la ausencia de medición no es un cero; `critical_known` (los críticos que el grafo conoce del sujeto, lleguen o no por camino) viaja `null` siempre que no se midió nada. Alcanzabilidad de código y exposición no tienen productor cableado en este corte: ningún análisis de código observa al sujeto y ninguna declaración VEX se lee, así que ambas dimensiones responden siempre `unknown` con la exposición observada en `null`; desconocido jamás se presenta como `not_exposed` ni como inalcanzable. Un sujeto de otra cuenta, inexistente o nunca medido responde la misma valoración desconocida honesta, sin oráculo de existencia: su tenant jamás se lee. Donde no se cableó grafo de riesgo, el lector responde no medido y la valoración lo dice en las tres dimensiones. Autorización dentro de la cuenta: para un sujeto de la propia cuenta, con un bundle Cedar cableado (perfil de mínimo privilegio) exige además el permiso `Investigate` del servicio Artifacts sobre el sujeto mismo, resuelto antes de leer los hechos de riesgo —denegación o decisión indeterminada: 403, y dos identidades de la misma cuenta pueden recibir respuestas distintas—; sin bundle cableado rige el modo tenant (solo autenticación y alcance de cuenta: cualquier identidad verificada de la cuenta valora sus propios sujetos), que es el comportamiento por defecto declarado de ese perfil: cablear un bundle es la transición, y ese permiso es el grant que hay que añadir. Un sujeto de otra cuenta ni siquiera llega a la pregunta Cedar: la puerta tenant responde la valoración desconocida sin consultar ningún almacén, para que una denegación no se convierta en oráculo.",
    security(("bearer_auth" = [])),
    params(RiskAssessmentQuery),
    responses(
        (status = 200, description = "La valoración contextual del sujeto pedido en la cuenta del solicitante: las tres dimensiones con su estado y cobertura declarados y los contadores solo cuando el estado los sostiene; desconocido honesto para el sujeto ajeno, inexistente o no medido.", body = RiskAssessmentView, content_type = "application/json"),
        (status = 400, description = "Falta `artifact_hrn`, viene vacío o no es un HRN canónico; texto plano de la superficie compartida.", body = String, content_type = "text/plain; charset=utf-8"),
        (status = 401, description = "Credencial ausente o inválida; texto plano de la superficie compartida.", body = String, content_type = "text/plain; charset=utf-8", headers(("WWW-Authenticate" = String, description = "Bearer"))),
        (status = 403, description = "Con bundle Cedar cableado y un sujeto de la propia cuenta, el permiso `Investigate` sobre el sujeto no fue concedido (denegación o decisión indeterminada), resuelto antes de leer los hechos de riesgo; en modo tenant sin bundle, y para un sujeto de otra cuenta, esta respuesta no se produce; texto plano de la superficie compartida.", body = String, content_type = "text/plain; charset=utf-8"),
        (status = 503, description = "El lector de hechos de riesgo no respondió, o el verificador de credenciales no respondió; texto plano de la superficie compartida.", body = String, content_type = "text/plain; charset=utf-8")
    )
)]
pub async fn get_risk_assessment(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(query): Query<RiskAssessmentQuery>,
) -> Result<Json<RiskAssessmentView>, RiskAssessmentApiError> {
    // Authentication is the first gate, before the query is looked at.
    let context = the_context(&state, &headers).await?;
    let subject_text = query
        .artifact_hrn
        .filter(|hrn| !hrn.is_empty())
        .ok_or_else(|| {
            RiskAssessmentApiError::BadRequest("the artifact_hrn is required".to_string())
        })?;
    let subject = Hrn::from_string(&subject_text).ok_or_else(|| {
        RiskAssessmentApiError::BadRequest("the artifact_hrn is not a canonical HRN".to_string())
    })?;
    let account = context.account().as_str().to_owned();

    // Authorization within the account (HSP-498): for a subject of
    // the caller's own account, the Cedar decision on the subject
    // itself is taken before the risk facts are read — in the
    // least-privilege profile only a permit for `Investigate`
    // reads; tenant mode keeps the contract above. A subject of
    // another account never reaches this question: the tenant gate
    // below answers the honest unknown without consulting a store
    // or the authorizer, so its refusal cannot become an oracle.
    if subject.account_id() == account.as_str()
        && authorize_observability_read(
            &state,
            &context,
            crate::actions::investigate(),
            &subject,
        ) == ObservabilityReadAuthorization::Refused
    {
        return Err(RiskAssessmentApiError::Forbidden);
    }

    // The subject facts, read through the graph tenant of the
    // principal — the derivation the promotion makes, applied here
    // only to a subject of the caller's own account. A subject of
    // another account is never read: it answers the same unmeasured
    // facts as one nobody measured, so this surface confirms nothing
    // about it. A reader that cannot answer is not smoothed into
    // unknown: the read fails as unavailable instead of presenting an
    // outage as an absence of measurement.
    let facts = if subject.account_id() != account {
        SubjectFacts::unknown()
    } else {
        match state.investigation_limits.the_graph_tenant(&subject) {
            Some(tenant) => state
                .risk_facts
                .risk_facts(&tenant, &subject)
                .await
                .map_err(|error| {
                    tracing::warn!(%error, "the risk facts could not be read");
                    RiskAssessmentApiError::Unavailable
                })?,
            None => SubjectFacts::unknown(),
        }
    };

    let now = Utc::now();
    let signals = SignalTable::new();
    let inputs = ContextualInputs {
        vex_acceptances: &[],
        reachability_evidence: &[],
        signals: &signals,
    };
    let report = contextual_report(&facts, &inputs, now);
    Ok(Json(RiskAssessmentView::of(
        account, &subject, &facts, &report,
    )))
}
