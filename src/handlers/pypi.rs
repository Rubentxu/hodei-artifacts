//! The **PyPI** surface: `twine upload` and `pip install` against a
//! Hodei repository.
//!
//! Lives at `/pypi/{repository}/...` and speaks the Simple API: the grammar
//! of names, files and documents is in `hodei_catalog::pypi`
//! (pure) and here there is only what needs effects.
//!
//! # The routes
//!
//! - `GET /pypi/{repository}/simple/` — the index of projects.
//! - `GET /pypi/{repository}/simple/{project}/` — the page of a
//!   project.
//! - `GET /pypi/{repository}/files/{project}/{file}` — the distribution.
//! - `POST /pypi/{repository}/` — the upload (`twine upload`).
//! - `POST /pypi/{repository}/yank` — withdraw a version.
//!
//! # How it authenticates
//!
//! `pip` and `twine` cannot send a `Bearer`: both use
//! basic authentication. That is why this surface accepts both forms: the
//! `Bearer` header with the platform credential, and the basic one, whose
//! password **is** the platform credential (the user is
//! informative), as in the OCI token endpoint.
//!
//! What can be done is decided by Cedar on each request, as in the rest
//! of the surfaces: the credential carries an identity, not permissions.
//!
//! # The index is written by this page
//!
//! The HTML that comes out of here is rendered by this service, with the values
//! escaped. A proxy does not return the upstream's HTML: it renders it again
//! with what the upstream declared in its JSON. An upstream may
//! publish whatever it wants in its HTML; what the client receives from here
//! cannot be injected by it.
//!
//! # A project's document
//!
//! It is a **snapshot**: each publication and each withdrawal writes a new
//! document in the content store and moves the path pointer
//! with a precondition on the previous digest. Distributions
//! are immutable content at their own path, and are not touched when rewriting
//! the document.
//!
//! # What is checked on an upload
//!
//! The hash the client declares must be that of the bytes that
//! arrived, and the name and version must be those of the file
//! name. A client that lies does not publish: the index cannot promise
//! a hash that is not that of the content being downloaded.

use axum::{
    body::Body,
    extract::{FromRequest, OriginalUri, State},
    http::{HeaderMap, HeaderValue, Method, Request, StatusCode, header},
    response::{IntoResponse, Response},
};
use base64::Engine as _;
use hodei_authz::VerifiedContext;
use hodei_catalog::{
    PackageCoordinates, RepositoryDescriptor, RepositoryFormat, RepositoryMode, UpstreamConfig,
    pypi::{self, FileEntry, ProjectDocument, ProjectName, Route},
};
use hodei_evidence::domain::content::ContentDigest;
use hodei_hub::blob::{BlobStore, BlobWriteSession, CommitExpectation};
use serde_json::Value;
use url::Url;

use crate::app_state::AppState;
use crate::audit::AuditResult;
use crate::handlers::{bearer_token, correlation_id, record_audit};
use crate::public_url::TheOrigin;
use crate::publication::{
    AuthorizedWrite, ImmutableAssetPublication, PublicationError, SnapshotError, SnapshotOutcome,
    SnapshotSpec, SnapshotTransition, TwoPhasePublishError, WriteGateError, authorize_write,
    publish_artifact_and_snapshot_in_state, update_snapshot_in_state,
};
use crate::quota::{ContentTransition, QuotaTicket};
use crate::raw::conditional;
use crate::resolution::{
    ResolutionError as RawApiError, apply_common_headers, the_admission_error, the_blob_error,
    the_catalog, the_content_store, the_current_asset, the_decision, the_proxy_asset_at,
    the_publication_error, the_quota_admission, the_repository_in, verify_credential_context,
};
use crate::upload_budget::UploadBudgetRefusal;

/// How many fields an upload may carry.
///
/// `twine` sends a few: the action, the protocol version, the
/// name, the version, the hash, the `requires-python` and the file. A
/// limit that is far too high and one that is too low give away a client that is not a
/// client.
const MAX_PARTS: usize = 64;

/// What the client is told when the retries run out.
const CONTENDED: &str = "the project is being updated concurrently; retry it";

/// What happens to a request that cannot be served.
#[derive(Debug)]
pub enum Failure {
    /// An error from the shared surface.
    Raw(RawApiError),
    /// An error from the PyPI protocol.
    Pypi(pypi::PypiError),
    /// Refusal from the global upload memory/concurrency budget.
    Budget(UploadBudgetRefusal),
    /// A status and a reason.
    Plain(StatusCode, String),
}

impl From<RawApiError> for Failure {
    fn from(error: RawApiError) -> Self {
        Self::Raw(error)
    }
}

impl From<pypi::PypiError> for Failure {
    fn from(error: pypi::PypiError) -> Self {
        Self::Pypi(error)
    }
}

impl From<UploadBudgetRefusal> for Failure {
    fn from(error: UploadBudgetRefusal) -> Self {
        Self::Budget(error)
    }
}

impl From<WriteGateError> for Failure {
    fn from(error: WriteGateError) -> Self {
        Self::Raw(error.into())
    }
}

impl From<PublicationError> for Failure {
    fn from(error: PublicationError) -> Self {
        Self::Raw(error.into())
    }
}

fn map_snapshot_error(error: SnapshotError<Failure>) -> Failure {
    match error {
        SnapshotError::NotFound => RawApiError::NotFound.into(),
        SnapshotError::Contended { .. } => Failure::plain(StatusCode::CONFLICT, CONTENDED),
        SnapshotError::Publication(err) => err.into(),
        SnapshotError::Transform(err) => err,
    }
}

impl Failure {
    fn plain(status: StatusCode, reason: &str) -> Self {
        Self::Plain(status, reason.to_string())
    }

    pub(crate) fn status_and_message(&self) -> (StatusCode, String) {
        match self {
            Self::Raw(error) => match error {
                RawApiError::Unauthorized => (StatusCode::UNAUTHORIZED, "unauthorized".into()),
                RawApiError::Forbidden => (StatusCode::FORBIDDEN, "forbidden".into()),
                RawApiError::NotFound => (StatusCode::NOT_FOUND, "not found".into()),
                RawApiError::BadRequest(reason) => (StatusCode::BAD_REQUEST, (*reason).into()),
                RawApiError::PreconditionFailed => (
                    StatusCode::PRECONDITION_FAILED,
                    "precondition failed".into(),
                ),
                RawApiError::RangeNotSatisfiable(_) => (
                    StatusCode::RANGE_NOT_SATISFIABLE,
                    "the range is not satisfiable".into(),
                ),
                RawApiError::PayloadTooLarge => (
                    StatusCode::PAYLOAD_TOO_LARGE,
                    "the content is larger than this service accepts".into(),
                ),
                RawApiError::Quota(refusal) => match refusal {
                    crate::quota::QuotaRefusal::StorageOver { .. } => (
                        StatusCode::PAYLOAD_TOO_LARGE,
                        "the content would take this account past its stored quota".into(),
                    ),
                    crate::quota::QuotaRefusal::UploadsSaturated { .. } => (
                        StatusCode::TOO_MANY_REQUESTS,
                        "this account already has as many uploads in flight as it may have".into(),
                    ),
                },
                RawApiError::Conflict(reason) => (StatusCode::CONFLICT, (*reason).into()),
                RawApiError::Unavailable => (
                    StatusCode::SERVICE_UNAVAILABLE,
                    "the PyPI surface is not available".into(),
                ),
                RawApiError::NotImplemented(reason) => {
                    (StatusCode::NOT_IMPLEMENTED, (*reason).into())
                }
                RawApiError::MethodNotAllowed(reason) => {
                    (StatusCode::METHOD_NOT_ALLOWED, (*reason).into())
                }
                RawApiError::BadGateway(reason) => (StatusCode::BAD_GATEWAY, (*reason).into()),
                RawApiError::Untrustworthy(reason) => (StatusCode::BAD_GATEWAY, (*reason).into()),
                RawApiError::GatewayTimeout => (
                    StatusCode::GATEWAY_TIMEOUT,
                    "the upstream did not answer".into(),
                ),
                RawApiError::Offline(reason) => (StatusCode::SERVICE_UNAVAILABLE, (*reason).into()),
                RawApiError::ReservedNamespace(reason) => (StatusCode::FORBIDDEN, reason.clone()),
                RawApiError::Admission(_) => error.the_verdict(),
                // A message that was only known at runtime travels with
                // the error and says what it says.
                RawApiError::Runtime { status, message } => (*status, message.to_string()),
                // The named verdicts of the verified read speak for
                // themselves (HSP-405): unwired spool and spool
                // saturation are the 503s they are named to be.
                RawApiError::VerifiedSpoolUnwired | RawApiError::SpoolSaturated { .. } => {
                    error.the_verdict()
                }
                RawApiError::Internal => (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "the service failed to answer".into(),
                ),
            },
            Self::Pypi(error) => match error {
                pypi::PypiError::InvalidName(_)
                | pypi::PypiError::InvalidFileName(_)
                | pypi::PypiError::InvalidVersion(_)
                | pypi::PypiError::MissingField(_)
                | pypi::PypiError::MissingFile
                | pypi::PypiError::Mismatch(_)
                | pypi::PypiError::DigestMismatch
                | pypi::PypiError::InvalidPath(_) => (StatusCode::BAD_REQUEST, error.message()),
                pypi::PypiError::FileExists => (
                    StatusCode::CONFLICT,
                    "the distribution is already published in this project".into(),
                ),
                pypi::PypiError::UnknownFile(_) => (StatusCode::NOT_FOUND, "not found".into()),
                pypi::PypiError::InvalidDocument(_) => (
                    StatusCode::BAD_GATEWAY,
                    "the stored project document is not valid".into(),
                ),
            },
            Self::Budget(refusal) => match refusal {
                UploadBudgetRefusal::ExceedsBudget => {
                    (StatusCode::PAYLOAD_TOO_LARGE, refusal.to_string())
                }
                UploadBudgetRefusal::Saturated { .. } => {
                    (StatusCode::SERVICE_UNAVAILABLE, refusal.to_string())
                }
            },
            Self::Plain(status, reason) => (*status, reason.clone()),
        }
    }

    fn retry_after_secs(&self) -> Option<u64> {
        match self {
            Self::Raw(error) => error.the_retry_after(),
            Self::Budget(UploadBudgetRefusal::Saturated { retry_after_secs }) => {
                Some(*retry_after_secs)
            }
            _ => None,
        }
    }

    /// The content length when the response is a `416`.
    ///
    /// RFC 9110 asks that the response to a range that cannot be served
    /// state in `Content-Range` the length of what exists: without that
    /// header the client does not even know how much there is.
    fn unsatisfiable_length(&self) -> Option<u64> {
        match self {
            Self::Raw(RawApiError::RangeNotSatisfiable(length)) => Some(*length),
            _ => None,
        }
    }
}

impl IntoResponse for Failure {
    fn into_response(self) -> Response {
        let (status, message) = self.status_and_message();
        let mut response = (status, message).into_response();
        // The advice on when to come back travels with the refusal for
        // saturation, in this surface as well: the verdict is a single
        // one, and the header is not a detail of the raw transport.
        if let Some(seconds) = self.retry_after_secs()
            && let Ok(value) = HeaderValue::from_str(&seconds.to_string())
        {
            response.headers_mut().insert(header::RETRY_AFTER, value);
        }
        response.headers_mut().insert(
            header::CONTENT_TYPE,
            HeaderValue::from_static("text/plain; charset=utf-8"),
        );
        if status == StatusCode::UNAUTHORIZED {
            response.headers_mut().insert(
                header::WWW_AUTHENTICATE,
                HeaderValue::from_static("Basic realm=\"hodei\", Bearer"),
            );
        }
        if let Some(length) = self.unsatisfiable_length()
            && let Ok(value) =
                HeaderValue::from_str(&crate::raw::range::the_unsatisfiable_range(length))
        {
            response.headers_mut().insert(header::CONTENT_RANGE, value);
        }
        response
    }
}

/// The repository and the rest of the path of `/pypi/{repository}/{rest}`.
fn the_split(uri: &OriginalUri) -> Result<(String, String), Failure> {
    let rest = uri
        .path()
        .strip_prefix("/pypi/")
        .ok_or(RawApiError::NotFound)?;
    let (repository, rest) = match rest.split_once('/') {
        Some((repository, rest)) => (repository, rest),
        // `/pypi/{repository}` alone: the `twine` upload, which publishes
        // at the root of the repository.
        None => (rest, ""),
    };
    if repository.is_empty() || !crate::raw::path::valid_repository_name(repository) {
        return Err(RawApiError::NotFound.into());
    }
    Ok((repository.to_string(), rest.to_string()))
}

/// The base URL of this repository as the client sees it.
///
/// The origin is decided by the deployment and not by the request: the `Host` and
/// `X-Forwarded-Proto` of a request can be written by anyone, and
/// a URL the client moves is a URL the client poisons.
fn the_base(origin: &TheOrigin, repository: &str) -> Result<String, Failure> {
    origin
        .url(&format!("/pypi/{repository}"))
        .ok_or(RawApiError::BadRequest(
            "the public address of the registry is unknown: the Host header is missing or invalid",
        ))
        .map_err(Failure::from)
}

/// The prefix where the files live, as the document stores it.
fn the_files_base(repository: &str) -> String {
    format!("/pypi/{}/files", repository)
}

/// The credential of the request.
///
/// The `Bearer` header carries the platform credential. Basic
/// credentials do too, in the **password**: the user is
/// informative, and that is how the Docker protocol carries them.
fn the_credential(headers: &HeaderMap) -> Option<String> {
    if let Some(token) = bearer_token(headers) {
        return Some(token);
    }
    let value = headers.get(header::AUTHORIZATION)?.to_str().ok()?;
    let encoded = value
        .strip_prefix("Basic ")
        .or_else(|| value.strip_prefix("basic "))?;
    let decoded = base64::engine::general_purpose::STANDARD
        .decode(encoded.trim())
        .ok()?;
    let decoded = String::from_utf8(decoded).ok()?;
    let (_user, password) = decoded.split_once(':')?;
    if password.is_empty() {
        return None;
    }
    Some(password.to_string())
}

/// The verified identity of whoever asks.
async fn the_pypi_context(
    state: &AppState,
    headers: &HeaderMap,
) -> Result<VerifiedContext, Failure> {
    let credential = the_credential(headers).ok_or(RawApiError::Unauthorized)?;
    Ok(verify_credential_context(state, &credential).await?)
}

/// What the request needs to know about itself.
struct Ask<'a> {
    /// Whether what is requested is only the head of the response.
    head: bool,
    /// The headers of the request.
    headers: &'a HeaderMap,
    /// The correlation of the request.
    correlation: &'a str,
}

/// A file of a project and the repository it comes from.
struct FileView {
    /// What the index knows about the file.
    entry: FileEntry,
    /// The repository that has it.
    owner: RepositoryDescriptor,
}

/// The document of a project, with the provenance of each file.
struct ProjectView {
    /// The normalized name of the project.
    name: String,
    /// The files, in the order they are published.
    files: Vec<FileView>,
}

/// Any request to `/pypi/{repository}/...`.
pub async fn handle(
    State(state): State<AppState>,
    origin: TheOrigin,
    method: Method,
    uri: OriginalUri,
    headers: HeaderMap,
    request: Request<Body>,
) -> Result<Response, Failure> {
    // Authentication is the first gate, as in the rest of the surfaces.
    let context = the_pypi_context(&state, &headers).await?;
    let correlation = correlation_id(&headers, &state.identity);
    let (repository_key, rest) = the_split(&uri)?;
    let route = pypi::route(&rest)?;
    let repository =
        the_repository_in(&state, &context, &repository_key, &[RepositoryFormat::PyPi]).await?;

    let reading = method == Method::GET || method == Method::HEAD;
    match (&route, reading) {
        (Route::Root, true) => {
            let resource = format!("{repository_key}/simple/");
            let outcome = the_root(
                &state,
                &context,
                &repository,
                &headers,
                &origin,
                &correlation,
            )
            .await;
            let result = match &outcome {
                Ok(_) => AuditResult::Allowed,
                Err(Failure::Raw(RawApiError::Forbidden)) => AuditResult::Denied,
                Err(_) => AuditResult::Failed,
            };
            record_audit(
                &state,
                context.principal().subject().as_str(),
                context.account().as_str(),
                "download",
                &resource,
                result,
                &correlation,
            );
            outcome
        }
        (Route::Project { project }, true) => {
            let resource = format!("{repository_key}/simple/{}/", project.as_str());
            let outcome = the_project_page(
                &state,
                &context,
                &repository,
                project,
                &Ask {
                    head: method == Method::HEAD,
                    headers: &headers,
                    correlation: &correlation,
                },
                &origin,
            )
            .await;
            let result = match &outcome {
                Ok(_) => AuditResult::Allowed,
                Err(Failure::Raw(RawApiError::Forbidden)) => AuditResult::Denied,
                Err(_) => AuditResult::Failed,
            };
            record_audit(
                &state,
                context.principal().subject().as_str(),
                context.account().as_str(),
                "download",
                &resource,
                result,
                &correlation,
            );
            outcome
        }
        (Route::File { project, filename }, true) => {
            let resource = format!("{repository_key}/files/{project}/{filename}");
            let outcome = the_file(
                &state,
                &context,
                &repository,
                project,
                filename,
                &Ask {
                    head: method == Method::HEAD,
                    headers: &headers,
                    correlation: &correlation,
                },
            )
            .await;
            let result = match &outcome {
                Ok(_) => AuditResult::Allowed,
                Err(Failure::Raw(RawApiError::Forbidden)) => AuditResult::Denied,
                Err(_) => AuditResult::Failed,
            };
            record_audit(
                &state,
                context.principal().subject().as_str(),
                context.account().as_str(),
                "download",
                &resource,
                result,
                &correlation,
            );
            outcome
        }
        (Route::Upload, false) if method == Method::POST => {
            let resource = format!("{repository_key}/");
            let outcome = upload(&state, &context, &repository, request, &correlation).await;
            let result = match &outcome {
                Ok(_) => AuditResult::Allowed,
                Err(Failure::Raw(RawApiError::Forbidden)) => AuditResult::Denied,
                Err(_) => AuditResult::Failed,
            };
            record_audit(
                &state,
                context.principal().subject().as_str(),
                context.account().as_str(),
                "upload",
                &resource,
                result,
                &correlation,
            );
            outcome
        }
        (Route::Yank, false) if method == Method::POST => {
            let resource = format!("{repository_key}/yank");
            let outcome = yank(&state, &context, &repository, request, &correlation).await;
            let result = match &outcome {
                Ok(_) => AuditResult::Allowed,
                Err(Failure::Raw(RawApiError::Forbidden)) => AuditResult::Denied,
                Err(_) => AuditResult::Failed,
            };
            record_audit(
                &state,
                context.principal().subject().as_str(),
                context.account().as_str(),
                "yank",
                &resource,
                result,
                &correlation,
            );
            outcome
        }
        (Route::Upload, _) | (Route::Yank, _) => Err(Failure::plain(
            StatusCode::METHOD_NOT_ALLOWED,
            "this PyPI operation is not supported",
        )),
        _ => Err(RawApiError::MethodNotAllowed("this PyPI operation is not supported").into()),
    }
}

// ---------------------------------------------------------------------------
// Reads
// ---------------------------------------------------------------------------

/// The index of the repository's projects.
///
/// A proxy cannot enumerate what it does not know: its index is empty, and the
/// client asks for the project it wants. A hosted one and a group can:
/// the first has its assets, and the second those of its members.
async fn the_root(
    state: &AppState,
    context: &VerifiedContext,
    repository: &RepositoryDescriptor,
    headers: &HeaderMap,
    origin: &TheOrigin,
    correlation: &str,
) -> Result<Response, Failure> {
    the_decision(state, context, crate::actions::download_asset(), repository)?;
    let projects = the_projects(state, context, repository, correlation).await?;
    // The repository's projects, in order.
    let base = the_base(origin, &repository.repo_key)?;
    let representation = pypi::negotiate(headers.get(header::ACCEPT).and_then(|v| v.to_str().ok()));
    let (body, content_type) = match representation {
        pypi::Representation::Json => {
            let value = pypi::render_root_json(&projects);
            let bytes = serde_json::to_vec(&value).map_err(|_| RawApiError::Internal)?;
            (bytes, pypi::JSON_CONTENT_TYPE)
        }
        pypi::Representation::Html => (
            pypi::render_root_html(&projects, &base).into_bytes(),
            "text/html; charset=utf-8",
        ),
    };
    Ok(the_page(body, content_type, None, correlation))
}

/// The repository's projects, in order.
async fn the_projects(
    state: &AppState,
    context: &VerifiedContext,
    repository: &RepositoryDescriptor,
    correlation: &str,
) -> Result<Vec<String>, Failure> {
    match repository.mode {
        RepositoryMode::Group => {
            let mut projects: Vec<String> = Vec::new();
            // The members of a group are leaves: none is another group.
            for member in super::raw_group::the_leaves(state, context, repository).await? {
                for project in the_leaf_projects(state, context, &member, correlation).await? {
                    if !projects.contains(&project) {
                        projects.push(project);
                    }
                }
            }
            projects.sort();
            Ok(projects)
        }
        _ => the_leaf_projects(state, context, repository, correlation).await,
    }
}

/// The projects of a repository that is not a group.
async fn the_leaf_projects(
    state: &AppState,
    context: &VerifiedContext,
    repository: &RepositoryDescriptor,
    correlation: &str,
) -> Result<Vec<String>, Failure> {
    if repository.mode == RepositoryMode::Proxy {
        // What is in the upstream cannot be enumerated without requesting it
        // project by project.
        let _ = correlation;
        return Ok(Vec::new());
    }
    let (reader, _) = the_catalog(state)?;
    let assets = reader
        .assets_under(context.account().as_str(), &repository.repo_key, "")
        .await
        .map_err(|error| the_publication_error(&error))?;
    let mut projects: Vec<String> = assets
        .iter()
        .map(|asset| asset.asset_path.clone())
        // A project document has no separator; the
        // distributions do.
        .filter(|path| !path.contains('/'))
        .collect();
    projects.sort();
    projects.dedup();
    Ok(projects)
}

/// The page of a project.
async fn the_project_page(
    state: &AppState,
    context: &VerifiedContext,
    repository: &RepositoryDescriptor,
    project: &ProjectName,
    ask: &Ask<'_>,
    origin: &TheOrigin,
) -> Result<Response, Failure> {
    the_decision(state, context, crate::actions::download_asset(), repository)?;
    let view = the_project(state, context, repository, project, ask.correlation).await?;
    let document = ProjectDocument {
        name: view.name.clone(),
        files: view.files.iter().map(|file| file.entry.clone()).collect(),
    };
    let base = the_base(origin, &repository.repo_key)?;
    let representation = pypi::negotiate(
        ask.headers
            .get(header::ACCEPT)
            .and_then(|v| v.to_str().ok()),
    );
    let (body, content_type) = match representation {
        pypi::Representation::Json => {
            let value = pypi::render_project_json(&document, &base);
            let bytes = serde_json::to_vec(&value).map_err(|_| RawApiError::Internal)?;
            (bytes, pypi::JSON_CONTENT_TYPE)
        }
        pypi::Representation::Html => (
            pypi::render_project_html(&document, &base).into_bytes(),
            "text/html; charset=utf-8",
        ),
    };
    let digest = ContentDigest::of_bytes(&body);
    let etag = conditional::the_etag(&digest);
    match conditional::the_read_condition(
        conditional::the_if_match(ask.headers).as_deref(),
        conditional::the_if_none_match(ask.headers).as_deref(),
        Some(&etag),
    ) {
        conditional::ReadOutcome::Failed => return Err(RawApiError::PreconditionFailed.into()),
        conditional::ReadOutcome::NotModified => {
            let mut response = StatusCode::NOT_MODIFIED.into_response();
            apply_common_headers(&mut response, &etag, ask.correlation);
            return Ok(response);
        }
        conditional::ReadOutcome::Serve => {}
    }
    let body = if ask.head { Vec::new() } else { body };
    Ok(the_page(body, content_type, Some(&etag), ask.correlation))
}

/// The document of a project, with the provenance of each file.
async fn the_project(
    state: &AppState,
    context: &VerifiedContext,
    repository: &RepositoryDescriptor,
    project: &ProjectName,
    correlation: &str,
) -> Result<ProjectView, Failure> {
    match repository.mode {
        RepositoryMode::Group => {
            let mut files: Vec<FileView> = Vec::new();
            // The group's namespace reservation is consulted with the project
            // name: a public upstream does not contribute files to a
            // reserved name, even if it has higher versions. The
            // members left out are not consulted.
            let (leaves, denied, judgement) =
                super::raw_group::the_governed_leaves(state, context, repository, project.as_str())
                    .await?;
            for member in leaves {
                // A member that does not have the project is not a failure: the
                // next one is tried.
                let view =
                    match the_leaf_project(state, context, &member, project, correlation).await {
                        Ok(view) => view,
                        Err(Failure::Raw(RawApiError::NotFound)) => continue,
                        Err(other) => return Err(other),
                    };
                for file in view.files {
                    // The first member that has the file wins.
                    if !files
                        .iter()
                        .any(|known| known.entry.filename == file.entry.filename)
                    {
                        files.push(file);
                    }
                }
            }
            if files.is_empty() {
                if !denied.is_empty()
                    && let Some(judgement) = judgement
                {
                    return Err(super::raw_group::the_group_reservation_explanation(
                        repository, &judgement, &denied,
                    )
                    .into());
                }
                return Err(RawApiError::NotFound.into());
            }
            Ok(ProjectView {
                name: project.as_str().to_string(),
                files,
            })
        }
        _ => the_leaf_project(state, context, repository, project, correlation).await,
    }
}

/// The document of a repository that is not a group.
async fn the_leaf_project(
    state: &AppState,
    context: &VerifiedContext,
    repository: &RepositoryDescriptor,
    project: &ProjectName,
    correlation: &str,
) -> Result<ProjectView, Failure> {
    if repository.mode == RepositoryMode::Proxy {
        return the_proxy_project(state, context, repository, project, correlation).await;
    }
    let asset_path = project.as_str();
    let asset = the_current_asset(state, context, &repository.repo_key, asset_path)
        .await?
        .ok_or(RawApiError::NotFound)?;
    let bytes = the_content_store(state)?
        .get(&asset.digest)
        .await
        .map_err(|error| the_blob_error(&error))?;
    let document = the_document(&bytes)?;
    let files = the_admitted_files(state, context, repository, document.files).await?;
    Ok(ProjectView {
        name: document.name,
        files: files
            .into_iter()
            .map(|entry| FileView {
                entry,
                owner: repository.clone(),
            })
            .collect(),
    })
}

/// The files the trust channel lets be served.
///
/// The open channel filters nothing. The `trusted` channel only lets be served the
/// digests with an active grant, and the index does not announce what cannot be
/// downloaded: it is the same as what the OCI surface does with its listings.
async fn the_admitted_files(
    state: &AppState,
    context: &VerifiedContext,
    repository: &RepositoryDescriptor,
    files: Vec<FileEntry>,
) -> Result<Vec<FileEntry>, Failure> {
    match crate::trust::servable(state, context.account().as_str(), repository).await {
        Ok(None) => Ok(files),
        Ok(Some(allowed)) => Ok(files
            .into_iter()
            .filter(|file| allowed.contains(&file.sha256))
            .collect()),
        Err(error) => Err(the_admission_error(error).into()),
    }
}

/// The document of a project exactly as the upstream published it.
async fn the_proxy_project(
    state: &AppState,
    context: &VerifiedContext,
    repository: &RepositoryDescriptor,
    project: &ProjectName,
    correlation: &str,
) -> Result<ProjectView, Failure> {
    let upstream = the_upstream(repository)?;
    let asset_path = project.as_str();
    let url = upstream.target(asset_path).ok_or(RawApiError::NotFound)?;
    let served = the_proxy_asset_at(
        state,
        context,
        repository,
        asset_path,
        Some(url),
        Some(pypi::JSON_CONTENT_TYPE),
        correlation,
    )
    .await?;
    let bytes = the_content_store(state)?
        .get(&served.asset.digest)
        .await
        .map_err(|error| the_blob_error(&error))?;
    let document = the_document(&bytes)?;
    let files = the_admitted_files(state, context, repository, document.files).await?;
    let files = files
        .into_iter()
        .filter_map(|entry| {
            // An upstream may declare a name that is not a
            // distribution. It is not announced: a link that cannot be
            // downloaded is a broken link, and the index does not publish them.
            pypi::Distribution::parse(&entry.filename).ok()?;
            // The upstream URL may be relative: it is relative to its base.
            let entry = match entry.source.as_deref() {
                Some(source) if !source.contains("://") => {
                    let source = upstream
                        .base
                        .join(source)
                        .map(|url| url.to_string())
                        .unwrap_or_else(|_| source.to_string());
                    FileEntry {
                        source: Some(source),
                        ..entry
                    }
                }
                _ => entry,
            };
            Some(FileView {
                entry,
                owner: repository.clone(),
            })
        })
        .collect();
    Ok(ProjectView {
        // The upstream name may come unnormalized: the index
        // states it as PEP 503 does, or does not state it.
        name: ProjectName::parse(&document.name)
            .map(|name| name.as_str().to_string())
            .unwrap_or_else(|_| project.as_str().to_string()),
        files,
    })
}

/// Reads a project document.
fn the_document(bytes: &[u8]) -> Result<ProjectDocument, Failure> {
    let value: Value = serde_json::from_slice(bytes)
        .map_err(|_| RawApiError::BadGateway("the stored project document is not valid"))?;
    pypi::ProjectDocument::from_value(&value)
        .map_err(|_| RawApiError::BadGateway("the stored project document is not valid"))
        .map_err(Failure::Raw)
}

/// Resolves the exact distribution advertised by the same index used for downloads.
pub(crate) async fn verified_distribution(
    state: &AppState,
    context: &VerifiedContext,
    repository: &RepositoryDescriptor,
    project: &ProjectName,
    version: &str,
    declared: &str,
) -> Result<Option<String>, Failure> {
    the_decision(state, context, crate::actions::download_asset(), repository)?;
    let Some(version) = pypi::canonical_version(version) else {
        return Ok(None);
    };
    let view = match the_project(state, context, repository, project, "mcp-resolution").await {
        Ok(view) => view,
        Err(Failure::Raw(RawApiError::NotFound)) => return Ok(None),
        Err(error) => return Err(error),
    };
    for file in &view.files {
        let Ok(distribution) = pypi::Distribution::parse(&file.entry.filename) else {
            continue;
        };
        if distribution.project != *project
            || distribution.version != version
            || !file.entry.sha256.eq_ignore_ascii_case(declared)
        {
            continue;
        }
        let path = format!("{project}/{}", file.entry.filename);
        let asset =
            the_distribution(state, context, &file.owner, &path, file, "mcp-resolution").await?;
        if asset.digest.value.eq_ignore_ascii_case(&file.entry.sha256) {
            return Ok(Some(asset.digest.value));
        }
        return Err(RawApiError::BadGateway(
            "the distribution does not match the hash the index published",
        )
        .into());
    }
    Ok(None)
}

/// The distribution of a project.
async fn the_file(
    state: &AppState,
    context: &VerifiedContext,
    repository: &RepositoryDescriptor,
    project: &ProjectName,
    filename: &str,
    ask: &Ask<'_>,
) -> Result<Response, Failure> {
    the_decision(state, context, crate::actions::download_asset(), repository)?;
    let view = the_project(state, context, repository, project, ask.correlation).await?;
    let file = view
        .files
        .iter()
        .find(|file| file.entry.filename == filename)
        .ok_or(RawApiError::NotFound)?;
    let asset_path = format!("{project}/{filename}");
    let asset = the_distribution(
        state,
        context,
        &file.owner,
        &asset_path,
        file,
        ask.correlation,
    )
    .await?;
    // What is served must be what the index promised.
    if asset.digest.value != file.entry.sha256 {
        return Err(RawApiError::BadGateway(
            "the distribution does not match the hash the index published",
        )
        .into());
    }
    let etag = conditional::the_etag(&asset.digest);
    match conditional::the_read_condition(
        conditional::the_if_match(ask.headers).as_deref(),
        conditional::the_if_none_match(ask.headers).as_deref(),
        Some(&etag),
    ) {
        conditional::ReadOutcome::Failed => return Err(RawApiError::PreconditionFailed.into()),
        conditional::ReadOutcome::NotModified => {
            let mut response = StatusCode::NOT_MODIFIED.into_response();
            apply_common_headers(&mut response, &etag, ask.correlation);
            return Ok(response);
        }
        conditional::ReadOutcome::Serve => {}
    }
    let store = the_content_store(state)?;
    let length = asset.size_bytes;
    // The range is served as the raw surface serves it: a `Range` that
    // is understood is a 206 with its `Content-Range`, and one that is not
    // understood is ignored. Today's `pip` requests ranges so as not to download
    // the same thing twice.
    let request = match crate::raw::range::the_range(
        ask.headers
            .get(header::RANGE)
            .and_then(|value| value.to_str().ok()),
        length,
    ) {
        Ok(request) => request,
        Err(crate::raw::range::RangeError::Unsatisfiable) => {
            return Err(RawApiError::RangeNotSatisfiable(length).into());
        }
    };
    let (body, status, content_range, response_length) = match request {
        crate::raw::range::RangeRequest::Whole => {
            if ask.head {
                (Body::empty(), StatusCode::OK, None, length)
            } else {
                let bytes = store
                    .get(&asset.digest)
                    .await
                    .map_err(|error| the_blob_error(&error))?;
                let served = bytes.len() as u64;
                (Body::from(bytes), StatusCode::OK, None, served)
            }
        }
        crate::raw::range::RangeRequest::Single { first, last } => {
            let served = last - first + 1;
            let content_range = crate::raw::range::the_content_range(first, last, length);
            if ask.head {
                (
                    Body::empty(),
                    StatusCode::PARTIAL_CONTENT,
                    Some(content_range),
                    served,
                )
            } else {
                let bytes = store
                    .read_range(&asset.digest, first, served)
                    .await
                    .map_err(|error| the_blob_error(&error))?;
                let served = bytes.len() as u64;
                (
                    Body::from(bytes),
                    StatusCode::PARTIAL_CONTENT,
                    Some(content_range),
                    served,
                )
            }
        }
    };
    let mut response = (status, body).into_response();
    apply_common_headers(&mut response, &etag, ask.correlation);
    response.headers_mut().insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("application/octet-stream"),
    );
    response.headers_mut().insert(
        header::HeaderName::from_static("x-content-type-options"),
        HeaderValue::from_static("nosniff"),
    );
    if let Some(content_range) = content_range
        && let Ok(value) = HeaderValue::from_str(&content_range)
    {
        response.headers_mut().insert(header::CONTENT_RANGE, value);
    }
    if ask.head
        && let Ok(value) = HeaderValue::from_str(&response_length.to_string())
    {
        response.headers_mut().insert(header::CONTENT_LENGTH, value);
    }
    Ok(response)
}

/// The asset of a distribution, wherever it comes from.
///
/// In a hosted one it is in the catalog. In a proxy it is fetched from the upstream via
/// the URL the upstream itself declares, and stored so as not to request
/// it again.
async fn the_distribution(
    state: &AppState,
    context: &VerifiedContext,
    owner: &RepositoryDescriptor,
    asset_path: &str,
    file: &FileView,
    correlation: &str,
) -> Result<hodei_catalog::AssetRecord, Failure> {
    if owner.mode == RepositoryMode::Proxy {
        let Some(source) = file.entry.source.as_deref() else {
            return Err(RawApiError::BadGateway(
                "the upstream does not say where the distribution is",
            )
            .into());
        };
        let url = Url::parse(source)
            .map_err(|_| RawApiError::BadGateway("the upstream declares an unusable URL"))?;
        let served = the_proxy_asset_at(
            state,
            context,
            owner,
            asset_path,
            Some(url),
            None,
            correlation,
        )
        .await?;
        // The trust gate goes here too: the software the upstream
        // brings is software, and what the channel does not admit is not
        // served even if it comes from outside.
        crate::trust::admit(
            state,
            context.account().as_str(),
            owner,
            &served.asset.digest,
        )
        .await
        .map_err(the_admission_error)?;
        return Ok(served.asset);
    }
    let asset = the_current_asset(state, context, &owner.repo_key, asset_path)
        .await?
        .ok_or(RawApiError::NotFound)?;
    // The trust gate goes before serving: what is not admitted is
    // a 404, like what does not exist.
    crate::trust::admit(state, context.account().as_str(), owner, &asset.digest)
        .await
        .map_err(the_admission_error)?;
    Ok(asset)
}

/// The upstream of a proxy repository.
fn the_upstream(repository: &RepositoryDescriptor) -> Result<UpstreamConfig, Failure> {
    UpstreamConfig::of(&repository.config)
        .ok()
        .flatten()
        .ok_or_else(|| Failure::plain(StatusCode::BAD_GATEWAY, "the proxy is not configured"))
}

/// A response with the body already ready.
fn the_page(
    body: Vec<u8>,
    content_type: &'static str,
    etag: Option<&str>,
    correlation: &str,
) -> Response {
    let length = body.len();
    let mut response = (StatusCode::OK, Body::from(body)).into_response();
    if let Some(etag) = etag {
        apply_common_headers(&mut response, etag, correlation);
    }
    response
        .headers_mut()
        .insert(header::CONTENT_TYPE, HeaderValue::from_static(content_type));
    response.headers_mut().insert(
        header::HeaderName::from_static("x-content-type-options"),
        HeaderValue::from_static("nosniff"),
    );
    if let Ok(value) = HeaderValue::from_str(&length.to_string()) {
        response.headers_mut().insert(header::CONTENT_LENGTH, value);
    }
    response
}

// ---------------------------------------------------------------------------
// Writes
// ---------------------------------------------------------------------------

/// Applies a change to a project's document and publishes it via the shared
/// optimistic publication seam.
///
/// Requiring `&AuthorizedWrite` ensures no PyPI project snapshot transition
/// can execute without first passing the shared Cedar + repository-mode write
/// gate.
async fn update_document<F>(
    state: &AppState,
    write: &AuthorizedWrite,
    project: &ProjectName,
    create: bool,
    correlation: &str,
    mut change: F,
) -> Result<SnapshotOutcome, Failure>
where
    F: FnMut(&mut ProjectDocument) -> Result<bool, Failure>,
{
    let files_base = the_files_base(write.repo_key());
    let spec = SnapshotSpec::new(
        project.as_str(),
        format!("{}{}", project.as_str(), pypi::PROJECT_COORDINATES_SUFFIX),
        create,
        correlation,
    );
    update_snapshot_in_state(state, write, &spec, |current_bytes| {
        let mut document = match current_bytes {
            Some(bytes) => {
                let value: Value = serde_json::from_slice(bytes)
                    .map_err(|_| Failure::Raw(RawApiError::Internal))?;
                pypi::ProjectDocument::from_value(&value)
                    .map_err(|_| Failure::Raw(RawApiError::Internal))?
            }
            None => ProjectDocument::new(project.as_str()),
        };
        let changed = change(&mut document)?;
        if !changed {
            return Ok(SnapshotTransition::Unchanged);
        }
        let bytes = serde_json::to_vec(&document.to_value(&files_base))
            .map_err(|_| Failure::Raw(RawApiError::Internal))?;
        Ok(SnapshotTransition::Publish(bytes))
    })
    .await
    .map_err(map_snapshot_error)
}

/// Whether the project index can store this entry.
///
/// The project document has a cap: that of the content this service
/// accepts. If the entry does not fit, this is said **before** publishing the
/// distribution. The size is checked against the document as it is now, and the
/// document that gets written afterwards checks it again: between the two
/// things the world may have changed, and what rules is the second
/// check.
async fn the_index_fits(
    state: &AppState,
    context: &VerifiedContext,
    repository: &RepositoryDescriptor,
    project: &ProjectName,
    entry: &FileEntry,
) -> Result<(), Failure> {
    let mut document =
        match the_current_asset(state, context, &repository.repo_key, project.as_str()).await? {
            Some(asset) => {
                let bytes = the_content_store(state)?
                    .get(&asset.digest)
                    .await
                    .map_err(|error| the_blob_error(&error))?;
                let value: Value =
                    serde_json::from_slice(&bytes).map_err(|_| RawApiError::Internal)?;
                pypi::ProjectDocument::from_value(&value).map_err(|_| RawApiError::Internal)?
            }
            None => pypi::ProjectDocument::new(project.as_str()),
        };
    if let Some(existing) = document.file(&entry.filename) {
        if existing.sha256 != entry.sha256 {
            return Err(pypi::PypiError::FileExists.into());
        }
        // It was already there with the exact same digest: the document does not grow.
        return Ok(());
    }
    document
        .add(entry.clone())
        .map_err(|_| RawApiError::Internal)?;
    let bytes = serde_json::to_vec(&document.to_value(&the_files_base(&repository.repo_key)))
        .map_err(|_| RawApiError::Internal)?;
    if bytes.len() > state.max_body_size {
        return Err(RawApiError::PayloadTooLarge.into());
    }
    Ok(())
}

/// A distribution streamed directly into CAS staging while enforcing per-account
/// quota and computing SHA-256 on the fly.
///
/// Dropping this handle without committing (on error, panic, or mid-flight
/// cancellation) triggers both `BlobWriteSession`'s drop cleanup (removing the
/// staging file / aborting the multipart) and `QuotaTicket`'s drop rollback.
struct StagedDistribution {
    filename: String,
    session: Box<dyn BlobWriteSession>,
    ticket: QuotaTicket,
}

impl StagedDistribution {
    async fn abort(&mut self) {
        let _ = self.session.abort().await;
    }

    async fn commit(mut self, store: &dyn BlobStore) -> Result<(ContentDigest, u64), Failure> {
        let digest = self.session.the_digest();
        let length = self.session.bytes_written();
        let already_had = match store.exists(&digest).await {
            Ok(exists) => exists,
            Err(error) => {
                self.abort().await;
                return Err(the_blob_error(&error).into());
            }
        };
        // The unified protocol (HSP-507), as in every other writer:
        // the durable intent is declared before the CAS commit, and
        // the settlement after it names the digest -- bytes this
        // attempt introduced settle, bytes already in the CAS are
        // adopted (a legacy charge is adopted at zero, never charged
        // again; a crashed attempt's owed charge lands exactly once).
        // An existence guess settling 0-or-length double-charged two
        // concurrent writers and lost a crash's charge forever.
        if let Err(admission) = self
            .ticket
            .declare_content(
                &digest.value,
                length,
                if already_had {
                    ContentTransition::Adopt
                } else {
                    ContentTransition::Settle
                },
            )
            .await
        {
            self.abort().await;
            return Err(the_quota_admission(admission).into());
        }
        let committed = match self
            .session
            .commit(CommitExpectation {
                digest: digest.clone(),
                length,
            })
            .await
        {
            Ok(committed) => committed,
            Err(error) => {
                self.abort().await;
                return Err(the_blob_error(&error).into());
            }
        };
        if already_had {
            self.ticket
                .adopt_content(&digest.value, length)
                .await
                .map_err(the_quota_admission)?;
        } else {
            self.ticket
                .settle_content(&digest.value, length)
                .await
                .map_err(the_quota_admission)?;
        }
        Ok((committed, length))
    }
}

fn declared_content_length(headers: &HeaderMap) -> Option<usize> {
    headers
        .get(header::CONTENT_LENGTH)
        .and_then(|value| value.to_str().ok())
        .and_then(|text| text.trim().parse::<usize>().ok())
}

/// `POST /pypi/{repository}/`: the `twine` upload.
async fn upload(
    state: &AppState,
    context: &VerifiedContext,
    repository: &RepositoryDescriptor,
    request: Request<Body>,
    correlation: &str,
) -> Result<Response, Failure> {
    let write = authorize_write(state, context, repository)?;
    let store = the_content_store(state)?;
    let _ = the_catalog(state)?;

    let content_length = declared_content_length(request.headers());
    if let Some(length) = content_length
        && length > state.upload_budget.pypi_transport_limit()
    {
        return Err(RawApiError::PayloadTooLarge.into());
    }
    let _lease = state
        .upload_budget
        .acquire(state.upload_budget.pypi_memory_need(content_length))
        .await?;

    let (fields, staged) =
        stream_multipart(state, write.account(), store.as_ref(), request).await?;
    let mut staged = staged.ok_or(pypi::PypiError::MissingFile)?;

    // The hash is computed on the fly while streaming to CAS staging: what the
    // client declares is verified against the staged bytes before committing.
    let digest = staged.session.the_digest();
    let length = staged.session.bytes_written();
    let upload = match pypi::parse_upload(&fields, &staged.filename, &digest.value) {
        Ok(upload) => upload,
        Err(error) => {
            staged.abort().await;
            return Err(error.into());
        }
    };

    let asset_path = format!("{}/{}", upload.project.as_str(), upload.filename);
    let entry = FileEntry {
        filename: upload.filename.clone(),
        sha256: upload.sha256.clone(),
        size: Some(length),
        requires_python: upload.requires_python.clone(),
        yanked: None,
        source: None,
    };
    // The project index must be able to hold it: if it does not fit, abort
    // staging before committing any blob. Publishing and then being unable to
    // announce leaves the content published and invisible.
    if let Err(error) = the_index_fits(
        state,
        write.context(),
        write.repository(),
        &upload.project,
        &entry,
    )
    .await
    {
        staged.abort().await;
        return Err(error);
    }

    // Check immutability before committing the staged blob so conflicting
    // re-uploads leave no unreferenced blob behind, and idempotent retries
    // whose blob is already in CAS skip re-committing and double-charging quota.
    let existing_asset =
        match the_current_asset(state, write.context(), write.repo_key(), &asset_path).await {
            Ok(existing) => existing,
            Err(error) => {
                staged.abort().await;
                return Err(error.into());
            }
        };
    let (digest, length) = match existing_asset {
        Some(existing) if existing.digest != digest || existing.size_bytes != length => {
            staged.abort().await;
            return Err(pypi::PypiError::FileExists.into());
        }
        Some(_) => match store.exists(&digest).await {
            Ok(true) => {
                // Idempotent retry of an already-published file: the
                // staged bytes are discarded, but the settlement is
                // not skipped (HSP-507) -- adopting the digest lands
                // a crashed first attempt's missing charge exactly
                // once and creates its receipt at zero when a legacy
                // charge already stands. Dropping the ticket unsettled
                // was the old path's lost charge.
                if let Err(admission) =
                    staged.ticket.adopt_content(&digest.value, length).await
                {
                    staged.abort().await;
                    return Err(the_quota_admission(admission).into());
                }
                staged.abort().await;
                (digest, length)
            }
            Ok(false) => staged.commit(store.as_ref()).await?,
            Err(error) => {
                staged.abort().await;
                return Err(the_blob_error(&error).into());
            }
        },
        None => staged.commit(store.as_ref()).await?,
    };

    // Atomic artifact-and-snapshot publication:
    // commits both the immutable distribution and the updated project index in
    // one catalog transaction (recovering an identical-digest preexisting
    // orphan idempotently and failing closed on any conflicting digest). No
    // uncommitted orphan is exposed and no rollback deletion ever runs.
    let artifact = ImmutableAssetPublication {
        asset_path: asset_path.clone(),
        coordinates: PackageCoordinates {
            // A PyPI version may have more than one file--the wheel
            // and the sdist-- and each is distinct content. That is why the
            // name in the coordinates is the file's: two
            // distributions of the same version are not the same published
            // version.
            package_name: asset_path,
            package_version: upload.version.clone(),
        },
        digest: digest.clone(),
        size_bytes: length,
        correlation_id: correlation.to_string(),
    };
    let files_base = the_files_base(write.repo_key());
    let snapshot_spec = SnapshotSpec::new(
        upload.project.as_str(),
        format!(
            "{}{}",
            upload.project.as_str(),
            pypi::PROJECT_COORDINATES_SUFFIX
        ),
        true,
        correlation,
    );
    let outcome = publish_artifact_and_snapshot_in_state(
        state,
        &write,
        artifact,
        &snapshot_spec,
        |current_bytes| {
            let mut document = match current_bytes {
                Some(bytes) => {
                    let value: Value = serde_json::from_slice(bytes)
                        .map_err(|_| Failure::Raw(RawApiError::Internal))?;
                    pypi::ProjectDocument::from_value(&value)
                        .map_err(|_| Failure::Raw(RawApiError::Internal))?
                }
                None => ProjectDocument::new(upload.project.as_str()),
            };
            if let Some(existing) = document.file(&entry.filename) {
                if existing.sha256 != entry.sha256 {
                    return Err(pypi::PypiError::FileExists.into());
                }
                // It was already there with the exact same digest: idempotent no-op.
                return Ok(SnapshotTransition::Unchanged);
            }
            document.add(entry.clone())?;
            let bytes = serde_json::to_vec(&document.to_value(&files_base))
                .map_err(|_| Failure::Raw(RawApiError::Internal))?;
            Ok(SnapshotTransition::Publish(bytes))
        },
    )
    .await
    .map_err(|error| match error {
        TwoPhasePublishError::Artifact(PublicationError::Conflict) => {
            pypi::PypiError::FileExists.into()
        }
        TwoPhasePublishError::Artifact(other) => other.into(),
        TwoPhasePublishError::Snapshot(error) => map_snapshot_error(error),
    })?;

    let body = serde_json::json!({
        "ok": true,
        "project": upload.project.as_str(),
        "version": upload.version,
        "filename": upload.filename,
        "sha256": upload.sha256,
        "changed": outcome.snapshot.changed(),
    });
    let mut response = (StatusCode::OK, axum::Json(body)).into_response();
    apply_common_headers(&mut response, &conditional::the_etag(&digest), correlation);
    Ok(response)
}

/// Streams a multipart upload with separate metadata and payload budgets.
///
/// Text form fields and ignored auxiliary parts (such as `gpg_signature` from
/// `twine upload --sign`) are capped by `upload_budget.max_metadata_bytes()`.
/// The distribution file (`name == "content"`) is streamed directly into a CAS
/// staging session (`BlobStore::begin()`) capped by
/// `upload_budget.max_payload_bytes()` and account quota without buffering the
/// full distribution in RAM.
async fn stream_multipart(
    state: &AppState,
    account: &str,
    store: &dyn BlobStore,
    request: Request<Body>,
) -> Result<(Vec<(String, String)>, Option<StagedDistribution>), Failure> {
    let mut multipart = axum::extract::Multipart::from_request(request, &state)
        .await
        .map_err(|_| {
            Failure::plain(
                StatusCode::BAD_REQUEST,
                "the upload is not a multipart form",
            )
        })?;
    let metadata_limit = state.upload_budget.max_metadata_bytes();
    let payload_limit = state.upload_budget.max_payload_bytes() as u64;
    let mut fields: Vec<(String, String)> = Vec::new();
    let mut staged: Option<StagedDistribution> = None;
    let mut metadata_bytes = 0usize;
    let mut parts = 0usize;

    let abort_staged = |staged: Option<StagedDistribution>| async move {
        if let Some(mut staged) = staged {
            staged.abort().await;
        }
    };

    while let Some(mut field) = match multipart.next_field().await {
        Ok(field) => field,
        Err(error) => {
            abort_staged(staged).await;
            return Err(the_upload_error(error.status()));
        }
    } {
        parts += 1;
        if parts > MAX_PARTS {
            abort_staged(staged).await;
            return Err(Failure::plain(
                StatusCode::BAD_REQUEST,
                "the upload carries too many fields",
            ));
        }
        let name = field.name().unwrap_or_default().to_string();
        let filename = field.file_name().map(str::to_string);
        metadata_bytes = metadata_bytes
            .saturating_add(name.len())
            .saturating_add(filename.as_deref().map_or(0, str::len));
        if metadata_bytes > metadata_limit {
            abort_staged(staged).await;
            return Err(RawApiError::PayloadTooLarge.into());
        }

        match filename {
            Some(filename) if name == "content" => {
                if staged.is_some() {
                    // Two distributions in one upload: one is not chosen, it is
                    // said no.
                    abort_staged(staged).await;
                    return Err(Failure::plain(
                        StatusCode::BAD_REQUEST,
                        "the upload carries more than one distribution",
                    ));
                }
                let ticket = state
                    .quota
                    .begin(account, None)
                    .await
                    .map_err(the_quota_admission)?;
                let session = store
                    .begin()
                    .await
                    .map_err(|error| the_blob_error(&error))?;
                let mut current = StagedDistribution {
                    filename,
                    session,
                    ticket,
                };
                let mut file_bytes: u64 = 0;
                while let Some(chunk) = match field.chunk().await {
                    Ok(chunk) => chunk,
                    Err(error) => {
                        current.abort().await;
                        return Err(the_upload_error(error.status()));
                    }
                } {
                    file_bytes = file_bytes.saturating_add(chunk.len() as u64);
                    if file_bytes > payload_limit {
                        current.abort().await;
                        return Err(RawApiError::PayloadTooLarge.into());
                    }
                    if let Err(admission) = current.ticket.admit(file_bytes).await {
                        current.abort().await;
                        return Err(the_quota_admission(admission).into());
                    }
                    if let Err(error) = current.session.append(&chunk).await {
                        current.abort().await;
                        return Err(the_blob_error(&error).into());
                    }
                }
                staged = Some(current);
            }
            Some(_) => {
                // A part with a file name that is not the distribution--the
                // signature of `twine upload --sign`--is not a second
                // distribution: drain without buffering, bounded by the
                // metadata budget. This surface does not store signatures.
                while let Some(chunk) = match field.chunk().await {
                    Ok(chunk) => chunk,
                    Err(error) => {
                        abort_staged(staged).await;
                        return Err(the_upload_error(error.status()));
                    }
                } {
                    metadata_bytes = metadata_bytes.saturating_add(chunk.len());
                    if metadata_bytes > metadata_limit {
                        abort_staged(staged).await;
                        return Err(RawApiError::PayloadTooLarge.into());
                    }
                }
            }
            None => {
                let mut bytes: Vec<u8> = Vec::new();
                while let Some(chunk) = match field.chunk().await {
                    Ok(chunk) => chunk,
                    Err(error) => {
                        abort_staged(staged).await;
                        return Err(the_upload_error(error.status()));
                    }
                } {
                    metadata_bytes = metadata_bytes.saturating_add(chunk.len());
                    if metadata_bytes > metadata_limit {
                        abort_staged(staged).await;
                        return Err(RawApiError::PayloadTooLarge.into());
                    }
                    bytes.extend_from_slice(&chunk);
                }
                fields.push((name, String::from_utf8_lossy(&bytes).into_owned()));
            }
        }
    }
    Ok((fields, staged))
}

/// The error of an upload that cannot be read.
///
/// A body that exceeds the cap is not a bad form: it is a body
/// that is too large, and the `413` is stated by `axum` itself. It is the same
/// `413` the handler states when what exceeds the cap is the file's
/// bytes: what the client needs to know is that it does not fit, and
/// not which layer the rejection comes from.
fn the_upload_error(status: StatusCode) -> Failure {
    if status == StatusCode::PAYLOAD_TOO_LARGE {
        return RawApiError::PayloadTooLarge.into();
    }
    Failure::plain(StatusCode::BAD_REQUEST, "the upload cannot be read")
}

/// `POST /pypi/{repository}/yank`: withdraws a version.
///
/// It is an own extension: PyPI has no API for this, and a command-line
/// client does not have one. What it does is what PEP 592 says:
/// the version stops being eligible, and remains downloadable if requested
/// exactly.
async fn yank(
    state: &AppState,
    context: &VerifiedContext,
    repository: &RepositoryDescriptor,
    request: Request<Body>,
    correlation: &str,
) -> Result<Response, Failure> {
    let write = authorize_write(state, context, repository)?;
    let body = axum::body::to_bytes(request.into_body(), 64 * 1024)
        .await
        .map_err(|_| RawApiError::BadRequest("the body cannot be read"))?;
    let value: Value = serde_json::from_slice(&body)
        .map_err(|_| RawApiError::BadRequest("the body is not a JSON object"))?;
    let project = value
        .get("project")
        .and_then(Value::as_str)
        .ok_or(RawApiError::BadRequest("the project is missing"))?;
    let project = ProjectName::parse(project)
        .map_err(|_| RawApiError::BadRequest("the project name is not valid"))?;
    let version = value
        .get("version")
        .and_then(Value::as_str)
        .ok_or(RawApiError::BadRequest("the version is missing"))?;
    // The version is canonicalized: the document stores versions as the
    // file names carry them, and those are canonical.
    let Some(version) = pypi::canonical_version(version) else {
        return Err(RawApiError::BadRequest("the version is not valid").into());
    };
    let yanked = value.get("yanked").and_then(Value::as_bool).unwrap_or(true);
    let reason = value
        .get("reason")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let written = update_document(state, &write, &project, false, correlation, |document| {
        let yanked = if yanked { Some(reason.clone()) } else { None };
        Ok(document.set_yanked(&version, yanked))
    })
    .await?;
    let body = serde_json::json!({
        "ok": true,
        "project": project.as_str(),
        "version": version,
        "yanked": yanked,
        "changed": written.changed(),
    });
    let mut response = (StatusCode::OK, axum::Json(body)).into_response();
    if let Some(digest) = written.digest() {
        apply_common_headers(&mut response, &conditional::the_etag(digest), correlation);
    }
    Ok(response)
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use axum::body::Body;
    use axum::http::{Method, Request, StatusCode, header};
    use bytes::Bytes;
    use futures_util::stream;
    use hodei_catalog::RepositoryFormat;
    use sha2::{Digest, Sha256};
    use tower::ServiceExt;

    use crate::quota::QuotaLimits;
    use crate::upload_budget::{UploadBudgetLimits, test_support::UploadTestHarness};

    const BOUNDARY: &str = "hsp338pypitestboundary";

    fn sha256_hex(bytes: &[u8]) -> String {
        Sha256::digest(bytes)
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect()
    }

    fn multipart_body(
        project: &str,
        version: &str,
        filename: &str,
        content: &[u8],
        declared_sha256: &str,
        extra_fields: &[(&str, &str)],
        signature: Option<&[u8]>,
    ) -> Vec<u8> {
        let mut body = Vec::new();
        for (name, value) in [
            (":action", "file_upload"),
            ("protocol_version", "1"),
            ("name", project),
            ("version", version),
            ("sha256_digest", declared_sha256),
        ]
        .into_iter()
        .chain(extra_fields.iter().copied())
        {
            body.extend_from_slice(
                format!(
                    "--{BOUNDARY}\r\n\
                     Content-Disposition: form-data; name=\"{name}\"\r\n\r\n{value}\r\n"
                )
                .as_bytes(),
            );
        }
        body.extend_from_slice(
            format!(
                "--{BOUNDARY}\r\n\
                 Content-Disposition: form-data; name=\"content\"; filename=\"{filename}\"\r\n\
                 Content-Type: application/octet-stream\r\n\r\n"
            )
            .as_bytes(),
        );
        body.extend_from_slice(content);
        body.extend_from_slice(b"\r\n");
        if let Some(sig) = signature {
            body.extend_from_slice(
                format!(
                    "--{BOUNDARY}\r\n\
                     Content-Disposition: form-data; name=\"gpg_signature\"; filename=\"{filename}.asc\"\r\n\
                     Content-Type: application/pgp-signature\r\n\r\n"
                )
                .as_bytes(),
            );
            body.extend_from_slice(sig);
            body.extend_from_slice(b"\r\n");
        }
        body.extend_from_slice(format!("--{BOUNDARY}--\r\n").as_bytes());
        body
    }

    fn upload_request(body: Body, content_length: Option<usize>) -> Request<Body> {
        let mut builder = Request::builder()
            .method(Method::POST)
            .uri("/pypi/pypi-hosted/")
            .header(header::HOST, "127.0.0.1:3000")
            .header(header::AUTHORIZATION, "Bearer test-token")
            .header(
                header::CONTENT_TYPE,
                format!("multipart/form-data; boundary={BOUNDARY}"),
            );
        if let Some(len) = content_length {
            builder = builder.header(header::CONTENT_LENGTH, len.to_string());
        }
        builder.body(body).expect("request")
    }

    #[tokio::test]
    async fn pypi_separates_metadata_limit_from_payload_limit_and_cleans_staging() {
        let harness = UploadTestHarness::new(
            RepositoryFormat::PyPi,
            "pypi-hosted",
            serde_json::json!({}),
            UploadBudgetLimits {
                max_metadata_bytes: 2 * 1024,
                max_payload_bytes: 32 * 1024,
                max_in_flight_bytes: 64 * 1024,
                max_concurrent_uploads: 4,
                acquire_timeout: Duration::from_secs(1),
                retry_after_secs: 2,
            },
            QuotaLimits::default(),
        );

        // 1. Valid 20 KiB payload with small metadata fits cleanly.
        let wheel = vec![0x5Au8; 20 * 1024];
        let hash = sha256_hex(&wheel);
        let body = multipart_body(
            "demo",
            "1.0.0",
            "demo-1.0.0-py3-none-any.whl",
            &wheel,
            &hash,
            &[],
            None,
        );
        let len = body.len();
        let resp = harness
            .router
            .clone()
            .oneshot(upload_request(Body::from(body), Some(len)))
            .await
            .expect("response");
        assert_eq!(resp.status(), StatusCode::OK);
        assert!(harness.store.staging_entries().unwrap().is_empty());

        // 2. Small payload (512 B) + oversized metadata field (4 KiB > 2 KiB) -> 413.
        let small = vec![0x11u8; 512];
        let small_hash = sha256_hex(&small);
        let giant_desc = "m".repeat(4 * 1024);
        let body = multipart_body(
            "bigmeta",
            "1.0.0",
            "bigmeta-1.0.0-py3-none-any.whl",
            &small,
            &small_hash,
            &[("description", giant_desc.as_str())],
            None,
        );
        let len = body.len();
        let resp = harness
            .router
            .clone()
            .oneshot(upload_request(Body::from(body), Some(len)))
            .await
            .expect("response");
        assert_eq!(resp.status(), StatusCode::PAYLOAD_TOO_LARGE);
        assert!(harness.store.staging_entries().unwrap().is_empty());

        // 3. Small payload + oversized ignored gpg_signature (4 KiB > 2 KiB) -> 413.
        let big_sig = vec![b'S'; 4 * 1024];
        let body = multipart_body(
            "bigsig",
            "1.0.0",
            "bigsig-1.0.0-py3-none-any.whl",
            &small,
            &small_hash,
            &[],
            Some(&big_sig),
        );
        let len = body.len();
        let resp = harness
            .router
            .clone()
            .oneshot(upload_request(Body::from(body), Some(len)))
            .await
            .expect("response");
        assert_eq!(resp.status(), StatusCode::PAYLOAD_TOO_LARGE);
        assert!(harness.store.staging_entries().unwrap().is_empty());

        // 4. Payload above max_payload_bytes (40 KiB > 32 KiB) -> 413, no staging left.
        let oversized = vec![0x22u8; 40 * 1024];
        let oversized_hash = sha256_hex(&oversized);
        let body = multipart_body(
            "bigfile",
            "1.0.0",
            "bigfile-1.0.0-py3-none-any.whl",
            &oversized,
            &oversized_hash,
            &[],
            None,
        );
        let resp = harness
            .router
            .clone()
            .oneshot(upload_request(Body::from(body), None))
            .await
            .expect("response");
        assert_eq!(resp.status(), StatusCode::PAYLOAD_TOO_LARGE);
        assert!(harness.store.staging_entries().unwrap().is_empty());

        // Global budget completely restored.
        assert_eq!(harness.state.upload_budget.available_slots(), 4);
        assert_eq!(harness.state.upload_budget.available_bytes(), 64 * 1024);
    }

    #[tokio::test]
    async fn pypi_digest_mismatch_and_mid_flight_cancellation_clean_staging_and_budget() {
        let harness = UploadTestHarness::new(
            RepositoryFormat::PyPi,
            "pypi-hosted",
            serde_json::json!({}),
            UploadBudgetLimits {
                max_metadata_bytes: 8 * 1024,
                max_payload_bytes: 128 * 1024,
                max_in_flight_bytes: 64 * 1024,
                max_concurrent_uploads: 2,
                acquire_timeout: Duration::from_secs(1),
                retry_after_secs: 2,
            },
            QuotaLimits::default(),
        );

        // Part A: Digest mismatch rejects with 400 and cleans staging without publishing.
        let wheel = vec![0x42u8; 8 * 1024];
        let wrong = "0".repeat(64);
        let body = multipart_body(
            "badhash",
            "1.0.0",
            "badhash-1.0.0-py3-none-any.whl",
            &wheel,
            &wrong,
            &[],
            None,
        );
        let len = body.len();
        let resp = harness
            .router
            .clone()
            .oneshot(upload_request(Body::from(body), Some(len)))
            .await
            .expect("response");
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
        assert!(harness.store.staging_entries().unwrap().is_empty());
        assert_eq!(harness.catalog.asset_count(), 0);
        assert_eq!(harness.state.quota.usage("acme").in_flight_bytes, 0);
        assert_eq!(harness.state.quota.usage("acme").active_uploads, 0);

        // Part B: Mid-flight cancellation while streaming into CAS staging.
        let (tx, mut rx) = tokio::sync::mpsc::channel::<Result<Bytes, std::io::Error>>(4);
        let streaming_body = Body::from_stream(stream::poll_fn(move |cx| rx.poll_recv(cx)));
        let router = harness.router.clone();
        let handle =
            tokio::spawn(async move { router.oneshot(upload_request(streaming_body, None)).await });

        let prefix = format!(
            "--{BOUNDARY}\r\n\
             Content-Disposition: form-data; name=\":action\"\r\n\r\nfile_upload\r\n\
             --{BOUNDARY}\r\n\
             Content-Disposition: form-data; name=\"protocol_version\"\r\n\r\n1\r\n\
             --{BOUNDARY}\r\n\
             Content-Disposition: form-data; name=\"name\"\r\n\r\ncancelled\r\n\
             --{BOUNDARY}\r\n\
             Content-Disposition: form-data; name=\"version\"\r\n\r\n1.0.0\r\n\
             --{BOUNDARY}\r\n\
             Content-Disposition: form-data; name=\"content\"; filename=\"cancelled-1.0.0-py3-none-any.whl\"\r\n\
             Content-Type: application/octet-stream\r\n\r\n"
        );
        tx.send(Ok(Bytes::from(prefix))).await.unwrap();
        tx.send(Ok(Bytes::from(vec![0xABu8; 16 * 1024])))
            .await
            .unwrap();

        // Wait until the handler has genuinely streamed chunks into a real CAS staging file on disk.
        let mut saw_staging = false;
        for _ in 0..100 {
            if !harness.store.staging_entries().unwrap().is_empty() {
                saw_staging = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert!(
            saw_staging,
            "PyPI upload must stream chunks to CAS staging before EOF"
        );
        assert_eq!(harness.state.upload_budget.available_slots(), 1);
        assert!(harness.state.quota.usage("acme").in_flight_bytes > 0);

        // Abort the in-flight request (simulates client disconnect / server timeout).
        handle.abort();
        let _ = handle.await;
        drop(tx);

        // RAII cleanup must remove the staging file and restore quota + global budget.
        assert!(
            harness.store.staging_entries().unwrap().is_empty(),
            "aborted PyPI upload left an orphan staging file"
        );
        assert_eq!(harness.catalog.asset_count(), 0);
        assert_eq!(harness.state.quota.usage("acme").in_flight_bytes, 0);
        assert_eq!(harness.state.quota.usage("acme").active_uploads, 0);
        assert_eq!(harness.state.upload_budget.available_slots(), 2);
        assert_eq!(harness.state.upload_budget.available_bytes(), 64 * 1024);
    }

    #[tokio::test]
    async fn pypi_global_saturation_returns_503_with_retry_after_and_quota_refuses_mid_stream() {
        // 1. Global concurrency saturation: 1 slot, non-blocking fail-closed.
        let harness = UploadTestHarness::new(
            RepositoryFormat::PyPi,
            "pypi-hosted",
            serde_json::json!({}),
            UploadBudgetLimits {
                max_metadata_bytes: 8 * 1024,
                max_payload_bytes: 64 * 1024,
                max_in_flight_bytes: 64 * 1024,
                max_concurrent_uploads: 1,
                acquire_timeout: Duration::ZERO,
                retry_after_secs: 4,
            },
            QuotaLimits {
                max_stored_bytes_per_account: Some(4 * 1024),
                max_concurrent_uploads_per_account: None,
                retry_after_secs: 2,
            },
        );

        let (tx, mut rx) = tokio::sync::mpsc::channel::<Result<Bytes, std::io::Error>>(4);
        let body1 = Body::from_stream(stream::poll_fn(move |cx| rx.poll_recv(cx)));
        let router1 = harness.router.clone();
        let in_flight =
            tokio::spawn(async move { router1.oneshot(upload_request(body1, None)).await });

        tx.send(Ok(Bytes::from(format!(
            "--{BOUNDARY}\r\n\
             Content-Disposition: form-data; name=\"name\"\r\n\r\nheld\r\n"
        ))))
        .await
        .unwrap();
        for _ in 0..100 {
            if harness.state.upload_budget.available_slots() == 0 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert_eq!(harness.state.upload_budget.available_slots(), 0);

        // Concurrent second upload must fail closed with 503 + Retry-After.
        let small = vec![0x33u8; 1024];
        let body2 = multipart_body(
            "second",
            "1.0.0",
            "second-1.0.0-py3-none-any.whl",
            &small,
            &sha256_hex(&small),
            &[],
            None,
        );
        let len2 = body2.len();
        let refused = harness
            .router
            .clone()
            .oneshot(upload_request(Body::from(body2), Some(len2)))
            .await
            .expect("response");
        assert_eq!(refused.status(), StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(
            refused
                .headers()
                .get(header::RETRY_AFTER)
                .and_then(|v| v.to_str().ok()),
            Some("4")
        );

        // Cancel first upload to release slot.
        in_flight.abort();
        let _ = in_flight.await;
        drop(tx);
        assert_eq!(harness.state.upload_budget.available_slots(), 1);

        // 2. Account storage quota (4 KiB) refuses an 8 KiB wheel mid-stream -> 413, no staging left.
        let over_quota = vec![0x77u8; 8 * 1024];
        let body3 = multipart_body(
            "quotaover",
            "1.0.0",
            "quotaover-1.0.0-py3-none-any.whl",
            &over_quota,
            &sha256_hex(&over_quota),
            &[],
            None,
        );
        let len3 = body3.len();
        let quota_refused = harness
            .router
            .clone()
            .oneshot(upload_request(Body::from(body3), Some(len3)))
            .await
            .expect("response");
        assert_eq!(quota_refused.status(), StatusCode::PAYLOAD_TOO_LARGE);
        assert!(harness.store.staging_entries().unwrap().is_empty());
        assert_eq!(harness.state.quota.usage("acme").stored_bytes, 0);
        assert_eq!(harness.state.quota.usage("acme").in_flight_bytes, 0);

        // 3. A 2 KiB wheel fits quota and budget -> 200 OK.
        let fits = vec![0x55u8; 2 * 1024];
        let body4 = multipart_body(
            "fits",
            "1.0.0",
            "fits-1.0.0-py3-none-any.whl",
            &fits,
            &sha256_hex(&fits),
            &[],
            None,
        );
        let len4 = body4.len();
        let ok = harness
            .router
            .clone()
            .oneshot(upload_request(Body::from(body4), Some(len4)))
            .await
            .expect("response");
        assert_eq!(ok.status(), StatusCode::OK);
        assert!(harness.store.staging_entries().unwrap().is_empty());
    }

    #[tokio::test]
    async fn pypi_write_gate_enforces_403_before_405_across_hosted_proxy_and_group() {
        use std::sync::Arc;

        use axum::body::to_bytes;
        use hodei_catalog::{
            CatalogWriter, DigestScope, RepositoryConfig, RepositoryDescriptor, RepositoryMode,
        };
        use kernel::Hrn;

        use crate::authorization::DenyAllAuthorizer;
        use crate::config::AppConfig;
        use crate::router::build_router;

        let harness = UploadTestHarness::new(
            RepositoryFormat::PyPi,
            "pypi-hosted",
            serde_json::json!({}),
            UploadBudgetLimits::for_body_limit(64 * 1024),
            QuotaLimits::default(),
        );
        let now = chrono::Utc::now();
        for (repo_key, mode) in [
            ("pypi-proxy", RepositoryMode::Proxy),
            ("pypi-group", RepositoryMode::Group),
        ] {
            harness
                .catalog
                .create_repository(
                    "acme",
                    RepositoryDescriptor {
                        repo_key: repo_key.to_string(),
                        account: "acme".to_string(),
                        hrn: Hrn::from_string(&format!(
                            "hrn:hodei:artifacts:eu:acme:repository/{repo_key}"
                        ))
                        .unwrap(),
                        format: RepositoryFormat::PyPi,
                        mode,
                        config: RepositoryConfig {
                            version: 1,
                            digest_scope: DigestScope::Global,
                            config_settings: serde_json::json!({}),
                        },
                        created_at: now,
                        updated_at: now,
                    },
                )
                .await
                .unwrap();
        }

        let mut config = AppConfig::default();
        config.security.raw_api_enabled = true;
        config.server.max_body_size = 64 * 1024;
        config.server.request_timeout_secs = 30;
        let denied_router = build_router(
            harness
                .state
                .clone()
                .with_authorization(Arc::new(DenyAllAuthorizer)),
            &config,
        );

        let wheel = b"wheel-bytes".to_vec();
        let upload_body = multipart_body(
            "demo",
            "1.0.0",
            "demo-1.0.0-py3-none-any.whl",
            &wheel,
            &sha256_hex(&wheel),
            &[],
            None,
        );
        let yank_body = serde_json::to_vec(&serde_json::json!({
            "project": "demo",
            "version": "1.0.0",
            "yanked": true
        }))
        .unwrap();

        let make_upload = |repo: &str| {
            Request::builder()
                .method(Method::POST)
                .uri(format!("/pypi/{repo}/"))
                .header(header::HOST, "127.0.0.1:3000")
                .header(header::AUTHORIZATION, "Bearer test-token")
                .header(
                    header::CONTENT_TYPE,
                    format!("multipart/form-data; boundary={BOUNDARY}"),
                )
                .header(header::CONTENT_LENGTH, upload_body.len().to_string())
                .body(Body::from(upload_body.clone()))
                .unwrap()
        };
        let make_yank = |repo: &str| {
            Request::builder()
                .method(Method::POST)
                .uri(format!("/pypi/{repo}/yank"))
                .header(header::HOST, "127.0.0.1:3000")
                .header(header::AUTHORIZATION, "Bearer test-token")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(yank_body.clone()))
                .unwrap()
        };

        // Denied caller gets 403 text/plain on hosted, proxy, AND group for both upload and yank.
        for repo in ["pypi-hosted", "pypi-proxy", "pypi-group"] {
            let resp = denied_router
                .clone()
                .oneshot(make_upload(repo))
                .await
                .expect("response");
            assert_eq!(
                resp.status(),
                StatusCode::FORBIDDEN,
                "denied PyPI upload on {repo} must return 403 before mode check"
            );
            assert_eq!(
                resp.headers()
                    .get(header::CONTENT_TYPE)
                    .and_then(|v| v.to_str().ok()),
                Some("text/plain; charset=utf-8")
            );
            let text = String::from_utf8(to_bytes(resp.into_body(), 4096).await.unwrap().to_vec())
                .unwrap();
            assert_eq!(text, "forbidden");

            let yank_resp = denied_router
                .clone()
                .oneshot(make_yank(repo))
                .await
                .expect("response");
            assert_eq!(yank_resp.status(), StatusCode::FORBIDDEN);
        }

        // Authorized caller gets 405 text/plain on proxy and group for both upload and yank.
        for repo in ["pypi-proxy", "pypi-group"] {
            let resp = harness
                .router
                .clone()
                .oneshot(make_upload(repo))
                .await
                .expect("response");
            assert_eq!(
                resp.status(),
                StatusCode::METHOD_NOT_ALLOWED,
                "authorized PyPI upload on {repo} must return 405"
            );
            assert_eq!(
                resp.headers()
                    .get(header::CONTENT_TYPE)
                    .and_then(|v| v.to_str().ok()),
                Some("text/plain; charset=utf-8")
            );
            let text = String::from_utf8(to_bytes(resp.into_body(), 4096).await.unwrap().to_vec())
                .unwrap();
            assert_eq!(text, "this repository does not accept uploads");

            let yank_resp = harness
                .router
                .clone()
                .oneshot(make_yank(repo))
                .await
                .expect("response");
            assert_eq!(yank_resp.status(), StatusCode::METHOD_NOT_ALLOWED);
        }
    }

    #[tokio::test]
    async fn pypi_phase2_failure_compensates_cleanly_without_leaving_orphan_distribution() {
        use std::sync::Arc;

        use axum::body::to_bytes;
        use hodei_catalog::CatalogError;

        use crate::config::AppConfig;
        use crate::publication::test_support::FaultInjectingCatalog;
        use crate::router::build_router;

        let harness = UploadTestHarness::new(
            RepositoryFormat::PyPi,
            "pypi-hosted",
            serde_json::json!({}),
            UploadBudgetLimits::for_body_limit(64 * 1024),
            QuotaLimits::default(),
        );
        let catalog = Arc::new(FaultInjectingCatalog::default());
        catalog.add_repository(
            "acme",
            "pypi-hosted",
            RepositoryFormat::PyPi,
            serde_json::json!({}),
        );
        catalog.fail_publish_on("demo", 1, || {
            CatalogError::unavailable("injected phase-2 project index outage")
        });

        let state = harness
            .state
            .clone()
            .with_catalog(catalog.clone(), catalog.clone());
        let mut config = AppConfig::default();
        config.security.raw_api_enabled = true;
        config.server.max_body_size = 64 * 1024;
        config.server.request_timeout_secs = 30;
        let router = build_router(state.clone(), &config);

        let wheel = b"pypi-wheel-phase2-compensation-bytes".to_vec();
        let body = multipart_body(
            "demo",
            "1.0.0",
            "demo-1.0.0-py3-none-any.whl",
            &wheel,
            &sha256_hex(&wheel),
            &[],
            None,
        );

        // 1. Atomic pair commit fails -> 503 fail-closed with zero assets written and zero deletes.
        let failed = router
            .clone()
            .oneshot(upload_request(Body::from(body.clone()), Some(body.len())))
            .await
            .expect("response");
        assert_eq!(failed.status(), StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(catalog.delete_calls(), 0);
        assert_eq!(
            catalog.asset_count(),
            0,
            "failed atomic commit must leave no orphan distribution"
        );
        assert!(harness.store.staging_entries().unwrap().is_empty());
        assert_eq!(
            state.upload_budget.available_bytes(),
            state.upload_budget.max_in_flight_bytes()
        );

        let get_index = Request::builder()
            .method(Method::GET)
            .uri("/pypi/pypi-hosted/simple/demo/")
            .header(header::HOST, "127.0.0.1:3000")
            .header(header::AUTHORIZATION, "Bearer test-token")
            .body(Body::empty())
            .unwrap();
        assert_eq!(
            router.clone().oneshot(get_index).await.unwrap().status(),
            StatusCode::NOT_FOUND
        );

        // 2. Subsequent retry succeeds cleanly and serves the distribution.
        let ok = router
            .clone()
            .oneshot(upload_request(Body::from(body.clone()), Some(body.len())))
            .await
            .expect("response");
        assert_eq!(ok.status(), StatusCode::OK);
        let ok_json: serde_json::Value =
            serde_json::from_slice(&to_bytes(ok.into_body(), 4096).await.unwrap()).unwrap();
        assert_eq!(ok_json["changed"], serde_json::json!(true));
        assert_eq!(catalog.asset_count(), 2);

        let dl = Request::builder()
            .method(Method::GET)
            .uri("/pypi/pypi-hosted/files/demo/demo-1.0.0-py3-none-any.whl")
            .header(header::HOST, "127.0.0.1:3000")
            .header(header::AUTHORIZATION, "Bearer test-token")
            .body(Body::empty())
            .unwrap();
        let dl_resp = router.clone().oneshot(dl).await.unwrap();
        assert_eq!(dl_resp.status(), StatusCode::OK);
        assert_eq!(
            to_bytes(dl_resp.into_body(), 4096).await.unwrap().as_ref(),
            wheel.as_slice()
        );
    }

    #[tokio::test]
    async fn pypi_phase1_orphan_recovers_idempotently_for_same_digest_and_rejects_different_digest()
    {
        use std::sync::Arc;

        use axum::body::to_bytes;
        use hodei_catalog::{CatalogReader, CatalogWriter, PackageCoordinates, Publication};
        use hodei_evidence::domain::content::ContentDigest;
        use hodei_hub::blob::{BlobStore, CommitExpectation};

        use crate::config::AppConfig;
        use crate::publication::test_support::FaultInjectingCatalog;
        use crate::router::build_router;

        let harness = UploadTestHarness::new(
            RepositoryFormat::PyPi,
            "pypi-hosted",
            serde_json::json!({}),
            UploadBudgetLimits::for_body_limit(64 * 1024),
            QuotaLimits::default(),
        );
        let catalog = Arc::new(FaultInjectingCatalog::default());
        catalog.add_repository(
            "acme",
            "pypi-hosted",
            RepositoryFormat::PyPi,
            serde_json::json!({}),
        );

        let state = harness
            .state
            .clone()
            .with_catalog(catalog.clone(), catalog.clone());
        let mut config = AppConfig::default();
        config.security.raw_api_enabled = true;
        config.server.max_body_size = 64 * 1024;
        config.server.request_timeout_secs = 30;
        let router = build_router(state.clone(), &config);

        let wheel_a = vec![b'W'; 4096];
        let wheel_b = vec![b'X'; 4096];
        let digest_a = ContentDigest::of_bytes(&wheel_a);
        let body_a = multipart_body(
            "demo",
            "1.0.0",
            "demo-1.0.0-py3-none-any.whl",
            &wheel_a,
            &sha256_hex(&wheel_a),
            &[],
            None,
        );
        let body_b = multipart_body(
            "demo",
            "1.0.0",
            "demo-1.0.0-py3-none-any.whl",
            &wheel_b,
            &sha256_hex(&wheel_b),
            &[],
            None,
        );

        // 1. Seed a preexisting orphan distribution directly into CAS + catalog (without index).
        {
            let mut ticket = state.quota.begin("acme", None).await.unwrap();
            ticket.admit(wheel_a.len() as u64).await.unwrap();
            let mut session = harness.store.begin().await.unwrap();
            session.append(&wheel_a).await.unwrap();
            session
                .commit(CommitExpectation {
                    digest: digest_a.clone(),
                    length: wheel_a.len() as u64,
                })
                .await
                .unwrap();
            ticket.settle(wheel_a.len() as u64).await.unwrap();
            catalog
                .publish(
                    "acme",
                    Publication {
                        repository: "pypi-hosted".to_string(),
                        asset_path: "demo/demo-1.0.0-py3-none-any.whl".to_string(),
                        coordinates: PackageCoordinates {
                            package_name: "demo/demo-1.0.0-py3-none-any.whl".to_string(),
                            package_version: "1.0.0".to_string(),
                        },
                        digest: digest_a.clone(),
                        size_bytes: wheel_a.len() as u64,
                        tags: Vec::new(),
                        actor: "hrn:hodei:iam::acme:User/alice".to_string(),
                        correlation_id: "seed-orphan".to_string(),
                        overwrite: false,
                        precondition: None,
                        subject: None,
                    },
                )
                .await
                .unwrap();
        }
        assert!(catalog.has_asset("acme", "pypi-hosted", "demo/demo-1.0.0-py3-none-any.whl"));
        assert!(!catalog.has_asset("acme", "pypi-hosted", "demo"));
        let stored_after_orphan = state.quota.usage("acme").stored_bytes;
        assert!(stored_after_orphan >= wheel_a.len() as u64);

        // 2. Retry with DIFFERENT digest must fail closed with 409 without overwriting or charging quota.
        let rejected = router
            .clone()
            .oneshot(upload_request(
                Body::from(body_b.clone()),
                Some(body_b.len()),
            ))
            .await
            .expect("response");
        assert_eq!(rejected.status(), StatusCode::CONFLICT);
        assert!(!catalog.has_asset("acme", "pypi-hosted", "demo"));
        assert_eq!(
            catalog
                .asset("acme", "pypi-hosted", "demo/demo-1.0.0-py3-none-any.whl")
                .await
                .unwrap()
                .digest,
            digest_a
        );
        assert_eq!(state.quota.usage("acme").stored_bytes, stored_after_orphan);
        assert!(harness.store.staging_entries().unwrap().is_empty());

        // 3. Retry with EXACT SAME digest recovers idempotently -> 200 OK, index updated, no double quota.
        let recovered = router
            .clone()
            .oneshot(upload_request(
                Body::from(body_a.clone()),
                Some(body_a.len()),
            ))
            .await
            .expect("response");
        assert_eq!(recovered.status(), StatusCode::OK);
        let recovered_json: serde_json::Value =
            serde_json::from_slice(&to_bytes(recovered.into_body(), 4096).await.unwrap()).unwrap();
        assert_eq!(recovered_json["changed"], serde_json::json!(true));
        let index_asset = catalog
            .asset("acme", "pypi-hosted", "demo")
            .await
            .expect("project index committed");
        let delta = state.quota.usage("acme").stored_bytes - stored_after_orphan;
        assert!(
            delta <= index_asset.size_bytes && delta < wheel_a.len() as u64,
            "idempotent recovery must not double-charge distribution quota (delta={delta}, index={})",
            index_asset.size_bytes
        );
        assert!(harness.store.staging_entries().unwrap().is_empty());

        // Download serves the original bytes verified against the index sha256.
        let dl = Request::builder()
            .method(Method::GET)
            .uri("/pypi/pypi-hosted/files/demo/demo-1.0.0-py3-none-any.whl")
            .header(header::HOST, "127.0.0.1:3000")
            .header(header::AUTHORIZATION, "Bearer test-token")
            .body(Body::empty())
            .unwrap();
        let dl_resp = router.clone().oneshot(dl).await.unwrap();
        assert_eq!(dl_resp.status(), StatusCode::OK);
        assert_eq!(
            to_bytes(dl_resp.into_body(), 8192).await.unwrap().as_ref(),
            wheel_a.as_slice()
        );

        // 4. Re-uploading DIFFERENT content after full publication still fails closed with 409.
        let conflict_after = router
            .clone()
            .oneshot(upload_request(
                Body::from(body_b.clone()),
                Some(body_b.len()),
            ))
            .await
            .expect("response");
        assert_eq!(conflict_after.status(), StatusCode::CONFLICT);
        assert_eq!(
            state.upload_budget.available_bytes(),
            state.upload_budget.max_in_flight_bytes()
        );
    }

    #[tokio::test]
    async fn pypi_concurrent_interleaving_and_lost_response_preserve_distribution_and_recover_idempotently()
     {
        use std::sync::Arc;

        use axum::body::to_bytes;
        use hodei_catalog::{CatalogReader, PackageCoordinates, pypi};
        use hodei_evidence::domain::content::ContentDigest;
        use hodei_hub::blob::{BlobStore, CommitExpectation};

        use crate::config::AppConfig;
        use crate::publication::test_support::FaultInjectingCatalog;
        use crate::router::build_router;

        let harness = UploadTestHarness::new(
            RepositoryFormat::PyPi,
            "pypi-hosted",
            serde_json::json!({}),
            UploadBudgetLimits::for_body_limit(64 * 1024),
            QuotaLimits::default(),
        );
        let catalog = Arc::new(FaultInjectingCatalog::default());
        catalog.add_repository(
            "acme",
            "pypi-hosted",
            RepositoryFormat::PyPi,
            serde_json::json!({}),
        );

        let state = harness
            .state
            .clone()
            .with_catalog(catalog.clone(), catalog.clone());
        let mut config = AppConfig::default();
        config.security.raw_api_enabled = true;
        config.server.max_body_size = 64 * 1024;
        config.server.request_timeout_secs = 30;
        let router = build_router(state.clone(), &config);

        // Scenario A: Writer B commits wheel + project index right before Writer A
        // enters `publish_pair`. Writer A retries, sees the exact same sha256
        // already announced, and resolves idempotently (200, changed=false)
        // without deleting or corrupting the wheel.
        let wheel = b"pypi-wheel-concurrent-interleaving".to_vec();
        let wheel_sha = sha256_hex(&wheel);
        let wheel_digest = ContentDigest::of_bytes(&wheel);
        let body = multipart_body(
            "racepkg",
            "1.0.0",
            "racepkg-1.0.0-py3-none-any.whl",
            &wheel,
            &wheel_sha,
            &[],
            None,
        );

        let mut doc = pypi::ProjectDocument::new("racepkg");
        doc.add(pypi::FileEntry {
            filename: "racepkg-1.0.0-py3-none-any.whl".to_string(),
            sha256: wheel_sha.clone(),
            size: Some(wheel.len() as u64),
            requires_python: None,
            yanked: None,
            source: None,
        })
        .unwrap();
        let index_bytes = serde_json::to_vec(&doc.to_value("/pypi/pypi-hosted/files")).unwrap();
        let index_digest = ContentDigest::of_bytes(&index_bytes);
        {
            let mut session = harness.store.begin().await.unwrap();
            session.append(&index_bytes).await.unwrap();
            session
                .commit(CommitExpectation {
                    digest: index_digest.clone(),
                    length: index_bytes.len() as u64,
                })
                .await
                .unwrap();
        }

        let catalog_b = Arc::clone(&catalog);
        let art_digest_b = wheel_digest.clone();
        let idx_digest_b = index_digest.clone();
        let art_len_b = wheel.len() as u64;
        let idx_len_b = index_bytes.len() as u64;
        catalog.on_next_publish_pair(move || {
            catalog_b.seed_committed_pair(
                "acme",
                "pypi-hosted",
                "racepkg/racepkg-1.0.0-py3-none-any.whl",
                PackageCoordinates {
                    package_name: "racepkg/racepkg-1.0.0-py3-none-any.whl".to_string(),
                    package_version: "1.0.0".to_string(),
                },
                art_digest_b,
                art_len_b,
                "racepkg",
                PackageCoordinates {
                    package_name: "racepkg#project".to_string(),
                    package_version: idx_digest_b.value.clone(),
                },
                idx_digest_b,
                idx_len_b,
            );
        });

        let concurrent = router
            .clone()
            .oneshot(upload_request(Body::from(body.clone()), Some(body.len())))
            .await
            .expect("response");
        assert_eq!(concurrent.status(), StatusCode::OK);
        let concurrent_json: serde_json::Value =
            serde_json::from_slice(&to_bytes(concurrent.into_body(), 4096).await.unwrap()).unwrap();
        assert_eq!(concurrent_json["changed"], serde_json::json!(false));
        assert_eq!(catalog.delete_calls(), 0);

        let dl = Request::builder()
            .method(Method::GET)
            .uri("/pypi/pypi-hosted/files/racepkg/racepkg-1.0.0-py3-none-any.whl")
            .header(header::HOST, "127.0.0.1:3000")
            .header(header::AUTHORIZATION, "Bearer test-token")
            .body(Body::empty())
            .unwrap();
        let dl_resp = router.clone().oneshot(dl).await.unwrap();
        assert_eq!(dl_resp.status(), StatusCode::OK);
        assert_eq!(
            to_bytes(dl_resp.into_body(), 4096).await.unwrap().as_ref(),
            wheel.as_slice()
        );

        // Scenario B: Lost response AFTER server commits wheel + project index.
        catalog.lose_response_after_commit_on("lostpypi", 1);
        let wheel_a = vec![b'L'; 4096];
        let wheel_b = vec![b'M'; 4096];
        let body_a = multipart_body(
            "lostpypi",
            "1.0.0",
            "lostpypi-1.0.0-py3-none-any.whl",
            &wheel_a,
            &sha256_hex(&wheel_a),
            &[],
            None,
        );
        let body_b = multipart_body(
            "lostpypi",
            "1.0.0",
            "lostpypi-1.0.0-py3-none-any.whl",
            &wheel_b,
            &sha256_hex(&wheel_b),
            &[],
            None,
        );

        let lost = router
            .clone()
            .oneshot(upload_request(
                Body::from(body_a.clone()),
                Some(body_a.len()),
            ))
            .await
            .expect("response");
        assert_eq!(lost.status(), StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(catalog.delete_calls(), 0);
        assert!(catalog.has_asset(
            "acme",
            "pypi-hosted",
            "lostpypi/lostpypi-1.0.0-py3-none-any.whl"
        ));
        assert!(catalog.has_asset("acme", "pypi-hosted", "lostpypi"));
        let stored_after_lost = state.quota.usage("acme").stored_bytes;

        // Retry with DIFFERENT digest fails closed with 409 without overwriting or charging quota.
        let conflict = router
            .clone()
            .oneshot(upload_request(
                Body::from(body_b.clone()),
                Some(body_b.len()),
            ))
            .await
            .expect("response");
        assert_eq!(conflict.status(), StatusCode::CONFLICT);
        assert_eq!(state.quota.usage("acme").stored_bytes, stored_after_lost);

        // Retry with IDENTICAL digest recovers idempotently (200, changed=false) with ZERO extra quota.
        let retry_ok = router
            .clone()
            .oneshot(upload_request(
                Body::from(body_a.clone()),
                Some(body_a.len()),
            ))
            .await
            .expect("response");
        assert_eq!(retry_ok.status(), StatusCode::OK);
        let retry_json: serde_json::Value =
            serde_json::from_slice(&to_bytes(retry_ok.into_body(), 4096).await.unwrap()).unwrap();
        assert_eq!(retry_json["changed"], serde_json::json!(false));
        assert_eq!(state.quota.usage("acme").stored_bytes, stored_after_lost);
        assert_eq!(
            catalog
                .asset(
                    "acme",
                    "pypi-hosted",
                    "lostpypi/lostpypi-1.0.0-py3-none-any.whl"
                )
                .await
                .unwrap()
                .digest,
            ContentDigest::of_bytes(&wheel_a)
        );
    }
}
