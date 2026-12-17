//! The repositories of the catalog.
//!
//! The catalog is the authority on what a repository is: it holds the
//! format of its content, the way it behaves and the channel it is served
//! on. This module is the console's view of that: the list of the
//! repositories of the account, and the creation of a new one.
//!
//! # The account comes first
//!
//! The account comes from the **verified principal**, never from the
//! request. The repositories of another account are not evaluated and are
//! not returned: they do not exist for this account.
//!
//! # The permission is Cedar's, one repository at a time
//!
//! A denial is a decision: the repository does not come out of the list.
//! A decision that **could not be taken** is not a decision, and the list
//! does not fill that silence with an empty answer: an empty list says
//! that there is nothing, and what happened is that nobody could ask.
//!
//! The action is the one of the repository, and not the one of its
//! content: this list says which repositories exist and how they behave,
//! not what is inside them. The content is what the search lists, and it
//! asks for the permission of the content.

use axum::{
    Json,
    body::{Body, to_bytes},
    extract::State,
    http::{HeaderMap, StatusCode, header},
    response::{IntoResponse, Response},
};
use hodei_authz::{AuthorizationOutcome, IndeterminateReason, VerifiedContext};
use hodei_catalog::{
    CatalogError, DigestScope, GroupConfig, RepositoryConfig, RepositoryDescriptor,
    RepositoryFormat, RepositoryMode, ServeChannel, UpstreamConfig, repository_hrn,
};
use kernel::Hrn;
use serde::Deserialize;
use serde_json::Value;

use crate::app_state::AppState;
use crate::audit::AuditResult;
use crate::handlers::{Authentication, correlation_id, error_body, record_audit, the_context};

/// The longest name a repository can have.
const MAX_NAME: usize = 128;

/// The region a repository has when the caller does not say one.
///
/// The region is part of the canonical name of the repository, and it is
/// the region of the deployment: the caller does not choose it, and the
/// service says which one it is.
const DEFAULT_REGION: &str = "eu";

/// What can fail in the repositories of the catalog.
#[derive(Debug)]
pub enum CatalogRepositoryError {
    /// The request could not be authenticated.
    Unauthorized,
    /// The principal may not do this.
    Forbidden,
    /// There is no such repository.
    NotFound,
    /// The request does not say what it says.
    BadRequest(String),
    /// There is already a repository with that name.
    Conflict,
    /// What is stored cannot be read.
    Corrupt,
    /// Something failed inside.
    Internal,
    /// A required deployment feature/dependency is not configured.
    NotImplemented(String),
    /// The repository moved under the editor: the configuration version it
    /// expected is not the version that is stored, and nothing was written.
    Precondition(String),
    /// The catalog could not answer.
    Unavailable,
}

impl IntoResponse for CatalogRepositoryError {
    fn into_response(self) -> Response {
        let (status, body) = match self {
            Self::Unauthorized => (
                StatusCode::UNAUTHORIZED,
                error_body("unauthenticated", "unauthorized"),
            ),
            Self::Forbidden => (StatusCode::FORBIDDEN, error_body("permission", "forbidden")),
            Self::NotFound => (StatusCode::NOT_FOUND, error_body("absence", "not found")),
            Self::BadRequest(reason) => (StatusCode::BAD_REQUEST, error_body("invalid", &reason)),
            Self::Conflict => (StatusCode::CONFLICT, error_body("conflict", "conflict")),
            Self::Corrupt => (
                StatusCode::INTERNAL_SERVER_ERROR,
                error_body("corruption", "what is stored cannot be read"),
            ),
            Self::Internal => (
                StatusCode::INTERNAL_SERVER_ERROR,
                error_body("indeterminate", "internal error"),
            ),
            Self::NotImplemented(reason) => (
                StatusCode::NOT_IMPLEMENTED,
                error_body("unavailable", &reason),
            ),
            Self::Precondition(reason) => (
                StatusCode::PRECONDITION_FAILED,
                error_body("precondition", &reason),
            ),
            Self::Unavailable => (
                StatusCode::SERVICE_UNAVAILABLE,
                error_body("unavailable", "the repositories are not available"),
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

/// What the console sees of a repository.
#[derive(Debug, serde::Serialize, utoipa::ToSchema)]
pub struct RepositorySummary {
    /// The name of the repository inside the account.
    pub name: String,
    /// The format of the content it holds.
    #[schema(value_type = String)]
    pub format: RepositoryFormat,
    /// How it behaves.
    #[schema(value_type = String)]
    pub mode: RepositoryMode,
    /// The channel it is served on.
    #[schema(value_type = String)]
    pub channel: ServeChannel,
}

/// The repositories of the account.
#[derive(Debug, serde::Serialize, utoipa::ToSchema)]
pub struct RepositoryList {
    /// The repositories the principal may read.
    pub repositories: Vec<RepositorySummary>,
}

/// JSON input for creating a catalog repository in the verified account.
///
/// Format, modality and deployment availability are discovered through
/// `GET /api/v1/capabilities`; the existing runtime validators decide whether
/// their combination and settings can be used. Unknown fields are ignored.
#[derive(Debug, Deserialize, utoipa::ToSchema)]
pub struct CreateRepositoryBody {
    /// Name inside the account. Whitespace is trimmed before validation; the
    /// result must contain 1 to 128 bytes of ASCII letters, digits, `-` or `_`.
    pub name: String,
    /// Serialized format name understood by this release; discover supported
    /// combinations through `GET /api/v1/capabilities`.
    #[schema(value_type = String)]
    pub format: RepositoryFormat,
    /// Serialized modality name, validated against the selected format.
    #[schema(value_type = String)]
    pub mode: RepositoryMode,
    /// Optional region, defaulting to `eu` when omitted or null. The resulting
    /// canonical repository HRN must be readable by this release.
    #[serde(default)]
    pub region: Option<String>,
    /// Optional JSON value. Omission or null uses the default configuration;
    /// any other value must be an object at runtime. Proxy upstream, group
    /// members, channel and format-specific settings use the existing runtime
    /// validators. The open JSON schema does not replace those checks.
    #[serde(default)]
    pub settings: Option<Value>,
}

/// `GET /api/v1/catalog/repositories`
///
/// The repositories of the account that the principal may read.
#[utoipa::path(
    get,
    path = "/api/v1/catalog/repositories",
    tag = "catalog-repositories",
    summary = "List readable catalog repositories",
    description = "Requires a verified Bearer principal. Lists repositories of its account permitted by Cedar ReadRepository. Denied repositories are omitted; an empty policy set returns 200 with an empty list. An indeterminate authorization decision fails the whole request with 500. Error bodies contain JSON text served as plain text, not application/json.",
    security(("bearer_auth" = [])),
    responses(
        (status = 200, description = "The repositories the principal may read, possibly empty.", body = RepositoryList, content_type = "application/json"),
        (status = 400, description = "The catalog adapter rejected its request. This operation declares no query parameters.", body = String, content_type = "text/plain; charset=utf-8"),
        (status = 401, description = "Missing or invalid credential.", body = String, content_type = "text/plain; charset=utf-8", headers(("WWW-Authenticate" = String, description = "Bearer"))),
        (status = 409, description = "The catalog adapter reported a conflict.", body = String, content_type = "text/plain; charset=utf-8"),
        (status = 500, description = "Catalog data could not be read, an internal catalog failure occurred, or Cedar could not decide.", body = String, content_type = "text/plain; charset=utf-8"),
        (status = 503, description = "The catalog search dependency is missing or unavailable, or the authentication provider is unavailable.", body = String, content_type = "text/plain; charset=utf-8")
    )
)]
pub async fn list_repositories(
    State(state): State<AppState>,
    headers: HeaderMap,
) -> Result<Json<RepositoryList>, CatalogRepositoryError> {
    let context = the_context(&state, &headers)
        .await
        .map_err(|failure| match failure {
            Authentication::Unauthorized => CatalogRepositoryError::Unauthorized,
            Authentication::Unavailable => CatalogRepositoryError::Unavailable,
        })?;

    // Without a catalog there are no repositories to list, and it says
    // that it cannot answer: a 404 would say there are none, and that is
    // not what happened.
    let searcher = state
        .catalog_search
        .as_ref()
        .ok_or(CatalogRepositoryError::Unavailable)?;

    let account = context.account().as_str();
    let repositories = searcher
        .repositories(account)
        .await
        .map_err(the_catalog_error)?;
    let permitted = the_permitted(&state, &context, repositories)?;

    Ok(Json(RepositoryList {
        repositories: permitted.iter().map(summary_of).collect(),
    }))
}

/// `POST /api/v1/catalog/repositories`
///
/// Creates a repository through the catalog writer after authentication,
/// validation and Cedar authorization. The account and audit actor come from
/// the verified context, not the body. Declaring tags, admission or a freeze
/// additionally requires the corresponding management action.
///
/// Returns the accepted repository summary as JSON with 201 and no Location
/// header. Errors contain JSON text served as plain text. Authentication runs
/// before body parsing; denied and indeterminate Cedar decisions both yield 403.
#[utoipa::path(
    post,
    path = "/api/v1/catalog/repositories",
    operation_id = "create_catalog_repository",
    tag = "catalog-repositories",
    summary = "Create a catalog repository",
    description = "Requires a verified Bearer principal and Cedar CreateRepository on the proposed repository. The account and audit actor come from the verified context. Declaring tags, admission or freeze settings also requires ManageRepositoryTags, ManageRepositoryAdmission or ManageRepositoryFreeze respectively; CreateRepository does not imply these permissions. The body is manually decoded as JSON after authentication, independently of Content-Type; unknown fields are ignored. Names are trimmed before validation. Format/modality combinations, region and settings are validated at runtime using the existing rules; discover supported combinations and deployment availability through GET /api/v1/capabilities. Error bodies contain JSON text served as plain text, not application/json.",
    security(("bearer_auth" = [])),
    request_body(content = CreateRepositoryBody, content_type = "application/json", description = "JSON repository input, parsed after authentication regardless of Content-Type; body limit is 1 MiB. Settings retain an open JSON schema and are validated by the existing modality and format rules at runtime."),
    responses(
        (status = 201, description = "The catalog writer accepted the repository; its summary is returned without a Location header.", body = RepositorySummary, content_type = "application/json"),
        (status = 400, description = "Unreadable or oversized body, malformed JSON, invalid field types, name, region, settings or incompatible format/modality; or the catalog adapter rejected its request.", body = String, content_type = "text/plain; charset=utf-8"),
        (status = 401, description = "Missing or invalid credential. Authentication precedes body reading and validation.", body = String, content_type = "text/plain; charset=utf-8", headers(("WWW-Authenticate" = String, description = "Bearer"))),
        (status = 403, description = "Cedar denied creation or a required settings-management action, or returned an indeterminate decision.", body = String, content_type = "text/plain; charset=utf-8"),
        (status = 409, description = "The catalog writer reported a conflict.", body = String, content_type = "text/plain; charset=utf-8"),
        (status = 500, description = "Stored catalog data could not be read, or an internal catalog or authorization failure occurred.", body = String, content_type = "text/plain; charset=utf-8"),
        (status = 501, description = "A required deployment capability for the selected format/modality or trusted channel is not configured.", body = String, content_type = "text/plain; charset=utf-8"),
        (status = 503, description = "The catalog writer is missing or unavailable, the catalog could not answer, or the authentication provider is unavailable.", body = String, content_type = "text/plain; charset=utf-8")
    )
)]
pub async fn create_repository(
    State(state): State<AppState>,
    headers: HeaderMap,
    request: axum::extract::Request<Body>,
) -> Result<(StatusCode, Json<RepositorySummary>), CatalogRepositoryError> {
    let context = the_context(&state, &headers)
        .await
        .map_err(|failure| match failure {
            Authentication::Unauthorized => CatalogRepositoryError::Unauthorized,
            Authentication::Unavailable => CatalogRepositoryError::Unavailable,
        })?;
    let correlation = correlation_id(&headers, &state.identity);

    // The body is parsed only after the authentication: a missing or
    // invalid credential is always a 401, even when the body is not
    // readable.
    let body = to_bytes(request.into_body(), 1024 * 1024)
        .await
        .map_err(|_| CatalogRepositoryError::BadRequest("the body is not readable".to_string()))?;
    let body: CreateRepositoryBody = serde_json::from_slice(&body).map_err(|error| {
        CatalogRepositoryError::BadRequest(format!("the body is not a repository: {error}"))
    })?;

    let account = context.account().as_str();
    let name = body.name.trim();
    if !valid_name(name) {
        return Err(CatalogRepositoryError::BadRequest(
            "the name of the repository is not valid".to_string(),
        ));
    }
    if !body.format.supports(&body.mode) {
        return Err(CatalogRepositoryError::BadRequest(format!(
            "the format {} does not serve the modality {}",
            body.format.as_str(),
            body.mode.as_str()
        )));
    }
    let config = the_config(&body)?;

    let region = body.region.as_deref().unwrap_or(DEFAULT_REGION);
    let hrn = repository_hrn("hodei", "artifacts", region, account, name);
    // The canonical name has to be a name this release can read. A region
    // that does not go on the wire is a bad request, and not a failure
    // inside: the caller said something that cannot be a repository.
    if Hrn::from_string(&hrn.to_string()).is_none() {
        return Err(CatalogRepositoryError::BadRequest(
            "the region of the repository is not valid".to_string(),
        ));
    }
    let action = crate::actions::create_repository();
    let outcome =
        match state
            .authorize_resource
            .execute_canonical(context.clone(), action.clone(), &hrn)
        {
            Ok(outcome) => outcome,
            Err(_) => {
                record_audit(
                    &state,
                    context.principal().subject().as_str(),
                    account,
                    &action.to_string(),
                    &hrn.to_string(),
                    AuditResult::Failed,
                    &correlation,
                );
                return Err(CatalogRepositoryError::Internal);
            }
        };
    if !outcome.allows_access() {
        let result = match outcome {
            AuthorizationOutcome::Deny(_) => AuditResult::Denied,
            AuthorizationOutcome::Indeterminate(_) => AuditResult::Failed,
            AuthorizationOutcome::Permit => AuditResult::Allowed,
        };
        record_audit(
            &state,
            context.principal().subject().as_str(),
            account,
            &action.to_string(),
            &hrn.to_string(),
            result,
            &correlation,
        );
        return Err(CatalogRepositoryError::Forbidden);
    }

    // Tags feed tag-based policies: declaring them needs its own action,
    // which `CreateRepository` never implies (HSP-321).
    require_tag_management(&state, &context, &hrn, &config, &correlation)?;
    // Admission names an external provider: its own action and the egress check (HSP-153).
    require_admission_management(&state, &context, &hrn, &config, &correlation)?;
    // A freeze blocks every publication: its own action too (HSP-322).
    require_freeze_management(&state, &context, &hrn, &config, &correlation)?;

    let writer = state
        .catalog_writer
        .as_ref()
        .ok_or(CatalogRepositoryError::Unavailable)?;
    if let Some(reason) =
        crate::handlers::capabilities::deployment_unavailable_reason(&state, body.format, body.mode)
    {
        return Err(CatalogRepositoryError::NotImplemented(reason.to_string()));
    }
    if ServeChannel::of(&config) == ServeChannel::Trusted
        && let Some(reason) =
            crate::handlers::capabilities::trusted_channel_unavailable_reason(&state)
    {
        return Err(CatalogRepositoryError::NotImplemented(reason.to_string()));
    }
    let now = state.identity.now();
    let descriptor = RepositoryDescriptor {
        hrn: hrn.clone(),
        account: account.to_string(),
        repo_key: name.to_string(),
        format: body.format,
        mode: body.mode,
        config,
        created_at: now,
        updated_at: now,
    };
    let created = writer
        .create_repository(account, descriptor)
        .await
        .map_err(|error| {
            let error = the_catalog_error(error);
            record_audit(
                &state,
                context.principal().subject().as_str(),
                account,
                &action.to_string(),
                &hrn.to_string(),
                AuditResult::Failed,
                &correlation,
            );
            error
        })?;

    record_audit(
        &state,
        context.principal().subject().as_str(),
        account,
        &action.to_string(),
        &hrn.to_string(),
        AuditResult::Allowed,
        &correlation,
    );
    Ok((StatusCode::CREATED, Json(summary_of(&created))))
}

/// The freeze of a repository as the client reads it back.
#[derive(Debug, serde::Serialize, utoipa::ToSchema)]
pub struct FreezeView {
    /// The repository.
    pub repository: String,
    /// Whether a freeze is declared after the request.
    pub frozen: bool,
    /// Whether the request changed anything (a release of nothing is `false`).
    pub changed: bool,
}

/// Resolve the repository of the verified account that a freeze change targets.
///
/// Another account's repository is the same 404 as one that never existed. The
/// freeze exists on hosted raw and npm repositories only. Cedar's
/// `ManageRepositoryFreeze` decides next (403, audited), and an undecidable
/// outcome is a 403 as well (fail closed).
async fn the_freeze_target(
    state: &AppState,
    context: &VerifiedContext,
    name: &str,
    correlation: &str,
) -> Result<RepositoryDescriptor, CatalogRepositoryError> {
    let reader = state
        .catalog_reader
        .as_ref()
        .ok_or(CatalogRepositoryError::Unavailable)?;
    let repository = match reader.repository(context.account().as_str(), name).await {
        Ok(repository) => repository,
        Err(CatalogError::Missing { .. } | CatalogError::Denied { .. }) => {
            return Err(CatalogRepositoryError::NotFound);
        }
        Err(error) => return Err(the_catalog_error(error)),
    };
    let action = crate::actions::manage_repository_freeze();
    let outcome = state
        .authorize_resource
        .execute_repository(context.clone(), action.clone(), &repository)
        .map_err(|_| CatalogRepositoryError::Internal)?;
    if !outcome.allows_access() {
        record_audit(
            state,
            context.principal().subject().as_str(),
            context.account().as_str(),
            &action.to_string(),
            &repository.hrn.to_string(),
            match outcome {
                AuthorizationOutcome::Indeterminate(_) => AuditResult::Failed,
                _ => AuditResult::Denied,
            },
            correlation,
        );
        return Err(CatalogRepositoryError::Forbidden);
    }
    if repository.mode != RepositoryMode::Hosted
        || !matches!(
            repository.format,
            RepositoryFormat::Raw | RepositoryFormat::Npm
        )
    {
        return Err(CatalogRepositoryError::BadRequest(
            "freeze is only supported on hosted raw and npm repositories".to_string(),
        ));
    }
    Ok(repository)
}

/// Write the new settings of a repository and audit what happened.
///
/// The write carries the configuration version the caller read, when it read
/// one: the store only moves the configuration while it still carries that
/// version, so an editor that read a stale state is refused instead of
/// overwriting what it did not see. Without an expectation the write behaves
/// as before.
async fn the_freeze_write(
    state: &AppState,
    context: &VerifiedContext,
    repository: &RepositoryDescriptor,
    settings: Value,
    outcome: &str,
    correlation: &str,
    expected_version: Option<u64>,
) -> Result<(), CatalogRepositoryError> {
    let writer = state
        .catalog_writer
        .as_ref()
        .ok_or(CatalogRepositoryError::Unavailable)?;
    let mut config = repository.config.clone();
    config.config_settings = settings;
    let action = crate::actions::manage_repository_freeze().to_string();
    let result = writer
        .update_config_expected(
            context.account().as_str(),
            &repository.repo_key,
            expected_version,
            config,
        )
        .await;
    let resource = format!("{} {outcome}", repository.hrn);
    match result {
        Ok(_) => {
            record_audit(
                state,
                context.principal().subject().as_str(),
                context.account().as_str(),
                &action,
                &resource,
                AuditResult::Allowed,
                correlation,
            );
            Ok(())
        }
        Err(error) => {
            record_audit(
                state,
                context.principal().subject().as_str(),
                context.account().as_str(),
                &action,
                &resource,
                AuditResult::Failed,
                correlation,
            );
            Err(the_catalog_error(error))
        }
    }
}

/// `PUT /api/v1/catalog/repositories/{name}/freeze`
///
/// Declares (or replaces) the publication freeze of a hosted raw or npm
/// repository. The body is the declaration (`scope`, `reason`, optional
/// `until`); it is validated with the same rules that serve it, and nothing is
/// written when it is unreadable.
#[utoipa::path(
    put,
    path = "/api/v1/catalog/repositories/{name}/freeze",
    operation_id = "put_repository_freeze",
    tag = "catalog-repositories",
    summary = "Declarar la congelación de publicación de un repositorio",
    description = "Requiere Bearer verificado y permiso Cedar ManageRepositoryFreeze sobre el repositorio (la denegación y el resultado indeterminado quedan auditados y responden 403). El freeze solo existe en repositorios hosted raw y npm; otro formato o modalidad es un 400. El cuerpo es la declaración (scope, reason y until opcional), se lee después de la autenticación con un límite de 64 KiB y se valida con las mismas reglas que la sirven: una declaración ilegible no escribe nada y responde 400. Con el encabezado If-Match la escritura solo aterriza mientras la configuración guardada lleva la versión que el llamante leyó; una versión desfasada responde 412 y no escribe nada. La declaración sustituye a la anterior; el repositorio queda congelado y la escritura queda auditada.",
    security(("bearer_auth" = [])),
    params(("name" = String, Path, description = "El nombre del repositorio dentro de la cuenta verificada.")),
    request_body(content = Value, content_type = "application/json", description = "La declaración del freeze en JSON abierto, validada en tiempo de ejecución con las reglas del freeze: alcance, motivo y vencimiento opcional."),
    responses(
        (status = 200, description = "El freeze quedó declarado: repository, frozen a true y changed a true.", body = FreezeView, content_type = "application/json"),
        (status = 400, description = "El cuerpo no es legible (límite de 64 KiB), no es una declaración de freeze válida, el encabezado If-Match no es una versión legible, o el freeze no se admite en ese formato o modalidad; texto plano.", body = String, content_type = "text/plain; charset=utf-8"),
        (status = 401, description = "Credencial ausente o inválida; la verificación de identidad corre en el propio handler; texto plano.", body = String, content_type = "text/plain; charset=utf-8", headers(("WWW-Authenticate" = String, description = "Desafío Bearer"))),
        (status = 403, description = "Cedar denegó ManageRepositoryFreeze o no pudo decidir; la decisión queda auditada; texto plano.", body = String, content_type = "text/plain; charset=utf-8"),
        (status = 404, description = "El repositorio no existe en la cuenta verificada: el de otra cuenta se esconde tras el mismo 404; texto plano.", body = String, content_type = "text/plain; charset=utf-8"),
        (status = 412, description = "El encabezado If-Match nombró una versión distinta de la guardada: la configuración se movió bajo el escritor y no se escribió nada; texto plano.", body = String, content_type = "text/plain; charset=utf-8"),
        (status = 409, description = "El escritor del catálogo reportó un conflicto al guardar la configuración; texto plano.", body = String, content_type = "text/plain; charset=utf-8"),
        (status = 500, description = "Los ajustes guardados del repositorio no se pueden leer, el catálogo guarda datos corruptos o el autorizador Cedar falló; texto plano.", body = String, content_type = "text/plain; charset=utf-8"),
        (status = 503, description = "El lector o el escritor del catálogo no están disponibles; texto plano.", body = String, content_type = "text/plain; charset=utf-8")
    )
)]
pub async fn put_freeze(
    State(state): State<AppState>,
    axum::extract::Path(name): axum::extract::Path<String>,
    headers: HeaderMap,
    request: axum::extract::Request<Body>,
) -> Result<Json<FreezeView>, CatalogRepositoryError> {
    let context = the_context(&state, &headers)
        .await
        .map_err(|failure| match failure {
            Authentication::Unauthorized => CatalogRepositoryError::Unauthorized,
            Authentication::Unavailable => CatalogRepositoryError::Unavailable,
        })?;
    let correlation = correlation_id(&headers, &state.identity);
    let repository = the_freeze_target(&state, &context, &name, &correlation).await?;
    let body = to_bytes(request.into_body(), 64 * 1024)
        .await
        .map_err(|_| CatalogRepositoryError::BadRequest("the body is not readable".to_string()))?;
    let declaration: Value = serde_json::from_slice(&body).map_err(|error| {
        CatalogRepositoryError::BadRequest(format!("the body is not a freeze: {error}"))
    })?;
    let mut settings = repository.config.config_settings.clone();
    let object = settings
        .as_object_mut()
        .ok_or(CatalogRepositoryError::Corrupt)?;
    object.insert(
        crate::publish_freeze::FREEZE_SETTING.to_string(),
        declaration,
    );
    crate::publish_freeze::FreezeConfig::from_settings(&settings)
        .map_err(CatalogRepositoryError::BadRequest)?;
    let expected = the_expected_version(&headers)?;
    the_freeze_write(
        &state,
        &context,
        &repository,
        settings,
        "freeze=set",
        &correlation,
        expected,
    )
    .await?;
    Ok(Json(FreezeView {
        repository: repository.repo_key,
        frozen: true,
        changed: true,
    }))
}

/// `DELETE /api/v1/catalog/repositories/{name}/freeze`
///
/// Releases the freeze. Releasing a repository that declares none answers `200`
/// with `changed: false` and writes nothing (idempotent).
#[utoipa::path(
    delete,
    path = "/api/v1/catalog/repositories/{name}/freeze",
    operation_id = "delete_repository_freeze",
    tag = "catalog-repositories",
    summary = "Liberar la congelación de publicación de un repositorio",
    description = "Requiere Bearer verificado y permiso Cedar ManageRepositoryFreeze sobre el repositorio (la denegación y el resultado indeterminado quedan auditados y responden 403). El freeze solo existe en repositorios hosted raw y npm; otro formato o modalidad es un 400. Libera la declaración si la hay y guarda la configuración sin ella, con la escritura auditada; liberar un repositorio que no declara ninguna responde 200 con changed a false y no escribe nada (idempotente). Con el encabezado If-Match la escritura solo aterriza mientras la configuración guardada lleva la versión que el llamante leyó; una versión desfasada responde 412 y no escribe nada.",
    security(("bearer_auth" = [])),
    params(("name" = String, Path, description = "El nombre del repositorio dentro de la cuenta verificada.")),
    responses(
        (status = 200, description = "El freeze quedó liberado (changed a true) o no había ninguno que liberar (changed a false, sin escritura): repository, frozen a false y changed.", body = FreezeView, content_type = "application/json"),
        (status = 400, description = "El encabezado If-Match no es una versión legible, o el freeze no se admite en ese formato o modalidad de repositorio; texto plano.", body = String, content_type = "text/plain; charset=utf-8"),
        (status = 401, description = "Credencial ausente o inválida; la verificación de identidad corre en el propio handler; texto plano.", body = String, content_type = "text/plain; charset=utf-8", headers(("WWW-Authenticate" = String, description = "Desafío Bearer"))),
        (status = 403, description = "Cedar denegó ManageRepositoryFreeze o no pudo decidir; la decisión queda auditada; texto plano.", body = String, content_type = "text/plain; charset=utf-8"),
        (status = 404, description = "El repositorio no existe en la cuenta verificada: el de otra cuenta se esconde tras el mismo 404; texto plano.", body = String, content_type = "text/plain; charset=utf-8"),
        (status = 412, description = "El encabezado If-Match nombró una versión distinta de la guardada: la configuración se movió bajo el escritor y no se escribió nada; texto plano.", body = String, content_type = "text/plain; charset=utf-8"),
        (status = 409, description = "El escritor del catálogo reportó un conflicto al guardar la configuración; texto plano.", body = String, content_type = "text/plain; charset=utf-8"),
        (status = 500, description = "Los ajustes guardados del repositorio no se pueden leer, el catálogo guarda datos corruptos o el autorizador Cedar falló; texto plano.", body = String, content_type = "text/plain; charset=utf-8"),
        (status = 503, description = "El lector o el escritor del catálogo no están disponibles; texto plano.", body = String, content_type = "text/plain; charset=utf-8")
    )
)]
pub async fn delete_freeze(
    State(state): State<AppState>,
    axum::extract::Path(name): axum::extract::Path<String>,
    headers: HeaderMap,
) -> Result<Json<FreezeView>, CatalogRepositoryError> {
    let context = the_context(&state, &headers)
        .await
        .map_err(|failure| match failure {
            Authentication::Unauthorized => CatalogRepositoryError::Unauthorized,
            Authentication::Unavailable => CatalogRepositoryError::Unavailable,
        })?;
    let correlation = correlation_id(&headers, &state.identity);
    let repository = the_freeze_target(&state, &context, &name, &correlation).await?;
    let mut settings = repository.config.config_settings.clone();
    let removed = settings
        .as_object_mut()
        .ok_or(CatalogRepositoryError::Corrupt)?
        .remove(crate::publish_freeze::FREEZE_SETTING)
        .is_some();
    if removed {
        let expected = the_expected_version(&headers)?;
        the_freeze_write(
            &state,
            &context,
            &repository,
            settings,
            "freeze=released",
            &correlation,
            expected,
        )
        .await?;
    }
    Ok(Json(FreezeView {
        repository: repository.repo_key,
        frozen: false,
        changed: removed,
    }))
}

/// One configuration action available to this principal, or its absence.
///
/// A preview of the decision the matching write will take: it governs
/// how the console presents the action and grants nothing. The write
/// still evaluates Cedar when it is asked — over the proposed settings
/// for the section actions of the edit — so a permission changed after
/// the read is decided by the service, never by this preview.
#[derive(Debug, serde::Serialize, utoipa::ToSchema)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ConfigurationActionView {
    /// This principal may ask for the action.
    Available,
    /// No such action may be asked for, with the reason.
    Unavailable {
        /// A human-readable explanation.
        reason: String,
    },
}

/// The configuration actions the service previews for this principal,
/// each one governed on its own: changing the tags, changing the
/// admission and freezing or releasing the publication freeze are
/// three presentations that do not imply one another.
#[derive(Debug, serde::Serialize, utoipa::ToSchema)]
pub struct ConfigurationActionsView {
    /// Whether this principal may change the tags: the edit asks for
    /// `ManageRepositoryConfiguration` and for `ManageRepositoryTags`.
    pub tags: ConfigurationActionView,
    /// Whether this principal may change the admission: the edit asks
    /// for `ManageRepositoryConfiguration` and for
    /// `ManageRepositoryAdmission`.
    pub admission: ConfigurationActionView,
    /// Whether this principal may freeze or release the publication
    /// freeze: the dedicated operations ask for
    /// `ManageRepositoryFreeze`.
    pub freeze: ConfigurationActionView,
}

/// The configuration of a repository, as the console reads it back.
///
/// The settings are the **redacted** view of the effective configuration: the
/// keys that name a credential are there — so the reader sees that a secret
/// is configured — and their values never are. The version is the token the
/// editor carries back on its conditional write.
#[derive(Debug, serde::Serialize, utoipa::ToSchema)]
pub struct ConfigurationView {
    /// The repository, inside the verified account.
    pub repository: String,
    /// The version of the configuration: it moves with every accepted edit,
    /// and it is the value the `ETag` header carries.
    pub version: u64,
    /// When the configuration was last written.
    pub updated_at: chrono::DateTime<chrono::Utc>,
    /// The effective settings, with the value of every key that names a
    /// credential replaced by the redaction mark.
    pub settings: Value,
    /// The preview of each configuration action of this principal on
    /// this repository: it governs the presentation only and grants
    /// nothing; every write still decides when it is asked.
    pub actions: ConfigurationActionsView,
}

/// The preview of one action over the outcomes its write concatenates.
///
/// A write that asks for two actions is available only when both
/// permit; a denial in either is the denied reason, and an outcome
/// that could not be checked is never presented as a permit.
fn configuration_action_preview(
    outcomes: &[AuthorizationOutcome],
    denied_reason: &str,
    unchecked_reason: &str,
) -> ConfigurationActionView {
    if outcomes
        .iter()
        .all(|outcome| matches!(outcome, AuthorizationOutcome::Permit))
    {
        return ConfigurationActionView::Available;
    }
    if outcomes
        .iter()
        .any(|outcome| matches!(outcome, AuthorizationOutcome::Indeterminate(_)))
    {
        return ConfigurationActionView::Unavailable {
            reason: unchecked_reason.to_string(),
        };
    }
    ConfigurationActionView::Unavailable {
        reason: denied_reason.to_string(),
    }
}

/// One evaluation of the preview, as an outcome: an authorizer that
/// cannot even evaluate answers indeterminate, never a permit.
async fn the_preview_outcome(
    state: &AppState,
    context: &VerifiedContext,
    action: hodei_authz::ActionId,
    repository: &RepositoryDescriptor,
) -> AuthorizationOutcome {
    match state
        .authorize_resource
        .execute_repository(context.clone(), action, repository)
    {
        Ok(outcome) => outcome,
        Err(_) => AuthorizationOutcome::Indeterminate(IndeterminateReason::EvaluationError),
    }
}

/// The preview of every configuration action over one repository.
///
/// The evaluations are the ones the writes take, asked over the
/// **stored** settings: the tags and admission actions of the edit are
/// decided again over the proposed settings when the edit is sent, so
/// a policy over the proposed tags may still refuse a previewed
/// change — the write decides, the preview only presents. A preview
/// is a read: unlike a refused write it is not audited, exactly as
/// the promotion preview of the package detail is not.
async fn the_configuration_actions(
    state: &AppState,
    context: &VerifiedContext,
    repository: &RepositoryDescriptor,
) -> ConfigurationActionsView {
    let configuration = the_preview_outcome(
        state,
        context,
        crate::actions::manage_repository_configuration(),
        repository,
    )
    .await;
    // A section of the edit is asked only when the edit itself is
    // permitted: without that permit the conjunction already fails,
    // with the motive of the edit or of the unchecked evaluation.
    let tags = if matches!(configuration, AuthorizationOutcome::Permit) {
        the_preview_outcome(
            state,
            context,
            crate::actions::manage_repository_tags(),
            repository,
        )
        .await
    } else {
        configuration.clone()
    };
    let admission = if matches!(configuration, AuthorizationOutcome::Permit) {
        the_preview_outcome(
            state,
            context,
            crate::actions::manage_repository_admission(),
            repository,
        )
        .await
    } else {
        configuration.clone()
    };
    let freeze = the_preview_outcome(
        state,
        context,
        crate::actions::manage_repository_freeze(),
        repository,
    )
    .await;
    ConfigurationActionsView {
        tags: configuration_action_preview(
            &[configuration.clone(), tags],
            "Your principal may not change the tags of this repository.",
            "Tags change permission could not be checked.",
        ),
        admission: configuration_action_preview(
            &[configuration, admission],
            "Your principal may not change the admission of this repository.",
            "Admission change permission could not be checked.",
        ),
        freeze: configuration_action_preview(
            &[freeze],
            "Your principal may not freeze or release this repository.",
            "Freeze permission could not be checked.",
        ),
    }
}

/// The value the view shows instead of the value of a key that names a
/// credential: the key is there, its value never is.
const REDACTED: &str = "[REDACTED]";

/// The words a key may carry for its value to be a secret the view never
/// shows. It is the vocabulary the deployment logs redact with.
const SENSITIVE_KEYS: [&str; 8] = [
    "token",
    "password",
    "passwd",
    "secret",
    "private_key",
    "api_key",
    "apikey",
    "credential",
];

/// Whether a settings key names a credential, by the redaction vocabulary.
fn the_sensitive(key: &str) -> bool {
    let key = key.to_ascii_lowercase();
    SENSITIVE_KEYS.iter().any(|word| key.contains(word)) || key.ends_with("_key")
}

/// The redacted view of the settings: every key that names a credential keeps
/// its place and loses its value, wherever it sits in the document. A value
/// that is not under such a key is what the repository declares and what the
/// editor needs to see to edit it.
fn the_redacted(value: &Value) -> Value {
    match value {
        Value::Object(map) => Value::Object(
            map.iter()
                .map(|(key, value)| {
                    if the_sensitive(key) {
                        (key.clone(), Value::String(REDACTED.to_string()))
                    } else {
                        (key.clone(), the_redacted(value))
                    }
                })
                .collect(),
        ),
        Value::Array(items) => Value::Array(items.iter().map(the_redacted).collect()),
        other => other.clone(),
    }
}

/// The version a conditional write demands, as the `If-Match` header says it.
///
/// The value is the configuration version the `ETag` of the read carried,
/// quoted or bare; `*` carries no expectation. A header that says something
/// else is a request that does not say what it says.
fn the_expected_version(headers: &HeaderMap) -> Result<Option<u64>, CatalogRepositoryError> {
    let Some(value) = headers.get(header::IF_MATCH) else {
        return Ok(None);
    };
    let text = value
        .to_str()
        .map_err(|_| CatalogRepositoryError::BadRequest("the If-Match header is not text".into()))?
        .trim();
    if text == "*" {
        return Ok(None);
    }
    let unquoted = text
        .strip_prefix('"')
        .and_then(|rest| rest.strip_suffix('"'))
        .unwrap_or(text);
    unquoted
        .parse::<u64>()
        .map(Some)
        .map_err(|_| {
            CatalogRepositoryError::BadRequest(
                "the If-Match header is not a configuration version".to_string(),
            )
        })
}

/// Resolve the repository of the verified account a configuration read or
/// edit targets, and decide the Cedar read permission over it.
///
/// Another account's repository is the same 404 as one that never existed.
/// A denial or an undecidable outcome of `ReadRepository` is a 403, audited.
async fn the_configuration_target(
    state: &AppState,
    context: &VerifiedContext,
    name: &str,
    correlation: &str,
) -> Result<RepositoryDescriptor, CatalogRepositoryError> {
    let reader = state
        .catalog_reader
        .as_ref()
        .ok_or(CatalogRepositoryError::Unavailable)?;
    let repository = match reader.repository(context.account().as_str(), name).await {
        Ok(repository) => repository,
        Err(CatalogError::Missing { .. } | CatalogError::Denied { .. }) => {
            return Err(CatalogRepositoryError::NotFound);
        }
        Err(error) => return Err(the_catalog_error(error)),
    };
    let action = crate::actions::read_repository();
    let outcome = state
        .authorize_resource
        .execute_repository(context.clone(), action.clone(), &repository)
        .map_err(|_| CatalogRepositoryError::Internal)?;
    if !outcome.allows_access() {
        record_audit(
            state,
            context.principal().subject().as_str(),
            context.account().as_str(),
            &action.to_string(),
            &repository.hrn.to_string(),
            match outcome {
                AuthorizationOutcome::Indeterminate(_) => AuditResult::Failed,
                _ => AuditResult::Denied,
            },
            correlation,
        );
        return Err(CatalogRepositoryError::Forbidden);
    }
    Ok(repository)
}

/// The body of an edit of the configuration.
///
/// The fields are the ones an edit may name, and no other: a field the body
/// does not name is left exactly as it is, and a body that names anything
/// else is refused. `null` removes what the field declares; a value declares
/// it.
#[derive(Debug, Deserialize, utoipa::ToSchema)]
#[serde(deny_unknown_fields)]
pub struct PatchConfigurationBody {
    /// The ABAC tags of the repository, as the tag-based policies read them.
    /// Absent: untouched. `null`: cleared. A list: replaces them.
    #[serde(default, deserialize_with = "the_optional_field")]
    #[schema(value_type = Vec<String>, nullable = true)]
    pub tags: Option<Option<Vec<String>>>,
    /// The declaration of evidence admission. Absent: untouched. `null`:
    /// removed. A declaration: declared, and reached through the egress
    /// allow-list at declaration time.
    #[serde(default, deserialize_with = "the_optional_field")]
    #[schema(value_type = AdmissionChange, nullable = true)]
    pub admission: Option<Option<AdmissionChange>>,
    /// The declaration of the publication freeze. Absent: untouched. `null`:
    /// released. A declaration: declared.
    #[serde(default, deserialize_with = "the_optional_field")]
    #[schema(value_type = FreezeChange, nullable = true)]
    pub freeze: Option<Option<FreezeChange>>,
    /// The configuration version the caller read, as `GET` served it. The
    /// edit only lands while the stored configuration still carries it: a
    /// stale expectation is a `412` and nothing is written.
    #[serde(default)]
    pub expected_version: Option<u64>,
}

/// Reads a field that says three things — absent, `null`, or a value. The
/// default reader of `serde` collapses `null` and absent into one `None`;
/// this one keeps the removal apart from the omission.
fn the_optional_field<'de, T, D>(deserializer: D) -> Result<Option<Option<T>>, D::Error>
where
    T: Deserialize<'de>,
    D: serde::Deserializer<'de>,
{
    Ok(Some(Option::<T>::deserialize(deserializer)?))
}

/// The admission a change declares, as the runtime validators read it back.
#[derive(Debug, Deserialize, utoipa::ToSchema)]
pub struct AdmissionChange {
    /// The evidence the repository requires (`integrity`, `scan`); it can
    /// never be empty: a declaration that requires nothing would admit
    /// everything.
    pub required: Vec<String>,
    /// The version of the repository's admission policy; the runtime default
    /// when omitted.
    #[serde(default)]
    pub policy_version: Option<String>,
    /// The external provider of evidence, if any; its address is checked
    /// against the egress allow-list at declaration time.
    #[serde(default)]
    pub provider: Option<AdmissionProviderChange>,
}

/// The external provider an admission change names.
#[derive(Debug, Deserialize, utoipa::ToSchema)]
pub struct AdmissionProviderChange {
    /// Where the report is requested.
    pub url: String,
    /// Who the provider is.
    pub id: String,
    /// Which version of it, stamped on the decision.
    pub version: String,
}

/// The freeze a change declares, as the runtime validators read it back.
#[derive(Debug, Deserialize, utoipa::ToSchema)]
pub struct FreezeChange {
    /// What the freeze blocks: `all` (every write) or `existing` (changes to
    /// what is published; new names are admitted).
    pub scope: String,
    /// Why, for the operator's log; 1 to 200 characters.
    pub reason: String,
    /// When the freeze ends by itself, as an RFC 3339 instant.
    #[serde(default)]
    pub until: Option<String>,
}

impl FreezeChange {
    /// The declaration as the settings carry it.
    fn declaration(&self) -> Value {
        let mut object = serde_json::Map::new();
        object.insert("scope".to_string(), Value::String(self.scope.clone()));
        object.insert("reason".to_string(), Value::String(self.reason.clone()));
        if let Some(until) = &self.until {
            object.insert("until".to_string(), Value::String(until.clone()));
        }
        Value::Object(object)
    }
}

impl AdmissionChange {
    /// The declaration as the settings carry it.
    fn declaration(&self) -> Value {
        let mut object = serde_json::Map::new();
        object.insert(
            "required".to_string(),
            Value::Array(
                self.required
                    .iter()
                    .map(|requirement| Value::String(requirement.clone()))
                    .collect(),
            ),
        );
        if let Some(policy_version) = &self.policy_version {
            object.insert(
                "policy_version".to_string(),
                Value::String(policy_version.clone()),
            );
        }
        if let Some(provider) = &self.provider {
            object.insert(
                "provider".to_string(),
                serde_json::json!({
                    "url": provider.url,
                    "id": provider.id,
                    "version": provider.version,
                }),
            );
        }
        Value::Object(object)
    }
}

/// `GET /api/v1/catalog/repositories/{name}/configuration`
///
/// The effective configuration of a repository, redacted: the keys that name
/// a credential are there, their values never are. The `ETag` carries the
/// configuration version, and the conditional edit carries it back.
#[utoipa::path(
    get,
    path = "/api/v1/catalog/repositories/{name}/configuration",
    operation_id = "get_catalog_repository_configuration",
    tag = "catalog-repositories",
    summary = "Leer la configuración efectiva y redactada de un repositorio",
    description = "Requiere Bearer verificado y permiso Cedar ReadRepository sobre el repositorio (la denegación y el resultado indeterminado quedan auditados y responden 403). La vista es la configuración efectiva con los valores de las claves que nombran una credencial sustituidos por la marca de redacción: se ve que una credencial está declarada, nunca su valor. El campo actions anticipa, por separado para etiquetas, admisión y freeze, si el principal puede pedir cada cambio: es una vista previa que gobierna la presentación y no concede nada, porque cada escritura vuelve a decidir Cedar al recibirla, y una acción que no se pudo comprobar se presenta como no disponible con su motivo. El encabezado ETag lleva la versión de la configuración, que es la que una edición condicional devuelve en If-Match o en expected_version. El repositorio de otra cuenta se esconde tras el mismo 404 que uno que no existe. Error bodies contain JSON text served as plain text, not application/json.",
    security(("bearer_auth" = [])),
    params(("name" = String, Path, description = "El nombre del repositorio dentro de la cuenta verificada.")),
    responses(
        (status = 200, description = "La configuración efectiva redactada: repositorio, versión (la que lleva el encabezado ETag), última escritura y ajustes con los secretos redactados.", body = ConfigurationView, content_type = "application/json", headers(("ETag" = String, description = "La versión de la configuración, entre comillas"))),
        (status = 401, description = "Missing or invalid credential.", body = String, content_type = "text/plain; charset=utf-8", headers(("WWW-Authenticate" = String, description = "Bearer"))),
        (status = 403, description = "Cedar denegó ReadRepository o no pudo decidir; la decisión queda auditada; texto plano.", body = String, content_type = "text/plain; charset=utf-8"),
        (status = 404, description = "El repositorio no existe en la cuenta verificada; texto plano.", body = String, content_type = "text/plain; charset=utf-8"),
        (status = 500, description = "Los ajustes guardados no se pueden leer, el catálogo guarda datos corruptos o el autorizador Cedar falló; texto plano.", body = String, content_type = "text/plain; charset=utf-8"),
        (status = 503, description = "El lector del catálogo no está disponible, o el proveedor de autenticación no responde; texto plano.", body = String, content_type = "text/plain; charset=utf-8")
    )
)]
pub async fn get_configuration(
    State(state): State<AppState>,
    axum::extract::Path(name): axum::extract::Path<String>,
    headers: HeaderMap,
) -> Result<Response, CatalogRepositoryError> {
    let context = the_context(&state, &headers)
        .await
        .map_err(|failure| match failure {
            Authentication::Unauthorized => CatalogRepositoryError::Unauthorized,
            Authentication::Unavailable => CatalogRepositoryError::Unavailable,
        })?;
    let correlation = correlation_id(&headers, &state.identity);
    let repository = the_configuration_target(&state, &context, &name, &correlation).await?;
    let actions = the_configuration_actions(&state, &context, &repository).await;
    let view = ConfigurationView {
        repository: repository.repo_key.clone(),
        version: repository.config.version,
        updated_at: repository.updated_at,
        settings: the_redacted(&repository.config.config_settings),
        actions,
    };
    let mut response = Json(view).into_response();
    if let Ok(value) = header::HeaderValue::from_str(&format!("\"{}\"", repository.config.version))
    {
        response.headers_mut().insert(header::ETAG, value);
    }
    Ok(response)
}

/// `PATCH /api/v1/catalog/repositories/{name}/configuration`
///
/// An edit of the declared configuration. The body names the fields it
/// changes and nothing else happens: an edit that omits a field preserves it,
/// including the settings it does not know about. Every field it names asks
/// for the management action of that section, and the edit itself asks for
/// `ManageRepositoryConfiguration`. The write is conditional: it only lands
/// while the stored configuration still carries the version the editor read.
#[utoipa::path(
    patch,
    path = "/api/v1/catalog/repositories/{name}/configuration",
    operation_id = "patch_catalog_repository_configuration",
    tag = "catalog-repositories",
    summary = "Editar parcialmente la configuración declarada de un repositorio",
    description = "Requiere Bearer verificado y permiso Cedar ManageRepositoryConfiguration sobre el repositorio (la denegación y el resultado indeterminado quedan auditados y responden 403); cada campo que el cuerpo nombra pide además su acción de gestión: ManageRepositoryTags para tags, ManageRepositoryAdmission para admission (con el proveedor comprobado contra la lista de egreso al declararlo) y ManageRepositoryFreeze para freeze. El cuerpo admite exactamente cuatro campos: tags, admission, freeze y expected_version; un campo omitido se conserva tal cual está, incluidos los ajustes que este corte no nombra, y un cuerpo que nombre cualquier otro campo es un 400. Un campo presente dice tres cosas: valor lo declara, null lo retira y la omisión no lo toca. Las declaraciones se validan con las mismas reglas que las sirven: una declaración ilegible no escribe nada y responde 400. La escritura es condicional: con expected_version en el cuerpo o If-Match en el encabezado, solo aterriza mientras la configuración guardada lleva la versión que el editor leyó; desfasada responde 412, no escribe nada y nombra la versión guardada.",
    security(("bearer_auth" = [])),
    params(("name" = String, Path, description = "El nombre del repositorio dentro de la cuenta verificada.")),
    request_body(content = PatchConfigurationBody, content_type = "application/json", description = "Los campos que el cambio nombra; lo que no nombra se conserva. Las declaraciones de admission y freeze llevan la misma forma que las sirven."),
    responses(
        (status = 200, description = "La configuración quedó escrita: la vista redactada del nuevo estado, con el ETag de la versión nueva.", body = ConfigurationView, content_type = "application/json", headers(("ETag" = String, description = "La versión de la configuración escrita, entre comillas"))),
        (status = 400, description = "El cuerpo no es legible, nombra un campo desconocido, una declaración no se puede leer, el proveedor de admission no está en la lista de egreso o el encabezado If-Match no es una versión legible; texto plano.", body = String, content_type = "text/plain; charset=utf-8"),
        (status = 401, description = "Missing or invalid credential.", body = String, content_type = "text/plain; charset=utf-8", headers(("WWW-Authenticate" = String, description = "Bearer"))),
        (status = 403, description = "Cedar denegó ManageRepositoryConfiguration o la acción de gestión de una sección nombrada, o no pudo decidir; la decisión queda auditada; texto plano.", body = String, content_type = "text/plain; charset=utf-8"),
        (status = 404, description = "El repositorio no existe en la cuenta verificada; texto plano.", body = String, content_type = "text/plain; charset=utf-8"),
        (status = 412, description = "La versión esperada (expected_version o If-Match) no es la guardada: la configuración se movió bajo el editor, nada se escribió y el cuerpo nombra ambas versiones; texto plano.", body = String, content_type = "text/plain; charset=utf-8"),
        (status = 409, description = "El escritor del catálogo reportó un conflicto al guardar la configuración; texto plano.", body = String, content_type = "text/plain; charset=utf-8"),
        (status = 500, description = "Los ajustes guardados no se pueden leer, el catálogo guarda datos corruptos o el autorizador Cedar falló; texto plano.", body = String, content_type = "text/plain; charset=utf-8"),
        (status = 503, description = "El lector o el escritor del catálogo no están disponibles, o el proveedor de autenticación no responde; texto plano.", body = String, content_type = "text/plain; charset=utf-8")
    )
)]
pub async fn patch_configuration(
    State(state): State<AppState>,
    axum::extract::Path(name): axum::extract::Path<String>,
    headers: HeaderMap,
    request: axum::extract::Request<Body>,
) -> Result<Response, CatalogRepositoryError> {
    let context = the_context(&state, &headers)
        .await
        .map_err(|failure| match failure {
            Authentication::Unauthorized => CatalogRepositoryError::Unauthorized,
            Authentication::Unavailable => CatalogRepositoryError::Unavailable,
        })?;
    let correlation = correlation_id(&headers, &state.identity);
    let account = context.account().as_str().to_string();
    let actor = context.principal().subject().as_str().to_string();

    // The body is parsed only after the authentication: a missing or
    // invalid credential is always a 401, even when the body is not
    // readable.
    let body = to_bytes(request.into_body(), 64 * 1024)
        .await
        .map_err(|_| CatalogRepositoryError::BadRequest("the body is not readable".to_string()))?;
    let patch: PatchConfigurationBody = serde_json::from_slice(&body).map_err(|error| {
        CatalogRepositoryError::BadRequest(format!("the body is not an edit: {error}"))
    })?;

    let repository = the_configuration_target(&state, &context, &name, &correlation).await?;
    let action = crate::actions::manage_repository_configuration();
    let outcome = state
        .authorize_resource
        .execute_repository(context.clone(), action.clone(), &repository)
        .map_err(|_| CatalogRepositoryError::Internal)?;
    if !outcome.allows_access() {
        record_audit(
            &state,
            &actor,
            &account,
            &action.to_string(),
            &repository.hrn.to_string(),
            match outcome {
                AuthorizationOutcome::Indeterminate(_) => AuditResult::Failed,
                _ => AuditResult::Denied,
            },
            &correlation,
        );
        return Err(CatalogRepositoryError::Forbidden);
    }

    // The version the edit demands: the body names it, or the `If-Match`
    // header does. Both naming different versions is a request that does
    // not say what it says.
    let header_version = the_expected_version(&headers)?;
    let expected_version = match (patch.expected_version, header_version) {
        (Some(body_version), Some(header)) if body_version != header => {
            return Err(CatalogRepositoryError::BadRequest(
                "the expected_version of the body and the If-Match header name different versions"
                    .to_string(),
            ));
        }
        (Some(body_version), _) => Some(body_version),
        (None, header) => header,
    };

    // The proposed settings: what is there, with only the named fields
    // replaced. An edit that omits a field preserves it — including the
    // settings this cut does not name.
    let mut settings = repository.config.config_settings.clone();
    let object = settings
        .as_object_mut()
        .ok_or(CatalogRepositoryError::Corrupt)?;
    if let Some(tags) = &patch.tags {
        match tags {
            Some(tags) => {
                object.insert(
                    crate::authorization::REPOSITORY_TAGS_SETTING.to_string(),
                    Value::Array(
                        tags.iter()
                            .map(|tag| Value::String(tag.clone()))
                            .collect(),
                    ),
                );
            }
            None => {
                object.remove(crate::authorization::REPOSITORY_TAGS_SETTING);
            }
        }
    }
    if let Some(admission) = &patch.admission {
        match admission {
            Some(admission) => {
                object.insert("admission".to_string(), admission.declaration());
            }
            None => {
                object.remove("admission");
            }
        }
    }
    if let Some(freeze) = &patch.freeze {
        match freeze {
            Some(freeze) => {
                object.insert(crate::publish_freeze::FREEZE_SETTING.to_string(), freeze.declaration());
            }
            None => {
                object.remove(crate::publish_freeze::FREEZE_SETTING);
            }
        }
    }
    let proposed = RepositoryConfig {
        version: repository.config.version,
        digest_scope: repository.config.digest_scope,
        config_settings: settings,
    };

    // Every section the edit names asks for the management action of that
    // section, decided over the proposed settings: a policy can limit which
    // tags a principal may assign, and a declaration that the runtime
    // validators cannot read is refused before anything is written.
    let hrn = &repository.hrn;
    if patch.tags.is_some() {
        require_scoped_action(
            &state,
            &context,
            hrn,
            &proposed,
            &correlation,
            crate::actions::manage_repository_tags(),
        )?;
    }
    if let Some(admission) = &patch.admission {
        require_scoped_action(
            &state,
            &context,
            hrn,
            &proposed,
            &correlation,
            crate::actions::manage_repository_admission(),
        )?;
        if admission.is_some() {
            let declared = crate::admission::AdmissionConfig::from_settings(&proposed.config_settings)
                .map_err(CatalogRepositoryError::BadRequest)?;
            if let Some(provider) = declared.and_then(|declared| declared.provider) {
                let allowed = state
                    .proxy_plane
                    .as_ref()
                    .is_some_and(|plane| plane.fetcher.check_destination(&provider.url).is_ok());
                if !allowed {
                    return Err(CatalogRepositoryError::BadRequest(
                        "the admission provider is not in the egress allow-list of this service"
                            .to_string(),
                    ));
                }
            }
        }
    }
    if let Some(freeze) = &patch.freeze {
        require_scoped_action(
            &state,
            &context,
            hrn,
            &proposed,
            &correlation,
            crate::actions::manage_repository_freeze(),
        )?;
        if freeze.is_some() {
            crate::publish_freeze::FreezeConfig::from_settings(&proposed.config_settings)
                .map_err(CatalogRepositoryError::BadRequest)?;
        }
    }

    // The conditional write: the store only moves the configuration while
    // it still carries the version the editor read. A stale expectation is
    // refused by the store itself, and nothing is written.
    let writer = state
        .catalog_writer
        .as_ref()
        .ok_or(CatalogRepositoryError::Unavailable)?;
    let written = match writer
        .update_config_expected(&account, &repository.repo_key, expected_version, proposed)
        .await
    {
        Ok(descriptor) => descriptor,
        Err(CatalogError::PreconditionFailed { detail, .. }) => {
            record_audit(
                &state,
                &actor,
                &account,
                &action.to_string(),
                &repository.hrn.to_string(),
                AuditResult::Denied,
                &correlation,
            );
            return Err(CatalogRepositoryError::Precondition(detail));
        }
        Err(error) => {
            record_audit(
                &state,
                &actor,
                &account,
                &action.to_string(),
                &repository.hrn.to_string(),
                AuditResult::Failed,
                &correlation,
            );
            return Err(the_catalog_error(error));
        }
    };
    record_audit(
        &state,
        &actor,
        &account,
        &action.to_string(),
        &repository.hrn.to_string(),
        AuditResult::Allowed,
        &correlation,
    );
    let actions = the_configuration_actions(&state, &context, &written).await;
    let view = ConfigurationView {
        repository: written.repo_key.clone(),
        version: written.config.version,
        updated_at: written.updated_at,
        settings: the_redacted(&written.config.config_settings),
        actions,
    };
    let mut response = Json(view).into_response();
    if let Ok(value) = header::HeaderValue::from_str(&format!("\"{}\"", written.config.version)) {
        response.headers_mut().insert(header::ETAG, value);
    }
    Ok(response)
}

/// Gate every write of repository tags behind `ManageRepositoryTags`.
///
/// It is a no-op only when the settings carry no `tags` key at all: an empty
/// `tags: []` is still a tag write and needs the action. The decision
/// evaluates the **proposed** tags as `resource.tags` of the repository being
/// created (plus the account namespace), so a policy can limit which tags a
/// principal may assign. The repository does not exist yet, which is why
/// `CreateRepository` itself keeps using the unscoped resource. Invalid tags are a bad
/// request; a denial or an undecidable outcome is a 403 (fail closed). Any
/// future endpoint that changes the tags of an existing repository must call
/// this same gate with the new configuration.
pub(crate) fn require_tag_management(
    state: &AppState,
    context: &VerifiedContext,
    hrn: &Hrn,
    config: &RepositoryConfig,
    correlation: &str,
) -> Result<(), CatalogRepositoryError> {
    if config
        .config_settings
        .get(crate::authorization::REPOSITORY_TAGS_SETTING)
        .is_none()
    {
        return Ok(());
    }
    require_scoped_action(
        state,
        context,
        hrn,
        config,
        correlation,
        crate::actions::manage_repository_tags(),
    )
}

/// Gate the declaration of evidence admission behind `ManageRepositoryAdmission`
/// and check the provider against the administrator's egress allow-list **at
/// declaration time** (HSP-153). `CreateRepository` never implies the action:
/// the declaration names a URL the service will call out to.
///
/// The Cedar decision comes first (403); an unusable declaration or a provider
/// outside the allow-list is a 400, and nothing is created.
pub(crate) fn require_admission_management(
    state: &AppState,
    context: &VerifiedContext,
    hrn: &Hrn,
    config: &RepositoryConfig,
    correlation: &str,
) -> Result<(), CatalogRepositoryError> {
    if config.config_settings.get("admission").is_none() {
        return Ok(());
    }
    require_scoped_action(
        state,
        context,
        hrn,
        config,
        correlation,
        crate::actions::manage_repository_admission(),
    )?;
    let declared = crate::admission::AdmissionConfig::from_settings(&config.config_settings)
        .map_err(CatalogRepositoryError::BadRequest)?;
    if let Some(provider) = declared.and_then(|declared| declared.provider) {
        let allowed = state
            .proxy_plane
            .as_ref()
            .is_some_and(|plane| plane.fetcher.check_destination(&provider.url).is_ok());
        if !allowed {
            return Err(CatalogRepositoryError::BadRequest(
                "the admission provider is not in the egress allow-list of this service"
                    .to_string(),
            ));
        }
    }
    Ok(())
}

/// Gate the declaration of a publication freeze behind `ManageRepositoryFreeze`
/// (HSP-322). `CreateRepository` and `UploadAsset` never imply it.
///
/// An unreadable declaration is rejected (400) before this gate runs, so the
/// caller only learns about the validity of their own input; once the declaration
/// parses, the Cedar decision comes first (403) and nothing is created.
pub(crate) fn require_freeze_management(
    state: &AppState,
    context: &VerifiedContext,
    hrn: &Hrn,
    config: &RepositoryConfig,
    correlation: &str,
) -> Result<(), CatalogRepositoryError> {
    if config
        .config_settings
        .get(crate::publish_freeze::FREEZE_SETTING)
        .is_none()
    {
        return Ok(());
    }
    require_scoped_action(
        state,
        context,
        hrn,
        config,
        correlation,
        crate::actions::manage_repository_freeze(),
    )?;
    crate::publish_freeze::FreezeConfig::from_settings(&config.config_settings)
        .map_err(CatalogRepositoryError::BadRequest)?;
    Ok(())
}

/// The Cedar decision of `action` over the repository being declared, with its
/// proposed settings as the resource scope. A denial or an undecidable outcome
/// is a 403 (fail closed) and is audited.
fn require_scoped_action(
    state: &AppState,
    context: &VerifiedContext,
    hrn: &Hrn,
    config: &RepositoryConfig,
    correlation: &str,
    action: hodei_authz::ActionId,
) -> Result<(), CatalogRepositoryError> {
    let account = context.account().as_str();
    let scope = crate::authorization::repository_scope(account, &config.config_settings)
        .map_err(|error| CatalogRepositoryError::BadRequest(error.to_string()))?;
    let outcome = state
        .authorize_resource
        .execute_canonical_scoped(context.clone(), action.clone(), hrn, scope)
        .map_err(|_| CatalogRepositoryError::Internal)?;
    if outcome.allows_access() {
        return Ok(());
    }
    let result = match outcome {
        AuthorizationOutcome::Indeterminate(_) => AuditResult::Failed,
        _ => AuditResult::Denied,
    };
    record_audit(
        state,
        context.principal().subject().as_str(),
        account,
        &action.to_string(),
        &hrn.to_string(),
        result,
        correlation,
    );
    Err(CatalogRepositoryError::Forbidden)
}

/// The repositories the principal may read.
///
/// Cedar decides one by one. A denial is a decision and the repository
/// does not come out; a decision that could not be taken is not a
/// decision, and the list does not answer with nothing.
fn the_permitted(
    state: &AppState,
    context: &VerifiedContext,
    repositories: Vec<RepositoryDescriptor>,
) -> Result<Vec<RepositoryDescriptor>, CatalogRepositoryError> {
    let action = crate::actions::read_repository();
    let mut permitted = Vec::with_capacity(repositories.len());
    for repository in repositories {
        let outcome = state
            .authorize_resource
            .execute_repository(context.clone(), action.clone(), &repository)
            .map_err(|_| CatalogRepositoryError::Internal)?;
        match outcome {
            AuthorizationOutcome::Permit => permitted.push(repository),
            AuthorizationOutcome::Deny(_) => {}
            AuthorizationOutcome::Indeterminate(_) => return Err(CatalogRepositoryError::Internal),
        }
    }
    Ok(permitted)
}

/// What the console sees of a repository.
fn summary_of(repository: &RepositoryDescriptor) -> RepositorySummary {
    RepositorySummary {
        name: repository.repo_key.clone(),
        format: repository.format,
        mode: repository.mode,
        channel: ServeChannel::of(&repository.config),
    }
}

/// The configuration of the repository that is being declared.
///
/// The settings are the ones of the modality, and they are validated with
/// the same rules that serve them: a proxy without an upstream, or a
/// group without members, is a repository that cannot work, and it is
/// refused here rather than after it exists.
fn the_config(body: &CreateRepositoryBody) -> Result<RepositoryConfig, CatalogRepositoryError> {
    let mut config = RepositoryConfig::new(DigestScope::Global);
    if let Some(settings) = &body.settings {
        if !settings.is_object() {
            return Err(CatalogRepositoryError::BadRequest(
                "the settings are not an object".to_string(),
            ));
        }
        config.config_settings = settings.clone();
    }
    // Admission (HSP-153) gates the hosted raw publication only. A declaration
    // anywhere else would look gated and not be, so it is refused up front, and
    // so is one that cannot be read (never interpreted generously).
    if config.config_settings.get("admission").is_some() {
        if body.mode != RepositoryMode::Hosted || body.format != RepositoryFormat::Raw {
            return Err(CatalogRepositoryError::BadRequest(
                "admission is only supported on hosted raw repositories".to_string(),
            ));
        }
        crate::admission::AdmissionConfig::from_settings(&config.config_settings)
            .map_err(CatalogRepositoryError::BadRequest)?;
    }
    // The look-alike policy (HSP-322) gates the hosted npm publication only;
    // anywhere else it would look active and not be. An unreadable declaration
    // is refused, never interpreted generously.
    if crate::typosquat::TyposquatConfig::from_settings(&config.config_settings)
        .map_err(CatalogRepositoryError::BadRequest)?
        .is_some()
        && (body.mode != RepositoryMode::Hosted || body.format != RepositoryFormat::Npm)
    {
        return Err(CatalogRepositoryError::BadRequest(
            "typosquat is only supported on hosted npm repositories".to_string(),
        ));
    }
    // A freeze gates the hosted raw and npm publication only (HSP-322); on any
    // other surface it would look active and not be. Unreadable is refused.
    if crate::publish_freeze::FreezeConfig::from_settings(&config.config_settings)
        .map_err(CatalogRepositoryError::BadRequest)?
        .is_some()
        && (body.mode != RepositoryMode::Hosted
            || !matches!(body.format, RepositoryFormat::Raw | RepositoryFormat::Npm))
    {
        return Err(CatalogRepositoryError::BadRequest(
            "freeze is only supported on hosted raw and npm repositories".to_string(),
        ));
    }
    // The apt settings (pinned key, rotation window, age bound) are read with
    // the rules that serve them (HSP-324): a typo cannot silently weaken them.
    if body.format == RepositoryFormat::Apt && config.config_settings.get("apt").is_some() {
        crate::handlers::apt::validate_apt_settings(&config)
            .map_err(CatalogRepositoryError::BadRequest)?;
    }
    match body.mode {
        RepositoryMode::Hosted => Ok(config),
        RepositoryMode::Proxy => match UpstreamConfig::of(&config) {
            Ok(Some(_)) => Ok(config),
            Ok(None) => Err(CatalogRepositoryError::BadRequest(
                "the proxy settings do not declare an upstream".to_string(),
            )),
            Err(error) => Err(CatalogRepositoryError::BadRequest(error.to_string())),
        },
        RepositoryMode::Group => match GroupConfig::of(&config) {
            Ok(Some(_)) => Ok(config),
            Ok(None) => Err(CatalogRepositoryError::BadRequest(
                "the group settings do not declare its members".to_string(),
            )),
            Err(error) => Err(CatalogRepositoryError::BadRequest(error.to_string())),
        },
    }
}

/// Whether the name of a repository is one that can exist.
///
/// The name is the key of the repository inside the account, and it goes
/// on the wire and in the path of its content: it cannot have spaces,
/// slashes or control characters.
fn valid_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= MAX_NAME
        && name
            .chars()
            .all(|character| character.is_ascii_alphanumeric() || matches!(character, '-' | '_'))
}

/// The error of the catalog, translated into what the client sees.
fn the_catalog_error(error: CatalogError) -> CatalogRepositoryError {
    match error {
        CatalogError::InvalidRequest { detail } => CatalogRepositoryError::BadRequest(detail),
        CatalogError::Conflict { .. } => CatalogRepositoryError::Conflict,
        CatalogError::PreconditionFailed { detail, .. } => {
            CatalogRepositoryError::Precondition(detail)
        }
        CatalogError::Corrupt { .. } => CatalogRepositoryError::Corrupt,
        CatalogError::Unavailable { .. } => CatalogRepositoryError::Unavailable,
        _ => CatalogRepositoryError::Internal,
    }
}

#[cfg(test)]
mod tests {
    use hodei_authz::{DenyReason, IndeterminateReason};

    use super::*;

    #[test]
    fn configuration_preview_permits_only_when_every_outcome_permits() {
        let available = configuration_action_preview(
            &[AuthorizationOutcome::Permit, AuthorizationOutcome::Permit],
            "may not",
            "could not be checked",
        );
        assert!(
            matches!(available, ConfigurationActionView::Available),
            "{available:?}"
        );

        let denied = configuration_action_preview(
            &[
                AuthorizationOutcome::Permit,
                AuthorizationOutcome::Deny(DenyReason::NoMatchingPolicy),
            ],
            "may not change the tags",
            "could not be checked",
        );
        let denied = serde_json::to_value(denied).expect("the preview serializes");
        assert_eq!(denied["kind"], "unavailable");
        assert_eq!(denied["reason"], "may not change the tags");

        let undetermined = configuration_action_preview(
            &[AuthorizationOutcome::Indeterminate(
                IndeterminateReason::EvaluationError,
            )],
            "may not",
            "could not be checked",
        );
        let undetermined = serde_json::to_value(undetermined).expect("the preview serializes");
        assert_eq!(undetermined["kind"], "unavailable");
        assert_eq!(undetermined["reason"], "could not be checked");
    }
}
