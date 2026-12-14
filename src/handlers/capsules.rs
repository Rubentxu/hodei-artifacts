//! The trust capsule of a release.
//!
//! The endpoint answers the question the capsule exists for: what evidence
//! do we have about this artefact, what is missing, what is invalid, what is
//! stale, and where did each assertion come from -- without asking a
//! vendor API anything.
//!
//! It is a read: the capsule is a view of the evidence that is there, and
//! reading it does not change anything.

use axum::{
    Json,
    extract::{RawQuery, State},
    http::{HeaderMap, StatusCode, header},
    response::{IntoResponse, Response},
};
use hodei_evidence::application::capsule::CapsuleAssembler;
use hodei_evidence::domain::capsule::TrustCapsule;
use kernel::Hrn;

use crate::app_state::AppState;
use crate::handlers::{the_context, the_one_value};

/// The error of a request for a capsule.
#[derive(Debug)]
pub enum CapsuleApiError {
    /// The request could not be authenticated.
    Unauthorized,
    /// The request was authenticated and not allowed.
    Forbidden,
    /// There is no such capsule, or it is not the caller's.
    NotFound,
    /// The request was not coherent.
    BadRequest,
    /// The store was not available.
    Unavailable,
}

impl IntoResponse for CapsuleApiError {
    fn into_response(self) -> Response {
        let (status, body) = match self {
            Self::Unauthorized => (StatusCode::UNAUTHORIZED, "unauthorized"),
            Self::Forbidden => (StatusCode::FORBIDDEN, "forbidden"),
            Self::NotFound => (StatusCode::NOT_FOUND, "not found"),
            Self::BadRequest => (StatusCode::BAD_REQUEST, "bad request"),
            Self::Unavailable => (StatusCode::SERVICE_UNAVAILABLE, "unavailable"),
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

/// The view of a capsule that the API returns.
///
/// It is the capsule and its profile: the profile says what each dimension
/// holds up, and every dimension links to the evidence that holds it up.
#[derive(Debug, serde::Serialize, utoipa::ToSchema)]
pub struct CapsuleView {
    /// The subject the capsule is about.
    pub subject: String,
    /// The version of the assembly.
    pub version: String,
    /// The hash of the inputs the reading was made from.
    pub content_hash: String,
    /// The profile, dimension by dimension.
    pub profile: hodei_evidence::domain::capsule::TrustProfile,
}

impl From<TrustCapsule> for CapsuleView {
    fn from(capsule: TrustCapsule) -> Self {
        Self {
            subject: capsule.subject.to_string(),
            version: capsule.version.clone(),
            content_hash: capsule.content_hash.to_string(),
            profile: capsule.profile.clone(),
        }
    }
}

/// `GET /api/v1/capsules?hrn=...`
#[utoipa::path(
    get,
    path = "/api/v1/capsules",
    tag = "capsules",
    security(("bearer_auth" = [])),
    params(
        ("hrn" = String, Query, description = "HRN canónico del artefacto del que se pide la cápsula de confianza. Un HRN bien formado de otro servicio o tipo no se evalúa.")
    ),
    responses(
        (status = 200, description = "La cápsula del sujeto: su perfil dimensión a dimensión, con el estado de cada una y los enlaces a la evidencia que la sostiene.", body = CapsuleView, content_type = "application/json"),
        (status = 400, description = "Falta el parámetro hrn, aparece más de una vez o no es un HRN canónico, o el autorizador no pudo decidir sobre el sujeto; texto plano de la superficie compartida.", body = String, content_type = "text/plain; charset=utf-8"),
        (status = 401, description = "Credencial ausente o inválida; texto plano de la superficie compartida.", body = String, content_type = "text/plain; charset=utf-8", headers(("WWW-Authenticate" = String, description = "Bearer"))),
        (status = 403, description = "Cedar deniega leer la cápsula del sujeto; texto plano de la superficie compartida.", body = String, content_type = "text/plain; charset=utf-8"),
        (status = 404, description = "El sujeto no existe, es ajeno a la cuenta o no es un artefacto de este servicio: la ausencia responde igual en todos los casos; texto plano de la superficie compartida.", body = String, content_type = "text/plain; charset=utf-8"),
        (status = 503, description = "El almacén de evidencia no respondió; texto plano de la superficie compartida.", body = String, content_type = "text/plain; charset=utf-8")
    )
)]
pub async fn get_capsule(
    State(state): State<AppState>,
    headers: HeaderMap,
    RawQuery(raw_query): RawQuery,
) -> Result<Json<CapsuleView>, CapsuleApiError> {
    // Authentication is the first gate.
    let context = the_context(&state, &headers)
        .await
        .map_err(|failure| match failure {
            crate::handlers::Authentication::Unauthorized => CapsuleApiError::Unauthorized,
            crate::handlers::Authentication::Unavailable => CapsuleApiError::Unavailable,
        })?;

    let query_hrn =
        the_one_value(raw_query.as_deref(), "hrn").ok_or(CapsuleApiError::BadRequest)?;
    let hrn = Hrn::from_string(&query_hrn).ok_or(CapsuleApiError::BadRequest)?;

    // The capsule is about an artefact. A well-formed HRN for another
    // service or type is not an artefact and is not evaluated.
    if hrn.partition() != "hodei"
        || hrn.service() != "artifacts"
        || hrn.resource_type() != "artifact"
    {
        return Err(CapsuleApiError::NotFound);
    }

    // The account comes from the verified principal. A foreign HRN is
    // hidden behind the same 404 as a missing one; it is not evaluated.
    if hrn.account_id() != context.account().as_str() {
        return Err(CapsuleApiError::NotFound);
    }

    let action = crate::actions::read_capsule();
    let outcome = state
        .authorize_resource
        .execute_canonical(context.clone(), action.clone(), &hrn)
        .map_err(|_| CapsuleApiError::BadRequest)?;
    if !outcome.allows_access() {
        return Err(CapsuleApiError::Forbidden);
    }

    let evidence = state
        .evidence_reader
        .evidence_of_subject(context.account().as_str(), &hrn)
        .await
        .map_err(|_| CapsuleApiError::Unavailable)?;

    let now = chrono::Utc::now();
    let capsule = CapsuleAssembler::new().assemble(&hrn, &evidence, now);

    Ok(Json(CapsuleView::from(capsule)))
}
