//! The **apm** surface: the APM Registry HTTP API v1 dialect
//! (`apm-registry`, **experimental**) over a **hosted**, **proxy** or
//! **group** Hodei repository.
//!
//! Lives at `/apm/{repository}/...` and speaks the wire the Microsoft
//! `apm` client speaks, fixed by the APM Registry HTTP API v1 reference
//! and verified against the real client (`apm` 0.39.2, pinned): the route
//! table, the percent-encoded `{owner}/{repo}` identity and the versions
//! document are those of `hodei_catalog::apm` (pure), and here there are
//! only effects.
//!
//! 1. `GET /v1/packages/{owner}/{repo}/versions`: the versions document.
//!    The `digest` of every version is the sha256 the CAS guarantees when
//!    serving, and the `size_bytes` the catalog asset declares.
//! 2. `GET`/`HEAD /v1/packages/{owner}/{repo}/versions/{version}/download`:
//!    the package ZIP. In the **hosted** path it is a **verified read**
//!    (HSP-400): the reservation for the archive is acquired before one
//!    byte is materialized, the CAS is read whole within the dialect's own
//!    50 MiB cap and the deployment's budget, and the store recomputes the
//!    sha256 while reading — an object altered after its validation never
//!    goes out as an archive. The verified bytes keep their reservation
//!    until the body dies (HSP-395). The `Digest` header (RFC 3230) and
//!    the `ETag` carry the same sha256, and the client verifies the
//!    download against the lockfile's `resolved_hash` and fails closed on
//!    a mismatch. HEAD answers existence and length only: it does not
//!    promise to verify bytes it never reads.
//! 3. `PUT /v1/packages/{owner}/{repo}/versions/{version}`: the publish,
//!    **hosted only**, through the shared write gate: Cedar (`upload_asset`)
//!    decides before the mode, and a proxy or group repository — which
//!    accepts no client writes — is refused with `405`, the honest answer
//!    for a repository kind that cannot publish. The archive is validated
//!    **fail-closed** (`hodei_catalog::apm::verify_package`) before any
//!    byte is committed: a package whose `apm.yml` does not name the
//!    identity and the version the URL names, that carries no Agent Skill,
//!    or that hides an unsafe entry, is a `422` whose problem carries the
//!    reasons in `extensions.errors[]`. Versions are immutable: a second
//!    publication of the same coordinates with other bytes is a `409`.
//!    Nothing the package carries is executed, nor extracted to disk.
//! 4. In the **proxy** path the two reads are resolved against the
//!    upstream the repository declares, speaking the same dialect: the
//!    versions document of the upstream, and the archive whose digest that
//!    document declares. The service keeps the digest and the origin of
//!    what it downloaded (the receipt names the upstream, the URL it came
//!    from and the digest), and the archive is validated **fail-closed**
//!    with the limits of the dialect before it is served. The proxy does
//!    not publish: the `PUT` is a `405`. What the proxy path does **not**
//!    do is declared in `docs/community/ecosystems.md`: it does not
//!    stream (the archive is buffered to validate it), the scope is
//!    checked on the path that is asked and not on every hop, and it
//!    reads only the shape of document that Hodei itself writes.
//! 5. In the **group** path the two reads are **composed** from what the
//!    members declare. The group stores nothing: it is an ordered list of
//!    repositories of the same format and a read rule, and the rule of
//!    the dialect is the **identity of the version**: the member that
//!    declares a version owns it, and the archive of that version —with
//!    its digest and from its own origin— is served by that member and by
//!    no other. A package that a hosted repository of the account already
//!    published is **reserved**: the proxy members of the group never
//!    answer for it. A member the principal cannot read is omitted
//!    without saying it exists, a member that fails stops the resolution,
//!    and two members that declare the same version with other bytes are
//!    an explicit `409`, never a silent substitution. The group does not
//!    publish either: the `PUT` is a `405`.
//!
//! Authentication is the registry's, mapped to the dialect: the client
//! carries its token as `Authorization: Bearer <token>` (only over TLS —
//! the client never sends credentials over plain HTTP), and the errors
//! travel as RFC 7807 (`application/problem+json`), as the v1 reference
//! fixes. Per-account scoping is the registry's, not the format's.

use axum::{
    body::{Body, Bytes},
    extract::{OriginalUri, State},
    http::{HeaderMap, HeaderValue, Method, StatusCode, header},
    response::{IntoResponse, Response},
};
use base64::Engine as _;
use futures_util::StreamExt as _;
use hodei_authz::{Credentials, VerifiedContext, verify_principal};
use hodei_catalog::{
    AssetRecord, CatalogError, PackageCoordinates, RepositoryDescriptor, RepositoryFormat,
    RepositoryMode, UpstreamConfig,
    apm::{self, PackageRef, Route, VersionEntry},
};
use hodei_evidence::domain::content::ContentDigest;
use hodei_hub::BlobStore;
use serde_json::{Value, json};
use sha2::Digest as _;
use std::sync::Arc;
use url::Url;

use super::raw::{
    RawApiError, Resolved, apply_cache_headers, apply_common_headers, apply_group_headers,
    the_admission_error, the_blob_error, the_catalog, the_content_store, the_current_asset,
    the_decision, the_publication_error, the_repository_in, the_resolved_asset, write_the_content,
};
use super::raw_group::{Step, record_resolution, trail_text};
use crate::app_state::AppState;
use crate::handlers::{bearer_token, correlation_id};
use crate::publication::{
    ImmutableAssetPublication, PublicationError, PublicationPorts, WriteGateError, authorize_write,
    publish_immutable_idempotent,
};
use crate::resolution::CacheStatus;
use crate::upload_budget::{
    UploadBudget, UploadBudgetRefusal, UploadLease, ValidationJoin, ValidationOutcome,
};

/// The chunk the CAS delivers per read: the same size the other
/// dialects stream with, and the one that keeps the server's RSS
/// bounded while the client writes the archive to disk.
const THE_CHUNK: u64 = 64 * 1024;

/// What happens to a request that cannot be served.
#[derive(Debug)]
pub enum Failure {
    /// An error from the shared surface.
    Raw(RawApiError),
    /// Refusal from the global upload memory/concurrency budget.
    Budget(UploadBudgetRefusal),
    /// Refusal from the joint per-replica data-plane budget (HSP-403):
    /// typed, finite, and it answered before any byte was assigned.
    JointBudget(crate::upload_budget::DataPlaneRefusal),
    /// A status, a problem `title` and a `detail`.
    Problem(StatusCode, &'static str, String),
    /// A publish the fail-closed validation refused: `422` with the
    /// reasons in `extensions.errors[]`, the form the v1 reference fixes.
    Validation(Vec<String>),
}

impl From<RawApiError> for Failure {
    fn from(error: RawApiError) -> Self {
        Self::Raw(error)
    }
}

impl From<UploadBudgetRefusal> for Failure {
    fn from(error: UploadBudgetRefusal) -> Self {
        Self::Budget(error)
    }
}

impl From<crate::upload_budget::DataPlaneRefusal> for Failure {
    fn from(error: crate::upload_budget::DataPlaneRefusal) -> Self {
        Self::JointBudget(error)
    }
}

impl From<WriteGateError> for Failure {
    fn from(error: WriteGateError) -> Self {
        // The write gate answers as the resolution vocabulary already
        // names it: Cedar's denial is a `403` on every repository kind,
        // and a kind that accepts no client writes is a `405`.
        Self::Raw(error.into())
    }
}

impl From<PublicationError> for Failure {
    fn from(error: PublicationError) -> Self {
        Self::Raw(error.into())
    }
}

impl IntoResponse for Failure {
    fn into_response(self) -> Response {
        let mut retry_after: Option<u64> = None;
        let (status, title, detail, errors) = match self {
            Self::Raw(error) => {
                let (status, message) = error.the_verdict();
                (status, the_title_of(status), message, Vec::new())
            }
            Self::Budget(UploadBudgetRefusal::ExceedsBudget) => (
                StatusCode::PAYLOAD_TOO_LARGE,
                "payload too large",
                UploadBudgetRefusal::ExceedsBudget.to_string(),
                Vec::new(),
            ),
            Self::Budget(UploadBudgetRefusal::Saturated { retry_after_secs }) => {
                retry_after = Some(retry_after_secs);
                (
                    StatusCode::SERVICE_UNAVAILABLE,
                    "unavailable",
                    UploadBudgetRefusal::Saturated { retry_after_secs }.to_string(),
                    Vec::new(),
                )
            }
            // The joint budget's too-large family: no wait fits the need
            // (`413`); the saturations say when to come back (`503`).
            Self::JointBudget(refusal) if refusal.is_too_large() => (
                StatusCode::PAYLOAD_TOO_LARGE,
                "payload too large",
                refusal.to_string(),
                Vec::new(),
            ),
            Self::JointBudget(refusal) => {
                retry_after = refusal.retry_after_secs();
                (
                    StatusCode::SERVICE_UNAVAILABLE,
                    "unavailable",
                    refusal.to_string(),
                    Vec::new(),
                )
            }
            Self::Problem(status, title, detail) => (status, title, detail, Vec::new()),
            Self::Validation(errors) => (
                StatusCode::UNPROCESSABLE_ENTITY,
                "validation failed",
                "the package does not satisfy the publish validation of the v1 reference"
                    .to_string(),
                errors,
            ),
        };
        // The dialect carries its errors as RFC 7807: `title` and `status`
        // are the required members, the reason is the `detail`, and the
        // reasons of a refused publication travel in `extensions.errors[]`.
        let mut body = json!({ "title": title, "status": status.as_u16(), "detail": detail });
        if !errors.is_empty() {
            body["extensions"] = json!({ "errors": errors });
        }
        let mut response = (status, axum::Json(body)).into_response();
        response.headers_mut().insert(
            header::CONTENT_TYPE,
            HeaderValue::from_static("application/problem+json"),
        );
        if status == StatusCode::UNAUTHORIZED {
            response
                .headers_mut()
                .insert(header::WWW_AUTHENTICATE, HeaderValue::from_static("Bearer"));
        }
        if let Some(secs) = retry_after
            && let Ok(value) = HeaderValue::from_str(&secs.to_string())
        {
            response.headers_mut().insert(header::RETRY_AFTER, value);
        }
        response
    }
}

/// The `title` of a problem: what kind of failure it is, in the one
/// word a client needs to tell it apart from the others.
fn the_title_of(status: StatusCode) -> &'static str {
    match status {
        StatusCode::BAD_REQUEST => "bad request",
        StatusCode::UNAUTHORIZED => "unauthenticated",
        StatusCode::FORBIDDEN => "forbidden",
        StatusCode::NOT_FOUND => "not found",
        StatusCode::METHOD_NOT_ALLOWED => "method not allowed",
        StatusCode::CONFLICT => "conflict",
        StatusCode::PAYLOAD_TOO_LARGE => "payload too large",
        StatusCode::UNSUPPORTED_MEDIA_TYPE => "unsupported media type",
        StatusCode::TOO_MANY_REQUESTS => "too many requests",
        StatusCode::UNAVAILABLE_FOR_LEGAL_REASONS => "unavailable",
        StatusCode::SERVICE_UNAVAILABLE => "unavailable",
        StatusCode::INTERNAL_SERVER_ERROR => "internal",
        _ => "the request cannot be served",
    }
}

impl Failure {
    /// An error with a status and a reason.
    fn the_problem(status: StatusCode, title: &'static str, detail: &str) -> Self {
        Self::Problem(status, title, detail.to_string())
    }

    /// What is not there does not say it once was: a `404` with no
    /// explanation of whether it existed elsewhere.
    fn the_absence() -> Self {
        Self::Raw(RawApiError::NotFound)
    }
}

/// The rest of the path of `/apm/{repository}/{rest}`, undecoded: the
/// protocol grammar rules are the only ones that may look at a `%2f`.
fn the_split(uri: &OriginalUri) -> Result<(String, String), Failure> {
    let rest = uri
        .path()
        .strip_prefix("/apm/")
        .ok_or_else(Failure::the_absence)?;
    let (repository, rest) = rest.split_once('/').ok_or_else(Failure::the_absence)?;
    if !crate::raw::path::valid_repository_name(repository) || rest.is_empty() {
        return Err(Failure::the_absence());
    }
    Ok((repository.to_string(), rest.to_string()))
}

/// Any request to `/apm/{repository}/...`.
pub async fn handle(
    State(state): State<AppState>,
    method: Method,
    uri: OriginalUri,
    headers: HeaderMap,
    body: Body,
) -> Result<Response, Failure> {
    let correlation = correlation_id(&headers, &state.identity);
    let (repository_key, rest) = the_split(&uri)?;
    let Some(route) = apm::parse(&rest) else {
        return Err(Failure::the_absence());
    };

    let context = the_context(&state, &headers).await?;
    match method {
        Method::GET | Method::HEAD => {
            let repository =
                the_repository_in(&state, &context, &repository_key, &[RepositoryFormat::Apm])
                    .await?;
            // Cedar decides BEFORE the mode check so an unauthorized caller
            // always receives `403` and cannot probe whether a repository is
            // hosted, proxy or group (no mode oracle).
            the_decision(
                &state,
                &context,
                crate::actions::download_asset(),
                &repository,
            )?;
            // The mode decides where the answer comes from: the catalog
            // for a hosted repository, the upstream the configuration
            // declares for a proxy one. The group is not served for this
            // dialect.
            match repository.mode {
                RepositoryMode::Hosted => match route {
                    Route::Versions(package) => {
                        the_versions(&state, &context, &repository, &package, &correlation).await
                    }
                    Route::Download(package, version) => {
                        the_archive(
                            &state,
                            &context,
                            &repository,
                            &package,
                            &version,
                            method == Method::HEAD,
                            &correlation,
                        )
                        .await
                    }
                    // A `GET` on the publish route is not a read: the route
                    // exists for `PUT` only.
                    Route::Publish(_, _) => Err(Failure::the_problem(
                        StatusCode::METHOD_NOT_ALLOWED,
                        "method not allowed",
                        "the publish route answers PUT only",
                    )),
                },
                RepositoryMode::Proxy => match route {
                    Route::Versions(package) => {
                        the_proxy_versions(&state, &context, &repository, &package, &correlation)
                            .await
                    }
                    Route::Download(package, version) => {
                        the_proxy_archive(
                            &state,
                            &context,
                            &repository,
                            &package,
                            &version,
                            method == Method::HEAD,
                            &correlation,
                        )
                        .await
                    }
                    // A proxy publishes nothing: the route exists for
                    // `PUT`, and a `PUT` on a proxy is refused by the
                    // write gate with a `405`.
                    Route::Publish(_, _) => Err(Failure::the_problem(
                        StatusCode::METHOD_NOT_ALLOWED,
                        "method not allowed",
                        "the publish route answers PUT only",
                    )),
                },
                RepositoryMode::Group => match route {
                    Route::Versions(package) => {
                        the_group_versions(&state, &context, &repository, &package, &correlation)
                            .await
                    }
                    Route::Download(package, version) => {
                        the_group_archive(
                            &state,
                            &context,
                            &repository,
                            &package,
                            &version,
                            method == Method::HEAD,
                            &correlation,
                        )
                        .await
                    }
                    // A group publishes nothing: the route exists for
                    // `PUT`, and a `PUT` on a group is refused by the
                    // write gate with a `405`.
                    Route::Publish(_, _) => Err(Failure::the_problem(
                        StatusCode::METHOD_NOT_ALLOWED,
                        "method not allowed",
                        "the publish route answers PUT only",
                    )),
                },
            }
        }
        Method::PUT => {
            let Route::Publish(package, version) = route else {
                return Err(Failure::the_problem(
                    StatusCode::METHOD_NOT_ALLOWED,
                    "method not allowed",
                    "only the publish route accepts PUT; the reads answer GET and HEAD",
                ));
            };
            let repository =
                the_repository_in(&state, &context, &repository_key, &[RepositoryFormat::Apm])
                    .await?;
            the_publish(
                &state,
                &context,
                &repository,
                (&package, &version),
                headers,
                body,
                &correlation,
            )
            .await
        }
        _ => Err(Failure::the_problem(
            StatusCode::METHOD_NOT_ALLOWED,
            "method not allowed",
            "the surface answers GET, HEAD and PUT",
        )),
    }
}

/// The publish of a package version: the dialect's `PUT`, **hosted only**.
///
/// The order of the gates is the contract's: Cedar decides
/// `upload_asset` **before** the mode, so a caller without the permission
/// is a `403` on every repository kind, and a repository kind that
/// accepts no client writes — a proxy or a group — is a `405`, the
/// honest answer for a repository that cannot publish. Then the archive
/// is validated **fail-closed** before any byte is committed, and only
/// then do the bytes reach the CAS (with the account quota charged) and
/// the shared immutable publication: a retry with the exact same bytes
/// is idempotent, and a second publication of the same coordinates with
/// other bytes is a `409`, because versions are immutable.
async fn the_publish(
    state: &AppState,
    context: &VerifiedContext,
    repository: &RepositoryDescriptor,
    (package, version): (&PackageRef, &str),
    headers: HeaderMap,
    body: Body,
    correlation: &str,
) -> Result<Response, Failure> {
    let write = authorize_write(state, context, repository).map_err(Failure::from)?;

    // The archive travels as a zip: a missing, non-ASCII, or wrong content
    // type is refused before any bytes are buffered.
    if let Some(wrong) = the_wrong_content_type(&headers) {
        return Err(Failure::the_problem(
            StatusCode::UNSUPPORTED_MEDIA_TYPE,
            "unsupported media type",
            &wrong,
        ));
    }

    // Align the effective payload limit with the upload budget, server limit
    // and the dialect's 50 MiB cap, and acquire a global memory/concurrency
    // lease before buffering the archive.
    let archive_limit = state
        .upload_budget
        .max_payload_bytes()
        .min(apm::MAX_ARCHIVE_BYTES)
        .min(state.max_body_size);
    let (bytes, lease) =
        read_archive_body(&state.upload_budget, archive_limit, &headers, body).await?;

    // Run CPU-bound ZIP decompression validation and SHA-256 hashing on a
    // blocking worker thread so large archives never stall the Tokio reactor.
    // `Bytes::clone` is an O(1) refcount bump (zero buffer copy).
    //
    // The lease travels WITH the worker (HSP-388 REV-03): a request that is
    // cancelled mid-verification leaves the worker holding the reservation
    // until the bytes it reserves die with it, and the budget is whole again
    // only when the worker is done. On success the lease comes back to the
    // handler and keeps covering the buffer through the CAS write below.
    let bytes_for_verify = bytes.clone();
    let package_for_verify = package.clone();
    let version_for_verify = version.to_string();
    let (verified, verified_buffer, lease) =
        crate::upload_budget::with_lease_on_worker(lease, bytes_for_verify, move |buffer| {
            apm::verify_package(buffer, &package_for_verify, &version_for_verify)
                .map(|verified_package| (verified_package, ContentDigest::of_bytes(buffer)))
        })
        .await
        .map_err(|_| Failure::Raw(RawApiError::Internal))?;
    drop(verified_buffer);
    let candidate_digest = match verified {
        Ok((_, digest)) => digest,
        Err(apm::PackageError::TooLarge) => return Err(Failure::Raw(RawApiError::PayloadTooLarge)),
        Err(other) => return Err(Failure::Validation(vec![other.to_string()])),
    };

    // Pre-check version existence BEFORE touching CAS or account quota:
    // - A conflicting version (different digest or size) is refused with
    //   `409` without leaving an orphan blob behind or charging quota.
    // - An idempotent retry with identical bytes whose blob is already in
    //   CAS returns `201` with the original `published_at` without
    //   rewriting CAS or double-charging quota.
    let asset_path = package.asset_path(version);
    let candidate_len = bytes.len() as u64;
    let existing = the_current_asset(state, write.context(), write.repo_key(), &asset_path).await?;
    let (digest, length, published_at) = match existing {
        Some(existing)
            if existing.digest != candidate_digest || existing.size_bytes != candidate_len =>
        {
            return Err(Failure::the_problem(
                StatusCode::CONFLICT,
                "conflict",
                &format!(
                    "Version '{version}' of {} already exists and versions are immutable",
                    package.id()
                ),
            ));
        }
        Some(existing) => {
            let store = the_content_store(state)?;
            let blob_present = store
                .exists(&candidate_digest)
                .await
                .map_err(|error| Failure::from(the_blob_error(&error)))?;
            if !blob_present {
                let (written_digest, written_len) =
                    write_the_content(state, write.account(), Body::from(bytes), None, None)
                        .await?;
                drop(lease);
                (written_digest, written_len, existing.updated_at)
            } else {
                drop(lease);
                (existing.digest, existing.size_bytes, existing.updated_at)
            }
        }
        None => {
            // Skip CAS staging/re-hashing when the blob is already present
            // in CAS (e.g. another package/version or a concurrent identical
            // PUT already committed it).
            //
            // Known cross-format concurrency notes (outside HSP-371's
            // single-format scope, reconciled by the registry's GC/quota
            // reconciliation path — HSP-138 `gc`/`scrub`):
            // - Shared `crate::resolution::write_content` checks
            //   `store.exists` before `commit` and settles quota on the
            //   calling task, leaving a narrow TOCTOU window under two
            //   simultaneous identical first-time uploads;
            // - `write_content` recomputes SHA-256 while streaming bytes
            //   into `BlobWriteSession` to enforce `CommitExpectation`;
            // - A concurrent different-bytes race can write a blob before
            //   `publish_immutable_idempotent` returns `409 Conflict`,
            //   leaving an unreferenced blob reclaimed by GC.
            let store = the_content_store(state)?;
            let blob_present = store
                .exists(&candidate_digest)
                .await
                .map_err(|error| Failure::from(the_blob_error(&error)))?;
            let (digest, length) = if blob_present {
                drop(lease);
                (candidate_digest, candidate_len)
            } else {
                // Pass `Bytes` straight into `Body::from(bytes)` without an
                // extra copy; drop the memory lease once the buffer is
                // persisted in CAS.
                let written = write_the_content(
                    state,
                    write.account(),
                    Body::from(bytes),
                    Some(candidate_digest),
                    None,
                )
                .await?;
                drop(lease);
                written
            };
            let ports = PublicationPorts::from_state(state).map_err(Failure::from)?;
            // Use `publish_immutable_idempotent` in the `None` race arm so
            // two concurrent PUTs carrying identical bytes both succeed
            // with `201` and the committed metadata, while different bytes
            // still fail closed with `409`.
            publish_immutable_idempotent(
                &ports,
                &write,
                ImmutableAssetPublication {
                    asset_path: asset_path.clone(),
                    coordinates: PackageCoordinates {
                        package_name: package.id(),
                        package_version: version.to_string(),
                    },
                    digest: digest.clone(),
                    size_bytes: length,
                    correlation_id: correlation.to_string(),
                },
            )
            .await
            .map_err(|error| match error {
                PublicationError::Conflict => Failure::the_problem(
                    StatusCode::CONFLICT,
                    "conflict",
                    &format!(
                        "Version '{version}' of {} already exists and versions are immutable",
                        package.id()
                    ),
                ),
                other => other.into(),
            })?;
            // Read back the stored record's `updated_at` so the `201`
            // response's `published_at` matches `GET .../versions` and any
            // subsequent idempotent retry; propagate catalog read failures
            // instead of fabricating a timestamp with `Utc::now()`.
            let stored_at =
                the_current_asset(state, write.context(), write.repo_key(), &asset_path)
                    .await?
                    .ok_or(Failure::Raw(RawApiError::Internal))?
                    .updated_at;
            (digest, length, stored_at)
        }
    };

    let document = json!({
        "package": package.id(),
        "version": version,
        "digest": apm::the_digest_id(&digest.value),
        "published_at": apm::the_timestamp(published_at),
        "size_bytes": length,
    });
    let mut response = (StatusCode::CREATED, axum::Json(document)).into_response();
    apply_common_headers(&mut response, &digest.value, correlation);
    Ok(response)
}

/// Buffers the archive request body under the global [`UploadBudget`] lease,
/// clearly separating transport/disconnect I/O errors (`400 Bad Request`)
/// from size/budget overruns (`413 Payload Too Large`), for both
/// `Content-Length` and chunked (`Transfer-Encoding: chunked`) uploads.
async fn read_archive_body(
    budget: &UploadBudget,
    archive_limit: usize,
    headers: &HeaderMap,
    body: Body,
) -> Result<(Bytes, UploadLease), Failure> {
    let content_length = declared_content_length(headers);
    if let Some(length) = content_length
        && length > archive_limit
    {
        return Err(Failure::Raw(RawApiError::PayloadTooLarge));
    }
    let needed = match content_length {
        Some(length) => length,
        None => archive_limit.min(budget.max_in_flight_bytes()),
    };
    let mut lease = budget.acquire(needed).await?;
    let mut buf = Vec::with_capacity(content_length.unwrap_or(0).min(archive_limit));
    let mut stream = body.into_data_stream();
    while let Some(chunk) = stream.next().await {
        let chunk = chunk.map_err(|_| {
            Failure::Raw(RawApiError::BadRequest(
                "the request body could not be read",
            ))
        })?;
        let next_len = buf.len().saturating_add(chunk.len());
        if next_len > archive_limit {
            return Err(Failure::Raw(RawApiError::PayloadTooLarge));
        }
        if next_len > lease.reserved_bytes() {
            return Err(UploadBudgetRefusal::ExceedsBudget.into());
        }
        buf.extend_from_slice(&chunk);
    }
    if content_length.is_none() {
        let excess = lease.reserved_bytes().saturating_sub(buf.len());
        lease.release_bytes(excess);
    }
    Ok((Bytes::from(buf), lease))
}

/// Parses a declared `Content-Length` header if present and valid.
fn declared_content_length(headers: &HeaderMap) -> Option<usize> {
    headers
        .get(header::CONTENT_LENGTH)?
        .to_str()
        .ok()?
        .trim()
        .parse::<usize>()
        .ok()
}

/// Whether the request's content type is missing, invalid ASCII, or not one
/// the publish accepts (`application/zip`, `application/octet-stream`,
/// `application/x-zip-compressed`).
fn the_wrong_content_type(headers: &HeaderMap) -> Option<String> {
    let Some(raw) = headers.get(header::CONTENT_TYPE) else {
        return Some("the archive must declare Content-Type: application/zip".to_string());
    };
    let Ok(text) = raw.to_str() else {
        return Some("the Content-Type header is not valid ASCII".to_string());
    };
    let declared = text
        .split(';')
        .next()
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    match declared.as_str() {
        "application/zip" | "application/octet-stream" | "application/x-zip-compressed" => None,
        other => Some(format!(
            "the archive must travel as application/zip, and `{other}` is not"
        )),
    }
}

/// The verified principal of the client's credentials.
///
/// The client carries the token as `Authorization: Bearer <token>`: the
/// registry verifies the credential as the principal's bearer, and
/// per-account scoping is whatever the token carries. A credential the
/// service cannot verify is not an identity.
async fn the_context(state: &AppState, headers: &HeaderMap) -> Result<VerifiedContext, Failure> {
    let token = bearer_token(headers).ok_or_else(|| {
        Failure::the_problem(
            StatusCode::UNAUTHORIZED,
            "unauthenticated",
            "the apm surface needs an API token as a Bearer credential",
        )
    })?;
    match verify_principal(state.authenticator.as_ref(), &Credentials::bearer(&token)).await {
        Ok(principal) => Ok(VerifiedContext::from_principal(principal)),
        Err(hodei_authz::AuthenticationError::ProviderUnavailable(_)) => {
            Err(RawApiError::Unavailable.into())
        }
        Err(_) => Err(Failure::the_problem(
            StatusCode::UNAUTHORIZED,
            "unauthenticated",
            "the credential is not one this registry can verify",
        )),
    }
}

fn json_response(status: StatusCode, value: &Value, correlation: &str) -> Response {
    let mut response = (status, axum::Json(value.clone())).into_response();
    apply_common_headers(&mut response, "\"json\"", correlation);
    response
}

// ---------------------------------------------------------------------------
// Reads
// ---------------------------------------------------------------------------

/// The versions document of a package: the archives the catalog holds.
///
/// The versions are derived from the listing under the package's prefix,
/// one archive per version, in the deterministic order of the version
/// selector. A record whose digest is not a sha256 is not a version: it
/// does not go into the document, because a `digest` the client cannot
/// verify against the download is a promise without bytes.
async fn the_versions(
    state: &AppState,
    context: &VerifiedContext,
    repository: &RepositoryDescriptor,
    package: &PackageRef,
    correlation: &str,
) -> Result<Response, Failure> {
    let versions = the_hosted_versions(state, context, repository, package).await?;
    let document = apm::versions_document(package, &versions);
    Ok(json_response(StatusCode::OK, &document, correlation))
}

/// The versions that a **hosted** repository declares for a package.
///
/// The versions are derived from the listing under the package's prefix,
/// one archive per version, in the deterministic order of the version
/// selector. A record whose digest is not a sha256 is not a version: it
/// does not go into the document, because a `digest` the client cannot
/// verify against the download is a promise without bytes.
///
/// The trust channel of the repository decides which of them may be
/// served: a version whose archive the channel hides is not offered.
async fn the_hosted_versions(
    state: &AppState,
    context: &VerifiedContext,
    repository: &RepositoryDescriptor,
    package: &PackageRef,
) -> Result<Vec<VersionEntry>, Failure> {
    let prefix = package.asset_prefix();
    let (reader, _) = the_catalog(state)?;
    let records = reader
        .assets_under(context.account().as_str(), &repository.repo_key, &prefix)
        .await
        .map_err(|error| Failure::from(the_publication_error(&error)))?;
    // Filter to flat `.zip` version assets with a valid sha256 BEFORE
    // calling `the_admitted`, so nested sub-owner assets that will be
    // discarded never trigger needless trust-ledger calls.
    let candidates: Vec<AssetRecord> = records
        .into_iter()
        .filter(|record| {
            PackageRef::the_version_of(&record.asset_path, &prefix).is_some()
                && apm::valid_sha256(&record.digest.value)
        })
        .collect();
    let admitted =
        super::raw::the_admitted(state, context.account().as_str(), repository, candidates)
            .await
            .map_err(Failure::from)?;
    let mut versions: Vec<VersionEntry> = admitted
        .iter()
        .filter_map(|record| {
            let version = PackageRef::the_version_of(&record.asset_path, &prefix)?;
            Some(VersionEntry {
                version,
                digest_hex: record.digest.value.clone(),
                published_at: apm::the_timestamp(record.updated_at),
                size_bytes: record.size_bytes,
            })
        })
        .collect();
    versions.sort_by(|left, right| left.version.cmp(&right.version));
    Ok(versions)
}

/// The package ZIP of a version, served from the CAS.
///
/// The download is a **verified read** (HSP-400): the reservation for the
/// whole archive is acquired before one byte is materialized, the CAS is
/// read whole — an archive of this dialect is bounded by the dialect's own
/// 50 MiB cap and by the deployment's in-flight budget — and the store
/// recomputes the sha256 the catalog names while reading. An object altered
/// after its publication, even preserving its length, fails closed here:
/// it is never delivered as an archive. The very bytes that were verified
/// go out under a lease that dies with the body (HSP-395), so the
/// reservation covers exactly the bytes alive, however long the client
/// takes to read them. The `Digest` (RFC 3230) and the `ETag` carry the
/// archive's sha256 — the one the versions document names, the one the
/// verified read just recomputed, and the one the client verifies the
/// download against.
///
/// HEAD keeps a narrower contract: existence and length, without reading
/// nor decompressing a byte of the archive behind them (HSP-400).
async fn the_archive(
    state: &AppState,
    context: &VerifiedContext,
    repository: &RepositoryDescriptor,
    package: &PackageRef,
    version: &str,
    head: bool,
    correlation: &str,
) -> Result<Response, Failure> {
    let asset_path = package.asset_path(version);
    let resolved =
        the_resolved_asset(state, context, repository.clone(), &asset_path, correlation).await?;
    let Resolved {
        asset,
        served,
        resolved_by: _,
        repository: backing,
    } = resolved;
    // The content served is the one the URL names: the version selector
    // is opaque, and the asset is the one the layout fixes.
    let hex = asset.digest.value.clone();
    if !apm::valid_sha256(&hex) {
        return Err(Failure::the_absence());
    }
    crate::trust::admit(state, context.account().as_str(), &backing, &asset.digest)
        .await
        .map_err(the_admission_error)?;
    let length = asset.size_bytes;
    let body = if head {
        // The HEAD contract is existence and length: it does not read the
        // object, so it does not promise to verify bytes it never read.
        Body::empty()
    } else {
        // The verified read is bounded: the dialect's own archive cap and
        // the deployment's budget bound what one download may hold. An
        // archive past either is a `413` with zero reads, the same verdict
        // the proxy path answers (HSP-388 REV-03).
        let archive_cap = apm::MAX_ARCHIVE_BYTES
            .min(state.upload_budget.max_payload_bytes())
            .min(state.upload_budget.max_in_flight_bytes());
        if length > archive_cap as u64 {
            return Err(Failure::Raw(RawApiError::PayloadTooLarge));
        }
        // Reserve before materializing: the bytes this read is about to
        // hold are out on the budget from the first one (HSP-400 AC#2),
        // in the budget's fixed order, refusing closed (`413`/`503`) when
        // the deployment has no room for them. Over the joint budget the
        // read draws the pool under the account's fairness (HSP-403).
        let lease = state
            .upload_budget
            .acquire_download(length as usize, Some(context.account().as_str()))
            .await
            .map_err(Failure::from)?;
        // The verifying read: the store recomputes the digest the catalog
        // names and fails closed (`Corrupted`) when the object is no
        // longer the one its validation certified (HSP-400 AC#1).
        let store = Arc::clone(the_content_store(state)?);
        let bytes = store
            .get(&asset.digest)
            .await
            .map_err(|error| the_blob_error(&error))?;
        if bytes.len() as u64 != length {
            return Err(Failure::the_problem(
                StatusCode::INTERNAL_SERVER_ERROR,
                "internal",
                "the stored archive does not match the length the catalog declares",
            ));
        }
        // The verified bytes keep their reservation until the body dies:
        // there is no window where the bytes are alive unreserved.
        the_leased_body(lease, Bytes::from(bytes))
    };
    let mut response = (StatusCode::OK, body).into_response();
    response.headers_mut().insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("application/zip"),
    );
    response.headers_mut().insert(
        header::HeaderName::from_static("x-content-type-options"),
        HeaderValue::from_static("nosniff"),
    );
    // The RFC 3230 digest: `sha-256=` with the base64 of the raw bytes.
    if let Some(value) = the_digest_header(&hex)
        && let Ok(value) = HeaderValue::from_str(&value)
    {
        response
            .headers_mut()
            .insert(header::HeaderName::from_static("digest"), value);
    }
    apply_cache_headers(&mut response, &served);
    apply_common_headers(&mut response, &hex, correlation);
    // The dialect's `ETag` is the quoted sha256, the form the download is
    // compared against.
    if let Ok(value) = HeaderValue::from_str(&format!("\"{hex}\"")) {
        response.headers_mut().insert(header::ETAG, value);
    }
    if let Ok(value) = HeaderValue::from_str(&length.to_string()) {
        response.headers_mut().insert(header::CONTENT_LENGTH, value);
    }
    Ok(response)
}

// ---------------------------------------------------------------------------
// The proxy
// ---------------------------------------------------------------------------

/// The upstream of an apm proxy repository.
///
/// A proxy without an upstream is not a proxy: there is nothing to
/// resolve against, and the answer says so instead of pretending.
fn the_upstream(repository: &RepositoryDescriptor) -> Result<UpstreamConfig, Failure> {
    UpstreamConfig::of(&repository.config)
        .ok()
        .flatten()
        .ok_or_else(|| {
            Failure::the_problem(
                StatusCode::BAD_GATEWAY,
                "not_configured",
                "this apm proxy declares no upstream to resolve against",
            )
        })
}

/// The URL of a path of the dialect in the upstream.
///
/// The path is the one the grammar built and it carries the encoding of
/// the identity: the owner of more than one segment travels as one
/// (`%2F`), and the URL has to carry it as it is. The path is also the
/// asset the service caches, so the scopes the configuration declares are
/// the paths that may be asked upstream.
fn the_upstream_url(upstream: &UpstreamConfig, path: &str) -> Result<Url, Failure> {
    apm::the_upstream_url(&upstream.base, path).ok_or_else(|| {
        Failure::the_problem(
            StatusCode::BAD_GATEWAY,
            "not_configured",
            "the upstream has no clean path to address",
        )
    })
}

/// The versions document of the upstream, resolved through the proxy
/// plane.
///
/// The document is **metadata**: the upstream republishes it when it
/// publishes a version, so the service keeps it under the cache policy
/// the configuration declares and revalidates it; the archive of a
/// version is **content**, immutable by its digest.
async fn the_upstream_document(
    state: &AppState,
    context: &VerifiedContext,
    repository: &RepositoryDescriptor,
    asset_path: &str,
    url: Url,
    correlation: &str,
) -> Result<(Value, crate::resolution::ProxyServed), Failure> {
    let served = crate::resolution::the_proxy_asset_as_verified(
        state,
        context.account().as_str(),
        context.principal().subject().as_str(),
        repository,
        asset_path,
        Some(url),
        Some("application/json"),
        None,
        false,
        correlation,
    )
    .await?;
    // The trust gate: a proxy is a repository too, and its channel
    // decides whether this digest may be served.
    crate::trust::admit(
        state,
        context.account().as_str(),
        repository,
        &served.asset.digest,
    )
    .await
    .map_err(the_admission_error)?;
    let bytes = the_content_store(state)?
        .get(&served.asset.digest)
        .await
        .map_err(|error| the_blob_error(&error))?
        .to_vec();
    let document = serde_json::from_slice(&bytes).map_err(|_| {
        Failure::the_problem(
            StatusCode::BAD_GATEWAY,
            "invalid",
            "the upstream did not answer with a versions document",
        )
    })?;
    Ok((document, served))
}

/// The versions of the upstream, when the upstream speaks the dialect.
///
/// The document of an upstream is read **fail-closed**: a document that
/// names another package, or that carries a version whose digest is not
/// a sha256, is a document this dialect cannot serve.
fn the_upstream_versions(
    document: &Value,
    package: &PackageRef,
) -> Result<Vec<VersionEntry>, Failure> {
    if apm::the_package_of(document).as_deref() != Some(package.id().as_str()) {
        return Err(Failure::the_problem(
            StatusCode::BAD_GATEWAY,
            "invalid",
            "the upstream did not answer with the versions document of this package",
        ));
    }
    apm::the_versions_of(document).ok_or_else(|| {
        Failure::the_problem(
            StatusCode::BAD_GATEWAY,
            "invalid",
            "the upstream did not answer with a versions document this dialect can read",
        )
    })
}

/// The versions the trust channel admits.
///
/// The channel of a repository decides which digests may be served: a
/// version whose archive the channel does not admit is not offered to
/// the client, because its download would be refused anyway.
async fn the_admitted_versions(
    state: &AppState,
    context: &VerifiedContext,
    repository: &RepositoryDescriptor,
    versions: Vec<VersionEntry>,
) -> Result<Vec<VersionEntry>, Failure> {
    let Some(allowed) = crate::trust::servable(state, context.account().as_str(), repository)
        .await
        .map_err(the_admission_error)?
    else {
        return Ok(versions);
    };
    Ok(versions
        .into_iter()
        .filter(|entry| allowed.contains(&entry.digest_hex))
        .collect())
}

/// The versions document of a package, resolved against the upstream.
///
/// The document is the upstream's: the versions it declares, the digests
/// it declares and the sizes it declares. What is **not** the upstream's
/// is the answer when the upstream does not speak the dialect: it is
/// refused, and never served.
async fn the_proxy_versions(
    state: &AppState,
    context: &VerifiedContext,
    repository: &RepositoryDescriptor,
    package: &PackageRef,
    correlation: &str,
) -> Result<Response, Failure> {
    let upstream = the_upstream(repository)?;
    let asset_path = package.the_versions_path();
    let url = the_upstream_url(&upstream, &asset_path)?;
    let (document, served) =
        the_upstream_document(state, context, repository, &asset_path, url, correlation).await?;
    let versions = the_upstream_versions(&document, package)?;
    let versions = the_admitted_versions(state, context, repository, versions).await?;
    let document = apm::versions_document(package, &versions);
    let mut response = json_response(StatusCode::OK, &document, correlation);
    apply_cache_headers(&mut response, &Some((served.status, served.provenance)));
    Ok(response)
}

/// The archive of a version, resolved against the upstream.
///
/// The digest is the one the upstream's versions document declares: the
/// archive of a version is immutable, and bytes that are not the ones the
/// upstream declared are neither published nor served. The package is
/// also validated **fail-closed** with the limits of the dialect, on the
/// proxy path as on the hosted one: an upstream that delivers bytes that
/// are not a package of this dialect does not get them served.
async fn the_proxy_archive(
    state: &AppState,
    context: &VerifiedContext,
    repository: &RepositoryDescriptor,
    package: &PackageRef,
    version: &str,
    head: bool,
    correlation: &str,
) -> Result<Response, Failure> {
    let upstream = the_upstream(repository)?;
    // The versions document comes first: the digest the archive must
    // have is the one the upstream declares for that version.
    let versions_path = package.the_versions_path();
    let versions_url = the_upstream_url(&upstream, &versions_path)?;
    let (document, _) = the_upstream_document(
        state,
        context,
        repository,
        &versions_path,
        versions_url,
        correlation,
    )
    .await?;
    let versions = the_upstream_versions(&document, package)?;
    let Some(entry) = versions.iter().find(|entry| entry.version == version) else {
        // The upstream does not have that version: the answer is the
        // absence, not a failure of the proxy.
        return Err(Failure::the_absence());
    };
    the_proxy_archive_of(
        state,
        context,
        repository,
        package,
        entry,
        head,
        correlation,
    )
    .await
}

/// The archive of a version of a proxy, with the digest it must have.
///
/// The digest is the one the versions document declared: the archive of a
/// version is immutable, and bytes that are not the ones that were
/// declared are neither published nor served. The package is also
/// validated **fail-closed** with the limits of the dialect, on the proxy
/// path as on the hosted one: an upstream that delivers bytes that are not
/// a package of this dialect does not get them served.
///
/// The version comes with its entry, because the version and the digest it
/// was declared with are one fact and not two: an archive served for a
/// digest nobody declared is not the archive of that version.
async fn the_proxy_archive_of(
    state: &AppState,
    context: &VerifiedContext,
    repository: &RepositoryDescriptor,
    package: &PackageRef,
    entry: &VersionEntry,
    head: bool,
    correlation: &str,
) -> Result<Response, Failure> {
    let version = entry.version.as_str();
    let digest_hex = entry.digest_hex.as_str();
    let upstream = the_upstream(repository)?;
    let asset_path = package.the_download_path(version);
    let url = the_upstream_url(&upstream, &asset_path)?;
    let served = crate::resolution::the_proxy_asset_as_verified(
        state,
        context.account().as_str(),
        context.principal().subject().as_str(),
        repository,
        &asset_path,
        Some(url),
        Some("application/zip"),
        Some(digest_hex),
        false,
        correlation,
    )
    .await?;
    // The trust gate: the channel decides whether this digest may be
    // served.
    crate::trust::admit(
        state,
        context.account().as_str(),
        repository,
        &served.asset.digest,
    )
    .await
    .map_err(the_admission_error)?;
    let hex = served.asset.digest.value.clone();
    if !apm::valid_sha256(&hex) {
        return Err(Failure::the_absence());
    }
    let length = served.asset.size_bytes;
    // The size is judged **before** one byte is materialized (HSP-388
    // REV-03): an archive the dialect refuses or that the deployment's
    // in-flight budget can never hold is a `413` with zero reads.
    let archive_cap = apm::MAX_ARCHIVE_BYTES
        .min(state.upload_budget.max_payload_bytes())
        .min(state.upload_budget.max_in_flight_bytes());
    if length > archive_cap as u64 {
        return Err(Failure::Raw(RawApiError::PayloadTooLarge));
    }
    // Validate **once** (HSP-388 REV-03): the verdict is bound to the
    // digest, the version of the validator and the identity the URL names.
    // A tampered archive (other digest), a new validation policy (other
    // validator version) or another identity is another key and never
    // inherits the mark. The trust admission above and the authorization of
    // the surface are judged **per request** and never travel with it.
    let verdict_key = crate::upload_budget::ValidationKey {
        digest: hex.clone(),
        validator: apm::VALIDATOR_VERSION.to_string(),
        identity: format!("{}@{version}", package.id()),
    };
    let mut validated: Option<(Bytes, crate::upload_budget::BudgetLease)> = None;
    // Validate **once** per burst (HSP-395): the validation of a key is a
    // singleflight. The first consumer that finds neither a recorded
    // verdict nor a live flight leads it; the rest wait for its settled
    // verdict — ten consumers of the same ZIP put ONE structural
    // validation in the air. A trust admission above and the authorization
    // of the surface are judged **per request** and never travel with the
    // verdict.
    loop {
        match state.upload_budget.the_validation_flight(&verdict_key) {
            ValidationJoin::Recorded => break,
            ValidationJoin::Followed(follower) => match follower.the_verdict().await {
                ValidationOutcome::Validated => break,
                // The followers answer the leader's refusal without
                // re-validating: a zip bomb one consumer uncovered is a
                // refusal for every concurrent consumer of the same bytes.
                // (The leader that uncovered a size past the dialect's
                // own cap answered `413`; the follower answers the
                // generic refusal of the dialect.)
                ValidationOutcome::Rejected => {
                    return Err(Failure::the_problem(
                        StatusCode::BAD_GATEWAY,
                        "invalid",
                        "the upstream did not deliver a package this dialect accepts",
                    ));
                }
                // The leader died before settling — its request was
                // cancelled mid-validation. Nobody owns the verdict, so
                // this consumer leads the flight again instead of
                // answering from an outcome nobody settled.
                ValidationOutcome::Abandoned => continue,
            },
            ValidationJoin::Led(leader) => {
                // The archive occupies the deployment's budget like an
                // upload of the same bytes would: one concurrency slot
                // and its own bytes, acquired in the budget's fixed order
                // before the read. Over the joint budget the validation
                // has its OWN CPU turns, decoupled from the upload
                // turnstile it used to share (HSP-403); the bytes still
                // come from the joint pool.
                let lease = state
                    .upload_budget
                    .acquire_validation(length as usize)
                    .await
                    .map_err(Failure::from)?;
                let bytes = the_content_store(state)?
                    .get(&served.asset.digest)
                    .await
                    .map_err(|error| the_blob_error(&error))?;
                let package_for_verify = package.clone();
                let version_for_verify = version.to_string();
                // The validation is CPU-bound: it never stalls the
                // reactor, and the lease travels with the worker — a
                // request cancelled mid-validation leaves the worker
                // holding the reservation until the bytes die with it.
                // The single read that validates is the one that serves;
                // the SHA-256 the read recomputes runs under this lease,
                // inside the budget (HSP-395).
                //
                // The flight lives with the worker, not with the request
                // (HSP-400 AC#3): the leader travels into the
                // `spawn_blocking` worker and settles there, so a request
                // cancelled mid-validation cannot abandon a flight whose
                // worker is still running — the followers keep waiting and
                // collect the real verdict, and nobody re-leads a second
                // concurrent validation of the same key while the first
                // worker lives. A worker that panics without settling is
                // a genuine abandonment: the followers re-lead, and a
                // refusal never lands in the verdict registry.
                let (verified, bytes, lease) = crate::upload_budget::with_lease_on_worker(
                    lease,
                    Bytes::from(bytes),
                    move |buffer| {
                        let verified =
                            apm::verify_package(buffer, &package_for_verify, &version_for_verify);
                        leader.settle(verified.is_ok());
                        verified
                    },
                )
                .await
                .map_err(|_| Failure::Raw(RawApiError::Internal))?;
                match verified {
                    Ok(_) => {
                        // The bytes stay with the lease that names them:
                        // the reservation dies when the body dies.
                        validated = Some((bytes, lease));
                    }
                    Err(apm::PackageError::TooLarge) => {
                        return Err(Failure::Raw(RawApiError::PayloadTooLarge));
                    }
                    Err(_) => {
                        return Err(Failure::the_problem(
                            StatusCode::BAD_GATEWAY,
                            "invalid",
                            "the upstream did not deliver a package this dialect accepts",
                        ));
                    }
                }
                break;
            }
        }
    }
    let body = if head {
        Body::empty()
    } else {
        match validated {
            // The very bytes that were validated, served without a second
            // read of the CAS, and never without their reservation: the
            // lease travels inside the body (HSP-395).
            Some((bytes, lease)) => the_leased_body(lease, bytes),
            // A previously validated download — or a verdict just settled
            // by another consumer — streams in chunks, never the whole
            // archive in memory, and the in-flight chunk sits on the
            // budget under a lease that dies with the body (HSP-395). The
            // stream verifies itself on the way out: a running sha-256
            // rides with the chunks and the final frame only goes out when
            // the bytes hash to the digest the verdict carries (HSP-400) —
            // an object altered after the verdict is a cut transfer, never
            // a complete archive.
            None => {
                let store = Arc::clone(the_content_store(state)?);
                let chunk = (THE_CHUNK as usize).min(length as usize).max(1);
                // Streaming never over-reserves the logical size: the
                // lease names the chunk in flight, and over the joint
                // budget it draws the pool under the account's fairness
                // (HSP-403).
                let lease = state
                    .upload_budget
                    .acquire_download(chunk, Some(context.account().as_str()))
                    .await
                    .map_err(Failure::from)?;
                the_leased_stream(store, served.asset.digest.clone(), length, lease)
            }
        }
    };
    let mut response = (StatusCode::OK, body).into_response();
    response.headers_mut().insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("application/zip"),
    );
    response.headers_mut().insert(
        header::HeaderName::from_static("x-content-type-options"),
        HeaderValue::from_static("nosniff"),
    );
    // The RFC 3230 digest: `sha-256=` with the base64 of the raw bytes.
    if let Some(value) = the_digest_header(&hex)
        && let Ok(value) = HeaderValue::from_str(&value)
    {
        response
            .headers_mut()
            .insert(header::HeaderName::from_static("digest"), value);
    }
    apply_cache_headers(&mut response, &Some((served.status, served.provenance)));
    apply_common_headers(&mut response, &hex, correlation);
    // The dialect's `ETag` is the quoted sha256, the form the download is
    // compared against.
    if let Ok(value) = HeaderValue::from_str(&format!("\"{hex}\"")) {
        response.headers_mut().insert(header::ETAG, value);
    }
    if let Ok(value) = HeaderValue::from_str(&length.to_string()) {
        response.headers_mut().insert(header::CONTENT_LENGTH, value);
    }
    Ok(response)
}

// ---------------------------------------------------------------------------
// The group
// ---------------------------------------------------------------------------

/// How a member of a group served what it declared: the status of the
/// cache it answered from and the provenance of what it kept.
type Served = (CacheStatus, Option<(String, String)>);

/// What a member of a group says about a package.
enum Declaration {
    /// The versions that the member declares, and how it served them.
    Versions(Vec<VersionEntry>, Option<Served>),
    /// The member says with certainty that it does not have the package.
    Missing,
    /// The member failed: the resolution stops there.
    Failed(Failure),
}

/// The reservation of the account over a package.
///
/// That a package is held is a fact of the account — what an upstream
/// must never impersonate, whoever asks. Who holds it is **not**: a holder
/// the principal cannot read is invisible to the answer, which is then
/// indistinguishable from a package nobody has.
struct Reservation {
    /// The holder, when the principal may read it.
    holder: Option<String>,
}

/// What the members of a group declare for a package.
struct Composition {
    /// The members that were consulted, in the order of precedence.
    leaves: Vec<RepositoryDescriptor>,
    /// The members that the group's own reservation left out.
    denied: Vec<String>,
    /// The judgement of the group's own reservation, when it reserved.
    judgement: Option<hodei_catalog::Judgement>,
    /// The reservation of the account over this package.
    reserved: Option<Reservation>,
    /// The versions, each one with the member that owns it.
    versions: Vec<apm::OwnedVersion>,
    /// The members that contributed versions, with how they served them.
    contributors: Vec<(String, Served)>,
}

/// How much an answer can be trusted to be current: the lower the rank, the
/// less it can be trusted.
///
/// A member that answered from a stale copy, or offline, makes the composed
/// answer as stale as it is: the document is a sum of what the members said,
/// and a stale member contributes stale bytes to it.
fn the_freshness(status: CacheStatus) -> u8 {
    match status {
        CacheStatus::Offline => 0,
        CacheStatus::Stale => 1,
        CacheStatus::Hit => 2,
        CacheStatus::Miss => 3,
        CacheStatus::Revalidated => 3,
        CacheStatus::Refreshed => 3,
    }
}

/// The cache status the group reports for a composed answer.
///
/// The answer is as fresh as its least fresh contributor, and the
/// provenance named is the one of the member that reached it. A group
/// whose members answered from their own caches says so, instead of
/// presenting a composed document as if it had just been fetched.
fn the_group_cache(contributors: &[(String, Served)]) -> Option<Served> {
    contributors
        .iter()
        .map(|(_, served)| served)
        .min_by_key(|(status, _)| the_freshness(*status))
        .cloned()
}

/// The versions document of a package, resolved through the group.
///
/// The group is a **composition**: it stores nothing, it is an ordered
/// list of repositories of the same format and a read rule. The rule of
/// the APM dialect is the **identity of the version**: the member that
/// declares a version owns it, and the archive of that version —with its
/// digest and from its own origin— is served by that member and by no
/// other.
///
/// The members are asked in the order of precedence and each one is asked
/// the question it would have been asked alone: the versions it declares
/// for the package. A member that **fails** stops the resolution: the
/// answer would depend on the health of the members, and a resolution
/// that changes with the health of a member is a resolution that mixes.
async fn the_group_versions(
    state: &AppState,
    context: &VerifiedContext,
    group: &RepositoryDescriptor,
    package: &PackageRef,
    correlation: &str,
) -> Result<Response, Failure> {
    let composition = the_group_composition(state, context, group, package, correlation).await?;
    if composition.versions.is_empty() {
        return Err(the_unserved(group, package, &composition));
    }
    let versions: Vec<VersionEntry> = composition
        .versions
        .iter()
        .map(apm::OwnedVersion::the_entry)
        .collect();
    let document = apm::versions_document(package, &versions);
    let mut response = json_response(StatusCode::OK, &document, correlation);
    // The answer says where it came from: the composed document is as
    // fresh as the least fresh member that contributed to it.
    apply_cache_headers(&mut response, &the_group_cache(&composition.contributors));
    Ok(response)
}

/// The archive of a version, resolved through the group.
///
/// The version the client names belongs to the member that declares it:
/// that member serves the bytes, with the digest the group announced. A
/// version that no member declares is an absence.
async fn the_group_archive(
    state: &AppState,
    context: &VerifiedContext,
    group: &RepositoryDescriptor,
    package: &PackageRef,
    version: &str,
    head: bool,
    correlation: &str,
) -> Result<Response, Failure> {
    let composition = the_group_composition(state, context, group, package, correlation).await?;
    let Some(owned) = composition
        .versions
        .iter()
        .find(|owned| owned.version == version)
    else {
        return Err(the_unserved(group, package, &composition));
    };
    let Some(member) = composition
        .leaves
        .iter()
        .find(|member| member.repo_key == owned.owner)
    else {
        // The composition names a member that is not among the leaves:
        // the group is misconfigured and is not resolved halfway.
        return Err(Failure::Raw(RawApiError::Unavailable));
    };
    let entry = owned.the_entry();
    let served = match member.mode {
        RepositoryMode::Proxy => {
            the_proxy_archive_of(state, context, member, package, &entry, head, correlation).await?
        }
        _ => the_archive(state, context, member, package, version, head, correlation).await?,
    };
    let mut response = served;
    // The answer names the member that owns the version: the group does
    // not serve bytes of its own, it serves the bytes of the member that
    // declared them.
    apply_group_headers(
        &mut response,
        &Some((owned.owner.clone(), group.config.version)),
    );
    Ok(response)
}

/// The composition of what the members of a group declare for a package.
async fn the_group_composition(
    state: &AppState,
    context: &VerifiedContext,
    group: &RepositoryDescriptor,
    package: &PackageRef,
    correlation: &str,
) -> Result<Composition, Failure> {
    let mut trail: Vec<(String, Step)> = Vec::new();
    // The namespace of the dialect is the **owner** of the package: the
    // reservation of the group leaves the public members out for the
    // packages of a reserved owner, and it is consulted before looking at
    // what each member has.
    let (leaves, denied, judgement) =
        super::raw_group::the_governed_leaves(state, context, group, &package.owner)
            .await
            .map_err(Failure::from)?;
    for key in &denied {
        trail.push((key.clone(), Step::Deny));
    }
    // The reservation of the account: a package that a hosted repository
    // of the account already published is not resolved from an upstream.
    let reserved = the_hosted_reservation(state, context, package).await?;

    let mut offered: Vec<(&str, Vec<VersionEntry>)> = Vec::with_capacity(leaves.len());
    let mut contributors: Vec<(String, Served)> = Vec::new();
    for member in &leaves {
        let key = member.repo_key.clone();
        if reserved.is_some() && member.mode == RepositoryMode::Proxy {
            // The reservation outranks the precedence of every proxy
            // member, readable holder or not.
            trail.push((key, Step::Deny));
            continue;
        }
        match the_member_versions(state, context, member, package, correlation).await {
            Declaration::Versions(versions, served) => {
                trail.push((key.clone(), Step::Hit));
                if let Some(served) = served {
                    contributors.push((key, served));
                }
                offered.push((member.repo_key.as_str(), versions));
            }
            Declaration::Missing => trail.push((key, Step::Miss)),
            Declaration::Failed(error) => {
                trail.push((key, Step::Error));
                record_resolution(
                    state,
                    context,
                    group,
                    &package.id(),
                    &trail_text(&trail),
                    false,
                    correlation,
                );
                return Err(error);
            }
        }
    }
    let versions = match apm::compose_versions(package, &offered) {
        Ok(versions) => versions,
        Err(conflict) => {
            // Two members declare the same version with other bytes: the
            // group refuses instead of composing one identity out of two.
            record_resolution(
                state,
                context,
                group,
                &package.id(),
                &trail_text(&trail),
                false,
                correlation,
            );
            return Err(Failure::the_problem(
                StatusCode::CONFLICT,
                "conflict",
                &conflict.to_string(),
            ));
        }
    };
    record_resolution(
        state,
        context,
        group,
        &package.id(),
        &trail_text(&trail),
        !versions.is_empty(),
        correlation,
    );
    Ok(Composition {
        leaves,
        denied,
        judgement,
        reserved,
        versions,
        contributors,
    })
}

/// The versions that a member declares for a package.
///
/// A hosted member answers with what it holds; a proxy member answers with
/// what its upstream declares, and the group does not translate the
/// dialect: it asks the member the question it would have asked alone.
async fn the_member_versions(
    state: &AppState,
    context: &VerifiedContext,
    member: &RepositoryDescriptor,
    package: &PackageRef,
    correlation: &str,
) -> Declaration {
    match member.mode {
        RepositoryMode::Proxy => {
            let upstream = match the_upstream(member) {
                Ok(upstream) => upstream,
                Err(error) => return Declaration::Failed(error),
            };
            let asset_path = package.the_versions_path();
            let url = match the_upstream_url(&upstream, &asset_path) {
                Ok(url) => url,
                Err(error) => return Declaration::Failed(error),
            };
            let (document, served) =
                match the_upstream_document(state, context, member, &asset_path, url, correlation)
                    .await
                {
                    Ok(answer) => answer,
                    // A 404 from a proxy means that the upstream does not have
                    // the package: it is a MISS, not a failure.
                    Err(Failure::Raw(RawApiError::NotFound)) => return Declaration::Missing,
                    Err(error) => return Declaration::Failed(error),
                };
            let versions = match the_upstream_versions(&document, package) {
                Ok(versions) => versions,
                Err(error) => return Declaration::Failed(error),
            };
            let versions = match the_admitted_versions(state, context, member, versions).await {
                Ok(versions) => versions,
                Err(error) => return Declaration::Failed(error),
            };
            if versions.is_empty() {
                Declaration::Missing
            } else {
                Declaration::Versions(versions, Some((served.status, served.provenance)))
            }
        }
        _ => match the_hosted_versions(state, context, member, package).await {
            Ok(versions) if !versions.is_empty() => Declaration::Versions(versions, None),
            Ok(_) => Declaration::Missing,
            Err(error) => Declaration::Failed(error),
        },
    }
}

/// The package that a hosted repository of the account holds, if any.
///
/// A package that a **hosted** apm repository of the same account already
/// knows is reserved: the proxy members of the group resolve neither its
/// versions nor its archive against the upstream, neither live nor from
/// the cache. An upstream that answered for a package the hosted one
/// already published would be an impersonation.
///
/// Cedar decides whether the holder may be **named**: the walk discovers
/// every holder of the account, and a repository the principal cannot read
/// still reserves the package — but the answer never says it exists.
async fn the_hosted_reservation(
    state: &AppState,
    context: &VerifiedContext,
    package: &PackageRef,
) -> Result<Option<Reservation>, Failure> {
    let search = state
        .catalog_search
        .as_ref()
        .ok_or(RawApiError::Unavailable)?;
    let reader = state
        .catalog_reader
        .as_ref()
        .ok_or(RawApiError::Unavailable)?;
    let account = context.account().as_str();
    let repositories = search
        .repositories(account)
        .await
        .map_err(|error| Failure::from(the_publication_error(&error)))?;
    let prefix = package.asset_prefix();
    let mut invisible = false;
    for repository in repositories {
        if repository.format != RepositoryFormat::Apm || repository.mode != RepositoryMode::Hosted {
            continue;
        }
        let known = match reader
            .assets_under(account, &repository.repo_key, &prefix)
            .await
        {
            Ok(known) => known,
            // The catalog denies the listing of a repository the principal
            // cannot read: the holder is invisible, and what it may hold
            // is unknown. The package stays reserved and the answer never
            // says that the repository exists.
            Err(CatalogError::Denied { .. }) => {
                invisible = true;
                continue;
            }
            Err(error) => return Err(Failure::from(the_publication_error(&error))),
        };
        if known.is_empty() {
            continue;
        }
        let readable =
            super::raw_group::can_read(state, context, &repository).map_err(Failure::from)?;
        if !readable {
            invisible = true;
            continue;
        }
        return Ok(Some(Reservation {
            holder: Some(repository.repo_key),
        }));
    }
    Ok(invisible.then_some(Reservation { holder: None }))
}

/// Why nobody served a package, when nobody did.
///
/// The order is the order of the explanations: the reservation that can be
/// named, the namespace rule that denied the members, and only then the
/// absence: a package that nobody holds, a holder the caller cannot read
/// and a holder the trust channel hides answer byte for byte the same
/// verdict.
fn the_unserved(
    group: &RepositoryDescriptor,
    package: &PackageRef,
    composition: &Composition,
) -> Failure {
    if let Some(Reservation {
        holder: Some(holder),
    }) = composition.reserved.as_ref()
    {
        return Failure::the_problem(
            StatusCode::CONFLICT,
            "conflict",
            &format!(
                "the package {} is reserved by the hosted repository {holder}: the group does \
                 not resolve it from its proxy members",
                package.id()
            ),
        );
    }
    if let Some(judgement) = composition.judgement.as_ref()
        && !composition.denied.is_empty()
    {
        return super::raw_group::the_group_reservation_explanation(
            group,
            judgement,
            &composition.denied,
        )
        .into();
    }
    Failure::the_absence()
}

/// The `Digest` header of an archive: `sha-256=` with the base64 of the
/// raw digest bytes, the RFC 3230 form. A hex that does not decode is a
/// digest nobody can carry.
fn the_digest_header(hex: &str) -> Option<String> {
    if !apm::valid_sha256(hex) {
        return None;
    }
    let mut raw = [0u8; 32];
    for (index, pair) in hex.as_bytes().chunks(2).enumerate() {
        let high = match pair[0] {
            byte @ b'0'..=b'9' => byte - b'0',
            byte @ b'a'..=b'f' => byte - b'a' + 10,
            _ => return None,
        };
        let low = match pair[1] {
            byte @ b'0'..=b'9' => byte - b'0',
            byte @ b'a'..=b'f' => byte - b'a' + 10,
            _ => return None,
        };
        raw[index] = (high << 4) | low;
    }
    Some(format!(
        "sha-256={}",
        base64::engine::general_purpose::STANDARD.encode(raw)
    ))
}

/// The validated bytes as a body whose reservation dies with it (HSP-395).
///
/// The lease travels inside the body stream: while the bytes it names are
/// in memory — being written to the client, however long that takes —
/// their reservation is out on the budget, and dropping the body, at
/// completion or at cancellation, returns it. There is no window where
/// the bytes are alive without the budget knowing.
fn the_leased_body<L: crate::upload_budget::TransferLease>(lease: L, bytes: Bytes) -> Body {
    let stream =
        futures_util::stream::try_unfold((Some(lease), Some(bytes)), |(lease, bytes)| async move {
            match bytes {
                Some(bytes) => Ok::<Option<(Bytes, (Option<L>, Option<Bytes>))>, std::io::Error>(
                    Some((bytes, (lease, None))),
                ),
                None => Ok(None),
            }
        });
    Body::from_stream(stream)
}

/// The archive as a streaming body under a live reservation (HSP-395),
/// verified while it streams (HSP-400).
///
/// A previously validated download never materializes the whole archive:
/// the CAS is read in 64 KiB chunks and the in-flight chunk sits on the
/// budget under a reservation that dies with the body. What it now also
/// does is **verify itself**: a running sha-256 rides with the chunks, and
/// the final frame is released only when the running digest matches the
/// one the verdict carries. An object altered after its validation — the
/// corruption a length-only range read cannot see — therefore never
/// arrives as a complete archive: the transfer is cut before its last
/// frame, and the reservation dies with the cut body all the same.
fn the_leased_stream<L: crate::upload_budget::TransferLease>(
    store: Arc<dyn BlobStore>,
    digest: ContentDigest,
    size: u64,
    lease: L,
) -> Body {
    let stream = futures_util::stream::try_unfold(
        (store, digest, size, 0u64, Some(lease), sha2::Sha256::new()),
        |(store, digest, size, offset, lease, mut hasher)| async move {
            if offset >= size {
                return Ok::<
                    Option<(
                        Bytes,
                        (
                            Arc<dyn BlobStore>,
                            ContentDigest,
                            u64,
                            u64,
                            Option<L>,
                            sha2::Sha256,
                        ),
                    )>,
                    std::io::Error,
                >(None);
            }
            let length = THE_CHUNK.min(size - offset);
            let bytes = store
                .read_range(&digest, offset, length)
                .await
                .map_err(|error| std::io::Error::other(error.to_string()))?;
            if bytes.len() as u64 != length {
                return Err(std::io::Error::other(
                    "the store answered a range shorter than the one asked",
                ));
            }
            hasher.update(&bytes);
            // The last frame is the verdict's: it only goes out when the
            // bytes read hash to the digest the validation certified. The
            // hasher is cloned for the check so the stream state keeps
            // carrying it whole until the body dies.
            let final_frame = offset + length >= size;
            if final_frame && crate::resolution::hex_of(&hasher.clone().finalize()) != digest.value
            {
                return Err(std::io::Error::other(
                    "the stored object no longer matches the digest its verdict carries",
                ));
            }
            Ok(Some((
                Bytes::from(bytes),
                (store, digest, size, offset + length, lease, hasher),
            )))
        },
    );
    Body::from_stream(stream)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn content_type_must_be_present_ascii_and_zip_compatible() {
        // Missing Content-Type is refused (415).
        let empty = HeaderMap::new();
        assert!(
            the_wrong_content_type(&empty).is_some(),
            "missing Content-Type must be rejected"
        );

        // Non-ASCII Content-Type is refused.
        let mut non_ascii = HeaderMap::new();
        non_ascii.insert(
            header::CONTENT_TYPE,
            HeaderValue::from_bytes(b"application/\xffzip").expect("raw header"),
        );
        assert!(
            the_wrong_content_type(&non_ascii).is_some(),
            "non-ASCII Content-Type must be rejected"
        );

        // Wrong media type is refused.
        let mut wrong = HeaderMap::new();
        wrong.insert(
            header::CONTENT_TYPE,
            HeaderValue::from_static("application/json"),
        );
        assert!(the_wrong_content_type(&wrong).is_some());

        // Accepted zip content types (with or without parameters) pass.
        for accepted in [
            "application/zip",
            "application/octet-stream",
            "application/x-zip-compressed",
            "application/zip; charset=binary",
        ] {
            let mut headers = HeaderMap::new();
            headers.insert(header::CONTENT_TYPE, HeaderValue::from_static(accepted));
            assert!(
                the_wrong_content_type(&headers).is_none(),
                "{accepted} should be accepted"
            );
        }
    }

    #[tokio::test]
    async fn budget_refusals_answer_problem_json_413_and_503_with_retry_after() {
        let exceeds = Failure::from(UploadBudgetRefusal::ExceedsBudget).into_response();
        assert_eq!(exceeds.status(), StatusCode::PAYLOAD_TOO_LARGE);
        assert_eq!(
            exceeds
                .headers()
                .get(header::CONTENT_TYPE)
                .and_then(|v| v.to_str().ok()),
            Some("application/problem+json")
        );

        let saturated = Failure::from(UploadBudgetRefusal::Saturated {
            retry_after_secs: 7,
        })
        .into_response();
        assert_eq!(saturated.status(), StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(
            saturated
                .headers()
                .get(header::RETRY_AFTER)
                .and_then(|v| v.to_str().ok()),
            Some("7")
        );
        assert_eq!(
            saturated
                .headers()
                .get(header::CONTENT_TYPE)
                .and_then(|v| v.to_str().ok()),
            Some("application/problem+json")
        );
    }

    #[tokio::test]
    async fn chunked_body_exceeding_limit_answers_413_and_client_io_error_answers_400() {
        use crate::upload_budget::UploadBudgetLimits;
        use std::time::Duration;

        let budget = UploadBudget::new(UploadBudgetLimits {
            max_metadata_bytes: 1024,
            max_payload_bytes: 1024,
            max_in_flight_bytes: 2048,
            max_concurrent_uploads: 2,
            acquire_timeout: Duration::from_millis(50),
            retry_after_secs: 1,
        });
        let chunked_headers = HeaderMap::new(); // No Content-Length header

        // 1. Chunked body exceeding `archive_limit` (1024) answers 413 problem+json.
        let chunks = vec![
            Ok::<Bytes, std::io::Error>(Bytes::from(vec![b'a'; 600])),
            Ok(Bytes::from(vec![b'b'; 600])),
        ];
        let body = Body::from_stream(futures_util::stream::iter(chunks));
        let err = read_archive_body(&budget, 1024, &chunked_headers, body)
            .await
            .expect_err("chunked body over archive_limit must be rejected");
        let resp = err.into_response();
        assert_eq!(resp.status(), StatusCode::PAYLOAD_TOO_LARGE);
        assert_eq!(
            resp.headers()
                .get(header::CONTENT_TYPE)
                .and_then(|v| v.to_str().ok()),
            Some("application/problem+json")
        );
        assert_eq!(budget.available_bytes(), 2048, "lease released on 413");
        assert_eq!(budget.available_slots(), 2, "slot released on 413");

        // 2. Chunked body exceeding budget `max_in_flight_bytes` (when archive_limit > budget)
        //    also answers 413 problem+json (`UploadBudgetRefusal::ExceedsBudget`).
        let chunks = vec![
            Ok::<Bytes, std::io::Error>(Bytes::from(vec![b'c'; 1500])),
            Ok(Bytes::from(vec![b'd'; 1000])),
        ];
        let body = Body::from_stream(futures_util::stream::iter(chunks));
        let err = read_archive_body(&budget, 4096, &chunked_headers, body)
            .await
            .expect_err("chunked body over budget must be rejected");
        let resp = err.into_response();
        assert_eq!(resp.status(), StatusCode::PAYLOAD_TOO_LARGE);
        assert_eq!(budget.available_bytes(), 2048);

        // 3. Client disconnect / transport I/O error mid-stream answers 400
        //    Bad Request — NEVER 413 Payload Too Large.
        let failing_chunks = vec![
            Ok::<Bytes, std::io::Error>(Bytes::from(vec![b'e'; 100])),
            Err(std::io::Error::new(
                std::io::ErrorKind::ConnectionReset,
                "peer disconnected",
            )),
        ];
        let body = Body::from_stream(futures_util::stream::iter(failing_chunks));
        let err = read_archive_body(&budget, 1024, &chunked_headers, body)
            .await
            .expect_err("client I/O error must fail");
        let resp = err.into_response();
        assert_eq!(
            resp.status(),
            StatusCode::BAD_REQUEST,
            "client I/O error must answer 400, not 413"
        );
        let body = axum::body::to_bytes(resp.into_body(), 4096)
            .await
            .expect("problem body");
        let problem: Value = serde_json::from_slice(&body).expect("problem json");
        assert_eq!(problem["title"], "bad request");
        assert_eq!(
            budget.available_bytes(),
            2048,
            "lease released on I/O error"
        );
    }
}

/// HSP-388 (REV-03): the memory and CPU budget of the APM verification.
///
/// The deterministic seams of this cell, all of them real code paths:
/// - a counting content store measures how many times the ZIP is fully
///   materialized from the CAS,
/// - a stub provenance ledger keeps the proxy plane honest without a graph,
/// - an in-process upstream speaks the dialect on an ephemeral port,
/// - the budget is the real [`UploadBudget`], and the cancellation case uses
///   the exact verification seam of the hosted publish.
#[cfg(test)]
mod rev03 {
    use super::*;

    use std::collections::HashMap;
    use std::sync::{Arc, Mutex};

    use async_trait::async_trait;
    use axum::Router;
    use axum::routing::get;
    use chrono::Utc;
    use hodei_catalog::{
        CatalogError, DigestScope, ProvenanceLedger, ProvenanceReceipt, RepositoryConfig,
    };
    use hodei_evidence::ContentDigest;
    use hodei_hub::blob::{BlobError, BlobStore, BlobWriteSession, FileBlobStore};
    use kernel::Hrn;
    use serde_json::json;

    use crate::proxy::ProxyPlane;
    use crate::proxy::egress::{AllowedHost, EgressPolicy};
    use crate::proxy::fetch::{FetchLimits, ProxyFetcher};
    use crate::quota::QuotaLimits;
    use crate::upload_budget::test_support::UploadTestHarness;
    use crate::upload_budget::{UploadBudget, UploadBudgetLimits};

    /// The identity every case resolves.
    const THE_PACKAGE: (&str, &str) = ("acme", "web-skills");
    const THE_VERSION: &str = "1.0.0";
    const THE_VERSIONS_PATH: &str = "/v1/packages/acme/web-skills/versions";
    const THE_DOWNLOAD_PATH: &str = "/v1/packages/acme/web-skills/versions/1.0.0/download";

    /// Valid `SKILL.md` frontmatter, the same fixture the proxy IT uses.
    const VALID_SKILL_DOC: &[u8] = b"---\nname: hello\ndescription: says hello\n---\n\n# hello\n";

    fn the_manifest() -> String {
        format!(
            "name: {}/{}\nversion: {THE_VERSION}\ndescription: a skill package of the suite\n",
            THE_PACKAGE.0, THE_PACKAGE.1
        )
    }

    fn with_entry(writer: &mut zip::ZipWriter<std::io::Cursor<Vec<u8>>>, path: &str, body: &[u8]) {
        let options = zip::write::SimpleFileOptions::default()
            .compression_method(zip::CompressionMethod::Stored);
        writer.start_file(path.to_string(), options).expect("entry");
        std::io::Write::write_all(writer, body).expect("body");
    }

    /// A valid package: `apm.yml` at the root and one Agent Skill.
    fn a_package() -> Vec<u8> {
        let mut writer = zip::ZipWriter::new(std::io::Cursor::new(Vec::new()));
        with_entry(&mut writer, "apm.yml", the_manifest().as_bytes());
        with_entry(&mut writer, ".apm/skills/hello/SKILL.md", VALID_SKILL_DOC);
        with_entry(&mut writer, "README.md", b"# web-skills\n");
        writer.finish().expect("the zip").into_inner()
    }

    /// The same valid package carrying a payload of `payload_len` stored
    /// (uncompressed) bytes, the shape of a real 50 MiB skill bundle for
    /// the measurement of the reaudit scenario (HSP-395).
    fn a_package_with_payload(payload_len: usize) -> Vec<u8> {
        let mut writer = zip::ZipWriter::new(std::io::Cursor::new(Vec::new()));
        with_entry(&mut writer, "apm.yml", the_manifest().as_bytes());
        with_entry(&mut writer, ".apm/skills/hello/SKILL.md", VALID_SKILL_DOC);
        with_entry(&mut writer, "README.md", b"# web-skills\n");
        let payload = vec![b'0'; payload_len];
        with_entry(&mut writer, ".apm/skills/hello/PAYLOAD.bin", &payload);
        writer.finish().expect("the zip").into_inner()
    }

    fn sha256_hex(bytes: &[u8]) -> String {
        use sha2::Digest as _;
        format!("{:x}", sha2::Sha256::digest(bytes))
    }

    /// The arrival gate of a simultaneous burst (HSP-395): every full read
    /// of the archive parks while the gate is closed, until the whole
    /// burst has arrived or until the gate's bounded patience runs out.
    /// The patience exists for the singleflight, which has **one** reader
    /// only: a gate that waited forever for arrivals that will never come
    /// would hang the green run.
    struct ArrivalGate {
        parked: std::sync::atomic::AtomicUsize,
        needed: usize,
    }

    impl ArrivalGate {
        fn for_burst(needed: usize) -> Arc<Self> {
            Arc::new(Self {
                parked: std::sync::atomic::AtomicUsize::new(0),
                needed,
            })
        }

        /// One full read arriving at the gate. With the whole burst here,
        /// nobody parks: every reader is already past its verdict check,
        /// which is exactly the interleaving the burst test claims.
        async fn the_arrival(&self) {
            use std::sync::atomic::Ordering;
            let arrived = self.parked.fetch_add(1, Ordering::SeqCst) + 1;
            if arrived >= self.needed {
                return;
            }
            let mut yields = 0;
            while self.parked.load(Ordering::SeqCst) < self.needed && yields < 8_000 {
                tokio::task::yield_now().await;
                yields += 1;
            }
        }
    }

    /// The CAS decorated with the counter of full reads per digest. Every
    /// materialization of the archive into RAM is counted: the red test
    /// measures exactly what the audit measured by hand.
    ///
    /// HSP-411 adds the two counters of the read session: the range reads
    /// per digest (one per 64 KiB fragment is the per-fragment loop) and
    /// the native read sessions per digest (one per strict read).
    struct CountingStore {
        inner: FileBlobStore,
        reads: Mutex<HashMap<String, usize>>,
        ranges: Mutex<HashMap<String, usize>>,
        sessions: Mutex<HashMap<String, usize>>,
        gate: Option<Arc<ArrivalGate>>,
    }

    impl CountingStore {
        fn new(inner: FileBlobStore) -> Self {
            Self {
                inner,
                reads: Mutex::new(HashMap::new()),
                ranges: Mutex::new(HashMap::new()),
                sessions: Mutex::new(HashMap::new()),
                gate: None,
            }
        }

        fn gated(inner: FileBlobStore, gate: Arc<ArrivalGate>) -> Self {
            Self {
                gate: Some(gate),
                ..Self::new(inner)
            }
        }

        fn reads_of(&self, digest: &str) -> usize {
            self.reads.lock().unwrap().get(digest).copied().unwrap_or(0)
        }

        /// The range reads the source received for a digest.
        fn the_ranges_of(&self, digest: &str) -> usize {
            self.ranges
                .lock()
                .unwrap()
                .get(digest)
                .copied()
                .unwrap_or(0)
        }

        /// The native read sessions the source opened for a digest.
        fn the_sessions_of(&self, digest: &str) -> usize {
            self.sessions
                .lock()
                .unwrap()
                .get(digest)
                .copied()
                .unwrap_or(0)
        }

        fn the_ranges(&self, digest: &ContentDigest) -> usize {
            self.the_ranges_of(&digest.value)
        }

        fn the_sessions(&self, digest: &ContentDigest) -> usize {
            self.the_sessions_of(&digest.value)
        }
    }

    fn the_count(store: &Arc<CountingStore>, digest: &ContentDigest) -> usize {
        store.reads_of(&digest.value)
    }

    #[async_trait]
    impl BlobStore for CountingStore {
        async fn put(&self, bytes: &[u8]) -> Result<ContentDigest, BlobError> {
            self.inner.put(bytes).await
        }

        async fn get(&self, digest: &ContentDigest) -> Result<Vec<u8>, BlobError> {
            *self
                .reads
                .lock()
                .unwrap()
                .entry(digest.value.clone())
                .or_insert(0) += 1;
            if let Some(gate) = &self.gate {
                gate.the_arrival().await;
            }
            self.inner.get(digest).await
        }

        async fn exists(&self, digest: &ContentDigest) -> Result<bool, BlobError> {
            self.inner.exists(digest).await
        }

        async fn begin(&self) -> Result<Box<dyn BlobWriteSession>, BlobError> {
            self.inner.begin().await
        }

        async fn get_with(
            &self,
            digest: &ContentDigest,
            policy: hodei_hub::blob::ReadPolicy,
        ) -> Result<Vec<u8>, BlobError> {
            *self
                .reads
                .lock()
                .unwrap()
                .entry(digest.value.clone())
                .or_insert(0) += 1;
            self.inner.get_with(digest, policy).await
        }

        async fn length(&self, digest: &ContentDigest) -> Result<u64, BlobError> {
            self.inner.length(digest).await
        }

        async fn read_range(
            &self,
            digest: &ContentDigest,
            offset: u64,
            length: u64,
        ) -> Result<Vec<u8>, BlobError> {
            *self
                .ranges
                .lock()
                .unwrap()
                .entry(digest.value.clone())
                .or_insert(0) += 1;
            self.inner.read_range(digest, offset, length).await
        }

        async fn open_read(
            &self,
            digest: &ContentDigest,
            request: hodei_hub::blob::ReadRequest,
        ) -> Result<Box<dyn hodei_hub::blob::BlobReadSession>, BlobError> {
            *self
                .sessions
                .lock()
                .unwrap()
                .entry(digest.value.clone())
                .or_insert(0) += 1;
            self.inner.open_read(digest, request).await
        }

        async fn verify(&self, digest: &ContentDigest) -> Result<(), BlobError> {
            self.inner.verify(digest).await
        }
    }

    /// The provenance ledger the plane records into: receipts are out of
    /// scope here, the cell measures reads and budget, not receipts.
    struct StubLedger;

    #[async_trait]
    impl ProvenanceLedger for StubLedger {
        async fn record(&self, _receipt: &ProvenanceReceipt) -> Result<(), CatalogError> {
            Ok(())
        }

        async fn receipts_of(
            &self,
            _account: &str,
            _repository: &str,
            _asset_path: &str,
        ) -> Result<Vec<ProvenanceReceipt>, CatalogError> {
            Ok(Vec::new())
        }
    }

    /// The upstream fixture: the dialect on an ephemeral port, the same two
    /// documents every time — the versions document and the archive.
    struct UpstreamFixture {
        base: String,
        port: u16,
        _server: tokio::task::JoinHandle<()>,
    }

    async fn start_upstream(versions_document: Vec<u8>, zip: Vec<u8>) -> UpstreamFixture {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("the upstream binds");
        let port = listener.local_addr().expect("local addr").port();
        let app = Router::new()
            .route(
                THE_VERSIONS_PATH,
                get(move || {
                    let document = versions_document.clone();
                    async move {
                        (
                            axum::http::StatusCode::OK,
                            [("content-type", "application/json")],
                            document,
                        )
                    }
                }),
            )
            .route(
                THE_DOWNLOAD_PATH,
                get(move || {
                    let archive = zip.clone();
                    async move {
                        (
                            axum::http::StatusCode::OK,
                            [("content-type", "application/zip")],
                            archive,
                        )
                    }
                }),
            );
        let server = tokio::spawn(async move {
            axum::serve(listener, app)
                .await
                .expect("the upstream serves");
        });
        UpstreamFixture {
            base: format!("http://127.0.0.1:{port}"),
            port,
            _server: server,
        }
    }

    /// The proxy repository descriptor the handler is called with: the same
    /// configuration the proxy IT posts, byte for byte.
    fn the_proxy_descriptor(base: &str) -> hodei_catalog::RepositoryDescriptor {
        let now = Utc::now();
        hodei_catalog::RepositoryDescriptor {
            repo_key: "mirror".to_string(),
            account: "acme".to_string(),
            hrn: Hrn::from_string("hrn:hodei:artifacts:eu:acme:repository/mirror")
                .expect("valid hrn"),
            format: hodei_catalog::RepositoryFormat::Apm,
            mode: hodei_catalog::RepositoryMode::Proxy,
            config: RepositoryConfig {
                version: 1,
                digest_scope: DigestScope::Global,
                config_settings: json!({
                    "proxy": {
                        "upstream": {
                            "id": "apm-upstream",
                            "url": base,
                            "scopes": ["v1/packages/"],
                        },
                        "cache": {
                            "metadata_paths": ["versions"],
                            "ttl": { "metadata_secs": 0, "content_secs": 0 },
                            "stale_if_error_secs": 3600,
                        },
                    },
                }),
            },
            created_at: now,
            updated_at: now,
        }
    }

    /// A budget the archive fits in comfortably.
    fn the_roomy_limits() -> UploadBudgetLimits {
        UploadBudgetLimits {
            max_metadata_bytes: 256 * 1024,
            max_payload_bytes: 32 * 1024 * 1024,
            max_in_flight_bytes: 32 * 1024 * 1024,
            max_concurrent_uploads: 4,
            acquire_timeout: std::time::Duration::from_secs(2),
            retry_after_secs: 1,
        }
    }

    /// Everything one proxy case needs.
    struct ProxyFixture {
        state: crate::app_state::AppState,
        repository: hodei_catalog::RepositoryDescriptor,
        context: hodei_authz::VerifiedContext,
        package: PackageRef,
        entry: VersionEntry,
        zip_digest: ContentDigest,
        counting: Arc<CountingStore>,
        _harness: UploadTestHarness,
        _upstream: UpstreamFixture,
        _cas: tempfile::TempDir,
    }

    impl ProxyFixture {
        fn zip_reads(&self) -> usize {
            the_count(&self.counting, &self.zip_digest)
        }
    }

    async fn the_proxy_fixture(limits: UploadBudgetLimits) -> ProxyFixture {
        the_gated_proxy_fixture(limits, None).await
    }

    /// The fixture with an arrival gate on the CAS full reads, for the
    /// bursts of simultaneous first GETs (HSP-395).
    async fn the_gated_proxy_fixture(
        limits: UploadBudgetLimits,
        gate: Option<Arc<ArrivalGate>>,
    ) -> ProxyFixture {
        the_zip_proxy_fixture(limits, gate, a_package()).await
    }

    /// The fixture serving `zip` as the upstream's archive, for the
    /// measurement of a real-size scenario (HSP-395).
    async fn the_zip_proxy_fixture(
        limits: UploadBudgetLimits,
        gate: Option<Arc<ArrivalGate>>,
        zip: Vec<u8>,
    ) -> ProxyFixture {
        let zip_hex = sha256_hex(&zip);
        let zip_len = zip.len() as u64;
        let versions_document = serde_json::to_vec(&json!({
            "package": format!("{}/{}", THE_PACKAGE.0, THE_PACKAGE.1),
            "versions": [{
                "version": THE_VERSION,
                "digest": format!("sha256:{zip_hex}"),
                "published_at": "2026-12-01T00:00:00Z",
                "size_bytes": zip_len,
            }],
        }))
        .expect("the versions document");
        let upstream = start_upstream(versions_document, zip).await;

        // The counting CAS has a temp dir of its own: the harness's own
        // store stays wired but unused, the state serves and fetches
        // through the counting decorator only.
        let cas_dir = tempfile::tempdir().expect("the counting cas dir");
        let counting = Arc::new(match gate {
            Some(gate) => CountingStore::gated(
                FileBlobStore::new(cas_dir.path().join("cas")).expect("the cas store"),
                gate,
            ),
            None => CountingStore::new(
                FileBlobStore::new(cas_dir.path().join("cas")).expect("the cas store"),
            ),
        });
        let plane = {
            let policy = EgressPolicy::new(vec![AllowedHost {
                host: "127.0.0.1".to_string(),
                port: Some(upstream.port),
                allow_private: true,
                allow_http: true,
            }])
            .expect("the egress policy holds");
            let fetcher = ProxyFetcher::new(policy, FetchLimits::default(), 4);
            Arc::new(ProxyPlane::new(fetcher, Arc::new(StubLedger)))
        };
        let counting_for_state = Arc::clone(&counting) as Arc<dyn BlobStore>;
        let harness = UploadTestHarness::new_wired(
            hodei_catalog::RepositoryFormat::Apm,
            "mirror",
            json!({}),
            limits,
            QuotaLimits::default(),
            move |state| {
                state
                    .with_content_store(counting_for_state)
                    .with_proxy_plane(plane)
            },
        );
        let state = harness.state.clone();

        let context = {
            let mut headers = HeaderMap::new();
            headers.insert(
                header::AUTHORIZATION,
                HeaderValue::from_static("Bearer rev03"),
            );
            the_context(&state, &headers)
                .await
                .expect("verified context")
        };

        let repository = the_proxy_descriptor(&upstream.base);
        let package = PackageRef {
            owner: THE_PACKAGE.0.to_string(),
            name: THE_PACKAGE.1.to_string(),
        };
        let entry = VersionEntry {
            version: THE_VERSION.to_string(),
            digest_hex: zip_hex.clone(),
            published_at: "2026-12-01T00:00:00Z".to_string(),
            size_bytes: zip_len,
        };
        let zip_digest = ContentDigest::sha256(zip_hex.clone());
        ProxyFixture {
            state,
            repository,
            context,
            package,
            entry,
            zip_digest,
            counting,
            _harness: harness,
            _upstream: upstream,
            _cas: cas_dir,
        }
    }

    /// The answer the proxy archive machinery gives, whatever its verdict:
    /// an `Ok` response or the failure mapped the way the surface maps it.
    async fn the_proxy_answer(fixture: &ProxyFixture, head: bool) -> axum::response::Response {
        match the_proxy_archive_of(
            &fixture.state,
            &fixture.context,
            &fixture.repository,
            &fixture.package,
            &fixture.entry,
            head,
            "rev03",
        )
        .await
        {
            Ok(response) => response,
            Err(failure) => failure.into_response(),
        }
    }

    /// REV-03 AC#2/AC#3, read counter, tightened by HSP-395: one GET
    /// validates once and serves the very bytes it validated; a HEAD right
    /// after answers from the verdict without re-reading nor
    /// re-decompressing; a second GET — a previously validated download —
    /// streams the body in chunks, without materializing the archive at
    /// all. The red run of this cell (commit `0cb137b`, over `41304d5`)
    /// measured five materializations of the archive; REV-03 brought the
    /// first GET to one; HSP-395 brings the second GET to zero full reads.
    #[tokio::test]
    async fn the_proxy_reads_the_zip_once_a_head_answers_from_the_verdict_and_a_get_streams_the_body_only()
     {
        let fixture = the_proxy_fixture(the_roomy_limits()).await;

        // The first GET: the archive is fetched, validated and served.
        let first = the_proxy_answer(&fixture, false).await;
        assert_eq!(first.status(), StatusCode::OK, "the first GET serves");
        let after_first = fixture.zip_reads();
        assert_eq!(
            after_first, 1,
            "the GET materializes the archive once: the read that validates \
             is the read that serves (it was twice before REV-03)"
        );

        // The HEAD right after: the verdict the GET left must answer it.
        let head = the_proxy_answer(&fixture, true).await;
        assert_eq!(head.status(), StatusCode::OK, "the HEAD answers");
        let after_head = fixture.zip_reads();
        assert_eq!(
            after_head, 1,
            "the HEAD answers from the verdict of the same digest, validator \
             and identity, without re-reading nor re-decompressing (it \
             re-validated from zero before REV-03)"
        );

        // The second GET: the verdict holds, the body streams — never the
        // whole archive in memory (HSP-395).
        let second = the_proxy_answer(&fixture, false).await;
        assert_eq!(second.status(), StatusCode::OK, "the second GET serves");
        let total = fixture.zip_reads();
        assert_eq!(
            total, 1,
            "the previously validated download streams its body without a \
             full read (it materialized the archive once more before \
             HSP-395, without a reservation)"
        );
    }

    /// HSP-395 ROJO (AC#3): N simultaneous first GETs of the same
    /// unvalidated ZIP fire N structural validations — one per consumer —
    /// where the budget's contract wants ONE for the whole burst.
    ///
    /// The interleaving is deterministic, no luck involved: the CAS full
    /// reads park on an arrival gate until the whole burst has arrived,
    /// so every consumer is already past its verdict check when the
    /// first one reads. Under that gate every full materialization of
    /// the archive in the burst is a structural validation — the read
    /// that validates is the one that serves, and nobody answered from a
    /// recorded verdict yet.
    ///
    /// After the singleflight by `ValidationKey` the same burst must
    /// materialize the archive exactly once: one consumer leads the
    /// validation, the rest follow its settled verdict and stream the
    /// body without a full read.
    #[tokio::test]
    async fn simultaneous_first_gets_of_the_same_zip_fire_one_validation_for_all_not_one_each() {
        let burst = 4; // the roomy budget's own concurrency
        let gate = ArrivalGate::for_burst(burst);
        let fixture = the_gated_proxy_fixture(the_roomy_limits(), Some(gate)).await;

        let futures: Vec<_> = (0..burst)
            .map(|_| the_proxy_answer(&fixture, false))
            .collect();
        let answers = futures_util::future::join_all(futures).await;
        for answer in &answers {
            assert_eq!(
                answer.status(),
                StatusCode::OK,
                "every consumer of the burst is served"
            );
        }
        assert_eq!(
            fixture.zip_reads(),
            1,
            "the burst put ONE structural validation in flight: N \
             materializations are N validations, one per consumer (the \
             pre-singleflight behavior this red test pins down)"
        );
    }

    /// HSP-395 ROJO (AC#1, the prior-verdict branch): a download whose
    /// validation is already recorded acquires NO reservation and serves
    /// the whole archive materialized in memory: with the budget drained
    /// to zero available bytes, the download still passes where it must
    /// fail by the quota.
    ///
    /// After the fix the same download must refuse (`503`, its own
    /// `Retry-After`) without reading: the bytes a previously validated
    /// download holds in flight sit on the budget like the bytes of any
    /// other body.
    #[tokio::test]
    async fn the_prior_verdict_download_passes_with_whole_bytes_where_the_drained_budget_must_refuse()
     {
        let fixture = the_proxy_fixture(the_roomy_limits()).await;
        // The verdict exists: these exact bytes were validated once, for
        // this validator and this identity.
        fixture
            .state
            .upload_budget
            .record_validation(crate::upload_budget::ValidationKey {
                digest: fixture.entry.digest_hex.clone(),
                validator: apm::VALIDATOR_VERSION.to_string(),
                identity: format!("{}@{}", fixture.package.id(), THE_VERSION),
            });
        // The budget is drained to zero available bytes: nothing else
        // fits in the deployment while the drain is held.
        let drained = fixture
            .state
            .upload_budget
            .acquire(fixture.state.upload_budget.max_in_flight_bytes())
            .await
            .expect("the drain holds the whole budget");

        let answer = the_proxy_answer(&fixture, false).await;
        assert_eq!(
            answer.status(),
            StatusCode::SERVICE_UNAVAILABLE,
            "with the budget drained the download must fail by the quota, \
             never pass with whole bytes held without a reservation"
        );
        assert_eq!(
            fixture.zip_reads(),
            0,
            "the refusal does not materialize the archive"
        );
        drop(drained);
    }

    /// HSP-395 AC#1, the validation branch: the bytes a GET validated stay
    /// with the lease that names them for the whole life of the body —
    /// while the response holds the archive un-consumed, the reservation
    /// is out on the budget; the body's death returns it. Before the fix
    /// the lease died inside the handler and the bytes were served
    /// unreserved.
    #[tokio::test]
    async fn the_served_validated_bytes_hold_their_reservation_until_the_body_dies() {
        let whole = the_roomy_limits().max_in_flight_bytes;
        let fixture = the_proxy_fixture(the_roomy_limits()).await;

        let answer = the_proxy_answer(&fixture, false).await;
        assert_eq!(answer.status(), StatusCode::OK, "the GET serves");
        assert_eq!(
            whole - fixture.state.upload_budget.available_bytes(),
            fixture.entry.size_bytes as usize,
            "the reservation lives while the body holds the bytes it names"
        );

        // The body dies: the lease dies with it, synchronously.
        drop(answer);
        assert_eq!(
            fixture.state.upload_budget.available_bytes(),
            whole,
            "the budget is whole again once the body is gone"
        );
    }

    /// HSP-395 AC#1+#2, the prior-verdict branch: a previously validated
    /// download streams in chunks — no full read of the archive — under a
    /// live chunk reservation that dies with the body, and the streamed
    /// bytes are exactly the validated archive: the integrity of the
    /// recovery holds without materializing (the digest the verdict
    /// carries is the digest the client receives).
    #[tokio::test]
    async fn the_prior_validated_download_streams_under_a_live_reservation_and_keeps_the_digest() {
        let whole = the_roomy_limits().max_in_flight_bytes;
        let fixture = the_proxy_fixture(the_roomy_limits()).await;
        // The verdict exists: the archive was validated once.
        fixture
            .state
            .upload_budget
            .record_validation(crate::upload_budget::ValidationKey {
                digest: fixture.entry.digest_hex.clone(),
                validator: apm::VALIDATOR_VERSION.to_string(),
                identity: format!("{}@{}", fixture.package.id(), THE_VERSION),
            });

        let answer = the_proxy_answer(&fixture, false).await;
        assert_eq!(answer.status(), StatusCode::OK, "the download serves");
        assert_eq!(
            fixture.zip_reads(),
            0,
            "the download streams without materializing the archive"
        );
        // The in-flight chunk sits on the budget while the body lives.
        let chunk = (THE_CHUNK as usize)
            .min(fixture.entry.size_bytes as usize)
            .max(1);
        assert_eq!(
            whole - fixture.state.upload_budget.available_bytes(),
            chunk,
            "the streaming download holds its chunk reservation while the \
             body lives"
        );

        // The streamed bytes are the validated archive: the integrity of
        // the recovery, demonstrated without materializing on the server.
        let body = axum::body::to_bytes(answer.into_body(), 1024 * 1024)
            .await
            .expect("the streamed body");
        assert_eq!(
            sha256_hex(&body),
            fixture.entry.digest_hex,
            "the streamed bytes hash to the digest the verdict carries"
        );
        assert_eq!(
            fixture.state.upload_budget.available_bytes(),
            whole,
            "the budget is whole again once the body is gone"
        );
    }

    /// ROJO of HSP-411, the counter: a previously validated download reads
    /// the object the store holds NOW in ONE native read session -- one
    /// verifying read on the small route, one session on the spool route.
    /// Before the adoption the download streams `read_range` fragments of
    /// 64 KiB: a range used as streaming is one ask to the source per
    /// fragment, the HEAD+GET loop the common verified reader removes.
    ///
    /// The archive carries 2 MiB of payload: past the 64 KiB chunk the
    /// loop is countable, and past the verified small ceiling (1 MiB) the
    /// adoption must take the spool's native session.
    #[tokio::test]
    async fn the_prior_verdict_download_reads_the_object_in_one_native_session() {
        let zip = a_package_with_payload(2 * 1024 * 1024);
        let fixture = the_zip_proxy_fixture(the_roomy_limits(), None, zip.clone()).await;
        // The verdict exists: the archive was validated once.
        fixture
            .state
            .upload_budget
            .record_validation(crate::upload_budget::ValidationKey {
                digest: fixture.entry.digest_hex.clone(),
                validator: apm::VALIDATOR_VERSION.to_string(),
                identity: format!("{}@{}", fixture.package.id(), THE_VERSION),
            });

        let answer = the_proxy_answer(&fixture, false).await;
        assert_eq!(answer.status(), StatusCode::OK, "the download serves");
        let body = axum::body::to_bytes(answer.into_body(), 8 * 1024 * 1024)
            .await
            .expect("the streamed body");
        assert_eq!(
            sha256_hex(&body),
            fixture.entry.digest_hex,
            "the served bytes are the archive"
        );
        assert_eq!(
            fixture.counting.the_ranges(&fixture.zip_digest),
            0,
            "the download carved {} ranges from the source: a range used \
             as streaming is one ask per 64 KiB fragment",
            fixture.counting.the_ranges(&fixture.zip_digest)
        );
        assert_eq!(
            fixture.counting.the_sessions(&fixture.zip_digest),
            1,
            "the download opened {} native read sessions: one strict read \
             is one native session",
            fixture.counting.the_sessions(&fixture.zip_digest)
        );
    }

    /// HSP-400 (LST-01) AC#1, the prior-verdict branch: a verdict recorded
    /// for the exact bytes must never serve an object the store no longer
    /// holds intact. The store object is altered **after** the verdict,
    /// preserving its length — the corruption `read_range` cannot see, and
    /// the one the streaming path delivered whole before this task.
    ///
    /// The HEAD contract stays as it is: existence and length answered from
    /// the verdict, without reading nor decompressing a byte (HSP-400).
    ///
    /// ROJO at `95faab9`: the GET answers `200` and the whole altered
    /// archive goes out as if it were the validated one.
    #[tokio::test]
    async fn a_prior_verdict_never_serves_a_store_object_altered_after_the_verdict() {
        let fixture = the_proxy_fixture(the_roomy_limits()).await;
        // The verdict exists: these exact bytes were validated once, for
        // this validator and this identity.
        fixture
            .state
            .upload_budget
            .record_validation(crate::upload_budget::ValidationKey {
                digest: fixture.entry.digest_hex.clone(),
                validator: apm::VALIDATOR_VERSION.to_string(),
                identity: format!("{}@{}", fixture.package.id(), THE_VERSION),
            });

        // The HEAD answers from the verdict: existence and length, without
        // reading the archive.
        let head = the_proxy_answer(&fixture, true).await;
        assert_eq!(head.status(), StatusCode::OK, "the HEAD answers");
        assert_eq!(
            fixture.zip_reads(),
            0,
            "the HEAD answers without reading the archive"
        );

        // The store object is altered after the verdict, preserving its
        // length: the corruption a length-only range read cannot see.
        let blob_path = fixture.counting.inner.the_path_of(&fixture.zip_digest);
        let mut stored = std::fs::read(&blob_path).expect("the cached archive blob");
        assert_eq!(
            stored.len() as u64,
            fixture.entry.size_bytes,
            "the fixture holds the archive the verdict names"
        );
        let mid = stored.len() / 2;
        stored[mid] ^= 0xff;
        std::fs::write(&blob_path, &stored).expect("the tamper");

        // The GET starts: the transfer is opened.
        let answer = the_proxy_answer(&fixture, false).await;
        assert_eq!(answer.status(), StatusCode::OK, "the transfer starts");

        // The altered bytes never arrive as a complete archive: the
        // transfer is cut before its last frame.
        let collected = axum::body::to_bytes(answer.into_body(), 8 * 1024 * 1024).await;
        assert!(
            collected.is_err(),
            "HSP-400 AC#1: the altered object was delivered whole as the \
             validated archive ({} bytes out)",
            collected.map(|bytes| bytes.len()).unwrap_or_default()
        );

        // The HEAD contract is untouched by the corruption behind it.
        let head_after = the_proxy_answer(&fixture, true).await;
        assert_eq!(
            head_after.status(),
            StatusCode::OK,
            "the HEAD keeps its existence and length contract"
        );
    }

    /// REV-03 AC#2, size before materializing: an archive the budget cannot
    /// ever hold is refused before one byte of it is read from the CAS.
    /// The red run of this cell (commit `0cb137b`, over `41304d5`) served a
    /// `200` with two reads: the proxy path ignored the budget entirely.
    #[tokio::test]
    async fn the_proxy_refuses_an_archive_the_budget_cannot_hold_without_reading_it() {
        let tight = UploadBudgetLimits {
            max_metadata_bytes: 256,
            max_payload_bytes: 64,
            max_in_flight_bytes: 64,
            max_concurrent_uploads: 1,
            acquire_timeout: std::time::Duration::ZERO,
            retry_after_secs: 1,
        };
        let fixture = the_proxy_fixture(tight).await;

        let answer = the_proxy_answer(&fixture, false).await;
        assert_eq!(
            answer.status(),
            StatusCode::PAYLOAD_TOO_LARGE,
            "an archive bigger than the whole in-flight budget is a 413"
        );
        assert_eq!(
            fixture.zip_reads(),
            0,
            "the refusal happens before one byte is read (two reads and a \
             full decompression happened before REV-03)"
        );
    }

    /// REV-03 AC#2, concurrency: while the budget's slots are held by
    /// validations in flight, another validation saturates and answers
    /// `503` with `Retry-After`, without reading the archive. The red run
    /// of this cell (commit `0cb137b`, over `41304d5`) served the archive
    /// whatever the budget was doing.
    #[tokio::test]
    async fn the_proxy_serves_503_without_reading_when_the_validation_budget_is_saturated() {
        let limits = UploadBudgetLimits {
            max_metadata_bytes: 256 * 1024,
            max_payload_bytes: 32 * 1024 * 1024,
            max_in_flight_bytes: 32 * 1024 * 1024,
            max_concurrent_uploads: 1,
            acquire_timeout: std::time::Duration::ZERO,
            retry_after_secs: 7,
        };
        let fixture = the_proxy_fixture(limits).await;

        // One validation is in flight: the budget's only slot is held.
        let in_flight = fixture
            .state
            .upload_budget
            .acquire(fixture.entry.size_bytes as usize)
            .await
            .expect("the in-flight validation holds the slot");

        let answer = the_proxy_answer(&fixture, false).await;
        assert_eq!(
            answer.status(),
            StatusCode::SERVICE_UNAVAILABLE,
            "a saturated validation budget answers 503"
        );
        assert_eq!(
            answer
                .headers()
                .get(header::RETRY_AFTER)
                .and_then(|value| value.to_str().ok()),
            Some("7"),
            "the saturation carries its Retry-After"
        );
        assert_eq!(
            fixture.zip_reads(),
            0,
            "the saturated request does not materialize the archive"
        );
        drop(in_flight);
    }

    /// REV-03 AC#3, the trust gate stays per request: on the trusted
    /// channel, a digest without an active grant is hidden **before** the
    /// budget or the verdict registry are consulted — the verdict can never
    /// serve what the channel hides. A missing ledger fails closed.
    #[tokio::test]
    async fn the_trusted_channel_hides_the_digest_before_any_verdict_or_read() {
        let fixture = the_proxy_fixture(the_roomy_limits()).await;
        // The trusted channel: `trust.serve` is not `open`.
        let mut trusted = fixture.repository.clone();
        trusted.config.config_settings["trust"] = serde_json::json!({ "serve": "trusted" });

        let answer = match the_proxy_archive_of(
            &fixture.state,
            &fixture.context,
            &trusted,
            &fixture.package,
            &fixture.entry,
            false,
            "rev03",
        )
        .await
        {
            Ok(response) => response,
            Err(failure) => failure.into_response(),
        };
        assert_eq!(
            answer.status(),
            StatusCode::SERVICE_UNAVAILABLE,
            "a trusted channel without a ledger fails closed (Unavailable), \
             never serves from a verdict"
        );
        assert_eq!(
            fixture.zip_reads(),
            0,
            "nothing is read, validated or served for a digest the channel \
             does not admit"
        );
    }

    /// REV-03 AC#1, the hosted cancellation case, on the real seam: the
    /// body is buffered under the lease, the verification runs on a
    /// `spawn_blocking` worker, and the request is cancelled while the
    /// worker holds the archive. The reservation must live as long as the
    /// bytes it reserves do.
    ///
    /// The barriers are deterministic channels, not sleeps: the case waits
    /// for the worker to start, detaches the awaiting future the way a
    /// cancelled request dies, observes the budget, and only then lets the
    /// worker finish.
    #[tokio::test]
    async fn a_cancelled_publish_keeps_the_reservation_held_until_the_worker_finishes() {
        use std::sync::mpsc;

        let limits = UploadBudgetLimits {
            max_metadata_bytes: 256 * 1024,
            max_payload_bytes: 32 * 1024 * 1024,
            max_in_flight_bytes: 1024 * 1024,
            max_concurrent_uploads: 1,
            acquire_timeout: std::time::Duration::from_secs(2),
            retry_after_secs: 1,
        };
        let budget = UploadBudget::new(limits);
        let archive = Bytes::from(a_package());
        let body = Body::from(archive.clone());
        let mut headers = HeaderMap::new();
        headers.insert(
            header::CONTENT_LENGTH,
            HeaderValue::from_str(&archive.len().to_string()).expect("a content length"),
        );

        // The exact buffering seam of the hosted publish.
        let (bytes, lease) = read_archive_body(&budget, archive.len(), &headers, body)
            .await
            .expect("the body is buffered under the lease");
        assert_eq!(bytes.len(), archive.len());

        // The exact verification seam of the hosted publish as it stands
        // now: the lease travels with the worker, not with the request.
        let bytes_for_verify = bytes.clone();
        let package = PackageRef {
            owner: THE_PACKAGE.0.to_string(),
            name: THE_PACKAGE.1.to_string(),
        };
        let (started_tx, started_rx) = mpsc::channel::<()>();
        let (gate_tx, gate_rx) = mpsc::channel::<()>();
        let verification = tokio::spawn(crate::upload_budget::with_lease_on_worker(
            lease,
            bytes_for_verify,
            move |buffer: &Bytes| {
                started_tx.send(()).expect("the worker announces itself");
                // The deterministic barrier: the worker is alive and holds
                // the archive until the test releases it.
                let _open = gate_rx.recv();
                apm::verify_package(buffer, &package, THE_VERSION).is_ok()
            },
        ));
        // The helper runs inside a spawned task: it must be polled for the
        // blocking worker to even start, so the wait yields instead of
        // blocking the executor.
        loop {
            match started_rx.try_recv() {
                Ok(()) => break,
                Err(mpsc::TryRecvError::Empty) => tokio::task::yield_now().await,
                Err(mpsc::TryRecvError::Disconnected) => {
                    panic!("the verification worker died before starting")
                }
            }
        }

        // The request is cancelled: its future detaches and dies. The lease
        // is inside the worker now, so the budget stays held: the permits
        // `read_archive_body` reserved (the archive's own length) are still
        // out.
        drop(verification);

        let reserved = 1024 * 1024 - archive.len();
        assert_eq!(
            budget.available_bytes(),
            reserved,
            "HSP-388 REV-03: the reservation must live while the worker \
             holds the reserved bytes, cancellation or not"
        );

        // The worker finishes; with it the lease and the bytes die. From
        // here on the budget is free again. The wait is a bounded yield
        // loop, not a sleep: the release is the synchronous tail of the
        // blocking task.
        drop(gate_tx);
        let mut yields = 0;
        while budget.available_bytes() != 1024 * 1024 && yields < 10_000 {
            tokio::task::yield_now().await;
            yields += 1;
        }
        assert_eq!(
            budget.available_bytes(),
            1024 * 1024,
            "the budget is whole again once the worker is gone"
        );
    }

    /// The representative case of the measurement (HSP-388): repeated
    /// archive serves through the proxy, the load a build cache produces.
    /// Run explicitly with `--ignored` before and after the change, on the
    /// same process harness, and record the numbers in the evidence of the
    /// SHA under measurement.
    #[tokio::test]
    #[ignore = "HSP-388 measurement: run explicitly before and after the change"]
    async fn the_measurement_of_repeated_proxy_serves_reports_rss_and_cpu() {
        let fixture = the_proxy_fixture(the_roomy_limits()).await;
        let serves = 25;
        let before = self_samples();
        for _ in 0..serves {
            let answer = the_proxy_answer(&fixture, false).await;
            assert_eq!(answer.status(), StatusCode::OK);
        }
        let after = self_samples();
        eprintln!(
            "HSP-388-MEASUREMENT serves={serves} rss_before_kib={} rss_after_kib={} rss_delta_kib={} cpu_ticks_delta={} (utime+stime, {} Hz)",
            before.0,
            after.0,
            after.0.saturating_sub(before.0),
            after.1.saturating_sub(before.1),
            clock_ticks_per_second(),
        );
    }

    /// The scenario of the reaudit (HSP-395), now measured: thirty
    /// downloads of a 50 MiB archive through the proxy, the load a build
    /// cache produces at real size. The first GET validates; the other
    /// twenty-nine answer from the recorded verdict. Run explicitly with
    /// `--ignored` before and after the change, on the same process
    /// harness, and record the numbers in the evidence of the SHA under
    /// measurement.
    #[tokio::test]
    #[ignore = "HSP-395 measurement: run explicitly before and after the change"]
    async fn the_measurement_of_thirty_fifty_mib_downloads_reports_rss_and_cpu() {
        // The dialect's own archive cap is exactly 50 MiB: the payload
        // leaves room for the manifest entries so the archive sits just
        // under it, the biggest bundle this dialect serves.
        let payload = 50 * 1024 * 1024 - 4096;
        let wide = UploadBudgetLimits {
            max_metadata_bytes: 256 * 1024,
            max_payload_bytes: 64 * 1024 * 1024,
            max_in_flight_bytes: 64 * 1024 * 1024,
            max_concurrent_uploads: 4,
            acquire_timeout: std::time::Duration::from_secs(5),
            retry_after_secs: 1,
        };
        let fixture = the_zip_proxy_fixture(wide, None, a_package_with_payload(payload)).await;
        let serves = 30;
        let before = self_samples();
        for _ in 0..serves {
            let answer = the_proxy_answer(&fixture, false).await;
            assert_eq!(answer.status(), StatusCode::OK);
        }
        let after = self_samples();
        eprintln!(
            "HSP-395-MEASUREMENT serves={serves} archive_bytes={} archive_mib={:.2} full_reads={} \
             rss_before_kib={} rss_after_kib={} rss_delta_kib={} cpu_ticks_delta={} \
             (utime+stime, {} Hz)",
            fixture.entry.size_bytes,
            fixture.entry.size_bytes as f64 / (1024.0 * 1024.0),
            fixture.zip_reads(),
            before.0,
            after.0,
            after.0.saturating_sub(before.0),
            after.1.saturating_sub(before.1),
            clock_ticks_per_second(),
        );
    }

    fn self_samples() -> (u64, u64) {
        let rss_kib = std::fs::read_to_string("/proc/self/status")
            .ok()
            .and_then(|status| {
                status.lines().find_map(|line| {
                    line.strip_prefix("VmRSS:")
                        .and_then(|value| value.trim().strip_suffix(" kB"))
                        .and_then(|value| value.trim().parse::<u64>().ok())
                })
            })
            .expect("this measurement reads /proc/self/status on Linux");
        let cpu_ticks = std::fs::read_to_string("/proc/self/stat")
            .ok()
            .and_then(|stat| {
                // Fields 14 (utime) and 15 (stime), after the comm field,
                // which may carry spaces and is parenthesized.
                let after_comm = stat.rsplit_once(')').map(|(_, rest)| rest)?;
                let fields: Vec<&str> = after_comm.split_whitespace().collect();
                let utime: u64 = fields[11].parse().ok()?;
                let stime: u64 = fields[12].parse().ok()?;
                Some(utime + stime)
            })
            .expect("this measurement reads /proc/self/stat on Linux");
        (rss_kib, cpu_ticks)
    }

    fn clock_ticks_per_second() -> u64 {
        // `sysconf(_SC_CLK_TCK)` is 100 on every Linux this workspace runs
        // on; the value travels in the evidence line so the reader can tell.
        100
    }
}

/// HSP-400 (LST-01): strict integrity of the downloads that were already
/// validated.
///
/// The corruption this cell reproduces is **after** the validation: an
/// object the store no longer holds intact, altered preserving its length.
/// The fixture is the real surface over the real harness — the archive is
/// published through the dialect's `PUT` (validated fail-closed), and the
/// tamper touches the blob file under the CAS store, the way a disk fault
/// or an out-of-band write would.
#[cfg(test)]
mod hsp400 {
    use super::*;

    use axum::Router;
    use tower::ServiceExt;

    use crate::quota::QuotaLimits;
    use crate::upload_budget::UploadBudgetLimits;
    use crate::upload_budget::test_support::UploadTestHarness;

    /// The identity every case publishes and asks for.
    const THE_REPO: &str = "hosted";
    const THE_OWNER: &str = "acme";
    const THE_NAME: &str = "web-skills";
    const THE_VERSION: &str = "1.0.0";
    const THE_DOWNLOAD: &str = "/apm/hosted/v1/packages/acme/web-skills/versions/1.0.0/download";
    const THE_PUBLISH: &str = "/apm/hosted/v1/packages/acme/web-skills/versions/1.0.0";

    /// Valid `SKILL.md` frontmatter, the same fixture the proxy IT uses.
    const VALID_SKILL_DOC: &[u8] = b"---\nname: hello\ndescription: says hello\n---\n\n# hello\n";

    fn the_manifest() -> String {
        format!(
            "name: {THE_OWNER}/{THE_NAME}\nversion: {THE_VERSION}\ndescription: a skill package of the suite\n"
        )
    }

    fn with_entry(writer: &mut zip::ZipWriter<std::io::Cursor<Vec<u8>>>, path: &str, body: &[u8]) {
        let options = zip::write::SimpleFileOptions::default()
            .compression_method(zip::CompressionMethod::Stored);
        writer.start_file(path.to_string(), options).expect("entry");
        std::io::Write::write_all(writer, body).expect("body");
    }

    /// A valid package: `apm.yml` at the root and one Agent Skill.
    fn a_package() -> Vec<u8> {
        let mut writer = zip::ZipWriter::new(std::io::Cursor::new(Vec::new()));
        with_entry(&mut writer, "apm.yml", the_manifest().as_bytes());
        with_entry(&mut writer, ".apm/skills/hello/SKILL.md", VALID_SKILL_DOC);
        with_entry(&mut writer, "README.md", b"# web-skills\n");
        writer.finish().expect("the zip").into_inner()
    }

    fn sha256_hex(bytes: &[u8]) -> String {
        format!("{:x}", sha2::Sha256::digest(bytes))
    }

    /// A budget the archive fits in comfortably.
    fn the_roomy_limits() -> UploadBudgetLimits {
        UploadBudgetLimits {
            max_metadata_bytes: 256 * 1024,
            max_payload_bytes: 32 * 1024 * 1024,
            max_in_flight_bytes: 32 * 1024 * 1024,
            max_concurrent_uploads: 4,
            acquire_timeout: std::time::Duration::from_secs(2),
            retry_after_secs: 1,
        }
    }

    fn apm_request(
        method: Method,
        uri: &'static str,
        body: Option<Vec<u8>>,
    ) -> axum::http::Request<Body> {
        let builder = axum::http::Request::builder()
            .method(method)
            .uri(uri)
            .header(
                header::AUTHORIZATION,
                HeaderValue::from_static("Bearer hsp400"),
            );
        match body {
            Some(bytes) => {
                let length = bytes.len().to_string();
                builder
                    .header(
                        header::CONTENT_TYPE,
                        HeaderValue::from_static("application/zip"),
                    )
                    .header(
                        header::CONTENT_LENGTH,
                        HeaderValue::from_str(&length).expect("length"),
                    )
                    .body(Body::from(bytes))
                    .expect("the request builds")
            }
            None => builder.body(Body::empty()).expect("the request builds"),
        }
    }

    async fn the_answer(
        router: &Router,
        method: Method,
        uri: &'static str,
        body: Option<Vec<u8>>,
    ) -> axum::response::Response {
        router
            .clone()
            .oneshot(apm_request(method, uri, body))
            .await
            .expect("the surface answers")
    }

    /// The hosted fixture: the harness's own catalog and CAS, the archive
    /// published through the surface itself (validated fail-closed by the
    /// dialect before any byte is committed).
    async fn the_hosted_fixture() -> (UploadTestHarness, Vec<u8>, String) {
        let harness = UploadTestHarness::new(
            hodei_catalog::RepositoryFormat::Apm,
            THE_REPO,
            json!({}),
            the_roomy_limits(),
            QuotaLimits::default(),
        );
        let zip = a_package();
        let published =
            the_answer(&harness.router, Method::PUT, THE_PUBLISH, Some(zip.clone())).await;
        assert_eq!(
            published.status(),
            StatusCode::CREATED,
            "the fixture publishes the valid archive"
        );
        let digest_hex = sha256_hex(&zip);
        (harness, zip, digest_hex)
    }

    /// HSP-400 (LST-01) AC#1: an object that was validated — the publish
    /// validated these bytes fail-closed — and is later altered in the
    /// store, preserving its length, is never delivered as an intact ZIP
    /// on a later GET.
    ///
    /// The HEAD contract stays as it is: existence and length, without
    /// reading nor decompressing the archive behind it (HSP-400).
    ///
    /// ROJO at `95faab9`: the hot path streams `read_range` chunks, which
    /// only validate length, so the altered bytes go out whole with the
    /// `Digest` and `ETag` of the archive they are not.
    #[tokio::test]
    async fn a_hosted_archive_altered_after_its_validation_is_never_served_as_an_intact_zip() {
        let (harness, zip, digest_hex) = the_hosted_fixture().await;

        // The first GET serves the bytes the digest names.
        let first = the_answer(&harness.router, Method::GET, THE_DOWNLOAD, None).await;
        assert_eq!(first.status(), StatusCode::OK, "the intact archive serves");
        let served = axum::body::to_bytes(first.into_body(), 1024 * 1024)
            .await
            .expect("the intact body");
        assert_eq!(served.as_ref(), zip.as_slice(), "the bytes are the archive");

        // The store object is altered after the validation, preserving its
        // length: the corruption a length-only range read cannot see.
        let digest = ContentDigest::sha256(digest_hex.clone());
        let blob_path = harness.store.the_path_of(&digest);
        let mut stored = std::fs::read(&blob_path).expect("the published blob");
        assert_eq!(stored, zip, "the blob holds the published archive");
        let mid = stored.len() / 2;
        stored[mid] ^= 0xff;
        std::fs::write(&blob_path, &stored).expect("the tamper");

        // A later GET must not deliver the altered object as the archive.
        let second = the_answer(&harness.router, Method::GET, THE_DOWNLOAD, None).await;
        assert!(
            !second.status().is_success(),
            "HSP-400 AC#1: the altered archive was delivered as an intact \
             ZIP ({}, with the Digest of bytes it is not)",
            second.status()
        );

        // The HEAD keeps its contract: existence and length, without
        // decompressing a ZIP it did not read.
        let head = the_answer(&harness.router, Method::HEAD, THE_DOWNLOAD, None).await;
        assert_eq!(
            head.status(),
            StatusCode::OK,
            "the HEAD keeps its existence and length contract"
        );
        let head_body = axum::body::to_bytes(head.into_body(), 64)
            .await
            .expect("the head body");
        assert!(head_body.is_empty(), "the HEAD carries no bytes to verify");
    }
}
