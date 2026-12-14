//! Integrity scrub of the registry.
//!
//! `GET /scrub` reads every blob of the store and every reference of the
//! catalog and answers with the findings: a corrupt blob, a reference with no
//! blob, a blob nobody references. It never writes and never repairs: a
//! repair takes bytes from a verified backup, and that is an operator
//! decision made with `hodei-recovery`, not something a request does.
//!
//! The route is its own resource for the administrative gate, so a policy can
//! grant it apart from the sweep. Only one scrub runs at a time; a second one
//! is answered with 409.

use crate::app_state::AppState;
use crate::recovery::{RecoveryError, ScrubReport};
use axum::{
    Extension, Json,
    extract::State,
    http::StatusCode,
    response::{IntoResponse, Response},
};
use hodei_authz::VerifiedContext;

/// The scrub of the whole registry.
#[utoipa::path(
    get,
    path = "/api/v1/scrub",
    tag = "scrub",
    summary = "Ejecutar la verificación de integridad del registro",
    description = "Requiere Bearer verificado y permiso Cedar sobre su propio recurso de ruta. Lee cada blob del almacén y cada referencia del catálogo y responde los hallazgos: blob corrupto, referencia sin blob y blob sin referencias, cada uno con su causa y con lo que se puede hacer. Nunca escribe ni repara. Solo un scrub a la vez: un segundo simultáneo es 409. Un hallazgo corrupt o broken_reference es daño de datos; un orphan es solo espacio y lo recoge la recolección.",
    security(("bearer_auth" = [])),
    responses(
        (status = 200, description = "El informe del scrub: blobs, bytes y raíces verificadas, hallazgos ordenados por digest y totales.", body = ScrubReport, content_type = "application/json"),
        (status = 400, description = "La verificación encontró una entrada que no puede interpretar.", body = ScrubErrorBody, content_type = "application/json"),
        (status = 409, description = "Ya hay un scrub en curso.", body = ScrubErrorBody, content_type = "application/json"),
        (status = 500, description = "El almacén o el catálogo fallaron durante la verificación.", body = ScrubErrorBody, content_type = "application/json"),
        (status = 501, description = "El scrub necesita catálogo durable y un almacén que pueda listar sus blobs; el deployment no lo ofrece.", body = ScrubErrorBody, content_type = "application/json"),
        (status = 503, description = "La verificación fue diferida por la capacidad de mantenimiento configurada.", body = ScrubErrorBody, content_type = "application/json")
    )
)]
pub async fn report(
    State(state): State<AppState>,
    Extension(_context): Extension<VerifiedContext>,
) -> Result<Json<ScrubReport>, ScrubApiError> {
    let scrub = state.scrub.clone().ok_or_else(|| {
        ScrubApiError::new(
            StatusCode::NOT_IMPLEMENTED,
            "the scrub needs the durable catalog and a store that can list its blobs",
        )
    })?;
    match scrub.try_run().await {
        Ok(Some(report)) => Ok(Json(report)),
        Ok(None) => Err(ScrubApiError::new(
            StatusCode::CONFLICT,
            "a scrub is already running",
        )),
        Err(error) => {
            // The detail is for the log: a path is not for the client.
            tracing::error!(%error, "the scrub failed");
            let (status, message) = match error {
                RecoveryError::Invalid(_) => (StatusCode::BAD_REQUEST, "the scrub failed"),
                RecoveryError::Deferred => (
                    StatusCode::SERVICE_UNAVAILABLE,
                    "the scrub was deferred by maintenance capacity",
                ),
                _ => (StatusCode::INTERNAL_SERVER_ERROR, "the scrub failed"),
            };
            Err(ScrubApiError::new(status, message))
        }
    }
}

/// Documentation-only schema of the JSON a scrub failure answers with.
///
/// This is not a runtime response type: `ScrubApiError` builds the body with
/// `serde_json::json!`. The fields are the ones that response carries.
#[derive(utoipa::ToSchema)]
pub struct ScrubErrorBody {
    /// The message of the failure.
    pub error: String,
    /// The numeric HTTP status of the response carrying this body.
    pub status: u16,
}

/// How a failure of the scrub reaches the client.
#[derive(Debug)]
pub struct ScrubApiError {
    status: StatusCode,
    message: String,
}

impl ScrubApiError {
    fn new(status: StatusCode, message: impl Into<String>) -> Self {
        Self {
            status,
            message: message.into(),
        }
    }
}

impl IntoResponse for ScrubApiError {
    fn into_response(self) -> Response {
        let body = Json(serde_json::json!({
            "error": self.message,
            "status": self.status.as_u16(),
        }));
        (self.status, body).into_response()
    }
}
