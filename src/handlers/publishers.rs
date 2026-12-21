//! Trusted publishers (HSP-152): the exchange and its management.
//!
//! - `POST /api/v1/publishers/exchange`: the OIDC ID token travels as the
//!   `Bearer` credential, the body names `{account, repository}`. A refusal
//!   is generic (`401 exchange_denied`, or `503` when the registry or the
//!   issuer's keys cannot be obtained); the reason goes to the service trail
//!   and never has the token in it.
//! - `GET|PUT|DELETE /api/v1/trusted-publishers/{repository}[/{id}]`: the
//!   management of the registry. Authenticated as any user, the repository
//!   must exist in the caller's account, and Cedar decides with the
//!   dedicated action `ManageTrustedPublishers` on the repository (ABAC
//!   scope included).

use axum::{
    Json,
    extract::{Path, State},
    http::{HeaderMap, StatusCode, header},
    response::{IntoResponse, Response},
};
use hodei_catalog::RepositoryFormat;
use serde::{Deserialize, Serialize};
use url::Url;

use crate::app_state::AppState;
use crate::audit::AuditResult;
use crate::handlers::{bearer_token, correlation_id, error_body, record_audit};
use crate::publishers::{ExchangeError, PublisherSpec, TrustedPublisher};
use crate::resolution::{ResolutionError, authorize_repository, the_context, the_repository_in};

/// The body of an exchange request.
#[derive(Debug, Deserialize, utoipa::ToSchema)]
#[serde(deny_unknown_fields)]
pub struct ExchangeRequest {
    pub account: String,
    pub repository: String,
    /// IAM role to assume through the publisher→role adapter
    /// (HSP-574). Absent: the legacy binding-only exchange, unchanged.
    #[serde(default)]
    pub role: Option<String>,
}

/// The credential an accepted exchange hands back: it uploads into one
/// repository of one account until it expires.
#[derive(Debug, Serialize, utoipa::ToSchema)]
pub struct ExchangeResponse {
    /// Always `Bearer`.
    #[schema(value_type = String)]
    pub token_type: &'static str,
    /// The publisher credential, short-lived.
    pub credential: String,
    /// Seconds the credential lives.
    pub expires_in: u64,
    /// What the credential is bound to.
    pub scope: ExchangeScope,
}

/// What an exchange credential may do.
#[derive(Debug, Serialize, utoipa::ToSchema)]
pub struct ExchangeScope {
    /// The verified account of the exchange.
    pub account: String,
    /// The repository the credential uploads into.
    pub repository: String,
    /// The actions the credential carries: only `upload` in this release.
    #[schema(value_type = Vec<String>)]
    pub actions: Vec<&'static str>,
    /// The IAM role the credential is bound to, on the role-adapter
    /// path (HSP-574); absent on a legacy exchange.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub role: Option<String>,
}

/// `POST /api/v1/publishers/exchange`
#[utoipa::path(
    post,
    path = "/api/v1/publishers/exchange",
    tag = "trusted-publishers",
    request_body(content = ExchangeRequest, content_type = "application/json"),
    security(("bearer_auth" = [])),
    responses(
        (status = 200, description = "El intercambio aceptó el ID token OIDC: responde una credencial de publicación corta, ligada a una cuenta y un repositorio concretos y con la única acción `upload`. El motivo de una negativa nunca viaja en la respuesta ni lleva el token.", body = ExchangeResponse, content_type = "application/json"),
        (status = 400, description = "El pedido de intercambio es malformado, o el cuerpo tiene una sintaxis JSON inválida; texto plano de la superficie compartida.", body = String, content_type = "text/plain; charset=utf-8"),
        (status = 401, description = "El ID token OIDC no ganó una credencial, o falta la credencial Bearer; texto plano de la superficie compartida.", body = String, content_type = "text/plain; charset=utf-8", headers(("WWW-Authenticate" = String, description = "Bearer"))),
        (status = 413, description = "El cuerpo JSON supera el límite por defecto de 2 MiB; se rechaza antes de entrar al handler.", body = String, content_type = "text/plain; charset=utf-8"),
        (status = 415, description = "Falta el content-type JSON o no está soportado; se rechaza antes de entrar al handler.", body = String, content_type = "text/plain; charset=utf-8"),
        (status = 422, description = "El cuerpo JSON no deserializa como ExchangeRequest; se rechaza antes de entrar al handler.", body = String, content_type = "text/plain; charset=utf-8"),
        (status = 429, description = "El presupuesto de intercambios del servicio está gastado; la cabecera `Retry-After` dice los segundos de espera; texto plano de la superficie compartida.", body = String, content_type = "text/plain; charset=utf-8"),
        (status = 501, description = "Los trusted publishers no están configurados en este deployment; texto plano de la superficie compartida.", body = String, content_type = "text/plain; charset=utf-8"),
        (status = 503, description = "El registro de publicadores o las claves del emisor no se pudieron obtener: se falla cerrado; texto plano de la superficie compartida.", body = String, content_type = "text/plain; charset=utf-8")
    )
)]
pub async fn exchange(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(request): Json<ExchangeRequest>,
) -> Response {
    let Some(service) = state.publishers.as_ref() else {
        return ResolutionError::NotImplemented("trusted publishers are not configured")
            .into_response();
    };
    let correlation = correlation_id(&headers, &state.identity);
    let Some(token) = bearer_token(&headers) else {
        return denied();
    };
    // What an anonymous caller writes never reaches the audit trail: the
    // denied events carry a fixed tenant and resource. Only a verified
    // exchange names its (verified) account and repository.
    const DENIED_TENANT: &str = "publishers";
    const DENIED_RESOURCE: &str = "publishers/exchange";
    let account = request.account.trim();
    let repository = request.repository.trim();
    let resource = format!("{account}/{repository}");
    // HSP-574: naming a role routes the same verified token through the
    // publisher→role adapter (receiver trust + boundary + assumption
    // in `publishers::role_adapter`); omitting it keeps the legacy
    // binding-only exchange byte-for-byte.
    let outcome = match &request.role {
        Some(role) => {
            let Some(iam) = state.iam_admin.as_ref() else {
                return ResolutionError::NotImplemented(
                    "role exchange requires the IAM administration service",
                )
                .into_response();
            };
            service
                .exchange_with_role(&token, account, repository, role, iam)
                .await
        }
        None => service.exchange(&token, account, repository).await,
    };
    match outcome {
        Ok(exchange) => {
            record_audit(
                &state,
                &exchange.workload,
                &exchange.account,
                "publishers.exchange",
                &resource,
                AuditResult::Allowed,
                &correlation,
            );
            (
                StatusCode::OK,
                Json(ExchangeResponse {
                    token_type: "Bearer",
                    credential: exchange.credential,
                    expires_in: exchange.expires_in,
                    scope: ExchangeScope {
                        account: exchange.account,
                        repository: exchange.repository,
                        actions: vec!["upload"],
                        role: exchange.role.clone(),
                    },
                }),
            )
                .into_response()
        }
        Err(error) => {
            // The reason is a fixed label: it never carries the token.
            tracing::info!(correlation_id = %correlation, reason = error.reason(), "publisher exchange refused");
            let result = match error {
                ExchangeError::Unavailable(_) => AuditResult::Failed,
                _ => AuditResult::Denied,
            };
            record_audit(
                &state,
                "unknown-workload",
                DENIED_TENANT,
                "publishers.exchange",
                DENIED_RESOURCE,
                result,
                &correlation,
            );
            match error {
                ExchangeError::RateLimited => {
                    let mut response = (
                        StatusCode::TOO_MANY_REQUESTS,
                        error_body("rate_limited", "too many exchange requests"),
                    )
                        .into_response();
                    response
                        .headers_mut()
                        .insert(header::RETRY_AFTER, header::HeaderValue::from_static("1"));
                    response
                }
                ExchangeError::BadRequest => (
                    StatusCode::BAD_REQUEST,
                    error_body("bad_request", "invalid exchange request"),
                )
                    .into_response(),
                ExchangeError::Unavailable(_) => (
                    StatusCode::SERVICE_UNAVAILABLE,
                    error_body("exchange_unavailable", "the exchange cannot be decided now"),
                )
                    .into_response(),
                ExchangeError::Denied(_) => denied(),
            }
        }
    }
}

fn denied() -> Response {
    let mut response = (
        StatusCode::UNAUTHORIZED,
        error_body("exchange_denied", "the exchange was denied"),
    )
        .into_response();
    response.headers_mut().insert(
        header::WWW_AUTHENTICATE,
        header::HeaderValue::from_static("Bearer"),
    );
    response
}

/// Authenticate, find the repository in the caller's account and ask Cedar
/// for `ManageTrustedPublishers` on it. A denial is audited.
async fn manage_gate(
    state: &AppState,
    headers: &HeaderMap,
    repository: &str,
) -> Result<(hodei_authz::VerifiedContext, String), ResolutionError> {
    let context = the_context(state, headers).await?;
    let descriptor = the_repository_in(
        state,
        &context,
        repository,
        &[RepositoryFormat::Raw, RepositoryFormat::Maven2],
    )
    .await?;
    let correlation = correlation_id(headers, &state.identity);
    let action = crate::actions::manage_trusted_publishers();
    if let Err(error) = authorize_repository(
        &state.authorize_resource,
        &context,
        action.clone(),
        &descriptor,
    ) {
        record_audit(
            state,
            context.principal().subject().as_str(),
            context.account().as_str(),
            &action.to_string(),
            repository,
            if matches!(error, ResolutionError::Forbidden) {
                AuditResult::Denied
            } else {
                AuditResult::Failed
            },
            &correlation,
        );
        return Err(error);
    }
    Ok((context, correlation))
}

fn service(state: &AppState) -> Result<&crate::publishers::PublishersService, ResolutionError> {
    state
        .publishers
        .as_deref()
        .ok_or(ResolutionError::NotImplemented(
            "trusted publishers are not configured",
        ))
}

/// `GET /api/v1/trusted-publishers/{repository}`
#[utoipa::path(
    get,
    path = "/api/v1/trusted-publishers/{repository}",
    tag = "trusted-publishers",
    params(
        ("repository" = String, Path, description = "El repositorio raw o Maven2 cuyos publicadores de confianza se listan."),
    ),
    security(("bearer_auth" = [])),
    responses(
        (status = 200, description = "Los publicadores de confianza registrados en el repositorio, de la cuenta del principal verificado: cada uno ata una identidad OIDC (emisor, audiencia, sujeto y afirmaciones fijadas) a la publicación en ese repositorio, con quién la registró y cuándo.", body = Vec<crate::publishers::TrustedPublisher>, content_type = "application/json"),
        (status = 401, description = "Credencial ausente o inválida; texto plano de la superficie compartida.", body = String, content_type = "text/plain; charset=utf-8", headers(("WWW-Authenticate" = String, description = "Bearer"))),
        (status = 403, description = "Cedar deniega `ManageTrustedPublishers` sobre el repositorio; texto plano de la superficie compartida.", body = String, content_type = "text/plain; charset=utf-8"),
        (status = 404, description = "El repositorio no existe en la cuenta, es ajeno a ella o no es raw ni Maven2: la ausencia responde igual en todos los casos; texto plano de la superficie compartida.", body = String, content_type = "text/plain; charset=utf-8"),
        (status = 500, description = "El autorizador no pudo decidir sobre el repositorio; texto plano de la superficie compartida.", body = String, content_type = "text/plain; charset=utf-8"),
        (status = 501, description = "Los trusted publishers no están configurados en este deployment; texto plano de la superficie compartida.", body = String, content_type = "text/plain; charset=utf-8"),
        (status = 503, description = "El catálogo o el registro de publicadores no respondieron; texto plano de la superficie compartida.", body = String, content_type = "text/plain; charset=utf-8")
    )
)]
pub async fn list(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(repository): Path<String>,
) -> Result<Response, ResolutionError> {
    let service = service(&state)?;
    let (context, _) = manage_gate(&state, &headers, &repository).await?;
    let records = service
        .registry()
        .list(context.account().as_str(), &repository)
        .await
        .map_err(|_| ResolutionError::Unavailable)?;
    Ok((StatusCode::OK, Json(records)).into_response())
}

/// `PUT /api/v1/trusted-publishers/{repository}/{id}`
#[utoipa::path(
    put,
    path = "/api/v1/trusted-publishers/{repository}/{id}",
    tag = "trusted-publishers",
    request_body(content = crate::publishers::PublisherSpec, content_type = "application/json"),
    params(
        ("repository" = String, Path, description = "El repositorio raw o Maven2 al que se ata la identidad OIDC."),
        ("id" = String, Path, description = "El identificador del publicador; reemplazar el registro de un id existente nunca cuenta contra el máximo."),
    ),
    security(("bearer_auth" = [])),
    responses(
        (status = 200, description = "El publicador registrado, tal y como queda guardado: identidad OIDC exacta (emisor, audiencia, sujeto y afirmaciones), url de claves dentro de la lista de egreso, quién lo registró y cuándo.", body = crate::publishers::TrustedPublisher, content_type = "application/json"),
        (status = 400, description = "El id no es un identificador válido, el emisor o la url de claves no son urls utilizables, la url de claves está fuera de la lista de egreso del servicio, o el cuerpo tiene una sintaxis JSON inválida; texto plano de la superficie compartida.", body = String, content_type = "text/plain; charset=utf-8"),
        (status = 401, description = "Credencial ausente o inválida; texto plano de la superficie compartida.", body = String, content_type = "text/plain; charset=utf-8", headers(("WWW-Authenticate" = String, description = "Bearer"))),
        (status = 403, description = "Cedar deniega `ManageTrustedPublishers` sobre el repositorio; texto plano de la superficie compartida.", body = String, content_type = "text/plain; charset=utf-8"),
        (status = 404, description = "El repositorio no existe en la cuenta, es ajeno a ella o no es raw ni Maven2; texto plano de la superficie compartida.", body = String, content_type = "text/plain; charset=utf-8"),
        (status = 409, description = "El repositorio ya tiene el máximo de publicadores de confianza y el id es nuevo; texto plano de la superficie compartida.", body = String, content_type = "text/plain; charset=utf-8"),
        (status = 413, description = "El cuerpo JSON supera el límite por defecto de 2 MiB; se rechaza antes de entrar al handler.", body = String, content_type = "text/plain; charset=utf-8"),
        (status = 415, description = "Falta el content-type JSON o no está soportado; se rechaza antes de entrar al handler.", body = String, content_type = "text/plain; charset=utf-8"),
        (status = 422, description = "El cuerpo JSON no deserializa como PublisherSpec; se rechaza antes de entrar al handler.", body = String, content_type = "text/plain; charset=utf-8"),
        (status = 500, description = "El autorizador no pudo decidir sobre el repositorio; texto plano de la superficie compartida.", body = String, content_type = "text/plain; charset=utf-8"),
        (status = 501, description = "Los trusted publishers no están configurados en este deployment; texto plano de la superficie compartida.", body = String, content_type = "text/plain; charset=utf-8"),
        (status = 503, description = "El catálogo o el registro de publicadores no respondieron; nada queda registrado; texto plano de la superficie compartida.", body = String, content_type = "text/plain; charset=utf-8")
    )
)]
pub async fn put_publisher(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path((repository, id)): Path<(String, String)>,
    Json(spec): Json<PublisherSpec>,
) -> Result<Response, ResolutionError> {
    let service = service(&state)?;
    let (context, correlation) = manage_gate(&state, &headers, &repository).await?;
    spec.validate(&id).map_err(ResolutionError::BadRequest)?;
    // HSP-574: a pinned resource HRN, when given, must name exactly
    // this repository in the caller's account — the role adapter
    // scopes its boundary to it verbatim.
    if !spec.resource_hrn.is_empty() {
        let hrn: hodei_authz::hodei_hrn::Hrn = spec
            .resource_hrn
            .parse()
            .map_err(|_| ResolutionError::BadRequest("invalid resource_hrn"))?;
        if hrn.account() != context.account().as_str()
            || hrn.resource_type() != "repository"
            || hrn.resource_path() != repository
        {
            return Err(ResolutionError::BadRequest(
                "the resource_hrn must name this repository in your account",
            ));
        }
    }
    // The cap is enforced here; replacing an existing id never counts.
    let existing = service
        .registry()
        .list(context.account().as_str(), &repository)
        .await
        .map_err(|_| ResolutionError::Unavailable)?;
    if existing.len() >= crate::publishers::MAX_PUBLISHERS_PER_REPOSITORY
        && !existing.iter().any(|record| record.id == id)
    {
        return Err(ResolutionError::Conflict(
            "the repository has the maximum number of trusted publishers",
        ));
    }
    // The administrator's egress decides where keys may come from, at the
    // moment of registration and again at every fetch.
    let url =
        Url::parse(&spec.jwks_url).map_err(|_| ResolutionError::BadRequest("invalid jwks_url"))?;
    if service.fetcher().check_destination(&url).is_err() {
        return Err(ResolutionError::BadRequest(
            "the jwks_url is not in the egress allow-list of this service",
        ));
    }
    let record = TrustedPublisher {
        id: id.clone(),
        account: context.account().as_str().to_string(),
        repository: repository.clone(),
        issuer: spec.issuer,
        audience: spec.audience,
        jwks_url: spec.jwks_url,
        subject: spec.subject,
        claims: spec.claims,
        resource_hrn: spec.resource_hrn,
        created_by: context.principal().subject().as_str().to_string(),
        created_at: chrono::Utc::now().to_rfc3339(),
    };
    service
        .registry()
        .put(&record)
        .await
        .map_err(|_| ResolutionError::Unavailable)?;
    record_audit(
        &state,
        &record.created_by,
        &record.account,
        "publishers.register",
        &format!("{repository}/{id}"),
        AuditResult::Allowed,
        &correlation,
    );
    Ok((StatusCode::OK, Json(record)).into_response())
}

/// `DELETE /api/v1/trusted-publishers/{repository}/{id}`
#[utoipa::path(
    delete,
    path = "/api/v1/trusted-publishers/{repository}/{id}",
    tag = "trusted-publishers",
    params(
        ("repository" = String, Path, description = "El repositorio raw o Maven2 del publicador."),
        ("id" = String, Path, description = "El identificador del publicador que se retira."),
    ),
    security(("bearer_auth" = [])),
    responses(
        (status = 204, description = "El publicador existía y queda retirado: la identidad OIDC ya no publica en el repositorio."),
        (status = 401, description = "Credencial ausente o inválida; texto plano de la superficie compartida.", body = String, content_type = "text/plain; charset=utf-8", headers(("WWW-Authenticate" = String, description = "Bearer"))),
        (status = 403, description = "Cedar deniega `ManageTrustedPublishers` sobre el repositorio; texto plano de la superficie compartida.", body = String, content_type = "text/plain; charset=utf-8"),
        (status = 404, description = "El repositorio no existe en la cuenta, es ajeno a ella, no es raw ni Maven2, o el publicador con ese id no está; texto plano de la superficie compartida.", body = String, content_type = "text/plain; charset=utf-8"),
        (status = 500, description = "El autorizador no pudo decidir sobre el repositorio; texto plano de la superficie compartida.", body = String, content_type = "text/plain; charset=utf-8"),
        (status = 501, description = "Los trusted publishers no están configurados en este deployment; texto plano de la superficie compartida.", body = String, content_type = "text/plain; charset=utf-8"),
        (status = 503, description = "El catálogo o el registro de publicadores no respondieron; nada queda retirado; texto plano de la superficie compartida.", body = String, content_type = "text/plain; charset=utf-8")
    )
)]
pub async fn delete_publisher(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path((repository, id)): Path<(String, String)>,
) -> Result<Response, ResolutionError> {
    let service = service(&state)?;
    let (context, correlation) = manage_gate(&state, &headers, &repository).await?;
    let existed = service
        .registry()
        .delete(context.account().as_str(), &repository, &id)
        .await
        .map_err(|_| ResolutionError::Unavailable)?;
    if !existed {
        return Err(ResolutionError::NotFound);
    }
    record_audit(
        &state,
        context.principal().subject().as_str(),
        context.account().as_str(),
        "publishers.remove",
        &format!("{repository}/{id}"),
        AuditResult::Allowed,
        &correlation,
    );
    Ok(StatusCode::NO_CONTENT.into_response())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The legacy exchange body, with no `role`, keeps deserializing
    /// exactly as before the role adapter existed (HSP-574/HSP-582):
    /// the field is optional and absent means the binding-only path.
    #[test]
    fn an_exchange_request_without_role_keeps_the_legacy_shape() {
        let request: ExchangeRequest =
            serde_json::from_str(r#"{"account":"acme","repository":"raw"} "#)
                .expect("the legacy body without role deserializes");
        assert_eq!(request.role, None);
    }

    #[test]
    fn an_exchange_request_with_role_carries_it() {
        let request: ExchangeRequest =
            serde_json::from_str(r#"{"account":"acme","repository":"raw","role":"deployer"}"#)
                .expect("the body with role deserializes");
        assert_eq!(request.role.as_deref(), Some("deployer"));
    }

    /// A legacy scope serializes without any `role` key, so a client
    /// written against the pre-role contract sees the same document;
    /// a role-adapter scope names its role.
    #[test]
    fn an_exchange_scope_omits_role_until_the_adapter_binds_one() {
        let legacy = ExchangeScope {
            account: "acme".to_string(),
            repository: "raw".to_string(),
            actions: vec!["upload"],
            role: None,
        };
        let value = serde_json::to_value(&legacy).expect("the legacy scope serializes");
        assert!(
            value.get("role").is_none(),
            "no role key on a legacy exchange: {value}"
        );

        let bound = ExchangeScope {
            role: Some("deployer".to_string()),
            ..legacy
        };
        let value = serde_json::to_value(&bound).expect("the bound scope serializes");
        assert_eq!(value["role"], "deployer");
    }
}
