//! The **hf** surface: the read dialect of the Hugging Face Hub
//! (`hf download` of `huggingface_hub` 1.x, which speaks httpx) over a
//! **hosted** Hodei repository.
//!
//! Lives at `/hf/{repository}/...` and speaks the dialect fixed by the
//! client, verified in the HSP-169 spike against huggingface.co and
//! against a local fixture (FMT-07 of `uat/UAT-FORMATS.md`): the route table,
//! the JSON revision document and the resolve headers are
//! those served by `hodei_catalog::hf` (pure), and here there are only effects.
//!
//! The client flow is that of the classic hub:
//!
//! 1. `GET /api/models/{repo_id}/revision/{rev}`: the revision
//!    document; the document's `sha` is the commit the client later uses
//!    in the resolves.
//! 2. `HEAD /{repo_id}/resolve/{rev}/{rfilename}`: a `302` with
//!    `X-Repo-Commit`, `X-Linked-Etag` (the sha256), `X-Linked-Size` and a
//!    **relative** `Location` (a path, without scheme or host) to the
//!    blob. The client only follows relative redirects.
//! 3. `HEAD`/`GET {Location}`: the metadata is read from the final response and
//!    the bytes are **streamed**, in CAS chunks, without a full buffer
//!    in memory: a model's weights are the typical large
//!    artifact.
//!
//! The blob's identity is its sha256: it is the etag the client uses to
//! name its cache and the digest the CAS guarantees when serving. The
//! classic client ONLY verifies the size --it does not check the sha256 declared in
//! `X-Linked-Etag`--: integrity is guaranteed by the server's CAS
//! (connection with HSP-105), which does not deliver bytes that are not
//! its digest.
//!
//! The server does not announce `X-Xet-*`: the client falls back to the classic
//! HTTP route, the dialect this release serves (a decision from the spike
//! fixture, documented). Writing is not declared: the classic upload and
//! xet are out of scope, and content enters through the hub's seeding.
//!
//! # The proxy of models
//!
//! The same dialect is served against an **upstream hub** when the
//! repository is a `proxy`. What changes is where the bytes come from and
//! what a revision means:
//!
//! - The upstream's revisions **move**: `main` is a name that the
//!   upstream republishes. The proxy does not serve a moving name as if
//!   it were fixed: the revision document it serves declares the
//!   **commit** that the upstream resolved the name to, and that commit
//!   is what names the bytes that are cached and served afterwards. A
//!   mutable revision is pinned to a commit.
//! - The upstream identifies its blobs by a git id (a sha1) when the file
//!   is small and by a **sha256** when the file is in LFS. The dialect's
//!   etag is always the sha256 of the bytes the proxy stored, and the
//!   sha256 the upstream declares is used to **check** them before they
//!   are served.
//! - The upstream answers the resolve with a redirection to its CDN. That
//!   redirection is followed **here**, under the egress policy of the
//!   service, and the client never sees it: what the client gets is a
//!   relative path to a blob of this surface.
//!
//! What the proxy does not serve: datasets, spaces, inference, Git, LFS
//! and Xet. It is the read of a model's revision and of its files.
//!
//! Authentication is the hub's, mapped to the dialect: the client carries
//! its token as `Authorization: Bearer <key>`, and the hub verifies the
//! credential as the principal's bearer. Per-account scoping is the
//! hub's, not the format's. The credential of the **upstream** is the
//! one the repository declares, and it travels only to the upstream's
//! origin.

use axum::{
    body::{Body, Bytes},
    extract::{OriginalUri, State},
    http::{HeaderMap, HeaderValue, Method, StatusCode, header},
    response::{IntoResponse, Response},
};
use chrono::{DateTime, Utc};
use hodei_authz::{Credentials, VerifiedContext, verify_principal};
use hodei_catalog::{
    AssetRecord, RepositoryDescriptor, RepositoryFormat, RepositoryMode, UpstreamConfig,
    hf::{self, BlobMeta, ModelRef, Route, UpstreamFile, UpstreamRevision},
};
use hodei_evidence::domain::content::ContentDigest;
use hodei_hub::BlobStore;
use serde_json::{Value, json};
use std::sync::Arc;
use url::Url;

use super::raw::{
    RawApiError, Resolved, apply_cache_headers, apply_common_headers, the_admission_error,
    the_blob_error, the_catalog, the_content_store, the_current_asset, the_decision,
    the_publication_error, the_repository_in, the_resolved_asset,
};
use crate::app_state::AppState;
use crate::handlers::{bearer_token, correlation_id};

/// The chunk the CAS delivers per read: the same size with which
/// the spike fixture served its 256 MiB, and the one that keeps the server's
/// RSS bounded while the client writes to disk.
const THE_CHUNK: u64 = 64 * 1024;

/// What happens to a request that cannot be served.
#[derive(Debug)]
pub enum Failure {
    /// An error from the shared surface.
    Raw(RawApiError),
    /// A status and a reason.
    Plain(StatusCode, String),
}

impl From<RawApiError> for Failure {
    fn from(error: RawApiError) -> Self {
        Self::Raw(error)
    }
}

impl IntoResponse for Failure {
    fn into_response(self) -> Response {
        let (status, message) = match self {
            Self::Raw(error) => error.the_verdict(),
            Self::Plain(status, message) => (status, message),
        };
        // The hub dialect carries its errors as plain JSON: the CLI
        // prints the status and the reason, and there is no protocol shape
        // that the client would turn into anything else.
        let body = json!({ "error": message });
        let mut response = (status, axum::Json(body)).into_response();
        if status == StatusCode::UNAUTHORIZED {
            response
                .headers_mut()
                .insert(header::WWW_AUTHENTICATE, HeaderValue::from_static("Bearer"));
        }
        response
    }
}

impl Failure {
    /// An error with a status and a reason.
    fn the_failure(status: StatusCode, detail: &str) -> Self {
        Self::Plain(status, detail.to_string())
    }

    /// What is not there does not say it once was: a `404` with no explanation of whether it
    /// existed elsewhere.
    fn the_absence() -> Self {
        Self::Raw(RawApiError::NotFound)
    }
}

/// The rest of the path of `/hf/{repository}/{rest}`, undecoded: the
/// protocol grammar rules are the only ones that may look at
/// a `%2f`.
fn the_split(uri: &OriginalUri) -> Result<(String, String), Failure> {
    let rest = uri
        .path()
        .strip_prefix("/hf/")
        .ok_or_else(Failure::the_absence)?;
    let (repository, rest) = rest.split_once('/').ok_or_else(Failure::the_absence)?;
    if !crate::raw::path::valid_repository_name(repository) || rest.is_empty() {
        return Err(Failure::the_absence());
    }
    Ok((repository.to_string(), rest.to_string()))
}

/// Any request to `/hf/{repository}/...`.
pub async fn handle(
    State(state): State<AppState>,
    method: Method,
    uri: OriginalUri,
    headers: HeaderMap,
) -> Result<Response, Failure> {
    let correlation = correlation_id(&headers, &state.identity);
    let (repository_key, rest) = the_split(&uri)?;
    let Some(route) = hf::parse(&rest) else {
        return Err(Failure::the_absence());
    };

    let context = the_context(&state, &headers).await?;
    let repository =
        the_repository_in(&state, &context, &repository_key, &[RepositoryFormat::Hf]).await?;
    let reading = method == Method::GET || method == Method::HEAD;
    if !reading {
        return Err(Failure::the_failure(
            StatusCode::METHOD_NOT_ALLOWED,
            "this hf operation is not supported",
        ));
    }
    the_decision(
        &state,
        &context,
        crate::actions::download_asset(),
        &repository,
    )?;
    // Two modalities, one dialect: the seeded hub reads what the
    // operator seeded, and the proxy reads what the upstream hub
    // declares. The group is not served: composing a resolution across
    // members is not proven.
    match repository.mode {
        RepositoryMode::Hosted => {
            read(
                &state,
                &context,
                &repository,
                &repository_key,
                route,
                method == Method::HEAD,
                headers
                    .get(header::RANGE)
                    .and_then(|value| value.to_str().ok()),
                &correlation,
            )
            .await
        }
        RepositoryMode::Proxy => {
            read_proxy(
                &state,
                &context,
                &repository,
                &repository_key,
                route,
                method == Method::HEAD,
                &headers,
                &correlation,
            )
            .await
        }
        RepositoryMode::Group => Err(Failure::the_absence()),
    }
}

/// The verified principal of the client's credentials.
///
/// The CLI carries the token as `Authorization: Bearer <key>`: the hub
/// verifies the credential as the principal's bearer, and per-account
/// scoping is whatever the token carries. A credential the hub cannot
/// verify is not an identity.
async fn the_context(state: &AppState, headers: &HeaderMap) -> Result<VerifiedContext, Failure> {
    let token = bearer_token(headers).ok_or(Failure::the_failure(
        StatusCode::UNAUTHORIZED,
        "the hf surface needs an API key as a Bearer credential",
    ))?;
    match verify_principal(state.authenticator.as_ref(), &Credentials::bearer(&token)).await {
        Ok(principal) => Ok(VerifiedContext::from_principal(principal)),
        Err(hodei_authz::AuthenticationError::ProviderUnavailable(_)) => {
            Err(RawApiError::Unavailable.into())
        }
        Err(_) => Err(Failure::the_failure(
            StatusCode::UNAUTHORIZED,
            "the credential is not one this hub can verify",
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

/// A read of the surface: the revision document, the `302` of the
/// resolve and the blob bytes.
#[allow(clippy::too_many_arguments)]
async fn read(
    state: &AppState,
    context: &VerifiedContext,
    repository: &RepositoryDescriptor,
    repository_key: &str,
    route: Route,
    head: bool,
    range: Option<&str>,
    correlation: &str,
) -> Result<Response, Failure> {
    match route {
        Route::ApiRevision(model, rev) => {
            let snapshot = the_snapshot(state, context, repository, &model).await?;
            // A revision that is neither the `main` branch nor the snapshot's
            // commit is a revision the hub never got to serve: the
            // catalog keeps the current state, not a branch history.
            if rev != "main" && rev != snapshot.commit {
                return Err(Failure::the_absence());
            }
            let document = hf::revision_document(
                &model,
                &snapshot.commit,
                snapshot.last_modified,
                &snapshot.the_filenames(),
            );
            Ok(json_response(StatusCode::OK, &document, correlation))
        }
        Route::Resolve(model, rev, filename) => {
            let snapshot = the_snapshot(state, context, repository, &model).await?;
            if rev != "main" && rev != snapshot.commit {
                return Err(Failure::the_absence());
            }
            let Some(record) = snapshot.the_record_of(&filename) else {
                return Err(Failure::the_absence());
            };
            let meta = BlobMeta {
                commit: snapshot.commit.clone(),
                sha256: record.digest.value.clone(),
                size: record.size_bytes,
            };
            if head {
                Ok(the_redirect(
                    repository_key,
                    &model,
                    &meta,
                    &filename,
                    correlation,
                ))
            } else {
                // A resolve `GET` delivers the same bytes as the
                // `Location`: the redirect is a way of naming the
                // blob, not a way of changing what is served.
                let asset_path = model.asset_path(&filename);
                the_blob(
                    state,
                    context,
                    repository,
                    &asset_path,
                    &meta,
                    false,
                    range,
                    correlation,
                )
                .await
            }
        }
        Route::Blob(model, digest, filename) => {
            // The path's digest names the content: a URL that
            // nobody built with the sha256 of what is there is a URL that
            // is not served.
            let snapshot = the_snapshot(state, context, repository, &model).await?;
            let Some(record) = snapshot.the_record_of(&filename) else {
                return Err(Failure::the_absence());
            };
            if record.digest.value != digest {
                return Err(Failure::the_absence());
            }
            let meta = BlobMeta {
                commit: snapshot.commit.clone(),
                sha256: record.digest.value.clone(),
                size: record.size_bytes,
            };
            let asset_path = model.asset_path(&filename);
            the_blob(
                state,
                context,
                repository,
                &asset_path,
                &meta,
                head,
                range,
                correlation,
            )
            .await
        }
        // The pinned blob is the shape of a proxy: the seeded hub has
        // no revision that a commit names, and the URL of one is not
        // served here.
        Route::PinnedBlob(..) => Err(Failure::the_absence()),
    }
}

/// The snapshot of a model: the files the catalog holds today.
///
/// The commit is the digest of the listing that forms it: two snapshots with the
/// same content are the same commit, and the commit only changes when
/// the content it declares changes.
struct Snapshot {
    /// The snapshot's model.
    model: ModelRef,
    /// The snapshot's commit.
    commit: String,
    /// The moment the content last moved.
    last_modified: DateTime<Utc>,
    /// The model's catalog assets, exactly as they arrived.
    records: Vec<AssetRecord>,
}

impl Snapshot {
    /// The asset of a snapshot file, if present.
    fn the_record_of(&self, filename: &str) -> Option<&AssetRecord> {
        let prefix = format!("{}/", self.model.asset_prefix());
        self.records
            .iter()
            .find(|record| record.asset_path.strip_prefix(&prefix) == Some(filename))
    }

    /// The `rfilename`s of the snapshot, in the deterministic order of the
    /// listing.
    fn the_filenames(&self) -> Vec<String> {
        let prefix = format!("{}/", self.model.asset_prefix());
        let mut names: Vec<String> = self
            .records
            .iter()
            .filter_map(|record| record.asset_path.strip_prefix(&prefix).map(str::to_string))
            .collect();
        names.sort();
        names
    }
}

/// The snapshot of a model, read from the catalog.
async fn the_snapshot(
    state: &AppState,
    context: &VerifiedContext,
    repository: &RepositoryDescriptor,
    model: &ModelRef,
) -> Result<Snapshot, Failure> {
    let records = assets_under(state, context, repository, &model.asset_prefix()).await?;
    if records.is_empty() {
        return Err(Failure::the_absence());
    }
    let entries: Vec<(&str, &str)> = records
        .iter()
        .filter_map(|record| {
            let prefix = format!("{}/", model.asset_prefix());
            let filename = record.asset_path.strip_prefix(&prefix)?;
            Some((filename, record.digest.value.as_str()))
        })
        .collect();
    let commit = hf::snapshot_commit(&entries);
    let last_modified = records
        .iter()
        .map(|record| record.updated_at)
        .max()
        .unwrap_or_else(Utc::now);
    Ok(Snapshot {
        model: model.clone(),
        commit,
        last_modified,
        records,
    })
}

/// The assets of a model, in the principal's account.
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

/// The resolve `302`: the metadata travels in headers and the `Location`
/// is a relative path to the blob. There is no body: the client only
/// reads headers here.
fn the_redirect(
    repository_key: &str,
    model: &ModelRef,
    meta: &BlobMeta,
    filename: &str,
    correlation: &str,
) -> Response {
    let location =
        hf::the_download_location(&format!("/hf/{repository_key}"), model, meta, filename);
    the_redirect_with(location, meta, correlation)
}

/// The resolve `302` with the `Location` it is given.
fn the_redirect_with(location: String, meta: &BlobMeta, correlation: &str) -> Response {
    let mut response = (StatusCode::FOUND, Body::empty()).into_response();
    for (name, value) in meta.the_linked_headers() {
        if let Ok(value) = HeaderValue::from_str(&value) {
            response
                .headers_mut()
                .insert(header::HeaderName::from_static(name), value);
        }
    }
    if let Ok(value) = HeaderValue::from_str(&location) {
        response.headers_mut().insert(header::LOCATION, value);
    }
    if let Ok(value) = HeaderValue::from_str("0") {
        response.headers_mut().insert(header::CONTENT_LENGTH, value);
    }
    apply_common_headers(&mut response, &meta.sha256, correlation);
    response
}

/// The blob bytes, served from the CAS.
///
/// The content is **streamed**: the CAS is read in 64 KiB chunks and
/// each chunk goes out as is, without a full buffer in memory. The declared
/// length is that of the catalog asset, the same one the
/// `Content-Length` announces to the client; a chunk that does not arrive is a
/// transport error, not short content. A `HEAD` answers the final
/// redirect metadata (the one the client reads) without the bytes.
#[allow(clippy::too_many_arguments)]
async fn the_blob(
    state: &AppState,
    context: &VerifiedContext,
    repository: &RepositoryDescriptor,
    asset_path: &str,
    meta: &BlobMeta,
    head: bool,
    range: Option<&str>,
    correlation: &str,
) -> Result<Response, Failure> {
    let resolved =
        the_resolved_asset(state, context, repository.clone(), asset_path, correlation).await?;
    let Resolved {
        asset,
        served,
        resolved_by: _,
        repository: backing,
    } = resolved;
    // The content served is the one the URL names: the asset's etag and
    // the path's sha256 are the same digest, and if they are not,
    // the URL was for other content that is no longer there.
    if asset.digest.value != meta.sha256 {
        return Err(Failure::the_absence());
    }
    crate::trust::admit(state, context.account().as_str(), &backing, &asset.digest)
        .await
        .map_err(the_admission_error)?;
    the_bytes(state, &asset, meta, head, &served, range, correlation)
}

/// The bytes of a blob, from the CAS.
///
/// The response carries the dialect's metadata (the commit, the etag
/// that is the sha256 of the content and its length), the `ETag` of the
/// classic hub and, when the client asks for a span, the `206` and the
/// `Content-Range` that say which span it is.
fn the_bytes(
    state: &AppState,
    asset: &AssetRecord,
    meta: &BlobMeta,
    head: bool,
    served: &Option<(crate::resolution::CacheStatus, Option<(String, String)>)>,
    range: Option<&str>,
    correlation: &str,
) -> Result<Response, Failure> {
    let length = asset.size_bytes;
    let asked = match crate::raw::range::the_range(range, length) {
        Ok(asked) => asked,
        Err(_) => {
            // A range that cannot be satisfied is answered with the
            // length the content has, and not with a half truth.
            let mut response = (StatusCode::RANGE_NOT_SATISFIABLE, Body::empty()).into_response();
            if let Ok(value) =
                HeaderValue::from_str(&crate::raw::range::the_unsatisfiable_range(length))
            {
                response.headers_mut().insert(header::CONTENT_RANGE, value);
            }
            return Ok(response);
        }
    };
    let (first, last, partial) = match asked {
        crate::raw::range::RangeRequest::Whole => (0, length.saturating_sub(1), false),
        crate::raw::range::RangeRequest::Single { first, last } => (first, last, true),
    };
    let span = if length == 0 { 0 } else { last - first + 1 };
    let body = if head {
        Body::empty()
    } else {
        let store = Arc::clone(the_content_store(state)?);
        let digest = asset.digest.clone();
        the_streamed_body(store, digest, span, first)
    };
    let mut response = if partial {
        (StatusCode::PARTIAL_CONTENT, body).into_response()
    } else {
        (StatusCode::OK, body).into_response()
    };
    response.headers_mut().insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("application/octet-stream"),
    );
    response.headers_mut().insert(
        header::HeaderName::from_static("x-content-type-options"),
        HeaderValue::from_static("nosniff"),
    );
    response.headers_mut().insert(
        header::HeaderName::from_static("accept-ranges"),
        HeaderValue::from_static("bytes"),
    );
    // The dialect metadata: the final `HEAD` of the redirect is where the
    // client reads it, and the `GET` repeats it out of the same honesty.
    for (name, value) in meta.the_linked_headers() {
        if let Ok(value) = HeaderValue::from_str(&value) {
            response
                .headers_mut()
                .insert(header::HeaderName::from_static(name), value);
        }
    }
    apply_cache_headers(&mut response, served);
    let etag = crate::raw::conditional::the_etag(&asset.digest);
    apply_common_headers(&mut response, &etag, correlation);
    // The dialect's `ETag` is the quoted sha256, the form of the classic
    // hub (that of the spike fixture): the hub's conditional etag
    // travels in the `X-Linked-Etag` that is already set.
    if let Ok(value) = HeaderValue::from_str(&format!("\"{}\"", meta.sha256)) {
        response.headers_mut().insert(header::ETAG, value);
    }
    if let Ok(value) = HeaderValue::from_str(&span.to_string()) {
        response.headers_mut().insert(header::CONTENT_LENGTH, value);
    }
    if partial
        && let Ok(value) =
            HeaderValue::from_str(&crate::raw::range::the_content_range(first, last, length))
    {
        response.headers_mut().insert(header::CONTENT_RANGE, value);
    }
    Ok(response)
}

/// The blob bytes as a streaming body: CAS chunks that
/// go out as they arrive.
///
/// `size` is how many bytes are served and `from` is where they start:
/// a range that does not start at the beginning reads its own span and
/// not the one that follows it.
fn the_streamed_body(
    store: Arc<dyn BlobStore>,
    digest: ContentDigest,
    size: u64,
    from: u64,
) -> Body {
    let end = from.saturating_add(size);
    let stream = futures_util::stream::try_unfold(
        (store, digest, end, from),
        |(store, digest, end, offset)| async move {
            if offset >= end {
                return Ok::<
                    Option<(Bytes, (Arc<dyn BlobStore>, ContentDigest, u64, u64))>,
                    std::io::Error,
                >(None);
            }
            let length = THE_CHUNK.min(end - offset);
            let bytes = store
                .read_range(&digest, offset, length)
                .await
                .map_err(|error| std::io::Error::other(error.to_string()))?;
            Ok(Some((
                Bytes::from(bytes),
                (store, digest, end, offset + length),
            )))
        },
    );
    Body::from_stream(stream)
}

// ---------------------------------------------------------------------------
// The proxy of models
// ---------------------------------------------------------------------------

/// The upstream of an hf proxy repository.
///
/// A proxy without an upstream is not a proxy: there is nothing to
/// resolve against, and the answer says so instead of pretending.
fn the_upstream(repository: &RepositoryDescriptor) -> Result<UpstreamConfig, Failure> {
    UpstreamConfig::of(&repository.config)
        .ok()
        .flatten()
        .ok_or_else(|| {
            Failure::the_failure(
                StatusCode::BAD_GATEWAY,
                "this hf proxy declares no upstream to resolve against",
            )
        })
}

/// The URL of a path in the upstream.
///
/// The path is **appended** to the base segment by segment: no path can
/// change the host, the scheme or escape the base.
fn the_upstream_url(upstream: &UpstreamConfig, path: &str) -> Result<Url, Failure> {
    let mut url = upstream.base.clone();
    {
        let mut segments = url.path_segments_mut().map_err(|()| {
            Failure::the_failure(
                StatusCode::BAD_GATEWAY,
                "this hf proxy declares no upstream to resolve against",
            )
        })?;
        // The base ends in `/`: the last empty segment is removed so
        // that the path does not generate a `//`.
        segments.pop_if_empty();
        for segment in path.split('/') {
            if segment.is_empty() || segment == "." || segment == ".." {
                return Err(Failure::the_failure(
                    StatusCode::BAD_GATEWAY,
                    "the upstream has no clean path to address",
                ));
            }
            segments.push(segment);
        }
    }
    Ok(url)
}

/// The URL of the revision document in the upstream.
///
/// The upstream declares the size of the files and their sha256 only
/// when it is asked for them: the document without them says which
/// files exist and nothing about what they are.
fn the_upstream_revision_url(
    upstream: &UpstreamConfig,
    model: &ModelRef,
    rev: &str,
) -> Result<Url, Failure> {
    let mut url = the_upstream_url(upstream, &hf::the_upstream_revision_path(model, rev))?;
    url.set_query(Some("blobs=true"));
    Ok(url)
}

/// The URL of the bytes of a file in the upstream.
///
/// The commit is the one the revision resolved to: the upstream serves
/// a commit, and a commit is the only revision whose bytes do not
/// move.
fn the_upstream_file_url(
    upstream: &UpstreamConfig,
    model: &ModelRef,
    commit: &str,
    filename: &str,
) -> Result<Url, Failure> {
    the_upstream_url(
        upstream,
        &hf::the_upstream_file_path(model, commit, filename),
    )
}

/// The revision of a model, as the upstream declares it.
///
/// The document is resolved through the proxy plane: it is the
/// upstream's, it is kept where the proxy keeps the documents of the
/// dialect, and it is the upstream's own that says which commit the
/// name resolves to.
///
/// A document that is not a revision is not served: what the upstream
/// does not declare is not declared, and a revision that is half
/// declared is not a revision.
async fn the_upstream_revision(
    state: &AppState,
    context: &VerifiedContext,
    repository: &RepositoryDescriptor,
    upstream: &UpstreamConfig,
    model: &ModelRef,
    rev: &str,
    correlation: &str,
) -> Result<UpstreamRevision, Failure> {
    if rev != "main" && !hf::valid_commit(rev) {
        return Err(Failure::the_absence());
    }
    let asset_path = hf::the_revision_asset_path(model, rev);
    let url = the_upstream_revision_url(upstream, model, rev)?;
    let served = crate::resolution::the_proxy_asset_as_verified(
        state,
        context.account().as_str(),
        context.principal().subject().as_str(),
        repository,
        &asset_path,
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
        .map_err(|error| the_blob_error(&error))?;
    let document: Value = serde_json::from_slice(&bytes).map_err(|_| {
        Failure::the_failure(
            StatusCode::BAD_GATEWAY,
            "the upstream did not answer with a revision document",
        )
    })?;
    let revision = hf::read_upstream_revision(&document).ok_or_else(|| {
        Failure::the_failure(
            StatusCode::BAD_GATEWAY,
            "the upstream did not answer with a revision document",
        )
    })?;
    // The document of a commit has to be the document of that commit:
    // an upstream that answers with another one is not answering.
    if rev != "main" && rev != revision.commit {
        return Err(Failure::the_failure(
            StatusCode::BAD_GATEWAY,
            "the upstream did not answer with the revision that was asked for",
        ));
    }
    Ok(revision)
}

/// The bytes of a file of a revision, resolved through the proxy plane.
///
/// The digest the upstream declares is the digest the bytes must have:
/// the file of a commit is immutable, and bytes that are not the ones
/// the upstream declared are neither published nor served.
#[allow(clippy::too_many_arguments)]
async fn the_file(
    state: &AppState,
    context: &VerifiedContext,
    repository: &RepositoryDescriptor,
    upstream: &UpstreamConfig,
    model: &ModelRef,
    commit: &str,
    file: &UpstreamFile,
    correlation: &str,
) -> Result<crate::resolution::ProxyServed, Failure> {
    let asset_path = hf::the_file_asset_path(model, commit, &file.filename);
    let url = the_upstream_file_url(upstream, model, commit, &file.filename)?;
    let served = crate::resolution::the_proxy_asset_as_verified(
        state,
        context.account().as_str(),
        context.principal().subject().as_str(),
        repository,
        &asset_path,
        Some(url),
        Some("application/octet-stream"),
        file.sha256.as_deref(),
        false,
        correlation,
    )
    .await?;
    crate::trust::admit(
        state,
        context.account().as_str(),
        repository,
        &served.asset.digest,
    )
    .await
    .map_err(the_admission_error)?;
    // The size the upstream declared is the size of the content: a file
    // that arrives with other bytes is not the file the revision
    // declared, and it is not served.
    if let Some(size) = file.size
        && served.asset.size_bytes != size
    {
        return Err(Failure::the_failure(
            StatusCode::BAD_GATEWAY,
            "the upstream delivered a file that is not the one the revision declared",
        ));
    }
    Ok(served)
}

/// A read of a **proxy** hf repository.
///
/// The upstream is asked for the very revision the client asked for, and
/// what it answers is what the client reads: the revision document is
/// the upstream's, the commit it declares is the one the bytes are
/// named by, and the sha256 of the file is the one the upstream
/// declared.
///
/// What is **not** the upstream's is the address of the bytes: the
/// redirection of the upstream is followed here, under the egress
/// policy of the service, and the client only ever sees a relative
/// path of this surface.
#[allow(clippy::too_many_arguments)]
async fn read_proxy(
    state: &AppState,
    context: &VerifiedContext,
    repository: &RepositoryDescriptor,
    repository_key: &str,
    route: Route,
    head: bool,
    headers: &HeaderMap,
    correlation: &str,
) -> Result<Response, Failure> {
    let upstream = the_upstream(repository)?;
    let range = headers
        .get(header::RANGE)
        .and_then(|value| value.to_str().ok());
    match route {
        Route::ApiRevision(model, rev) => {
            let plane = state.proxy_plane.as_ref().ok_or_else(|| {
                Failure::the_failure(StatusCode::SERVICE_UNAVAILABLE, "the proxy is unavailable")
            })?;
            let _permit = plane.hf_revisions.try_acquire().map_err(|_| {
                Failure::the_failure(
                    StatusCode::SERVICE_UNAVAILABLE,
                    "revision verification is busy; retry later",
                )
            })?;
            let revision = the_upstream_revision(
                state,
                context,
                repository,
                &upstream,
                &model,
                &rev,
                correlation,
            )
            .await?;
            for file in &revision.files {
                let served = the_file(
                    state,
                    context,
                    repository,
                    &upstream,
                    &model,
                    &revision.commit,
                    file,
                    correlation,
                )
                .await?;
                // Offline resolution already verified this same CAS object in chunks.
                if served.status != crate::resolution::CacheStatus::Offline {
                    crate::resolution::verify_sha256_in_chunks(
                        the_content_store(state)?.as_ref(),
                        &served.asset.digest,
                        served.asset.size_bytes,
                    )
                    .await
                    .map_err(|error| the_blob_error(&error))?;
                }
            }
            // The document declares the **commit** the name resolved
            // to: the client downloads that commit and not a name that
            // moves.
            let document = hf::revision_document(
                &model,
                &revision.commit,
                the_moment(&revision),
                &revision.the_filenames(),
            );
            Ok(json_response(StatusCode::OK, &document, correlation))
        }
        Route::Resolve(model, rev, filename) => {
            let revision = the_upstream_revision(
                state,
                context,
                repository,
                &upstream,
                &model,
                &rev,
                correlation,
            )
            .await?;
            // A revision that is neither the branch nor the commit the
            // upstream resolved it to is a revision the upstream never
            // served.
            if rev != "main" && rev != revision.commit {
                return Err(Failure::the_absence());
            }
            let Some(file) = revision.the_file(&filename) else {
                return Err(Failure::the_absence());
            };
            let served = the_file(
                state,
                context,
                repository,
                &upstream,
                &model,
                &revision.commit,
                file,
                correlation,
            )
            .await?;
            let meta = BlobMeta {
                commit: revision.commit.clone(),
                sha256: served.asset.digest.value.clone(),
                size: served.asset.size_bytes,
            };
            if head {
                Ok(the_pinned_redirect(
                    repository_key,
                    &model,
                    &revision.commit,
                    &meta,
                    &filename,
                    correlation,
                ))
            } else {
                // A resolve `GET` delivers the same bytes as the
                // `Location`: the redirect is a way of naming the blob,
                // not a way of changing what is served.
                let asset_path = hf::the_file_asset_path(&model, &revision.commit, &filename);
                the_proxy_blob(
                    state,
                    context,
                    repository,
                    &asset_path,
                    &revision.commit,
                    &meta.sha256,
                    head,
                    range,
                    correlation,
                )
                .await
            }
        }
        Route::PinnedBlob(model, commit, digest, filename) => {
            // The path's digest names the content: a URL that nobody
            // built with the sha256 of what is there is a URL that is
            // not served.
            let asset_path = hf::the_file_asset_path(&model, &commit, &filename);
            the_proxy_blob(
                state,
                context,
                repository,
                &asset_path,
                &commit,
                &digest,
                head,
                range,
                correlation,
            )
            .await
        }
        // The seeded shape names a blob without a revision: the proxy
        // serves the pinned one, and this is not it.
        Route::Blob(..) => Err(Failure::the_absence()),
    }
}

/// The bytes of a blob that the proxy holds.
///
/// The blob is read from the catalog and from the CAS: the bytes are
/// **ours** by now, and the upstream is not asked for them again.
#[allow(clippy::too_many_arguments)]
async fn the_proxy_blob(
    state: &AppState,
    context: &VerifiedContext,
    repository: &RepositoryDescriptor,
    asset_path: &str,
    commit: &str,
    digest: &str,
    head: bool,
    range: Option<&str>,
    correlation: &str,
) -> Result<Response, Failure> {
    let Some(asset) = the_current_asset(state, context, &repository.repo_key, asset_path).await?
    else {
        return Err(Failure::the_absence());
    };
    if asset.digest.value != digest {
        return Err(Failure::the_absence());
    }
    crate::trust::admit(state, context.account().as_str(), repository, &asset.digest)
        .await
        .map_err(the_admission_error)?;
    // The length is the one of the content that is held: the client
    // reads it in the metadata of the blob and downloads what it says.
    let meta = BlobMeta {
        commit: commit.to_string(),
        sha256: digest.to_string(),
        size: asset.size_bytes,
    };
    the_bytes(state, &asset, &meta, head, &None, range, correlation)
}

/// The resolve `302` of a pinned revision.
///
/// The `Location` is a relative path that names the commit and the
/// digest of the blob: the client follows it here and never sees the
/// address of the upstream.
fn the_pinned_redirect(
    repository_key: &str,
    model: &ModelRef,
    commit: &str,
    meta: &BlobMeta,
    filename: &str,
    correlation: &str,
) -> Response {
    let location = hf::the_pinned_download_location(
        &format!("/hf/{repository_key}"),
        model,
        commit,
        meta,
        filename,
    );
    the_redirect_with(location, meta, correlation)
}

/// The moment the upstream says the revision moved.
fn the_moment(revision: &UpstreamRevision) -> DateTime<Utc> {
    revision
        .last_modified
        .as_deref()
        .and_then(|text| DateTime::parse_from_rfc3339(text).ok())
        .map(|at| at.with_timezone(&Utc))
        .unwrap_or_else(Utc::now)
}
