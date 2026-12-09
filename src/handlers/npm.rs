//! The **npm** surface: `npm publish`, `npm install`, `npm dist-tag` and
//! `npm deprecate` against a Hodei repository.
//!
//! Lives at `/npm/{repository}/...` and speaks the registry protocol: the
//! grammar of paths and documents is in `hodei_catalog::npm` (pure) and
//! here there is only what needs effects.
//!
//! # Hosted
//!
//! The packument is a **snapshot**: each publication, deprecation or
//! dist-tag move writes a new document in the content store
//! and moves the path pointer with a precondition on the previous
//! digest (the catalog's `If-Match`). The bytes of earlier snapshots
//! are not touched, and two concurrent writers do not overwrite each other: the one that
//! loses re-reads and retries.
//!
//! Tarballs are immutable content at `{name}/-/{file}.tgz`:
//! publishing the same version again is a `403`, as in the npm registry
//! (a `409` would make `libnpmpublish` try to merge documents).
//!
//! # Unpublish
//!
//! The policy is conservative: **nothing is deleted**. `npm unpublish` receives
//! a `403` saying to use `npm deprecate`, and the attempt is left in the
//! audit trail.
//!
//! # Proxy and group
//!
//! They reuse the same resolution as the rest of the formats: the packument is
//! treated as revalidatable metadata (TTL, offline) and the tarball as
//! immutable content. In a group the first member that responds wins.

use axum::{
    body::Body,
    extract::{OriginalUri, State},
    http::{HeaderMap, HeaderValue, Method, Request, StatusCode, header},
    response::{IntoResponse, Response},
};
use base64::Engine as _;
use futures_util::StreamExt;
use hodei_authz::VerifiedContext;
use hodei_catalog::{
    PackageCoordinates, RepositoryDescriptor, RepositoryFormat, RepositoryMode,
    npm::{self, NpmConfig, NpmError, PackageName, Route},
};
use hodei_evidence::domain::content::ContentDigest;
use serde::de::{self, DeserializeSeed, IgnoredAny, MapAccess, SeqAccess, Visitor};
use serde_json::{Map, Number, Value, json};
use sha2::{Digest, Sha256, Sha384, Sha512};

use crate::app_state::AppState;
use crate::audit::AuditResult;
use crate::handlers::{correlation_id, record_audit};
use crate::public_url::TheOrigin;
use crate::publication::{
    AuthorizedWrite, ImmutableAssetPublication, PublicationError, SnapshotError, SnapshotOutcome,
    SnapshotSpec, SnapshotTransition, TwoPhasePublishError, WriteGateError, authorize_write,
    publish_artifact_and_snapshot_in_state, update_snapshot_in_state,
};
use crate::raw::{conditional, path};
use crate::resolution::{
    ResolutionError as RawApiError, ResolvedAsset, WrittenContent, apply_common_headers,
    apply_origin_headers, authorize_repository, hex_of, resolve_asset, the_admission_error,
    the_blob_error, the_content_store, the_context, the_current_asset, the_decision,
    the_proxy_asset, the_repository_in, write_content,
};
use crate::upload_budget::{UploadBudget, UploadBudgetRefusal, UploadLease};

/// What the client is told when the retries run out.
const CONTENDED: &str = "the package is being updated concurrently; retry";

/// What happens to a request that cannot be served.
///
/// npm reads the body of an error as JSON: `{"error": "..."}`.
#[derive(Debug)]
pub enum Failure {
    /// An error from the shared surface.
    Raw(RawApiError),
    /// An error from the npm protocol.
    Npm(NpmError),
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

impl From<NpmError> for Failure {
    fn from(error: NpmError) -> Self {
        Self::Npm(error)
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

    fn status_and_message(&self) -> (StatusCode, String) {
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
                    "the npm surface is not available".into(),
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
                    "the upstream did not answer in time".into(),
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
                RawApiError::Internal => {
                    (StatusCode::INTERNAL_SERVER_ERROR, "internal error".into())
                }
            },
            Self::Npm(error) => {
                let status = match error {
                    // npm answers 403 when publishing over an existing version.
                    NpmError::VersionExists(_) | NpmError::Unpublish => StatusCode::FORBIDDEN,
                    NpmError::InvalidPath(_) | NpmError::UnknownVersion(_) => StatusCode::NOT_FOUND,
                    NpmError::InvalidName(_)
                    | NpmError::InvalidDocument(_)
                    | NpmError::InvalidTag(_) => StatusCode::BAD_REQUEST,
                };
                (status, error.message())
            }
            Self::Budget(refusal) => match refusal {
                UploadBudgetRefusal::ExceedsBudget => {
                    (StatusCode::PAYLOAD_TOO_LARGE, refusal.to_string())
                }
                UploadBudgetRefusal::Saturated { .. } => {
                    (StatusCode::SERVICE_UNAVAILABLE, refusal.to_string())
                }
            },
            Self::Plain(status, message) => (*status, message.clone()),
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
}

impl IntoResponse for Failure {
    fn into_response(self) -> Response {
        let (status, message) = self.status_and_message();
        let mut response = (status, axum::Json(json!({ "error": message }))).into_response();
        // The advice on when to come back travels with the refusal for
        // saturation, in this surface as well: the verdict is a single
        // one, and the header is not a detail of the raw transport.
        if let Some(seconds) = self.retry_after_secs()
            && let Ok(value) = HeaderValue::from_str(&seconds.to_string())
        {
            response.headers_mut().insert(header::RETRY_AFTER, value);
        }
        if status == StatusCode::UNAUTHORIZED {
            response
                .headers_mut()
                .insert(header::WWW_AUTHENTICATE, HeaderValue::from_static("Bearer"));
        }
        response
    }
}

/// The repository and the rest of the path of `/npm/{repository}/{rest}`.
///
/// The rest is read **undecoded**: the name of a scoped package
/// arrives as `@scope%2fname` and decoding it too early would
/// confuse it with two segments.
fn the_split(uri: &OriginalUri) -> Result<(String, String), Failure> {
    let rest = uri
        .path()
        .strip_prefix("/npm/")
        .ok_or(RawApiError::NotFound)?;
    let (repository, rest) = rest.split_once('/').ok_or(RawApiError::NotFound)?;
    if !path::valid_repository_name(repository) || rest.is_empty() {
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
        .url(&format!("/npm/{repository}"))
        .ok_or(RawApiError::BadRequest(
            "the public address of the registry is unknown: the Host header is missing or invalid",
        ))
        .map_err(Failure::from)
}

fn the_now(state: &AppState) -> String {
    state
        .identity
        .now()
        .to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
}

fn json_response(
    status: StatusCode,
    value: &Value,
    etag: Option<&str>,
    correlation: &str,
) -> Response {
    let mut response = (status, axum::Json(value.clone())).into_response();
    if let Some(etag) = etag {
        apply_common_headers(&mut response, etag, correlation);
    }
    response
}

/// Any request to `/npm/{repository}/...`.
pub async fn handle(
    State(state): State<AppState>,
    origin: TheOrigin,
    method: Method,
    uri: OriginalUri,
    headers: HeaderMap,
    request: Request<Body>,
) -> Result<Response, Failure> {
    // Authentication is the first gate, as in the rest of the surfaces.
    let context = the_context(&state, &headers).await?;
    let correlation = correlation_id(&headers, &state.identity);
    let (repository_key, rest) = the_split(&uri)?;
    let route = npm::route(&rest)?;
    let repository =
        the_repository_in(&state, &context, &repository_key, &[RepositoryFormat::Npm]).await?;

    let reading = method == Method::GET || method == Method::HEAD;
    match (&route, reading) {
        (Route::Ping, true) => {
            the_decision(
                &state,
                &context,
                crate::actions::download_asset(),
                &repository,
            )?;
            Ok(json_response(
                StatusCode::OK,
                &json!({}),
                None,
                &correlation,
            ))
        }
        (Route::Whoami, true) => {
            the_decision(
                &state,
                &context,
                crate::actions::download_asset(),
                &repository,
            )?;
            let username = context.principal().subject().as_str();
            Ok(json_response(
                StatusCode::OK,
                &json!({ "username": username }),
                None,
                &correlation,
            ))
        }
        (
            Route::Packument { .. }
            | Route::Tarball { .. }
            | Route::DistTags { .. }
            | Route::DistTag { .. },
            true,
        ) => {
            let resource = format!(
                "{repository_key}/{}",
                route.asset_path().unwrap_or_default()
            );
            let outcome = read(
                &state,
                &context,
                repository,
                &route,
                method == Method::HEAD,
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
        (Route::Packument { name }, false) if method == Method::PUT => {
            put_packument(&state, &context, &repository, name, request, &correlation).await
        }
        (Route::DistTag { name, tag }, false) if method == Method::PUT => {
            put_dist_tag(
                &state,
                &context,
                &repository,
                name,
                tag,
                request,
                &correlation,
            )
            .await
        }
        (Route::DistTag { name, tag }, false) if method == Method::DELETE => {
            delete_dist_tag(&state, &context, &repository, name, tag, &correlation).await
        }
        // `npm unpublish <name>@<version>` does `PUT .../-rev/{rev}` with the
        // document without that version; the whole package, a `DELETE`.
        (Route::UnpublishPackage { name } | Route::UnpublishTarball { name, .. }, false)
            if method == Method::DELETE || method == Method::PUT =>
        {
            refuse_unpublish(&state, &context, &repository, name, &correlation)
        }
        _ => Err(RawApiError::MethodNotAllowed("this npm operation is not supported").into()),
    }
}

// ---------------------------------------------------------------------------
// Reads
// ---------------------------------------------------------------------------

#[allow(clippy::too_many_arguments)]
async fn read(
    state: &AppState,
    context: &VerifiedContext,
    repository: RepositoryDescriptor,
    route: &Route,
    head: bool,
    headers: &HeaderMap,
    origin: &TheOrigin,
    correlation: &str,
) -> Result<Response, Failure> {
    let _decision = authorize_repository(
        &state.authorize_resource,
        context,
        crate::actions::download_asset(),
        &repository,
    )?;
    let requested = repository.repo_key.clone();
    let asset_path = route.asset_path().ok_or(RawApiError::NotFound)?;
    let ResolvedAsset {
        asset,
        digest,
        origin: resolution_origin,
        repository: backing,
    } = resolve_asset(state, context, repository, &asset_path, correlation).await?;
    // The trust gate goes before the read conditions: a
    // 304 would say the content exists.
    crate::trust::admit(state, context.account().as_str(), &backing, &digest)
        .await
        .map_err(the_admission_error)?;

    let store = the_content_store(state)?;
    // A proxied tarball must match the integrity/shasum declared by the
    // upstream packument before serving a 200 or 304 (including HEAD).
    let verified_tarball = match route {
        Route::Tarball { name, file } if backing.mode == RepositoryMode::Proxy => {
            let bytes = store
                .get(&asset.digest)
                .await
                .map_err(|error| the_blob_error(&error))?;
            verify_proxy_tarball(state, context, &backing, name, file, &bytes, correlation).await?;
            Some(bytes)
        }
        _ => None,
    };

    let etag = conditional::the_etag(&digest);
    match conditional::the_read_condition(
        conditional::the_if_match(headers).as_deref(),
        conditional::the_if_none_match(headers).as_deref(),
        Some(&etag),
    ) {
        conditional::ReadOutcome::Failed => return Err(RawApiError::PreconditionFailed.into()),
        conditional::ReadOutcome::NotModified => {
            let mut response = StatusCode::NOT_MODIFIED.into_response();
            apply_common_headers(&mut response, &etag, correlation);
            apply_origin_headers(&mut response, &resolution_origin);
            return Ok(response);
        }
        conditional::ReadOutcome::Serve => {}
    }

    let (body, content_type, length) = match route {
        Route::Tarball { .. } => {
            if head {
                (
                    Vec::new(),
                    "application/octet-stream",
                    asset.size_bytes as usize,
                )
            } else {
                let bytes = match verified_tarball {
                    Some(bytes) => bytes,
                    None => store
                        .get(&asset.digest)
                        .await
                        .map_err(|error| the_blob_error(&error))?,
                };
                let length = bytes.len();
                (bytes.to_vec(), "application/octet-stream", length)
            }
        }
        _ => {
            let bytes = store
                .get(&asset.digest)
                .await
                .map_err(|error| the_blob_error(&error))?;
            let mut packument = npm::parse_packument(&bytes).map_err(|_| {
                Failure::plain(
                    StatusCode::BAD_GATEWAY,
                    "the stored packument is not a valid document",
                )
            })?;
            let expected_name = match route {
                Route::Packument { name }
                | Route::DistTags { name }
                | Route::DistTag { name, .. } => name,
                _ => return Err(RawApiError::NotFound.into()),
            };
            if backing.mode == RepositoryMode::Proxy {
                verify_proxy_packument_name(&packument, expected_name)?;
            }
            let document = match route {
                Route::DistTags { .. } => npm::dist_tags(&packument),
                Route::DistTag { tag, .. } => {
                    // `npm view` and clients that request a tag read the
                    // version as a JSON string.
                    packument
                        .get("dist-tags")
                        .and_then(Value::as_object)
                        .and_then(|tags| tags.get(tag))
                        .cloned()
                        .ok_or(Failure::plain(StatusCode::NOT_FOUND, "no such dist-tag"))?
                }
                Route::Packument { name } => {
                    npm::rewrite_tarballs(
                        &mut packument,
                        name.full(),
                        &the_base(origin, &requested)?,
                    );
                    Value::Object(packument)
                }
                _ => return Err(RawApiError::NotFound.into()),
            };
            let serialized = serde_json::to_vec(&document).map_err(|_| RawApiError::Internal)?;
            let length = serialized.len();
            (
                if head { Vec::new() } else { serialized },
                "application/json",
                length,
            )
        }
    };

    let mut response = (StatusCode::OK, Body::from(body)).into_response();
    apply_common_headers(&mut response, &etag, correlation);
    apply_origin_headers(&mut response, &resolution_origin);
    response
        .headers_mut()
        .insert(header::CONTENT_TYPE, HeaderValue::from_static(content_type));
    response.headers_mut().insert(
        header::HeaderName::from_static("x-content-type-options"),
        HeaderValue::from_static("nosniff"),
    );
    if head && let Ok(value) = HeaderValue::from_str(&length.to_string()) {
        // A HEAD says how much the GET would bring.
        response.headers_mut().insert(header::CONTENT_LENGTH, value);
    }
    Ok(response)
}

/// Ensures a proxied packument declares the same package identity that was requested.
fn verify_proxy_packument_name(
    packument: &Map<String, Value>,
    expected: &PackageName,
) -> Result<(), Failure> {
    if let Some(declared) = packument.get("name").and_then(Value::as_str)
        && declared != expected.full()
    {
        return Err(RawApiError::BadGateway(
            "the upstream packument name does not match the requested package",
        )
        .into());
    }
    Ok(())
}

/// Verifies a proxied tarball against the `dist.integrity` and `dist.shasum`
/// declared in its upstream packument, failing closed on any mismatch or absence.
async fn verify_proxy_tarball(
    state: &AppState,
    context: &VerifiedContext,
    backing: &RepositoryDescriptor,
    name: &PackageName,
    file: &str,
    bytes: &[u8],
    correlation: &str,
) -> Result<(), Failure> {
    let served = the_proxy_asset(state, context, backing, name.full(), correlation).await?;
    let store = the_content_store(state)?;
    let packument_bytes = store
        .get(&served.asset.digest)
        .await
        .map_err(|error| the_blob_error(&error))?;
    let packument = npm::parse_packument(&packument_bytes).map_err(|_| {
        Failure::plain(
            StatusCode::BAD_GATEWAY,
            "the stored packument is not a valid document",
        )
    })?;
    verify_proxy_packument_name(&packument, name)?;
    let dist = find_tarball_dist(&packument, name, file).ok_or(RawApiError::NotFound)?;
    verify_tarball_dist(dist, bytes)
}

/// Locates the `dist` metadata entry in a packument matching `file`.
fn find_tarball_dist<'a>(
    packument: &'a Map<String, Value>,
    name: &PackageName,
    file: &str,
) -> Option<&'a Map<String, Value>> {
    let versions = packument.get("versions").and_then(Value::as_object)?;
    for (version, entry) in versions {
        let Some(dist) = entry.get("dist").and_then(Value::as_object) else {
            continue;
        };
        let declared_file = dist
            .get("tarball")
            .and_then(Value::as_str)
            .and_then(|url| url.rsplit('/').next());
        if declared_file == Some(file) || name.tarball_file(version) == file {
            return Some(dist);
        }
    }
    None
}

/// Verifies tarball bytes against a version's `dist.integrity` (SRI) and `dist.shasum`.
fn verify_tarball_dist(dist: &Map<String, Value>, bytes: &[u8]) -> Result<(), Failure> {
    let integrity = dist.get("integrity").and_then(Value::as_str);
    let shasum = dist.get("shasum").and_then(Value::as_str);
    if integrity.is_none() && shasum.is_none() {
        return Err(RawApiError::BadGateway(
            "the upstream packument does not declare a tarball checksum",
        )
        .into());
    }
    if let Some(integrity) = integrity
        && !verify_sri(integrity, bytes)
    {
        return Err(RawApiError::BadGateway(
            "the tarball does not match the integrity the packument declared",
        )
        .into());
    }
    if let Some(shasum) = shasum {
        let actual = hex_of(&sha1::Sha1::digest(bytes));
        if !shasum.eq_ignore_ascii_case(&actual) {
            return Err(RawApiError::BadGateway(
                "the tarball does not match the shasum the packument declared",
            )
            .into());
        }
    }
    Ok(())
}

/// Verifies a Subresource Integrity (`<alg>-<base64>`) value against `bytes`.
fn verify_sri(integrity: &str, bytes: &[u8]) -> bool {
    let mut verified_any = false;
    for token in integrity.split_whitespace() {
        let Some((alg, expected_b64)) = token.split_once('-') else {
            return false;
        };
        if expected_b64.is_empty() {
            return false;
        }
        let actual_b64 = match alg.to_ascii_lowercase().as_str() {
            "sha512" => base64::engine::general_purpose::STANDARD.encode(Sha512::digest(bytes)),
            "sha384" => base64::engine::general_purpose::STANDARD.encode(Sha384::digest(bytes)),
            "sha256" => base64::engine::general_purpose::STANDARD.encode(Sha256::digest(bytes)),
            "sha1" => base64::engine::general_purpose::STANDARD.encode(sha1::Sha1::digest(bytes)),
            _ => return false,
        };
        if actual_b64 != expected_b64 {
            return false;
        }
        verified_any = true;
    }
    verified_any
}

// ---------------------------------------------------------------------------
// Writes
// ---------------------------------------------------------------------------

/// The freeze gate of the repository (HSP-322), run after Cedar and before any
/// byte is written. `existing` is whether the write changes a package that is
/// already published.
fn the_freeze_gate(
    state: &AppState,
    context: &VerifiedContext,
    repository: &RepositoryDescriptor,
    name: &PackageName,
    existing: bool,
    correlation: &str,
) -> Result<(), Failure> {
    match crate::publish_freeze::gate(
        state,
        context,
        repository,
        name.full(),
        existing,
        correlation,
    ) {
        Ok(()) => Ok(()),
        Err(crate::publish_freeze::Refusal::Frozen) => Err(Failure::plain(
            StatusCode::CONFLICT,
            crate::publish_freeze::REFUSED_REASON,
        )),
        Err(crate::publish_freeze::Refusal::Unavailable) => Err(RawApiError::Unavailable.into()),
    }
}

/// Applies a change to the packument and publishes it as a new snapshot via the
/// shared optimistic publication seam.
///
/// Requiring `&AuthorizedWrite` ensures no npm snapshot transition can execute
/// without first passing the shared Cedar + repository-mode write gate.
async fn update_packument<F>(
    state: &AppState,
    write: &AuthorizedWrite,
    name: &PackageName,
    create: bool,
    correlation: &str,
    mut change: F,
) -> Result<SnapshotOutcome, Failure>
where
    F: FnMut(&mut Map<String, Value>, &str) -> Result<bool, Failure>,
{
    let spec = SnapshotSpec::new(
        name.full(),
        format!("{}{}", name.full(), npm::PACKUMENT_COORDINATES_SUFFIX),
        create,
        correlation,
    );
    update_snapshot_in_state(state, write, &spec, |current_bytes| {
        let now = the_now(state);
        let mut packument = match current_bytes {
            Some(bytes) => {
                npm::parse_packument(bytes).map_err(|_| Failure::Raw(RawApiError::Internal))?
            }
            None => npm::empty_packument(name, &now),
        };
        let changed = change(&mut packument, &now)?;
        if !changed && current_bytes.is_some() {
            return Ok(SnapshotTransition::Unchanged);
        }
        let bytes = serde_json::to_vec(&Value::Object(packument))
            .map_err(|_| Failure::Raw(RawApiError::Internal))?;
        Ok(SnapshotTransition::Publish(bytes))
    })
    .await
    .map_err(map_snapshot_error)
}

/// The `rev` npm expects to see in write responses.
fn the_rev(digest: &ContentDigest) -> String {
    let short: String = digest.value.chars().take(32).collect();
    format!("1-{short}")
}

fn written_response(name: &PackageName, digest: &ContentDigest, correlation: &str) -> Response {
    let etag = conditional::the_etag(digest);
    json_response(
        StatusCode::CREATED,
        &json!({ "ok": true, "id": name.full(), "rev": the_rev(digest) }),
        Some(&etag),
        correlation,
    )
}

fn declared_content_length(headers: &HeaderMap) -> Option<usize> {
    headers
        .get(header::CONTENT_LENGTH)
        .and_then(|value| value.to_str().ok())
        .and_then(|text| text.trim().parse::<usize>().ok())
}

/// Reads an npm write request body under both per-request wire limits and the
/// global [`UploadBudget`].
///
/// Permits are acquired once up front (deadlock-free single-phase reservation):
/// - When `Content-Length` is known, the exact peak memory estimate is reserved.
/// - When `Content-Length` is absent (chunked transfer), a bounded conservative
///   reservation is acquired up front and shrunk back to actual usage at EOF.
///
/// Dropping the returned [`UploadLease`] on error or cancellation releases every
/// permit immediately.
async fn read_budgeted_body(
    budget: &UploadBudget,
    request: Request<Body>,
    wire_limit: usize,
    include_decode_headroom: bool,
) -> Result<(Vec<u8>, UploadLease), Failure> {
    let content_length = declared_content_length(request.headers());
    if let Some(length) = content_length
        && length > wire_limit
    {
        return Err(RawApiError::PayloadTooLarge.into());
    }

    let needed = match content_length {
        Some(length) if include_decode_headroom => budget.npm_peak_memory_estimate(length),
        Some(length) => length,
        None if include_decode_headroom => budget
            .npm_peak_memory_estimate(wire_limit)
            .min(budget.max_in_flight_bytes()),
        None => wire_limit.min(budget.max_in_flight_bytes()),
    };
    let mut lease = budget.acquire(needed).await?;

    let mut body = Vec::with_capacity(content_length.unwrap_or(0).min(wire_limit));
    let mut stream = request.into_body().into_data_stream();
    while let Some(chunk) = stream.next().await {
        let chunk = chunk.map_err(|_| RawApiError::BadRequest("the body could not be read"))?;
        let next_len = body.len().saturating_add(chunk.len());
        if next_len > wire_limit {
            return Err(RawApiError::PayloadTooLarge.into());
        }
        if content_length.is_none() {
            let required = if include_decode_headroom {
                budget.npm_peak_memory_estimate(next_len)
            } else {
                next_len
            };
            if required > lease.reserved_bytes() {
                return Err(UploadBudgetRefusal::ExceedsBudget.into());
            }
        }
        body.extend_from_slice(&chunk);
    }

    if content_length.is_none() {
        let actual_need = if include_decode_headroom {
            budget.npm_peak_memory_estimate(body.len())
        } else {
            body.len()
        };
        let excess = lease.reserved_bytes().saturating_sub(actual_need);
        lease.release_bytes(excess);
    }

    Ok((body, lease))
}

/// Decoded attachment payload extracted zero-copy from `_attachments.<file>.data`.
enum DecodedAttachmentData {
    Missing,
    TooLarge,
    InvalidBase64 { encoded_len: usize },
    Valid { bytes: Vec<u8>, encoded_len: usize },
}

struct ParsedAttachment {
    file: String,
    data: DecodedAttachmentData,
    length: Option<u64>,
}

enum ParsedAttachments {
    Absent,
    One(ParsedAttachment),
    TooMany,
}

struct MetadataBudget {
    used: usize,
    limit: usize,
    overflowed: bool,
}

impl MetadataBudget {
    fn charge(&mut self, bytes: usize) -> bool {
        self.used = self.used.saturating_add(bytes);
        if self.used > self.limit {
            self.overflowed = true;
            false
        } else {
            true
        }
    }
}

struct BoundedValueSeed<'a> {
    budget: &'a mut MetadataBudget,
}

impl<'de> DeserializeSeed<'de> for BoundedValueSeed<'_> {
    type Value = Value;

    fn deserialize<D>(self, deserializer: D) -> Result<Self::Value, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        deserializer.deserialize_any(self)
    }
}

impl<'de> Visitor<'de> for BoundedValueSeed<'_> {
    type Value = Value;

    fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("a JSON value within the metadata budget")
    }

    fn visit_bool<E: de::Error>(self, value: bool) -> Result<Self::Value, E> {
        if !self.budget.charge(5) {
            return Err(E::custom("metadata budget exceeded"));
        }
        Ok(Value::Bool(value))
    }

    fn visit_i64<E: de::Error>(self, value: i64) -> Result<Self::Value, E> {
        if !self.budget.charge(8) {
            return Err(E::custom("metadata budget exceeded"));
        }
        Ok(Value::Number(Number::from(value)))
    }

    fn visit_u64<E: de::Error>(self, value: u64) -> Result<Self::Value, E> {
        if !self.budget.charge(8) {
            return Err(E::custom("metadata budget exceeded"));
        }
        Ok(Value::Number(Number::from(value)))
    }

    fn visit_f64<E: de::Error>(self, value: f64) -> Result<Self::Value, E> {
        if !self.budget.charge(8) {
            return Err(E::custom("metadata budget exceeded"));
        }
        Ok(Number::from_f64(value)
            .map(Value::Number)
            .unwrap_or(Value::Null))
    }

    fn visit_str<E: de::Error>(self, value: &str) -> Result<Self::Value, E> {
        if !self.budget.charge(value.len().saturating_add(2)) {
            return Err(E::custom("metadata budget exceeded"));
        }
        Ok(Value::String(value.to_string()))
    }

    fn visit_string<E: de::Error>(self, value: String) -> Result<Self::Value, E> {
        if !self.budget.charge(value.len().saturating_add(2)) {
            return Err(E::custom("metadata budget exceeded"));
        }
        Ok(Value::String(value))
    }

    fn visit_unit<E: de::Error>(self) -> Result<Self::Value, E> {
        if !self.budget.charge(4) {
            return Err(E::custom("metadata budget exceeded"));
        }
        Ok(Value::Null)
    }

    fn visit_none<E: de::Error>(self) -> Result<Self::Value, E> {
        self.visit_unit()
    }

    fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
        let mut items = Vec::new();
        while let Some(item) = seq.next_element_seed(BoundedValueSeed {
            budget: self.budget,
        })? {
            if !self.budget.charge(1) {
                return Err(de::Error::custom("metadata budget exceeded"));
            }
            items.push(item);
        }
        Ok(Value::Array(items))
    }

    fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
        let mut object = Map::new();
        while let Some(key) = map.next_key::<String>()? {
            if !self.budget.charge(key.len().saturating_add(3)) {
                return Err(de::Error::custom("metadata budget exceeded"));
            }
            let value = map.next_value_seed(BoundedValueSeed {
                budget: self.budget,
            })?;
            object.insert(key, value);
        }
        Ok(Value::Object(object))
    }
}

struct Base64DataSeed {
    max_payload_bytes: usize,
    max_base64_len: usize,
}

impl Base64DataSeed {
    fn decode_slice(&self, encoded: &str) -> DecodedAttachmentData {
        let encoded_len = encoded.len();
        if encoded_len > self.max_base64_len {
            return DecodedAttachmentData::TooLarge;
        }
        match base64::engine::general_purpose::STANDARD.decode(encoded) {
            Ok(bytes) if bytes.len() > self.max_payload_bytes => DecodedAttachmentData::TooLarge,
            Ok(bytes) => DecodedAttachmentData::Valid { bytes, encoded_len },
            Err(_) => DecodedAttachmentData::InvalidBase64 { encoded_len },
        }
    }
}

impl<'de> DeserializeSeed<'de> for Base64DataSeed {
    type Value = DecodedAttachmentData;

    fn deserialize<D>(self, deserializer: D) -> Result<Self::Value, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        deserializer.deserialize_any(self)
    }
}

impl<'de> Visitor<'de> for Base64DataSeed {
    type Value = DecodedAttachmentData;

    fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("a base64 string attachment payload")
    }

    /// Zero-copy hot path: decodes directly from the raw HTTP buffer without
    /// allocating an intermediate base64 `String`.
    fn visit_borrowed_str<E: de::Error>(self, value: &'de str) -> Result<Self::Value, E> {
        Ok(self.decode_slice(value))
    }

    fn visit_str<E: de::Error>(self, value: &str) -> Result<Self::Value, E> {
        Ok(self.decode_slice(value))
    }

    fn visit_bool<E: de::Error>(self, _: bool) -> Result<Self::Value, E> {
        Ok(DecodedAttachmentData::Missing)
    }

    fn visit_i64<E: de::Error>(self, _: i64) -> Result<Self::Value, E> {
        Ok(DecodedAttachmentData::Missing)
    }

    fn visit_u64<E: de::Error>(self, _: u64) -> Result<Self::Value, E> {
        Ok(DecodedAttachmentData::Missing)
    }

    fn visit_f64<E: de::Error>(self, _: f64) -> Result<Self::Value, E> {
        Ok(DecodedAttachmentData::Missing)
    }

    fn visit_unit<E: de::Error>(self) -> Result<Self::Value, E> {
        Ok(DecodedAttachmentData::Missing)
    }

    fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
        while seq.next_element::<IgnoredAny>()?.is_some() {}
        Ok(DecodedAttachmentData::Missing)
    }

    fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
        while map.next_entry::<IgnoredAny, IgnoredAny>()?.is_some() {}
        Ok(DecodedAttachmentData::Missing)
    }
}

struct OptionalU64Seed;

impl<'de> DeserializeSeed<'de> for OptionalU64Seed {
    type Value = Option<u64>;

    fn deserialize<D>(self, deserializer: D) -> Result<Self::Value, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        deserializer.deserialize_any(self)
    }
}

impl<'de> Visitor<'de> for OptionalU64Seed {
    type Value = Option<u64>;

    fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("an optional u64 length")
    }

    fn visit_u64<E: de::Error>(self, value: u64) -> Result<Self::Value, E> {
        Ok(Some(value))
    }

    fn visit_i64<E: de::Error>(self, value: i64) -> Result<Self::Value, E> {
        Ok(u64::try_from(value).ok())
    }

    fn visit_f64<E: de::Error>(self, _: f64) -> Result<Self::Value, E> {
        Ok(None)
    }

    fn visit_bool<E: de::Error>(self, _: bool) -> Result<Self::Value, E> {
        Ok(None)
    }

    fn visit_str<E: de::Error>(self, _: &str) -> Result<Self::Value, E> {
        Ok(None)
    }

    fn visit_unit<E: de::Error>(self) -> Result<Self::Value, E> {
        Ok(None)
    }

    fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
        while seq.next_element::<IgnoredAny>()?.is_some() {}
        Ok(None)
    }

    fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
        while map.next_entry::<IgnoredAny, IgnoredAny>()?.is_some() {}
        Ok(None)
    }
}

struct AttachmentEntrySeed {
    max_payload_bytes: usize,
    max_base64_len: usize,
}

impl<'de> DeserializeSeed<'de> for AttachmentEntrySeed {
    type Value = (DecodedAttachmentData, Option<u64>);

    fn deserialize<D>(self, deserializer: D) -> Result<Self::Value, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        deserializer.deserialize_any(self)
    }
}

impl<'de> Visitor<'de> for AttachmentEntrySeed {
    type Value = (DecodedAttachmentData, Option<u64>);

    fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("an npm attachment object")
    }

    fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
        let mut data = DecodedAttachmentData::Missing;
        let mut length = None;
        while let Some(key) = map.next_key::<String>()? {
            match key.as_str() {
                "data" => {
                    data = map.next_value_seed(Base64DataSeed {
                        max_payload_bytes: self.max_payload_bytes,
                        max_base64_len: self.max_base64_len,
                    })?;
                }
                "length" => {
                    length = map.next_value_seed(OptionalU64Seed)?;
                }
                _ => {
                    let _ = map.next_value::<IgnoredAny>()?;
                }
            }
        }
        Ok((data, length))
    }

    fn visit_bool<E: de::Error>(self, _: bool) -> Result<Self::Value, E> {
        Ok((DecodedAttachmentData::Missing, None))
    }

    fn visit_i64<E: de::Error>(self, _: i64) -> Result<Self::Value, E> {
        Ok((DecodedAttachmentData::Missing, None))
    }

    fn visit_u64<E: de::Error>(self, _: u64) -> Result<Self::Value, E> {
        Ok((DecodedAttachmentData::Missing, None))
    }

    fn visit_f64<E: de::Error>(self, _: f64) -> Result<Self::Value, E> {
        Ok((DecodedAttachmentData::Missing, None))
    }

    fn visit_str<E: de::Error>(self, _: &str) -> Result<Self::Value, E> {
        Ok((DecodedAttachmentData::Missing, None))
    }

    fn visit_unit<E: de::Error>(self) -> Result<Self::Value, E> {
        Ok((DecodedAttachmentData::Missing, None))
    }

    fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
        while seq.next_element::<IgnoredAny>()?.is_some() {}
        Ok((DecodedAttachmentData::Missing, None))
    }
}

struct AttachmentsSeed<'a> {
    budget: &'a mut MetadataBudget,
    max_payload_bytes: usize,
    max_base64_len: usize,
}

impl<'de> DeserializeSeed<'de> for AttachmentsSeed<'_> {
    type Value = ParsedAttachments;

    fn deserialize<D>(self, deserializer: D) -> Result<Self::Value, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        deserializer.deserialize_any(self)
    }
}

impl<'de> Visitor<'de> for AttachmentsSeed<'_> {
    type Value = ParsedAttachments;

    fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("the npm _attachments map")
    }

    fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
        let mut parsed = ParsedAttachments::Absent;
        while let Some(file) = map.next_key::<String>()? {
            if !self.budget.charge(file.len().saturating_add(4)) {
                return Err(de::Error::custom("metadata budget exceeded"));
            }
            match parsed {
                ParsedAttachments::Absent => {
                    let (data, length) = map.next_value_seed(AttachmentEntrySeed {
                        max_payload_bytes: self.max_payload_bytes,
                        max_base64_len: self.max_base64_len,
                    })?;
                    parsed = ParsedAttachments::One(ParsedAttachment { file, data, length });
                }
                ParsedAttachments::One(_) | ParsedAttachments::TooMany => {
                    let _ = map.next_value::<IgnoredAny>()?;
                    parsed = ParsedAttachments::TooMany;
                }
            }
        }
        Ok(parsed)
    }

    fn visit_bool<E: de::Error>(self, _: bool) -> Result<Self::Value, E> {
        Ok(ParsedAttachments::Absent)
    }

    fn visit_i64<E: de::Error>(self, _: i64) -> Result<Self::Value, E> {
        Ok(ParsedAttachments::Absent)
    }

    fn visit_u64<E: de::Error>(self, _: u64) -> Result<Self::Value, E> {
        Ok(ParsedAttachments::Absent)
    }

    fn visit_f64<E: de::Error>(self, _: f64) -> Result<Self::Value, E> {
        Ok(ParsedAttachments::Absent)
    }

    fn visit_str<E: de::Error>(self, _: &str) -> Result<Self::Value, E> {
        Ok(ParsedAttachments::Absent)
    }

    fn visit_unit<E: de::Error>(self) -> Result<Self::Value, E> {
        Ok(ParsedAttachments::Absent)
    }

    fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
        while seq.next_element::<IgnoredAny>()?.is_some() {}
        Ok(ParsedAttachments::Absent)
    }
}

struct TopLevelSeed<'a> {
    budget: &'a mut MetadataBudget,
    max_payload_bytes: usize,
    max_base64_len: usize,
    not_an_object: &'a mut bool,
}

impl<'de> DeserializeSeed<'de> for TopLevelSeed<'_> {
    type Value = (Map<String, Value>, ParsedAttachments);

    fn deserialize<D>(self, deserializer: D) -> Result<Self::Value, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        deserializer.deserialize_any(self)
    }
}

impl<'de> Visitor<'de> for TopLevelSeed<'_> {
    type Value = (Map<String, Value>, ParsedAttachments);

    fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("a top-level npm JSON object")
    }

    fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
        let mut object = Map::new();
        let mut attachments = ParsedAttachments::Absent;
        while let Some(key) = map.next_key::<String>()? {
            if !self.budget.charge(key.len().saturating_add(3)) {
                return Err(de::Error::custom("metadata budget exceeded"));
            }
            if key == "_attachments" {
                attachments = map.next_value_seed(AttachmentsSeed {
                    budget: self.budget,
                    max_payload_bytes: self.max_payload_bytes,
                    max_base64_len: self.max_base64_len,
                })?;
            } else {
                let value = map.next_value_seed(BoundedValueSeed {
                    budget: self.budget,
                })?;
                object.insert(key, value);
            }
        }
        Ok((object, attachments))
    }

    fn visit_bool<E: de::Error>(self, _: bool) -> Result<Self::Value, E> {
        *self.not_an_object = true;
        Err(E::custom("not an object"))
    }

    fn visit_i64<E: de::Error>(self, _: i64) -> Result<Self::Value, E> {
        *self.not_an_object = true;
        Err(E::custom("not an object"))
    }

    fn visit_u64<E: de::Error>(self, _: u64) -> Result<Self::Value, E> {
        *self.not_an_object = true;
        Err(E::custom("not an object"))
    }

    fn visit_f64<E: de::Error>(self, _: f64) -> Result<Self::Value, E> {
        *self.not_an_object = true;
        Err(E::custom("not an object"))
    }

    fn visit_str<E: de::Error>(self, _: &str) -> Result<Self::Value, E> {
        *self.not_an_object = true;
        Err(E::custom("not an object"))
    }

    fn visit_unit<E: de::Error>(self) -> Result<Self::Value, E> {
        *self.not_an_object = true;
        Err(E::custom("not an object"))
    }

    fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
        while seq.next_element::<IgnoredAny>()?.is_some() {}
        *self.not_an_object = true;
        Err(de::Error::custom("not an object"))
    }
}

/// Parses an npm `PUT /{name}` body while separating metadata bytes from decoded
/// tarball bytes and decoding `_attachments.<file>.data` zero-copy from `&[u8]`.
fn parse_npm_update(
    expected: &PackageName,
    body: &[u8],
    budget: &UploadBudget,
) -> Result<npm::Update, Failure> {
    let max_metadata_bytes = budget.max_metadata_bytes();
    let max_payload_bytes = budget.max_payload_bytes();
    let max_base64_len = budget.npm_max_base64_len();

    let mut metadata_budget = MetadataBudget {
        used: 0,
        limit: max_metadata_bytes,
        overflowed: false,
    };
    let mut not_an_object = false;
    let mut deserializer = serde_json::Deserializer::from_slice(body);
    let parsed = TopLevelSeed {
        budget: &mut metadata_budget,
        max_payload_bytes,
        max_base64_len,
        not_an_object: &mut not_an_object,
    }
    .deserialize(&mut deserializer);

    let (object, attachments) = match parsed {
        Ok(pair) => {
            if deserializer.end().is_err() {
                return Err(NpmError::InvalidDocument("the body is not a JSON document").into());
            }
            pair
        }
        Err(_) if metadata_budget.overflowed => return Err(RawApiError::PayloadTooLarge.into()),
        Err(_) if not_an_object => {
            return Err(NpmError::InvalidDocument("the body is not a JSON object").into());
        }
        Err(_) => return Err(NpmError::InvalidDocument("the body is not a JSON document").into()),
    };

    let declared = object
        .get("name")
        .and_then(Value::as_str)
        .ok_or(NpmError::InvalidDocument("the document has no name"))?;
    if declared != expected.full() {
        return Err(
            NpmError::InvalidDocument("the document is for another package than the path").into(),
        );
    }

    let document = npm::Document {
        name: expected.clone(),
        value: object,
    };

    let attachment = match attachments {
        ParsedAttachments::Absent => {
            if body.len() > max_metadata_bytes {
                return Err(RawApiError::PayloadTooLarge.into());
            }
            return Ok(npm::Update::Metadata(Box::new(document)));
        }
        ParsedAttachments::TooMany => {
            return Err(
                NpmError::InvalidDocument("a publication carries exactly one tarball").into(),
            );
        }
        ParsedAttachments::One(attachment) => attachment,
    };

    let versions = document
        .value
        .get("versions")
        .and_then(Value::as_object)
        .ok_or(NpmError::InvalidDocument("the document has no versions"))?;
    if versions.len() != 1 {
        return Err(NpmError::InvalidDocument("a publication carries exactly one version").into());
    }
    let (version, manifest) = versions.iter().next().expect("one version");
    npm::valid_version(version)?;
    let Value::Object(manifest) = manifest else {
        return Err(NpmError::InvalidDocument("the version is not an object").into());
    };
    if manifest.get("name").and_then(Value::as_str) != Some(expected.full())
        || manifest.get("version").and_then(Value::as_str) != Some(version.as_str())
    {
        return Err(NpmError::InvalidDocument(
            "the version does not say the name and version it is published under",
        )
        .into());
    }

    // `libnpmpublish` calls the attachment `{full name}-{version}.tgz`
    // (`@acme/widget-1.0.0.tgz` if scoped); the registry stores it as
    // `{base}-{version}.tgz`. Both forms are accepted and the second is stored.
    let basename = expected.tarball_file(version);
    if attachment.file != basename
        && attachment.file != format!("{}-{version}.tgz", expected.full())
    {
        return Err(
            NpmError::InvalidDocument("the tarball is not called {name}-{version}.tgz").into(),
        );
    }

    let (bytes, encoded_len) = match attachment.data {
        DecodedAttachmentData::Missing => {
            return Err(NpmError::InvalidDocument("the tarball has no data").into());
        }
        DecodedAttachmentData::TooLarge => return Err(RawApiError::PayloadTooLarge.into()),
        DecodedAttachmentData::InvalidBase64 { encoded_len } => {
            if body.len().saturating_sub(encoded_len) > max_metadata_bytes {
                return Err(RawApiError::PayloadTooLarge.into());
            }
            return Err(NpmError::InvalidDocument("the tarball is not base64").into());
        }
        DecodedAttachmentData::Valid { bytes, encoded_len } => (bytes, encoded_len),
    };

    // Enforce the metadata ceiling on the wire bytes outside the base64
    // attachment payload too (catches whitespace/formatting bloat).
    if body.len().saturating_sub(encoded_len) > max_metadata_bytes {
        return Err(RawApiError::PayloadTooLarge.into());
    }
    if bytes.is_empty() {
        return Err(NpmError::InvalidDocument("the tarball is empty").into());
    }
    if let Some(length) = attachment.length
        && length != bytes.len() as u64
    {
        return Err(NpmError::InvalidDocument("the tarball is not as long as it says").into());
    }

    let tags = match document.value.get("dist-tags").and_then(Value::as_object) {
        Some(tags) => {
            let mut chosen = Vec::new();
            for (tag, target) in tags {
                npm::valid_tag(tag)?;
                if target.as_str() != Some(version.as_str()) {
                    return Err(NpmError::InvalidTag(
                        "a publication only tags the version it publishes",
                    )
                    .into());
                }
                chosen.push(tag.clone());
            }
            if chosen.is_empty() {
                vec![npm::LATEST.to_string()]
            } else {
                chosen
            }
        }
        None => vec![npm::LATEST.to_string()],
    };

    let version = version.clone();
    let manifest = manifest.clone();
    Ok(npm::Update::Publish(Box::new(npm::NewVersion {
        name: expected.clone(),
        version,
        manifest,
        tags,
        attachment: npm::Attachment {
            file: basename,
            bytes,
        },
        document,
    })))
}

/// The repository's scope policy: applies to every write of a
/// package (publish, deprecate, move or remove a dist-tag).
fn the_scope_gate(repository: &RepositoryDescriptor, name: &PackageName) -> Result<(), Failure> {
    let config = NpmConfig::of_settings(&repository.config.config_settings)
        .map_err(|_| RawApiError::Internal)?;
    if config.admits(name) {
        Ok(())
    } else {
        Err(Failure::plain(
            StatusCode::FORBIDDEN,
            "this repository does not host packages of that scope",
        ))
    }
}

/// What the client reads when the look-alike policy refuses a new name: the
/// matched name and the rule stay in the operator's log.
const TYPOSQUAT_REFUSED: &str = "this repository does not accept that package name";

/// `PUT /npm/{repository}/{name}`: publish a version or deprecate.
async fn put_packument(
    state: &AppState,
    context: &VerifiedContext,
    repository: &RepositoryDescriptor,
    route_name: &PackageName,
    request: Request<Body>,
    correlation: &str,
) -> Result<Response, Failure> {
    let write = authorize_write(state, context, repository)?;
    // Publishing requires the strict rules for new names.
    let name = PackageName::parse(route_name.full(), true)?;
    the_scope_gate(write.repository(), &name)?;
    let (body, mut lease) = read_budgeted_body(
        &state.upload_budget,
        request,
        state.upload_budget.npm_wire_limit(),
        true,
    )
    .await?;
    let wire_len = body.len();
    let update = parse_npm_update(&name, &body, &state.upload_budget)?;
    // Free the raw JSON+base64 wire buffer immediately after parsing and return
    // its permits to waiting uploads.
    drop(body);
    lease.release_bytes(wire_len);

    match update {
        npm::Update::Publish(new) => {
            publish_version(state, &write, &name, *new, lease, correlation).await
        }
        npm::Update::Metadata(document) => {
            lease.release_bytes(usize::MAX);
            the_freeze_gate(
                state,
                write.context(),
                write.repository(),
                &name,
                true,
                correlation,
            )?;
            let outcome = update_packument(
                state,
                &write,
                &name,
                false,
                correlation,
                |packument, now| Ok(npm::apply_metadata(packument, &document, now)?),
            )
            .await;
            match outcome {
                Ok(written) => {
                    let digest = written.digest().ok_or(RawApiError::Internal)?;
                    let mut response = written_response(&name, digest, correlation);
                    *response.status_mut() = StatusCode::OK;
                    Ok(response)
                }
                Err(Failure::Npm(NpmError::Unpublish)) => {
                    // Removing a version in a PUT is a disguised unpublish.
                    audit_unpublish(
                        state,
                        write.context(),
                        write.repository(),
                        &name,
                        correlation,
                    );
                    Err(Failure::Npm(NpmError::Unpublish))
                }
                Err(other) => Err(other),
            }
        }
    }
}

async fn publish_version(
    state: &AppState,
    write: &AuthorizedWrite,
    name: &PackageName,
    mut new: npm::NewVersion,
    mut lease: UploadLease,
    correlation: &str,
) -> Result<Response, Failure> {
    let context = write.context();
    let repository = write.repository();
    let bytes = std::mem::take(&mut new.attachment.bytes);
    let decoded_len = bytes.len();
    // What the service knows about the tarball is what it computes, not what the
    // client says: if the client declares otherwise, it is rejected.
    let facts = npm::TarballFacts {
        shasum: hex_of(&sha1::Sha1::digest(&bytes)),
        integrity: format!(
            "sha512-{}",
            base64::engine::general_purpose::STANDARD.encode(Sha512::digest(&bytes))
        ),
    };
    npm::check_declared_dist(&new.manifest, &facts)?;

    // A published version is not rewritten: this is said before writing bytes.
    let existing = the_current_asset(state, context, &repository.repo_key, name.full()).await?;
    // A frozen repository refuses before any byte is written (HSP-322).
    the_freeze_gate(
        state,
        context,
        repository,
        name,
        existing.is_some(),
        correlation,
    )?;
    // A NEW name is judged against the look-alike policy the repository
    // declares (HSP-322), before any byte is written. A new version of an
    // existing package is the package itself and is not judged.
    if existing.is_none() {
        match crate::typosquat::gate(state, context, repository, name.full(), correlation).await {
            Ok(()) => {}
            Err(crate::typosquat::Refusal::Rejected) => {
                return Err(Failure::plain(StatusCode::FORBIDDEN, TYPOSQUAT_REFUSED));
            }
            Err(crate::typosquat::Refusal::Unavailable) => {
                return Err(RawApiError::Unavailable.into());
            }
        }
    }
    if let Some(current) = existing {
        let stored = the_content_store(state)?
            .get(&current.digest)
            .await
            .map_err(|error| the_blob_error(&error))?;
        let packument = npm::parse_packument(&stored).map_err(|_| RawApiError::Internal)?;
        if npm::has_version(&packument, &new.version) {
            return Err(NpmError::VersionExists(new.version.clone()).into());
        }
    }

    // 1. Check whether an earlier interrupted publish already committed this
    // tarball path (phase 1 without phase 2). A different digest fails closed
    // before writing any bytes or touching quota; an identical digest whose
    // blob is already in CAS skips re-writing and double-charging quota.
    let tarball_path = name.tarball_path(&new.version);
    let tarball_digest = ContentDigest::of_bytes(&bytes);
    let tarball_len = decoded_len as u64;
    let existing_tarball =
        the_current_asset(state, context, &repository.repo_key, &tarball_path).await?;
    let (digest, length) = match existing_tarball {
        Some(existing)
            if existing.digest != tarball_digest || existing.size_bytes != tarball_len =>
        {
            lease.release_bytes(decoded_len);
            return Err(NpmError::VersionExists(new.version.clone()).into());
        }
        Some(_) => {
            let store = the_content_store(state)?;
            if store
                .exists(&tarball_digest)
                .await
                .map_err(|error| the_blob_error(&error))?
            {
                drop(bytes);
                lease.release_bytes(decoded_len);
                (tarball_digest, tarball_len)
            } else {
                let WrittenContent { digest, length } =
                    write_content(state, write.account(), Body::from(bytes), None, None).await?;
                lease.release_bytes(decoded_len);
                (digest, length)
            }
        }
        None => {
            // Move the decoded bytes directly without cloning, then release the
            // remaining byte permits as soon as the CAS write drops the buffer.
            let WrittenContent { digest, length } =
                write_content(state, write.account(), Body::from(bytes), None, None).await?;
            lease.release_bytes(decoded_len);
            (digest, length)
        }
    };

    // 2. Atomic artifact-and-snapshot publication:
    //    commits both the immutable tarball and the updated packument in one
    //    catalog transaction (recovering an identical-digest preexisting orphan
    //    idempotently and failing closed on any conflicting digest). No
    //    uncommitted orphan is exposed and no rollback deletion ever runs.
    let artifact = ImmutableAssetPublication {
        asset_path: tarball_path,
        coordinates: PackageCoordinates {
            package_name: name.full().to_string(),
            package_version: new.version.clone(),
        },
        digest,
        size_bytes: length,
        correlation_id: correlation.to_string(),
    };
    let snapshot_spec = SnapshotSpec::new(
        name.full(),
        format!("{}{}", name.full(), npm::PACKUMENT_COORDINATES_SUFFIX),
        true,
        correlation,
    );
    let origin_actor = write.actor().to_string();
    let outcome = publish_artifact_and_snapshot_in_state(
        state,
        write,
        artifact,
        &snapshot_spec,
        |current_bytes| {
            let now = the_now(state);
            let mut packument = match current_bytes {
                Some(bytes) => {
                    npm::parse_packument(bytes).map_err(|_| Failure::Raw(RawApiError::Internal))?
                }
                None => npm::empty_packument(name, &now),
            };
            let origin = npm::Origin {
                publisher: origin_actor.clone(),
                at: now.to_string(),
                correlation: correlation.to_string(),
            };
            npm::add_version(&mut packument, &new, &facts, &origin)?;
            let bytes = serde_json::to_vec(&Value::Object(packument))
                .map_err(|_| Failure::Raw(RawApiError::Internal))?;
            Ok(SnapshotTransition::Publish(bytes))
        },
    )
    .await
    .map_err(|error| match error {
        TwoPhasePublishError::Artifact(PublicationError::Conflict) => {
            NpmError::VersionExists(new.version.clone()).into()
        }
        TwoPhasePublishError::Artifact(other) => other.into(),
        TwoPhasePublishError::Snapshot(error) => map_snapshot_error(error),
    })?;
    let digest = outcome.snapshot.digest().ok_or(RawApiError::Internal)?;
    Ok(written_response(name, digest, correlation))
}

/// `PUT /npm/{repository}/-/package/{name}/dist-tags/{tag}`
async fn put_dist_tag(
    state: &AppState,
    context: &VerifiedContext,
    repository: &RepositoryDescriptor,
    name: &PackageName,
    tag: &str,
    request: Request<Body>,
    correlation: &str,
) -> Result<Response, Failure> {
    let write = authorize_write(state, context, repository)?;
    the_scope_gate(write.repository(), name)?;
    the_freeze_gate(
        state,
        write.context(),
        write.repository(),
        name,
        true,
        correlation,
    )?;
    let (body, _lease) = read_budgeted_body(
        &state.upload_budget,
        request,
        state.upload_budget.max_metadata_bytes(),
        false,
    )
    .await?;
    // npm sends the version as a JSON string.
    let version: String = serde_json::from_slice(&body).map_err(|_| {
        NpmError::InvalidDocument("the body has to be a JSON string with a version")
    })?;
    npm::valid_version(&version)?;
    let written = update_packument(state, &write, name, false, correlation, |packument, now| {
        Ok(npm::set_dist_tag(packument, tag, &version, now)?)
    })
    .await?;
    let digest = written.digest().ok_or(RawApiError::Internal)?;
    let mut response = written_response(name, digest, correlation);
    *response.status_mut() = StatusCode::OK;
    Ok(response)
}

/// `DELETE /npm/{repository}/-/package/{name}/dist-tags/{tag}`
async fn delete_dist_tag(
    state: &AppState,
    context: &VerifiedContext,
    repository: &RepositoryDescriptor,
    name: &PackageName,
    tag: &str,
    correlation: &str,
) -> Result<Response, Failure> {
    let write = authorize_write(state, context, repository)?;
    the_scope_gate(write.repository(), name)?;
    the_freeze_gate(
        state,
        write.context(),
        write.repository(),
        name,
        true,
        correlation,
    )?;
    let written = update_packument(state, &write, name, false, correlation, |packument, now| {
        Ok(npm::remove_dist_tag(packument, tag, now)?)
    })
    .await?;
    if !written.changed() {
        return Err(Failure::plain(StatusCode::NOT_FOUND, "no such dist-tag"));
    }
    let digest = written.digest().ok_or(RawApiError::Internal)?;
    let mut response = written_response(name, digest, correlation);
    *response.status_mut() = StatusCode::OK;
    Ok(response)
}

/// `DELETE .../-rev/{rev}`: nothing is deleted, and the attempt is left in the trail.
fn refuse_unpublish(
    state: &AppState,
    context: &VerifiedContext,
    repository: &RepositoryDescriptor,
    name: &PackageName,
    correlation: &str,
) -> Result<Response, Failure> {
    let write = authorize_write(state, context, repository)?;
    audit_unpublish(
        state,
        write.context(),
        write.repository(),
        name,
        correlation,
    );
    Err(NpmError::Unpublish.into())
}

fn audit_unpublish(
    state: &AppState,
    context: &VerifiedContext,
    repository: &RepositoryDescriptor,
    name: &PackageName,
    correlation: &str,
) {
    record_audit(
        state,
        context.principal().subject().as_str(),
        context.account().as_str(),
        "unpublish",
        &format!("{}/{}", repository.repo_key, name.full()),
        AuditResult::Denied,
        correlation,
    );
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use axum::body::{Body, to_bytes};
    use axum::http::{Method, Request, StatusCode, header};
    use base64::Engine as _;
    use bytes::Bytes;
    use futures_util::stream;
    use hodei_catalog::RepositoryFormat;
    use serde_json::{Value, json};
    use tower::ServiceExt;

    use crate::quota::QuotaLimits;
    use crate::upload_budget::{UploadBudgetLimits, test_support::UploadTestHarness};

    fn publish_doc(name: &str, version: &str, tarball: &[u8]) -> Value {
        json!({
            "_id": name,
            "name": name,
            "dist-tags": { "latest": version },
            "versions": {
                version: {
                    "name": name,
                    "version": version,
                    "_id": format!("{name}@{version}")
                }
            },
            "_attachments": {
                format!("{name}-{version}.tgz"): {
                    "content_type": "application/octet-stream",
                    "data": base64::engine::general_purpose::STANDARD.encode(tarball),
                    "length": tarball.len()
                }
            }
        })
    }

    fn npm_put(uri: &str, body: Body, content_length: Option<usize>) -> Request<Body> {
        let mut builder = Request::builder()
            .method(Method::PUT)
            .uri(uri)
            .header(header::HOST, "127.0.0.1:3000")
            .header(header::AUTHORIZATION, "Bearer test-token")
            .header(header::CONTENT_TYPE, "application/json");
        if let Some(len) = content_length {
            builder = builder.header(header::CONTENT_LENGTH, len.to_string());
        }
        builder.body(body).expect("request")
    }

    #[tokio::test]
    async fn npm_separates_metadata_limit_from_payload_limit_and_caps_dist_tags() {
        let harness = UploadTestHarness::new(
            RepositoryFormat::Npm,
            "npm-hosted",
            json!({}),
            UploadBudgetLimits {
                max_metadata_bytes: 2 * 1024,
                max_payload_bytes: 32 * 1024,
                max_in_flight_bytes: 128 * 1024,
                max_concurrent_uploads: 4,
                acquire_timeout: Duration::from_secs(1),
                retry_after_secs: 2,
            },
            QuotaLimits::default(),
        );

        // 1. Valid 16 KiB tarball with normal metadata -> 201 Created.
        let tarball = vec![0x4Au8; 16 * 1024];
        let body = serde_json::to_vec(&publish_doc("widget", "1.0.0", &tarball)).unwrap();
        let len = body.len();
        let ok = harness
            .router
            .clone()
            .oneshot(npm_put(
                "/npm/npm-hosted/widget",
                Body::from(body),
                Some(len),
            ))
            .await
            .expect("response");
        assert_eq!(ok.status(), StatusCode::CREATED);

        // 2. Small 128 B tarball with 4 KiB metadata (> 2 KiB max_metadata_bytes) -> 413 JSON.
        let mut big_meta = publish_doc("bigmeta", "1.0.0", &[1u8; 128]);
        big_meta["description"] = json!("d".repeat(4 * 1024));
        let body = serde_json::to_vec(&big_meta).unwrap();
        let len = body.len();
        let refused = harness
            .router
            .clone()
            .oneshot(npm_put(
                "/npm/npm-hosted/bigmeta",
                Body::from(body),
                Some(len),
            ))
            .await
            .expect("response");
        assert_eq!(refused.status(), StatusCode::PAYLOAD_TOO_LARGE);
        let err_json: Value =
            serde_json::from_slice(&to_bytes(refused.into_body(), 4096).await.unwrap()).unwrap();
        assert!(err_json["error"].is_string());

        // 3. Metadata-only update (deprecate) > 2 KiB -> 413 JSON.
        let big_deprecate = json!({
            "name": "widget",
            "versions": { "1.0.0": { "name": "widget", "version": "1.0.0", "deprecated": "x".repeat(4 * 1024) } }
        });
        let body = serde_json::to_vec(&big_deprecate).unwrap();
        let len = body.len();
        let refused = harness
            .router
            .clone()
            .oneshot(npm_put(
                "/npm/npm-hosted/widget",
                Body::from(body),
                Some(len),
            ))
            .await
            .expect("response");
        assert_eq!(refused.status(), StatusCode::PAYLOAD_TOO_LARGE);

        // 4. Dist-tag body > 2 KiB -> 413 JSON (no longer allowed to use payload limit).
        let big_tag = serde_json::to_vec(&json!("v".repeat(4 * 1024))).unwrap();
        let len = big_tag.len();
        let refused = harness
            .router
            .clone()
            .oneshot(npm_put(
                "/npm/npm-hosted/-/package/widget/dist-tags/beta",
                Body::from(big_tag),
                Some(len),
            ))
            .await
            .expect("response");
        assert_eq!(refused.status(), StatusCode::PAYLOAD_TOO_LARGE);

        // 5. Decoded tarball > 32 KiB max_payload_bytes -> 413 JSON.
        let too_big = vec![0x99u8; 36 * 1024];
        let body = serde_json::to_vec(&publish_doc("toobig", "1.0.0", &too_big)).unwrap();
        let len = body.len();
        let refused = harness
            .router
            .clone()
            .oneshot(npm_put(
                "/npm/npm-hosted/toobig",
                Body::from(body),
                Some(len),
            ))
            .await
            .expect("response");
        assert_eq!(refused.status(), StatusCode::PAYLOAD_TOO_LARGE);

        // Budget fully restored.
        assert_eq!(harness.state.upload_budget.available_slots(), 4);
        assert_eq!(harness.state.upload_budget.available_bytes(), 128 * 1024);
    }

    #[tokio::test]
    async fn npm_global_memory_budget_saturation_exceeds_and_cancellation_release() {
        let harness = UploadTestHarness::new(
            RepositoryFormat::Npm,
            "npm-hosted",
            json!({}),
            UploadBudgetLimits {
                max_metadata_bytes: 4 * 1024,
                max_payload_bytes: 64 * 1024,
                max_in_flight_bytes: 40 * 1024,
                max_concurrent_uploads: 4,
                acquire_timeout: Duration::ZERO,
                retry_after_secs: 3,
            },
            QuotaLimits::default(),
        );

        // 1. Single upload whose peak memory exceeds entire 40 KiB global budget -> 413 immediately.
        let huge_for_global = vec![0x12u8; 25 * 1024]; // ~33 KiB base64 + 25 KiB decoded > 40 KiB
        let body = serde_json::to_vec(&publish_doc("exceeds", "1.0.0", &huge_for_global)).unwrap();
        let len = body.len();
        let resp = harness
            .router
            .clone()
            .oneshot(npm_put(
                "/npm/npm-hosted/exceeds",
                Body::from(body),
                Some(len),
            ))
            .await
            .expect("response");
        assert_eq!(resp.status(), StatusCode::PAYLOAD_TOO_LARGE);
        assert_eq!(harness.state.upload_budget.available_bytes(), 40 * 1024);

        // 2. Start a streaming npm upload reserving ~30 KiB and pause mid-body.
        let (tx, mut rx) = tokio::sync::mpsc::channel::<Result<Bytes, std::io::Error>>(4);
        let paused_body = Body::from_stream(stream::poll_fn(move |cx| rx.poll_recv(cx)));
        let declared_wire = 16 * 1024; // peak estimate ~28 KiB <= 40 KiB
        let router1 = harness.router.clone();
        let in_flight = tokio::spawn(async move {
            router1
                .oneshot(npm_put(
                    "/npm/npm-hosted/inflight",
                    paused_body,
                    Some(declared_wire),
                ))
                .await
        });

        tx.send(Ok(Bytes::from_static(b"{\"name\":\"inflight\"")))
            .await
            .unwrap();
        for _ in 0..100 {
            if harness.state.upload_budget.available_bytes() < 40 * 1024 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert!(harness.state.upload_budget.available_bytes() < 20 * 1024);

        // 3. Concurrent upload needing ~24 KiB fails closed with 503 + Retry-After: 3.
        let second = vec![0x34u8; 10 * 1024];
        let body2 = serde_json::to_vec(&publish_doc("second", "1.0.0", &second)).unwrap();
        let len2 = body2.len();
        let saturated = harness
            .router
            .clone()
            .oneshot(npm_put(
                "/npm/npm-hosted/second",
                Body::from(body2),
                Some(len2),
            ))
            .await
            .expect("response");
        assert_eq!(saturated.status(), StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(
            saturated
                .headers()
                .get(header::RETRY_AFTER)
                .and_then(|v| v.to_str().ok()),
            Some("3")
        );

        // 4. Cancel in-flight upload -> all byte permits and slot released immediately.
        in_flight.abort();
        let _ = in_flight.await;
        drop(tx);
        assert_eq!(harness.state.upload_budget.available_bytes(), 40 * 1024);
        assert_eq!(harness.state.upload_budget.available_slots(), 4);
        assert_eq!(harness.catalog.asset_count(), 0);
        assert!(harness.store.staging_entries().unwrap().is_empty());

        // 5. Chunked upload (no Content-Length) succeeds and releases full budget.
        let chunked_bytes = serde_json::to_vec(&publish_doc("chunked", "1.0.0", &second)).unwrap();
        let ok = harness
            .router
            .clone()
            .oneshot(npm_put(
                "/npm/npm-hosted/chunked",
                Body::from(chunked_bytes),
                None,
            ))
            .await
            .expect("response");
        assert_eq!(ok.status(), StatusCode::CREATED);
        assert_eq!(harness.state.upload_budget.available_bytes(), 40 * 1024);
        assert_eq!(harness.state.upload_budget.available_slots(), 4);
    }

    #[tokio::test]
    async fn npm_preserves_scope_digest_freeze_and_immutability_gates() {
        // Scope gate + digest mismatch + immutability.
        let harness = UploadTestHarness::new(
            RepositoryFormat::Npm,
            "npm-scoped",
            json!({ "npm": { "scopes": ["@acme"] } }),
            UploadBudgetLimits::for_body_limit(64 * 1024),
            QuotaLimits::default(),
        );
        let tarball = b"hello npm tarball".to_vec();

        // Scope refused -> 403.
        let bad_scope = serde_json::to_vec(&publish_doc("@other/pkg", "1.0.0", &tarball)).unwrap();
        let len = bad_scope.len();
        let resp = harness
            .router
            .clone()
            .oneshot(npm_put(
                "/npm/npm-scoped/@other%2fpkg",
                Body::from(bad_scope),
                Some(len),
            ))
            .await
            .expect("response");
        assert_eq!(resp.status(), StatusCode::FORBIDDEN);
        assert_eq!(harness.catalog.asset_count(), 0);

        // Bad declared integrity -> 400.
        let mut bad_dist = publish_doc("@acme/pkg", "1.0.0", &tarball);
        bad_dist["versions"]["1.0.0"]["dist"] = json!({ "integrity": "sha512-AAAA" });
        let body = serde_json::to_vec(&bad_dist).unwrap();
        let len = body.len();
        let resp = harness
            .router
            .clone()
            .oneshot(npm_put(
                "/npm/npm-scoped/@acme%2fpkg",
                Body::from(body),
                Some(len),
            ))
            .await
            .expect("response");
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
        assert_eq!(harness.catalog.asset_count(), 0);

        // Valid publish -> 201, duplicate version -> 403.
        let valid = serde_json::to_vec(&publish_doc("@acme/pkg", "1.0.0", &tarball)).unwrap();
        let len = valid.len();
        let resp = harness
            .router
            .clone()
            .oneshot(npm_put(
                "/npm/npm-scoped/@acme%2fpkg",
                Body::from(valid.clone()),
                Some(len),
            ))
            .await
            .expect("response");
        assert_eq!(resp.status(), StatusCode::CREATED);
        let dup = harness
            .router
            .clone()
            .oneshot(npm_put(
                "/npm/npm-scoped/@acme%2fpkg",
                Body::from(valid),
                Some(len),
            ))
            .await
            .expect("response");
        assert_eq!(dup.status(), StatusCode::FORBIDDEN);

        // Freeze gate on frozen repository -> 409 Conflict, nothing written.
        let frozen_harness = UploadTestHarness::new(
            RepositoryFormat::Npm,
            "npm-frozen",
            json!({
                "freeze": {
                    "scope": "all",
                    "reason": "incident"
                }
            }),
            UploadBudgetLimits::for_body_limit(64 * 1024),
            QuotaLimits::default(),
        );
        let body = serde_json::to_vec(&publish_doc("pkg", "1.0.0", &tarball)).unwrap();
        let len = body.len();
        let frozen = frozen_harness
            .router
            .clone()
            .oneshot(npm_put("/npm/npm-frozen/pkg", Body::from(body), Some(len)))
            .await
            .expect("response");
        assert_eq!(frozen.status(), StatusCode::CONFLICT);
        assert_eq!(frozen_harness.catalog.asset_count(), 0);
        assert_eq!(
            frozen_harness.state.upload_budget.available_bytes(),
            frozen_harness.state.upload_budget.max_in_flight_bytes()
        );
    }

    #[tokio::test]
    async fn npm_write_gate_enforces_403_before_405_across_hosted_proxy_and_group() {
        use std::sync::Arc;

        use hodei_catalog::{
            CatalogWriter, DigestScope, RepositoryConfig, RepositoryDescriptor, RepositoryMode,
        };
        use kernel::Hrn;

        use crate::authorization::DenyAllAuthorizer;
        use crate::config::AppConfig;
        use crate::router::build_router;

        let harness = UploadTestHarness::new(
            RepositoryFormat::Npm,
            "npm-hosted",
            json!({}),
            UploadBudgetLimits::for_body_limit(64 * 1024),
            QuotaLimits::default(),
        );
        let now = chrono::Utc::now();
        for (repo_key, mode) in [
            ("npm-proxy", RepositoryMode::Proxy),
            ("npm-group", RepositoryMode::Group),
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
                        format: RepositoryFormat::Npm,
                        mode,
                        config: RepositoryConfig {
                            version: 1,
                            digest_scope: DigestScope::Global,
                            config_settings: json!({}),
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

        let body_bytes = serde_json::to_vec(&publish_doc("pkg", "1.0.0", b"tgz")).unwrap();

        // Denied caller gets 403 JSON on hosted, proxy, AND group across every write route.
        for repo in ["npm-hosted", "npm-proxy", "npm-group"] {
            let publish_req = npm_put(
                &format!("/npm/{repo}/pkg"),
                Body::from(body_bytes.clone()),
                Some(body_bytes.len()),
            );
            let resp = denied_router
                .clone()
                .oneshot(publish_req)
                .await
                .expect("response");
            assert_eq!(
                resp.status(),
                StatusCode::FORBIDDEN,
                "denied npm publish on {repo} must return 403 before mode check"
            );
            let err: Value =
                serde_json::from_slice(&to_bytes(resp.into_body(), 4096).await.unwrap()).unwrap();
            assert_eq!(err["error"], "forbidden");

            let dist_tag_req = npm_put(
                &format!("/npm/{repo}/-/package/pkg/dist-tags/latest"),
                Body::from(r#""1.0.0""#),
                Some(7),
            );
            let resp = denied_router
                .clone()
                .oneshot(dist_tag_req)
                .await
                .expect("response");
            assert_eq!(resp.status(), StatusCode::FORBIDDEN);

            let del_tag_req = Request::builder()
                .method(Method::DELETE)
                .uri(format!("/npm/{repo}/-/package/pkg/dist-tags/latest"))
                .header(header::HOST, "127.0.0.1:3000")
                .header(header::AUTHORIZATION, "Bearer test-token")
                .body(Body::empty())
                .unwrap();
            let resp = denied_router
                .clone()
                .oneshot(del_tag_req)
                .await
                .expect("response");
            assert_eq!(resp.status(), StatusCode::FORBIDDEN);

            let unpublish_req = Request::builder()
                .method(Method::DELETE)
                .uri(format!("/npm/{repo}/pkg/-rev/1-abc"))
                .header(header::HOST, "127.0.0.1:3000")
                .header(header::AUTHORIZATION, "Bearer test-token")
                .body(Body::empty())
                .unwrap();
            let resp = denied_router
                .clone()
                .oneshot(unpublish_req)
                .await
                .expect("response");
            assert_eq!(resp.status(), StatusCode::FORBIDDEN);
        }

        // Authorized caller gets 405 JSON on proxy and group across every write route.
        for repo in ["npm-proxy", "npm-group"] {
            let publish_req = npm_put(
                &format!("/npm/{repo}/pkg"),
                Body::from(body_bytes.clone()),
                Some(body_bytes.len()),
            );
            let resp = harness
                .router
                .clone()
                .oneshot(publish_req)
                .await
                .expect("response");
            assert_eq!(
                resp.status(),
                StatusCode::METHOD_NOT_ALLOWED,
                "authorized npm publish on {repo} must return 405"
            );
            let err: Value =
                serde_json::from_slice(&to_bytes(resp.into_body(), 4096).await.unwrap()).unwrap();
            assert_eq!(err["error"], "this repository does not accept uploads");

            let dist_tag_req = npm_put(
                &format!("/npm/{repo}/-/package/pkg/dist-tags/latest"),
                Body::from(r#""1.0.0""#),
                Some(7),
            );
            let resp = harness
                .router
                .clone()
                .oneshot(dist_tag_req)
                .await
                .expect("response");
            assert_eq!(resp.status(), StatusCode::METHOD_NOT_ALLOWED);

            let del_tag_req = Request::builder()
                .method(Method::DELETE)
                .uri(format!("/npm/{repo}/-/package/pkg/dist-tags/latest"))
                .header(header::HOST, "127.0.0.1:3000")
                .header(header::AUTHORIZATION, "Bearer test-token")
                .body(Body::empty())
                .unwrap();
            let resp = harness
                .router
                .clone()
                .oneshot(del_tag_req)
                .await
                .expect("response");
            assert_eq!(resp.status(), StatusCode::METHOD_NOT_ALLOWED);
        }
    }

    #[tokio::test]
    async fn npm_phase2_failure_compensates_cleanly_without_leaving_orphan_tarball() {
        use std::sync::Arc;

        use axum::body::to_bytes;
        use hodei_catalog::CatalogError;

        use crate::config::AppConfig;
        use crate::publication::test_support::FaultInjectingCatalog;
        use crate::router::build_router;

        let harness = UploadTestHarness::new(
            RepositoryFormat::Npm,
            "npm-hosted",
            json!({}),
            UploadBudgetLimits::for_body_limit(64 * 1024),
            QuotaLimits::default(),
        );
        let catalog = Arc::new(FaultInjectingCatalog::default());
        catalog.add_repository("acme", "npm-hosted", RepositoryFormat::Npm, json!({}));
        catalog.fail_publish_on("widget", 1, || {
            CatalogError::unavailable("injected phase-2 packument outage")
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

        let tarball = b"npm-tarball-phase2-compensation".to_vec();
        let body = serde_json::to_vec(&publish_doc("widget", "1.0.0", &tarball)).unwrap();

        // 1. Atomic pair commit fails -> HTTP 503 fail-closed with zero assets written and zero deletes.
        let failed = router
            .clone()
            .oneshot(npm_put(
                "/npm/npm-hosted/widget",
                Body::from(body.clone()),
                Some(body.len()),
            ))
            .await
            .expect("response");
        assert_eq!(failed.status(), StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(catalog.delete_calls(), 0);
        assert_eq!(
            catalog.asset_count(),
            0,
            "failed atomic commit must leave no orphan tarball or partial packument"
        );
        assert_eq!(
            state.upload_budget.available_bytes(),
            state.upload_budget.max_in_flight_bytes()
        );

        // Neither tarball nor packument is exposed after rollback.
        let get_tarball = Request::builder()
            .method(Method::GET)
            .uri("/npm/npm-hosted/widget/-/widget-1.0.0.tgz")
            .header(header::HOST, "127.0.0.1:3000")
            .header(header::AUTHORIZATION, "Bearer test-token")
            .body(Body::empty())
            .unwrap();
        assert_eq!(
            router.clone().oneshot(get_tarball).await.unwrap().status(),
            StatusCode::NOT_FOUND
        );
        let get_packument = Request::builder()
            .method(Method::GET)
            .uri("/npm/npm-hosted/widget")
            .header(header::HOST, "127.0.0.1:3000")
            .header(header::AUTHORIZATION, "Bearer test-token")
            .body(Body::empty())
            .unwrap();
        assert_eq!(
            router
                .clone()
                .oneshot(get_packument)
                .await
                .unwrap()
                .status(),
            StatusCode::NOT_FOUND
        );

        // 2. Subsequent retry succeeds cleanly and serves the tarball.
        let ok = router
            .clone()
            .oneshot(npm_put(
                "/npm/npm-hosted/widget",
                Body::from(body.clone()),
                Some(body.len()),
            ))
            .await
            .expect("response");
        assert_eq!(ok.status(), StatusCode::CREATED);
        assert_eq!(catalog.asset_count(), 2);

        let dl = Request::builder()
            .method(Method::GET)
            .uri("/npm/npm-hosted/widget/-/widget-1.0.0.tgz")
            .header(header::HOST, "127.0.0.1:3000")
            .header(header::AUTHORIZATION, "Bearer test-token")
            .body(Body::empty())
            .unwrap();
        let dl_resp = router.clone().oneshot(dl).await.unwrap();
        assert_eq!(dl_resp.status(), StatusCode::OK);
        assert_eq!(
            to_bytes(dl_resp.into_body(), 4096).await.unwrap().as_ref(),
            tarball.as_slice()
        );
    }

    #[tokio::test]
    async fn npm_phase1_orphan_recovers_idempotently_for_same_digest_and_rejects_different_digest()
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
            RepositoryFormat::Npm,
            "npm-hosted",
            json!({}),
            UploadBudgetLimits::for_body_limit(64 * 1024),
            QuotaLimits::default(),
        );
        let catalog = Arc::new(FaultInjectingCatalog::default());
        catalog.add_repository("acme", "npm-hosted", RepositoryFormat::Npm, json!({}));

        let state = harness
            .state
            .clone()
            .with_catalog(catalog.clone(), catalog.clone());
        let mut config = AppConfig::default();
        config.security.raw_api_enabled = true;
        config.server.max_body_size = 64 * 1024;
        config.server.request_timeout_secs = 30;
        let router = build_router(state.clone(), &config);

        let tarball_a = vec![b'A'; 4096];
        let tarball_b = vec![b'B'; 4096];
        let digest_a = ContentDigest::of_bytes(&tarball_a);
        let body_a = serde_json::to_vec(&publish_doc("widget", "1.0.0", &tarball_a)).unwrap();
        let body_b = serde_json::to_vec(&publish_doc("widget", "1.0.0", &tarball_b)).unwrap();

        // 1. Seed a preexisting orphan tarball directly into CAS + catalog (without a packument).
        {
            let mut ticket = state.quota.begin("acme", None).await.unwrap();
            ticket.admit(tarball_a.len() as u64).await.unwrap();
            let mut session = harness.store.begin().await.unwrap();
            session.append(&tarball_a).await.unwrap();
            session
                .commit(CommitExpectation {
                    digest: digest_a.clone(),
                    length: tarball_a.len() as u64,
                })
                .await
                .unwrap();
            ticket.settle(tarball_a.len() as u64).await.unwrap();
            catalog
                .publish(
                    "acme",
                    Publication {
                        repository: "npm-hosted".to_string(),
                        asset_path: "widget/-/widget-1.0.0.tgz".to_string(),
                        coordinates: PackageCoordinates {
                            package_name: "widget".to_string(),
                            package_version: "1.0.0".to_string(),
                        },
                        digest: digest_a.clone(),
                        size_bytes: tarball_a.len() as u64,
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
        assert!(catalog.has_asset("acme", "npm-hosted", "widget/-/widget-1.0.0.tgz"));
        assert!(!catalog.has_asset("acme", "npm-hosted", "widget"));
        let stored_after_orphan = state.quota.usage("acme").stored_bytes;
        assert!(stored_after_orphan >= tarball_a.len() as u64);

        // 2. Retry with DIFFERENT digest must fail closed with 403 and not touch orphan or quota.
        let rejected = router
            .clone()
            .oneshot(npm_put(
                "/npm/npm-hosted/widget",
                Body::from(body_b.clone()),
                Some(body_b.len()),
            ))
            .await
            .expect("response");
        assert_eq!(rejected.status(), StatusCode::FORBIDDEN);
        assert!(!catalog.has_asset("acme", "npm-hosted", "widget"));
        assert_eq!(
            catalog
                .asset("acme", "npm-hosted", "widget/-/widget-1.0.0.tgz")
                .await
                .unwrap()
                .digest,
            digest_a
        );
        assert_eq!(state.quota.usage("acme").stored_bytes, stored_after_orphan);

        // 3. Retry with EXACT SAME digest recovers idempotently -> 201 Created, no double tarball quota.
        let recovered = router
            .clone()
            .oneshot(npm_put(
                "/npm/npm-hosted/widget",
                Body::from(body_a.clone()),
                Some(body_a.len()),
            ))
            .await
            .expect("response");
        assert_eq!(recovered.status(), StatusCode::CREATED);
        assert!(catalog.has_asset("acme", "npm-hosted", "widget"));
        let packument_asset = catalog
            .asset("acme", "npm-hosted", "widget")
            .await
            .expect("packument committed");
        let delta = state.quota.usage("acme").stored_bytes - stored_after_orphan;
        assert!(
            delta <= packument_asset.size_bytes && delta < tarball_a.len() as u64,
            "idempotent recovery must not double-charge tarball quota (delta={delta}, packument={})",
            packument_asset.size_bytes
        );

        // Download tarball and packument both succeed with original content.
        let dl = Request::builder()
            .method(Method::GET)
            .uri("/npm/npm-hosted/widget/-/widget-1.0.0.tgz")
            .header(header::HOST, "127.0.0.1:3000")
            .header(header::AUTHORIZATION, "Bearer test-token")
            .body(Body::empty())
            .unwrap();
        let dl_resp = router.clone().oneshot(dl).await.unwrap();
        assert_eq!(dl_resp.status(), StatusCode::OK);
        assert_eq!(
            to_bytes(dl_resp.into_body(), 8192).await.unwrap().as_ref(),
            tarball_a.as_slice()
        );

        // 4. Once published in the packument, repeating the same version fails closed with 403.
        let dup = router
            .clone()
            .oneshot(npm_put(
                "/npm/npm-hosted/widget",
                Body::from(body_a.clone()),
                Some(body_a.len()),
            ))
            .await
            .expect("response");
        assert_eq!(dup.status(), StatusCode::FORBIDDEN);
        assert_eq!(
            state.upload_budget.available_bytes(),
            state.upload_budget.max_in_flight_bytes()
        );
    }

    #[tokio::test]
    async fn npm_concurrent_interleaving_and_lost_response_never_delete_published_tarball() {
        use std::sync::Arc;

        use axum::body::to_bytes;
        use hodei_catalog::{CatalogReader, PackageCoordinates};
        use hodei_evidence::domain::content::ContentDigest;
        use hodei_hub::blob::{BlobStore, CommitExpectation};
        use sha2::{Digest, Sha512};

        use crate::config::AppConfig;
        use crate::publication::test_support::FaultInjectingCatalog;
        use crate::resolution::hex_of;
        use crate::router::build_router;

        let harness = UploadTestHarness::new(
            RepositoryFormat::Npm,
            "npm-hosted",
            json!({}),
            UploadBudgetLimits::for_body_limit(64 * 1024),
            QuotaLimits::default(),
        );
        let catalog = Arc::new(FaultInjectingCatalog::default());
        catalog.add_repository("acme", "npm-hosted", RepositoryFormat::Npm, json!({}));

        let state = harness
            .state
            .clone()
            .with_catalog(catalog.clone(), catalog.clone());
        let mut config = AppConfig::default();
        config.security.raw_api_enabled = true;
        config.server.max_body_size = 64 * 1024;
        config.server.request_timeout_secs = 30;
        let router = build_router(state.clone(), &config);

        // Scenario A: Writer B commits tarball + packument right before Writer A
        // enters `publish_pair`. Writer A must fail closed with 403 and NEVER
        // delete Writer B's announced tarball.
        let tarball = b"npm-tarball-interleaved-race".to_vec();
        let tarball_digest = ContentDigest::of_bytes(&tarball);
        let body = serde_json::to_vec(&publish_doc("racepkg", "1.0.0", &tarball)).unwrap();

        let packument_doc = json!({
            "_id": "racepkg",
            "name": "racepkg",
            "dist-tags": { "latest": "1.0.0" },
            "versions": {
                "1.0.0": {
                    "name": "racepkg",
                    "version": "1.0.0",
                    "dist": {
                        "shasum": hex_of(&sha1::Sha1::digest(&tarball)),
                        "integrity": format!(
                            "sha512-{}",
                            base64::engine::general_purpose::STANDARD.encode(Sha512::digest(&tarball))
                        ),
                    }
                }
            },
            "time": { "created": "2026-12-01T00:00:00.000Z", "modified": "2026-12-01T00:00:00.000Z", "1.0.0": "2026-12-01T00:00:00.000Z" }
        });
        let packument_bytes = serde_json::to_vec(&packument_doc).unwrap();
        let packument_digest = ContentDigest::of_bytes(&packument_bytes);
        {
            let mut session = harness.store.begin().await.unwrap();
            session.append(&packument_bytes).await.unwrap();
            session
                .commit(CommitExpectation {
                    digest: packument_digest.clone(),
                    length: packument_bytes.len() as u64,
                })
                .await
                .unwrap();
        }

        let catalog_b = Arc::clone(&catalog);
        let art_digest_b = tarball_digest.clone();
        let pack_digest_b = packument_digest.clone();
        let pack_len_b = packument_bytes.len() as u64;
        let art_len_b = tarball.len() as u64;
        catalog.on_next_publish_pair(move || {
            catalog_b.seed_committed_pair(
                "acme",
                "npm-hosted",
                "racepkg/-/racepkg-1.0.0.tgz",
                PackageCoordinates {
                    package_name: "racepkg".to_string(),
                    package_version: "1.0.0".to_string(),
                },
                art_digest_b,
                art_len_b,
                "racepkg",
                PackageCoordinates {
                    package_name: "racepkg#packument".to_string(),
                    package_version: pack_digest_b.value.clone(),
                },
                pack_digest_b,
                pack_len_b,
            );
        });

        let loser = router
            .clone()
            .oneshot(npm_put(
                "/npm/npm-hosted/racepkg",
                Body::from(body.clone()),
                Some(body.len()),
            ))
            .await
            .expect("response");
        assert_eq!(loser.status(), StatusCode::FORBIDDEN);
        assert_eq!(catalog.delete_calls(), 0);

        let dl = Request::builder()
            .method(Method::GET)
            .uri("/npm/npm-hosted/racepkg/-/racepkg-1.0.0.tgz")
            .header(header::HOST, "127.0.0.1:3000")
            .header(header::AUTHORIZATION, "Bearer test-token")
            .body(Body::empty())
            .unwrap();
        let dl_resp = router.clone().oneshot(dl).await.unwrap();
        assert_eq!(dl_resp.status(), StatusCode::OK);
        assert_eq!(
            to_bytes(dl_resp.into_body(), 4096).await.unwrap().as_ref(),
            tarball.as_slice()
        );

        // Scenario B: Lost response AFTER server commits both tarball and packument.
        catalog.lose_response_after_commit_on("lostnpm", 1);
        let lost_tarball = b"npm-tarball-lost-response".to_vec();
        let lost_body =
            serde_json::to_vec(&publish_doc("lostnpm", "1.0.0", &lost_tarball)).unwrap();
        let lost_resp = router
            .clone()
            .oneshot(npm_put(
                "/npm/npm-hosted/lostnpm",
                Body::from(lost_body.clone()),
                Some(lost_body.len()),
            ))
            .await
            .expect("response");
        assert_eq!(lost_resp.status(), StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(catalog.delete_calls(), 0);
        assert!(catalog.has_asset("acme", "npm-hosted", "lostnpm/-/lostnpm-1.0.0.tgz"));
        assert!(catalog.has_asset("acme", "npm-hosted", "lostnpm"));

        // Packument and tarball both resolve consistently despite the dropped reply.
        let get_pack = Request::builder()
            .method(Method::GET)
            .uri("/npm/npm-hosted/lostnpm")
            .header(header::HOST, "127.0.0.1:3000")
            .header(header::AUTHORIZATION, "Bearer test-token")
            .body(Body::empty())
            .unwrap();
        assert_eq!(
            router.clone().oneshot(get_pack).await.unwrap().status(),
            StatusCode::OK
        );
        let get_tgz = Request::builder()
            .method(Method::GET)
            .uri("/npm/npm-hosted/lostnpm/-/lostnpm-1.0.0.tgz")
            .header(header::HOST, "127.0.0.1:3000")
            .header(header::AUTHORIZATION, "Bearer test-token")
            .body(Body::empty())
            .unwrap();
        let tgz_resp = router.clone().oneshot(get_tgz).await.unwrap();
        assert_eq!(tgz_resp.status(), StatusCode::OK);
        assert_eq!(
            to_bytes(tgz_resp.into_body(), 4096).await.unwrap().as_ref(),
            lost_tarball.as_slice()
        );

        // Repeat PUT fails closed with 403 without deleting or charging extra quota.
        let stored_before_dup = state.quota.usage("acme").stored_bytes;
        let dup = router
            .clone()
            .oneshot(npm_put(
                "/npm/npm-hosted/lostnpm",
                Body::from(lost_body.clone()),
                Some(lost_body.len()),
            ))
            .await
            .expect("response");
        assert_eq!(dup.status(), StatusCode::FORBIDDEN);
        assert_eq!(state.quota.usage("acme").stored_bytes, stored_before_dup);
        assert_eq!(
            catalog
                .asset("acme", "npm-hosted", "lostnpm/-/lostnpm-1.0.0.tgz")
                .await
                .unwrap()
                .digest,
            ContentDigest::of_bytes(&lost_tarball)
        );
    }
}
