//! The **apm** surface: the APM Registry HTTP API v1 dialect
//! (`apm-registry`, **experimental**) over a **hosted** Hodei repository.
//!
//! Lives at `/apm/{repository}/...` and speaks the wire the Microsoft
//! `apm` client speaks, fixed by the APM Registry HTTP API v1 reference:
//! the route table, the percent-encoded `{owner}/{repo}` identity and the
//! versions document are those of `hodei_catalog::apm` (pure), and here
//! there are only effects.
//!
//! 1. `GET /v1/packages/{owner}/{repo}/versions`: the versions document.
//!    The `digest` of every version is the sha256 the CAS guarantees when
//!    serving, and the `size_bytes` the catalog asset declares.
//! 2. `GET`/`HEAD /v1/packages/{owner}/{repo}/versions/{version}/download`:
//!    the package ZIP, **streamed** from the CAS in chunks, without a full
//!    buffer in memory. The `Digest` header (RFC 3230) and the `ETag`
//!    carry the same sha256, and the bytes that come out are the bytes the
//!    digest names: integrity is guaranteed by the server's CAS
//!    (connection with HSP-105), which does not deliver bytes that are not
//!    its digest.
//!
//! The surface is **read-only**: the dialect's publish (`PUT`) is not
//! served in this release, and the content enters through operator
//! seeding, exactly like the `hf` hub dialect. A repository of the format
//! is operator-seeded and its creation is refused, and no modality is
//! declarable yet: the native `apm` client has not run against this
//! surface, so the accreditation is protocol-level only (the cases of
//! `hsp371_apm_hosted_it` are the observation source). Until the hosted
//! cell is accredited, the capabilities endpoint says `apm-registry` as
//! what is **experimental**, not as what is declarable.
//!
//! Authentication is the registry's, mapped to the dialect: the client
//! carries its token as `Authorization: Bearer <token>`, and the errors
//! travel as RFC 7807 (`application/problem+json`), as the v1 reference
//! fixes. Per-account scoping is the registry's, not the format's.

use axum::{
    body::{Body, Bytes},
    extract::{OriginalUri, State},
    http::{HeaderMap, HeaderValue, Method, StatusCode, header},
    response::{IntoResponse, Response},
};
use base64::Engine as _;
use hodei_authz::{Credentials, VerifiedContext, verify_principal};
use hodei_catalog::{
    AssetRecord, RepositoryDescriptor, RepositoryFormat, RepositoryMode,
    apm::{self, PackageRef, Route, VersionEntry},
};
use hodei_evidence::domain::content::ContentDigest;
use hodei_hub::BlobStore;
use serde_json::{Value, json};
use std::sync::Arc;

use super::raw::{
    RawApiError, Resolved, apply_cache_headers, apply_common_headers, the_admission_error,
    the_catalog, the_content_store, the_decision, the_publication_error, the_repository_in,
    the_resolved_asset,
};
use crate::app_state::AppState;
use crate::handlers::{bearer_token, correlation_id};

/// The chunk the CAS delivers per read: the same size the other
/// dialects stream with, and the one that keeps the server's RSS
/// bounded while the client writes the archive to disk.
const THE_CHUNK: u64 = 64 * 1024;

/// What happens to a request that cannot be served.
#[derive(Debug)]
pub enum Failure {
    /// An error from the shared surface.
    Raw(RawApiError),
    /// A status, a problem `title` and a `detail`.
    Problem(StatusCode, &'static str, String),
}

impl From<RawApiError> for Failure {
    fn from(error: RawApiError) -> Self {
        Self::Raw(error)
    }
}

impl IntoResponse for Failure {
    fn into_response(self) -> Response {
        let (status, title, detail) = match self {
            Self::Raw(error) => {
                let (status, message) = error.the_verdict();
                (status, the_title_of(status), message)
            }
            Self::Problem(status, title, detail) => (status, title, detail),
        };
        // The dialect carries its errors as RFC 7807: `title` and `status`
        // are the required members, and the reason is the `detail`.
        let body = json!({ "title": title, "status": status.as_u16(), "detail": detail });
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
        response
    }
}

/// The `title` of a problem: what kind of failure it is, in the one
/// word a client needs to tell it apart from the others.
fn the_title_of(status: StatusCode) -> &'static str {
    match status {
        StatusCode::UNAUTHORIZED => "unauthenticated",
        StatusCode::FORBIDDEN => "forbidden",
        StatusCode::NOT_FOUND => "not found",
        StatusCode::METHOD_NOT_ALLOWED => "method not allowed",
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
) -> Result<Response, Failure> {
    let correlation = correlation_id(&headers, &state.identity);
    let (repository_key, rest) = the_split(&uri)?;
    let Some(route) = apm::parse(&rest) else {
        return Err(Failure::the_absence());
    };

    let context = the_context(&state, &headers).await?;
    // The publish of the dialect is refused for what it is — a write on a
    // surface that declares none in this release — and said with its own
    // answer: a client that runs `apm publish` against this registry is
    // told the route exists and is not served, before anything is looked
    // up, because the refusal is a property of the surface and not of the
    // repository it names.
    let reading = method == Method::GET || method == Method::HEAD;
    let publish = matches!(route, Route::Publish(_, _));
    if publish || !reading {
        return Err(Failure::the_problem(
            StatusCode::METHOD_NOT_ALLOWED,
            "method not allowed",
            "the publish of the apm dialect is not served in this release: the surface is \
             read-only and the content enters through operator seeding",
        ));
    }
    let repository =
        the_repository_in(&state, &context, &repository_key, &[RepositoryFormat::Apm]).await?;
    // The mode served is hosted: the dialect's proxy and group are
    // behaviors this release has not verified against the native client,
    // and they are not declared.
    if repository.mode != RepositoryMode::Hosted {
        return Err(Failure::the_absence());
    }
    the_decision(
        &state,
        &context,
        crate::actions::download_asset(),
        &repository,
    )?;
    match route {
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
        // The grammar names the publish route; the arm exists so the match
        // stays total, and it is unreachable: the refusal above answered it.
        Route::Publish(_, _) => Err(Failure::the_problem(
            StatusCode::METHOD_NOT_ALLOWED,
            "method not allowed",
            "the publish of the apm dialect is not served in this release: the surface is \
             read-only and the content enters through operator seeding",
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
    let records = assets_under(state, context, repository, &package.asset_prefix()).await?;
    let mut versions: Vec<VersionEntry> = records
        .iter()
        .filter_map(|record| {
            let version = PackageRef::the_version_of(&record.asset_path, &package.asset_prefix())?;
            Some((version, record))
        })
        .filter(|(_, record)| apm::valid_sha256(&record.digest.value))
        .map(|(version, record)| VersionEntry {
            version,
            digest_hex: record.digest.value.clone(),
            published_at: apm::the_timestamp(record.updated_at),
            size_bytes: record.size_bytes,
        })
        .collect();
    versions.sort_by(|left, right| left.version.cmp(&right.version));
    let document = apm::versions_document(package, &versions);
    Ok(json_response(StatusCode::OK, &document, correlation))
}

/// The package ZIP of a version, served from the CAS.
///
/// The content is **streamed**: the CAS is read in 64 KiB chunks and each
/// chunk goes out as is, without a full buffer in memory. The declared
/// length is that of the catalog asset, the same one the
/// `Content-Length` announces to the client; a chunk that does not arrive
/// is a transport error, not short content. The `Digest` (RFC 3230) and
/// the `ETag` carry the archive's sha256 — the one the versions document
/// names, and the one the client verifies the download against.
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
        Body::empty()
    } else {
        let store = Arc::clone(the_content_store(state)?);
        let digest = asset.digest.clone();
        the_streamed_body(store, digest, length)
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

/// The listing under a prefix, in the principal's account.
async fn assets_under(
    state: &AppState,
    context: &VerifiedContext,
    repository: &RepositoryDescriptor,
    prefix: &str,
) -> Result<Vec<AssetRecord>, Failure> {
    let (reader, _) = the_catalog(state)?;
    // A scan stops at the segment boundary: `c` must not match `c2`.
    let prefix = if prefix.ends_with('/') {
        prefix.to_string()
    } else {
        format!("{prefix}/")
    };
    let records = reader
        .assets_under(context.account().as_str(), &repository.repo_key, &prefix)
        .await
        .map_err(|error| Failure::from(the_publication_error(&error)))?;
    // A listing exposes digests and existence: what the channel does not
    // admit is not in it.
    super::raw::the_admitted(state, context.account().as_str(), repository, records)
        .await
        .map_err(Failure::from)
}

/// The archive bytes as a streaming body: CAS chunks that
/// go out as they arrive.
fn the_streamed_body(store: Arc<dyn BlobStore>, digest: ContentDigest, size: u64) -> Body {
    let stream = futures_util::stream::try_unfold(
        (store, digest, size, 0u64),
        |(store, digest, size, offset)| async move {
            if offset >= size {
                return Ok::<
                    Option<(Bytes, (Arc<dyn BlobStore>, ContentDigest, u64, u64))>,
                    std::io::Error,
                >(None);
            }
            let length = THE_CHUNK.min(size - offset);
            let bytes = store
                .read_range(&digest, offset, length)
                .await
                .map_err(|error| std::io::Error::other(error.to_string()))?;
            Ok(Some((
                Bytes::from(bytes),
                (store, digest, size, offset + length),
            )))
        },
    );
    Body::from_stream(stream)
}
