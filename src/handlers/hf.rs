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
//!    the bytes are served through the verified reader: one native session
//!    verifies the current object against the catalog digest before the first
//!    byte, and large artifacts (a model's weights are the typical case) flow
//!    from its private spool instead of a full in-memory buffer.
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
    http::{HeaderMap, HeaderValue, Method, Request, StatusCode, header},
    response::{IntoResponse, Response},
};
use chrono::{DateTime, Utc};
use hodei_authz::{Credentials, VerifiedContext, verify_principal};
use hodei_catalog::{
    AssetRecord, PackageCoordinates, RepositoryDescriptor, RepositoryFormat, RepositoryMode,
    UpstreamConfig,
    hf::{
        self, BatchObject, BlobMeta, CommittedFile, IngestedFile, IngestedRevision, ModelRef,
        Route, UpstreamFile, UpstreamRevision, WriteRoute,
    },
};
use hodei_evidence::domain::content::ContentDigest;
use serde_json::{Value, json};
use std::collections::BTreeMap;
use url::Url;

use super::raw::{
    RawApiError, Resolved, apply_cache_headers, apply_common_headers, the_admission_error,
    the_blob_error, the_catalog, the_content_store, the_current_asset, the_decision,
    the_publication_error, the_repository_in, the_resolved_asset,
};
use crate::app_state::AppState;
use crate::handlers::{bearer_token, correlation_id};
use crate::public_url::TheOrigin;
use crate::publication::{
    AuthorizedWrite, ImmutableAssetPublication, SnapshotSpec, SnapshotTransition, authorize_write,
    publish_immutable_in_state, update_snapshot_in_state,
};
use crate::resolution::{
    the_verified_body, the_verified_error, the_verified_reader, the_verified_window_body,
};
use crate::signed_url::{Claims, Scope};

/// What happens to a request that cannot be served.
#[derive(Debug)]
pub enum Failure {
    /// An error from the shared surface.
    Raw(RawApiError),
    /// A status and a reason.
    Plain(StatusCode, String),
    /// A recognized write route requested with another method.
    MethodNotAllowed(&'static str),
}

impl From<RawApiError> for Failure {
    fn from(error: RawApiError) -> Self {
        Self::Raw(error)
    }
}

impl IntoResponse for Failure {
    fn into_response(self) -> Response {
        let allowed = match &self {
            Self::MethodNotAllowed(method) => Some(*method),
            _ => None,
        };
        let (status, message) = match self {
            Self::Raw(error) => error.the_verdict(),
            Self::Plain(status, message) => (status, message),
            Self::MethodNotAllowed(_) => (
                StatusCode::METHOD_NOT_ALLOWED,
                "this route does not accept this method".to_string(),
            ),
        };
        // The hub dialect carries its errors as plain JSON: the CLI
        // prints the status and the reason, and there is no protocol shape
        // that the client would turn into anything else.
        let body = json!({ "error": message });
        let mut response = (status, axum::Json(body)).into_response();
        if let Some(method) = allowed {
            response
                .headers_mut()
                .insert(header::ALLOW, HeaderValue::from_static(method));
        }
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

// Check the protocol method before authentication, capability use or body consumption.
// A signed PUT URL is not permission to invoke the same path with another method.
fn require_write_method(method: &Method, route: &WriteRoute) -> Result<(), Failure> {
    let allowed = match route {
        WriteRoute::LfsPut(..) => "PUT",
        WriteRoute::CreateRepo
        | WriteRoute::Preupload(..)
        | WriteRoute::LfsBatch(..)
        | WriteRoute::LfsVerify(..)
        | WriteRoute::Commit(..)
        | WriteRoute::CreateBranch(..) => "POST",
    };
    if method.as_str() != allowed {
        return Err(Failure::MethodNotAllowed(allowed));
    }
    Ok(())
}

/// Any request to `/hf/{repository}/...`.
pub async fn handle(
    State(state): State<AppState>,
    origin: TheOrigin,
    method: Method,
    uri: OriginalUri,
    headers: HeaderMap,
    request: Request<Body>,
) -> Result<Response, Failure> {
    let correlation = correlation_id(&headers, &state.identity);
    let (repository_key, rest) = the_split(&uri)?;
    if let Some(route) = hf::parse_write(&rest) {
        require_write_method(request.method(), &route)?;
    }
    let reading = method == Method::GET || method == Method::HEAD;

    // The bytes of an object travel **without a credential**: the URL of
    // the upload is the credential. It is verified before anything else,
    // and it is bound to the method, to the path, to the repository, to
    // the account and to the principal that asked for it.
    if !reading && let Some(route @ WriteRoute::LfsPut(..)) = hf::parse_write(&rest) {
        return the_upload(&state, &uri, request, &repository_key, route, &correlation).await;
    }

    if reading {
        let Some(route) = hf::parse(&rest) else {
            return Err(Failure::the_absence());
        };

        let context = the_context(&state, &headers).await?;
        let repository =
            the_repository_in(&state, &context, &repository_key, &[RepositoryFormat::Hf]).await?;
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
    } else {
        let Some(route) = hf::parse_write(&rest) else {
            // A path the write dialect does not carry may still be a path
            // the read dialect carries: the resolve of a file is one, and
            // a write on it is a method the route does not accept, not a
            // path that does not exist.
            if hf::parse(&rest).is_some() {
                let context = the_context(&state, &headers).await?;
                the_repository_in(&state, &context, &repository_key, &[RepositoryFormat::Hf])
                    .await?;
                return Err(Failure::the_failure(
                    StatusCode::METHOD_NOT_ALLOWED,
                    "this route of the surface is read-only",
                ));
            }
            return Err(Failure::the_absence());
        };
        let context = the_context(&state, &headers).await?;
        let repository =
            the_repository_in(&state, &context, &repository_key, &[RepositoryFormat::Hf]).await?;
        write(
            &state,
            &origin,
            &context,
            &repository,
            &repository_key,
            route,
            &uri,
            request,
            &correlation,
        )
        .await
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
            let revision = the_hosted_revision(state, context, repository, &model, &rev).await?;
            let document = revision.the_document(&model);
            Ok(json_response(StatusCode::OK, &document, correlation))
        }
        // The client that is not told which revision it wants asks for the
        // model: the head of the branch is what it gets.
        Route::ApiModel(model) => {
            let revision = the_hosted_revision(state, context, repository, &model, "main").await?;
            let document = revision.the_document(&model);
            Ok(json_response(StatusCode::OK, &document, correlation))
        }
        // The tree is the listing the client asks for when the siblings of
        // the document are not trustworthy.
        Route::Tree(model, rev) => {
            let revision = the_hosted_revision(state, context, repository, &model, &rev).await?;
            Ok(json_response(
                StatusCode::OK,
                &hf::the_tree_response(revision.the_files()),
                correlation,
            ))
        }
        Route::Resolve(model, rev, filename) => {
            let revision = the_hosted_revision(state, context, repository, &model, &rev).await?;
            let Some(file) = revision.the_file(&filename) else {
                return Err(Failure::the_absence());
            };
            let meta = BlobMeta {
                commit: revision.the_commit().to_string(),
                sha256: file.sha256.clone(),
                size: file.size,
            };
            match &revision {
                // The bytes the client published are named by their
                // content, and the revision they belong to travels in the
                // URL: the same file of two revisions has two contents and
                // one name.
                Hosted::Ingested { .. } => {
                    if head {
                        Ok(the_pinned_redirect(
                            repository_key,
                            &model,
                            revision.the_commit(),
                            &meta,
                            &filename,
                            correlation,
                        ))
                    } else {
                        let asset_path =
                            hf::the_ingested_file_asset_path(&model, &file.sha256, &filename);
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
                Hosted::Seeded { .. } => {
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
        // The blob of a revision the client published: the revision has to
        // declare that digest for that file, and the bytes are the ones the
        // digest names.
        Route::PinnedBlob(model, commit, digest, filename) => {
            let revision = the_hosted_revision(state, context, repository, &model, &commit).await?;
            let Some(file) = revision.the_file(&filename) else {
                return Err(Failure::the_absence());
            };
            if file.sha256 != digest {
                return Err(Failure::the_absence());
            }
            let meta = BlobMeta {
                commit: commit.clone(),
                sha256: digest.clone(),
                size: file.size,
            };
            let asset_path = hf::the_ingested_file_asset_path(&model, &digest, &filename);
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
    }
}

/// A revision of a hosted repository: the one the client published, or the
/// listing the operator seeded.
enum Hosted {
    /// The revision the client published: its document is the one that was
    /// committed, and its files are the ones the commit names.
    Ingested {
        /// The commit that names the revision.
        commit: String,
        /// The revision, as the document declares it.
        revision: IngestedRevision,
        /// The document, as it was committed.
        document: Value,
    },
    /// The listing the operator seeded: its commit is the digest of the
    /// listing, and it moves when the listing moves.
    Seeded {
        /// The commit that names the listing.
        commit: String,
        /// The files of the listing.
        files: Vec<IngestedFile>,
        /// The moment the listing last moved.
        last_modified: DateTime<Utc>,
    },
}

impl Hosted {
    /// The commit that names the revision.
    fn the_commit(&self) -> &str {
        match self {
            Self::Ingested { commit, .. } => commit,
            Self::Seeded { commit, .. } => commit,
        }
    }

    /// The files of the revision.
    fn the_files(&self) -> &[IngestedFile] {
        match self {
            Self::Ingested { revision, .. } => &revision.files,
            Self::Seeded { files, .. } => files,
        }
    }

    /// The file of the revision, if it has one.
    fn the_file(&self, filename: &str) -> Option<&IngestedFile> {
        self.the_files()
            .iter()
            .find(|file| file.filename == filename)
    }

    /// The document of the revision, as the client reads it.
    fn the_document(&self, model: &ModelRef) -> Value {
        match self {
            Self::Ingested { document, .. } => document.clone(),
            Self::Seeded {
                commit,
                files,
                last_modified,
            } => {
                let names: Vec<String> = files.iter().map(|file| file.filename.clone()).collect();
                hf::revision_document(model, commit, *last_modified, &names)
            }
        }
    }
}

/// The revision a hosted repository serves for a name.
///
/// The history the client published is authoritative when it exists: a
/// model that was published is served from its commits, and the listing
/// the operator seeded is what a model that was never published serves.
///
/// A name that is neither the head nor a commit of the published history
/// is a revision this hub never served, and it is answered with the same
/// absence as a repository that does not exist.
async fn the_hosted_revision(
    state: &AppState,
    context: &VerifiedContext,
    repository: &RepositoryDescriptor,
    model: &ModelRef,
    rev: &str,
) -> Result<Hosted, Failure> {
    // The commit of a published revision is a 40-hex name.
    if hf::valid_commit(rev) {
        let Some((document, revision)) =
            the_ingested_document_of(state, context, repository, model, rev).await?
        else {
            return Err(Failure::the_absence());
        };
        return Ok(Hosted::Ingested {
            commit: revision.commit.clone(),
            revision,
            document,
        });
    }
    if rev == "main"
        && let Some((document, revision)) =
            the_ingested_document_of(state, context, repository, model, "main").await?
    {
        return Ok(Hosted::Ingested {
            commit: revision.commit.clone(),
            revision,
            document,
        });
    }
    // The listing the operator seeded.
    let snapshot = the_snapshot(state, context, repository, model).await?;
    if rev != "main" && rev != snapshot.commit {
        return Err(Failure::the_absence());
    }
    Ok(Hosted::Seeded {
        commit: snapshot.commit.clone(),
        files: snapshot.the_files(),
        last_modified: snapshot.last_modified,
    })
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

    /// The files of the snapshot, with the digest and the length of each
    /// one.
    fn the_files(&self) -> Vec<IngestedFile> {
        let prefix = format!("{}/", self.model.asset_prefix());
        let mut files: Vec<IngestedFile> = self
            .records
            .iter()
            .filter_map(|record| {
                let filename = record.asset_path.strip_prefix(&prefix)?;
                Some(IngestedFile {
                    filename: filename.to_string(),
                    sha256: record.digest.value.clone(),
                    size: record.size_bytes,
                })
            })
            .collect();
        files.sort_by(|one, other| one.filename.cmp(&other.filename));
        files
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

/// The blob bytes, served through the verified reader.
///
/// One native session verifies the current object against the catalog digest
/// before the first byte; the whole GET then flows from the private spool in
/// bounded chunks (never the source), and a range is carved from what was
/// verified. The declared length is that of the catalog asset, the same one
/// the `Content-Length` announces to the client; a digest or length mismatch
/// is rejected before any byte goes out. A `HEAD` answers the final redirect
/// metadata (the one the client reads) without the bytes.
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
    the_bytes(state, &asset, meta, head, &served, range, correlation).await
}

/// The bytes of a blob, from the CAS, through the common verified reader.
///
/// The response carries the dialect's metadata (the commit, the etag
/// that is the sha256 of the content and its length), the `ETag` of the
/// classic hub and, when the client asks for a span, the `206` and the
/// `Content-Range` that say which span it is. Every byte on the wire
/// comes from **what was verified** (HSP-405): ONE native read session
/// verifies the object the store holds NOW against the sha256 the
/// catalog names -- the verdict's own buffer on the small route, the
/// private spool in bounded chunks on the large one -- and the serving
/// never touches the source again. A blob altered after its publication
/// never arrives as the file the `ETag` names: the strict read refuses
/// before its first byte.
async fn the_bytes(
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
        // The HEAD contract is metadata: existence and length, without
        // reading a byte it does not serve.
        Body::empty()
    } else {
        // The strict read: the trust admission above and the
        // authorization of the surface were taken before this line and
        // never travel inside the reader. The Range keeps its dialect:
        // the interval is carved from what was verified, never from the
        // source again.
        let reader = the_verified_reader(state).map_err(Failure::Raw)?;
        let content = match asked {
            crate::raw::range::RangeRequest::Single { first, last } => {
                let served_span = last - first + 1;
                reader
                    .the_range(&asset.digest, Some(length), first, served_span)
                    .await
                    .map_err(|error| Failure::Raw(the_verified_error(&error)))?
            }
            crate::raw::range::RangeRequest::Whole => reader
                .the_whole(&asset.digest, Some(length))
                .await
                .map_err(|error| Failure::Raw(the_verified_error(&error)))?,
        };
        match asked {
            crate::raw::range::RangeRequest::Single { first, last } => {
                the_verified_window_body(content, Some((first, last - first + 1)))
            }
            crate::raw::range::RangeRequest::Whole => the_verified_body(content),
        }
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

// ---------------------------------------------------------------------------
// The publication of a model
// ---------------------------------------------------------------------------

/// The base of the paths of the surface, as the client addresses them.
fn the_base(repository_key: &str) -> String {
    format!("/hf/{repository_key}")
}

/// The body of a request, read whole and bounded.
///
/// The bodies of the write dialect are small: a list of files, a list of
/// objects or a commit. The bytes of the objects do not come here: they
/// travel in the upload, streamed.
async fn the_body(request: Request<Body>, limit: usize) -> Result<Bytes, Failure> {
    axum::body::to_bytes(request.into_body(), limit)
        .await
        .map_err(|_| {
            Failure::the_failure(
                StatusCode::PAYLOAD_TOO_LARGE,
                "the body is larger than this service accepts",
            )
        })
}

/// The claims of a capability, or the refusal of a request that carries
/// none.
///
/// A request that carries no signature is not a request that a probe can
/// learn anything from: it is refused, and it is refused the same way as
/// one that carries a signature that is not this hub's.
fn the_claims(uri: &OriginalUri) -> Result<Claims, Failure> {
    Claims::parse(uri.query().unwrap_or_default()).map_err(|_| {
        Failure::the_failure(
            StatusCode::FORBIDDEN,
            "this request carries no capability this hub issued",
        )
    })
}

// Borrowing the request keeps verification before body consumption and binds the
// signature to the actual HTTP method, not the method the caller expected.
fn verified_upload_claims(
    signer: &crate::signed_url::SignedUrls,
    request: &Request<Body>,
    uri: &OriginalUri,
    repository_key: &str,
    now: i64,
) -> Result<Claims, Failure> {
    let claims = the_claims(uri)?;
    signer
        .verify(
            request.method().as_str(),
            uri.path(),
            repository_key,
            &claims,
            now,
        )
        .map_err(|_| {
            Failure::the_failure(
                StatusCode::FORBIDDEN,
                "the upload URL is not one this hub issued",
            )
        })?;
    Ok(claims)
}

/// The absolute URL of a capability, signed for the method and the path it
/// names.
///
/// The signature covers the method, the path, the repository, the account
/// and the principal, and the path carries the model, the digest and the
/// length. So the URL is a credential for exactly one upload of exactly
/// one object, and it dies by itself.
///
/// A deployment without a signing key issues nothing: the hub fails closed
/// and says so.
fn the_capability_url(
    state: &AppState,
    origin: &TheOrigin,
    method: &str,
    path: &str,
    repository_key: &str,
    context: &VerifiedContext,
) -> Result<String, Failure> {
    let scope = Scope {
        method,
        path,
        repository: repository_key,
        account: context.account().as_str(),
        subject: context.principal().subject().as_str(),
    };
    let claims = state
        .signed_urls
        .issue(&scope, Utc::now().timestamp())
        .map_err(|_| {
            Failure::the_failure(
                StatusCode::NOT_IMPLEMENTED,
                "this deployment has no signing key: the upload URL cannot be issued",
            )
        })?;
    let base = origin.url(path).ok_or_else(|| {
        Failure::the_failure(
            StatusCode::SERVICE_UNAVAILABLE,
            "this deployment does not say where it lives",
        )
    })?;
    Ok(format!("{base}?{}", claims.to_query()))
}

/// The bytes of one object of a commit.
///
/// The request carries **no credential**: the URL of the upload is the
/// credential, and it was signed for the account, the repository, the
/// model, the digest and the length it uploads. The bytes that arrive are
/// written against the account the signature covers, and they have to be
/// the ones the URL names: the digest is checked while the bytes stream
/// into the store, and the length is checked against the one the URL
/// carries.
async fn the_upload(
    state: &AppState,
    uri: &OriginalUri,
    request: Request<Body>,
    repository_key: &str,
    object: WriteRoute,
    correlation: &str,
) -> Result<Response, Failure> {
    require_write_method(request.method(), &object)?;
    let WriteRoute::LfsPut(model, oid, size) = object else {
        return Err(Failure::the_absence());
    };
    let claims = verified_upload_claims(
        &state.signed_urls,
        &request,
        uri,
        repository_key,
        Utc::now().timestamp(),
    )?;
    // The account is the one the signature covers: it is not read from the
    // request, because the request carries no credential at all.
    let account = claims.account.clone();
    let repository = crate::resolution::the_repository_of(
        state,
        &account,
        repository_key,
        &[RepositoryFormat::Hf],
    )
    .await
    .map_err(Failure::from)?;
    if repository.mode != RepositoryMode::Hosted {
        return Err(Failure::the_failure(
            StatusCode::METHOD_NOT_ALLOWED,
            "this repository does not accept uploads",
        ));
    }
    // The bytes have to be the ones the URL names.
    let expected = ContentDigest::sha256(oid);
    let (written, length) = crate::resolution::write_the_content(
        state,
        &account,
        request.into_body(),
        Some(expected),
        None,
    )
    .await
    .map_err(Failure::from)?;
    if length != size {
        return Err(Failure::the_failure(
            StatusCode::BAD_REQUEST,
            "the object does not have the length its URL declares",
        ));
    }
    let _ = model;
    Ok(json_response(
        StatusCode::OK,
        &json!({ "oid": written.value, "size": length }),
        correlation,
    ))
}

/// A publication of a model: the write side of the dialect.
///
/// The gate is the shared one: Cedar decides `upload_asset` first, and
/// then the mode of the repository decides whether it accepts writes. A
/// caller without permission always gets a 403, and an authorized caller
/// against a repository that does not accept writes gets a 405.
#[allow(clippy::too_many_arguments)]
async fn write(
    state: &AppState,
    origin: &TheOrigin,
    context: &VerifiedContext,
    repository: &RepositoryDescriptor,
    repository_key: &str,
    route: WriteRoute,
    uri: &OriginalUri,
    request: Request<Body>,
    correlation: &str,
) -> Result<Response, Failure> {
    require_write_method(request.method(), &route)?;
    let authorized = authorize_write(state, context, repository)
        .map_err(|error| Failure::from(RawApiError::from(error)))?;
    match route {
        WriteRoute::CreateRepo => {
            let body = the_body(request, state.max_body_size).await?;
            let value: Value = serde_json::from_slice(&body).map_err(|_| {
                Failure::the_failure(
                    StatusCode::BAD_REQUEST,
                    "the creation is not one this hub reads",
                )
            })?;
            let name = value.get("name").and_then(Value::as_str).ok_or_else(|| {
                Failure::the_failure(
                    StatusCode::BAD_REQUEST,
                    "the creation does not name the model",
                )
            })?;
            let owner = value
                .get("organization")
                .and_then(Value::as_str)
                .ok_or_else(|| {
                    Failure::the_failure(
                        StatusCode::BAD_REQUEST,
                        "the creation does not name the owner of the model",
                    )
                })?;
            if !hf::valid_repo_part(owner) || !hf::valid_repo_part(name) {
                return Err(Failure::the_failure(
                    StatusCode::BAD_REQUEST,
                    "the name of the model is not one the hub carries",
                ));
            }
            let model = ModelRef {
                owner: owner.to_string(),
                name: name.to_string(),
            };
            // The url of the answer has to start with the endpoint of the
            // client: it is the way the client learns the namespace and the
            // name of the model it is publishing.
            let path = format!(
                "{}/{}/{}",
                the_base(repository_key),
                model.owner,
                model.name
            );
            let url = origin.url(&path).ok_or_else(|| {
                Failure::the_failure(
                    StatusCode::SERVICE_UNAVAILABLE,
                    "this deployment does not say where it lives",
                )
            })?;
            Ok(json_response(
                StatusCode::OK,
                &json!({ "url": url }),
                correlation,
            ))
        }
        WriteRoute::Preupload(model, _revision) => {
            let body = the_body(request, state.max_body_size).await?;
            let value: Value = serde_json::from_slice(&body).map_err(|_| {
                Failure::the_failure(
                    StatusCode::BAD_REQUEST,
                    "the preupload is not one this hub reads",
                )
            })?;
            let files = value
                .get("files")
                .and_then(Value::as_array)
                .ok_or_else(|| {
                    Failure::the_failure(
                        StatusCode::BAD_REQUEST,
                        "the preupload does not declare the files",
                    )
                })?;
            let mut declared = Vec::with_capacity(files.len());
            for file in files {
                let path = file.get("path").and_then(Value::as_str).ok_or_else(|| {
                    Failure::the_failure(
                        StatusCode::BAD_REQUEST,
                        "a file of the preupload has no name",
                    )
                })?;
                if !hf::valid_filename(path) {
                    return Err(Failure::the_failure(
                        StatusCode::BAD_REQUEST,
                        "a file of the preupload has a name the hub does not carry",
                    ));
                }
                let size = file.get("size").and_then(Value::as_u64).ok_or_else(|| {
                    Failure::the_failure(
                        StatusCode::BAD_REQUEST,
                        "a file of the preupload has no length",
                    )
                })?;
                declared.push((path.to_string(), size));
            }
            let _ = model;
            Ok(json_response(
                StatusCode::OK,
                &hf::the_preupload_response(&declared),
                correlation,
            ))
        }
        WriteRoute::LfsBatch(model) => {
            let body = the_body(request, state.max_body_size).await?;
            let value: Value = serde_json::from_slice(&body).map_err(|_| {
                Failure::the_failure(
                    StatusCode::BAD_REQUEST,
                    "the batch is not one this hub reads",
                )
            })?;
            let objects = value
                .get("objects")
                .and_then(Value::as_array)
                .ok_or_else(|| {
                    Failure::the_failure(
                        StatusCode::BAD_REQUEST,
                        "the batch does not declare the objects",
                    )
                })?;
            let store = the_content_store(state)?;
            let mut answers = Vec::with_capacity(objects.len());
            for object in objects {
                let oid = object.get("oid").and_then(Value::as_str).ok_or_else(|| {
                    Failure::the_failure(
                        StatusCode::BAD_REQUEST,
                        "an object of the batch has no digest",
                    )
                })?;
                if !hf::valid_sha256(oid) {
                    return Err(Failure::the_failure(
                        StatusCode::BAD_REQUEST,
                        "an object of the batch has a digest that is not one",
                    ));
                }
                let size = object.get("size").and_then(Value::as_u64).ok_or_else(|| {
                    Failure::the_failure(
                        StatusCode::BAD_REQUEST,
                        "an object of the batch has no length",
                    )
                })?;
                let digest = ContentDigest::sha256(oid);
                // The content the store already holds is not uploaded
                // again: the commit will name it, and it is the same bytes.
                let there = store
                    .exists(&digest)
                    .await
                    .map_err(|error| Failure::from(the_blob_error(&error)))?;
                if there {
                    answers.push(BatchObject {
                        oid: oid.to_string(),
                        size,
                        upload: None,
                        verify: None,
                    });
                    continue;
                }
                let upload_path = hf::the_upload_path(&the_base(repository_key), &model, oid, size);
                let verify_path = hf::the_verify_path(&the_base(repository_key), &model, oid);
                let upload = the_capability_url(
                    state,
                    origin,
                    "PUT",
                    &upload_path,
                    repository_key,
                    context,
                )?;
                let verify = the_capability_url(
                    state,
                    origin,
                    "POST",
                    &verify_path,
                    repository_key,
                    context,
                )?;
                answers.push(BatchObject {
                    oid: oid.to_string(),
                    size,
                    upload: Some(upload),
                    verify: Some(verify),
                });
            }
            Ok(json_response(
                StatusCode::OK,
                &hf::the_batch_response(&answers),
                correlation,
            ))
        }
        WriteRoute::LfsVerify(_model, oid) => {
            // The verification travels on a capability too: it is the
            // answer of the batch, and the batch is what says which object
            // is being verified.
            let claims = the_claims(uri)?;
            state
                .signed_urls
                .verify(
                    request.method().as_str(),
                    uri.path(),
                    repository_key,
                    &claims,
                    Utc::now().timestamp(),
                )
                .map_err(|_| {
                    Failure::the_failure(
                        StatusCode::FORBIDDEN,
                        "the verification URL is not one this hub issued",
                    )
                })?;
            let body = the_body(request, state.max_body_size).await?;
            let value: Value = serde_json::from_slice(&body).map_err(|_| {
                Failure::the_failure(
                    StatusCode::BAD_REQUEST,
                    "the verification is not one this hub reads",
                )
            })?;
            let declared = value.get("oid").and_then(Value::as_str).unwrap_or_default();
            if declared != oid {
                return Err(Failure::the_failure(
                    StatusCode::BAD_REQUEST,
                    "the verification names another object",
                ));
            }
            let size = value.get("size").and_then(Value::as_u64).unwrap_or(0);
            let store = the_content_store(state)?;
            let digest = ContentDigest::sha256(oid);
            let length = store
                .length(&digest)
                .await
                .map_err(|error| Failure::from(the_blob_error(&error)))?;
            if length != size {
                return Err(Failure::the_failure(
                    StatusCode::BAD_REQUEST,
                    "the object does not have the length it declares",
                ));
            }
            Ok(json_response(StatusCode::OK, &json!({}), correlation))
        }
        WriteRoute::Commit(model, revision) => {
            let body = the_body(request, state.max_body_size).await?;
            let operations = hf::read_the_commit(&body).ok_or_else(|| {
                Failure::the_failure(
                    StatusCode::BAD_REQUEST,
                    "the commit is not one this hub reads",
                )
            })?;
            the_commit(
                state,
                origin,
                &authorized,
                repository_key,
                &model,
                &revision,
                operations,
                correlation,
            )
            .await
        }
        WriteRoute::CreateBranch(model, branch) => {
            the_branch(
                state,
                origin,
                &authorized,
                context,
                repository,
                repository_key,
                &model,
                &branch,
                correlation,
            )
            .await
        }
        // The upload of the bytes does not come here: it is answered
        // before the gate, because it carries no credential at all.
        WriteRoute::LfsPut(..) => Err(Failure::the_absence()),
    }
}

/// The document of an ingested revision, as it was committed.
///
/// `None` when there is no such revision: a model that was never
/// published has no document, and the listing the operator seeded is the
/// fallback.
async fn the_ingested_document_of(
    state: &AppState,
    context: &VerifiedContext,
    repository: &RepositoryDescriptor,
    model: &ModelRef,
    revision: &str,
) -> Result<Option<(Value, IngestedRevision)>, Failure> {
    let asset_path = hf::the_ingested_revision_asset_path(model, revision);
    let Some(asset) = the_current_asset(state, context, &repository.repo_key, &asset_path).await?
    else {
        return Ok(None);
    };
    let bytes = the_content_store(state)?
        .get(&asset.digest)
        .await
        .map_err(|error| Failure::from(the_blob_error(&error)))?;
    let document: Value = serde_json::from_slice(&bytes).map_err(|_| {
        Failure::the_failure(
            StatusCode::INTERNAL_SERVER_ERROR,
            "the document of the revision is not one this hub reads",
        )
    })?;
    let revision = hf::read_the_ingested_document(&document).ok_or_else(|| {
        Failure::the_failure(
            StatusCode::INTERNAL_SERVER_ERROR,
            "the document of the revision is not one this hub reads",
        )
    })?;
    Ok(Some((document, revision)))
}

/// The commit of a model.
///
/// The tree of the commit is the tree of the parent with the operations
/// of the commit applied to it: that is what a commit is. The bytes of
/// the files are published **before** the document of the commit, and the
/// document of the commit is what makes the revision visible. A commit
/// that fails half way leaves no visible revision: the objects that were
/// published are there, but nothing names them.
///
/// The head of the branch moves to the commit that was made, and it moves
/// with the optimistic precondition of the shared seam: two writers that
/// race do not overwrite each other, one of them retries.
#[allow(clippy::too_many_arguments)]
async fn the_commit(
    state: &AppState,
    origin: &TheOrigin,
    authorized: &AuthorizedWrite,
    repository_key: &str,
    model: &ModelRef,
    revision: &str,
    operations: hf::CommitOperations,
    correlation: &str,
) -> Result<Response, Failure> {
    let context = authorized.context();
    let repository = authorized.repository();
    let parent = the_ingested_document_of(state, context, repository, model, revision).await?;
    // The parent the client declares has to be the head of the branch: a
    // commit that builds upon another one is refused, and it is refused
    // with the conflict that says the branch moved.
    if let Some(declared) = operations.parent.as_deref()
        && parent
            .as_ref()
            .map(|(_, revision)| revision.commit.as_str())
            != Some(declared)
    {
        return Err(Failure::the_failure(
            StatusCode::CONFLICT,
            "the commit does not build upon the head of the branch",
        ));
    }

    // The tree of the parent, with the operations of the commit.
    let mut tree: BTreeMap<String, IngestedFile> = parent
        .as_ref()
        .map(|(_, revision)| {
            revision
                .files
                .iter()
                .map(|file| (file.filename.clone(), file.clone()))
                .collect()
        })
        .unwrap_or_default();
    let mut published: Vec<IngestedFile> = Vec::new();
    for file in operations.files {
        match file {
            CommittedFile::Inline { filename, content } => {
                // The content travels inside the commit: it is stored now,
                // with the quota of the account that commits.
                let (digest, length) = crate::resolution::write_the_content(
                    state,
                    context.account().as_str(),
                    Body::from(content),
                    None,
                    None,
                )
                .await
                .map_err(Failure::from)?;
                let file = IngestedFile {
                    filename: filename.clone(),
                    sha256: digest.value.clone(),
                    size: length,
                };
                published.push(file.clone());
                tree.insert(filename, file);
            }
            CommittedFile::Object {
                filename,
                sha256,
                size,
            } => {
                // The bytes of an object travel before the commit: they
                // have to be there, and they have to be the ones the
                // commit names.
                let digest = ContentDigest::sha256(&sha256);
                let store = the_content_store(state)?;
                if !store
                    .exists(&digest)
                    .await
                    .map_err(|error| Failure::from(the_blob_error(&error)))?
                {
                    return Err(Failure::the_failure(
                        StatusCode::CONFLICT,
                        "the commit names an object that was not uploaded",
                    ));
                }
                let length = store
                    .length(&digest)
                    .await
                    .map_err(|error| Failure::from(the_blob_error(&error)))?;
                if length != size {
                    return Err(Failure::the_failure(
                        StatusCode::BAD_REQUEST,
                        "an object of the commit does not have the length it declares",
                    ));
                }
                let file = IngestedFile {
                    filename: filename.clone(),
                    sha256: sha256.clone(),
                    size,
                };
                published.push(file.clone());
                tree.insert(filename, file);
            }
        }
    }
    for deleted in &operations.deleted_files {
        tree.remove(deleted);
    }
    for folder in &operations.deleted_folders {
        let prefix = format!("{folder}/");
        tree.retain(|name, _| !name.starts_with(&prefix));
    }

    let entries: Vec<(String, String)> = tree
        .iter()
        .map(|(name, file)| (name.clone(), file.sha256.clone()))
        .collect();
    let commit = hf::the_commit_of(
        &entries,
        parent
            .as_ref()
            .map(|(_, revision)| revision.commit.as_str()),
        &operations.summary,
        Utc::now(),
    );

    // The bytes of the files, before the document that names them.
    for file in &published {
        the_published_file(state, authorized, model, file, correlation).await?;
    }

    // The document of the commit: what makes the revision visible.
    let files: Vec<IngestedFile> = tree.values().cloned().collect();
    let document = hf::the_ingested_document(model, &commit, Utc::now(), &files);
    let bytes = serde_json::to_vec(&document).map_err(|_| {
        Failure::the_failure(
            StatusCode::INTERNAL_SERVER_ERROR,
            "the document of the revision could not be written",
        )
    })?;
    the_published_document(state, authorized, model, &commit, &bytes, correlation).await?;

    // And the head of the branch moves to the commit that was made.
    the_head_moved(state, authorized, model, revision, &bytes, correlation).await?;

    let path = format!(
        "{}/{}/commit/{}",
        the_base(repository_key),
        model.repo_id(),
        commit
    );
    let url = origin.url(&path).unwrap_or(path);
    Ok(json_response(
        StatusCode::OK,
        &hf::the_commit_response(&url, &commit),
        correlation,
    ))
}

/// Publishes the bytes of a file of a revision.
///
/// The path carries the digest: the bytes of a file are named by their
/// content, and the same content published in two commits is one asset.
async fn the_published_file(
    state: &AppState,
    authorized: &AuthorizedWrite,
    model: &ModelRef,
    file: &IngestedFile,
    correlation: &str,
) -> Result<(), Failure> {
    let publication = ImmutableAssetPublication {
        asset_path: hf::the_ingested_file_asset_path(model, &file.sha256, &file.filename),
        coordinates: PackageCoordinates {
            package_name: format!("{}/file/{}", model.repo_id(), file.sha256),
            package_version: file.filename.clone(),
        },
        digest: ContentDigest::sha256(&file.sha256),
        size_bytes: file.size,
        correlation_id: correlation.to_string(),
    };
    publish_immutable_in_state(state, authorized, publication)
        .await
        .map_err(|error| Failure::from(RawApiError::from(error)))?;
    Ok(())
}

/// Publishes the document of a commit.
///
/// The document of a commit does not move: a commit that is published twice
/// with a different content is a conflict, and the conflict fails the
/// commit instead of changing what a commit says.
async fn the_published_document(
    state: &AppState,
    authorized: &AuthorizedWrite,
    model: &ModelRef,
    commit: &str,
    bytes: &[u8],
    correlation: &str,
) -> Result<(), Failure> {
    let ports = crate::publication::PublicationPorts::from_state(state)
        .map_err(|error| Failure::from(RawApiError::from(error)))?;
    let (digest, length) =
        crate::publication::store_snapshot_bytes(&ports, authorized.account(), bytes)
            .await
            .map_err(|error| Failure::from(RawApiError::from(error)))?;
    let publication = ImmutableAssetPublication {
        asset_path: hf::the_ingested_revision_asset_path(model, commit),
        coordinates: PackageCoordinates {
            package_name: format!("{}/revision", model.repo_id()),
            package_version: commit.to_string(),
        },
        digest,
        size_bytes: length,
        correlation_id: correlation.to_string(),
    };
    publish_immutable_in_state(state, authorized, publication)
        .await
        .map_err(|error| Failure::from(RawApiError::from(error)))?;
    Ok(())
}

/// Moves the head of a branch to the document of a commit.
///
/// The head is a pointer that moves: it is published with the optimistic
/// precondition of the shared seam, so two writers that race do not
/// overwrite each other.
async fn the_head_moved(
    state: &AppState,
    authorized: &AuthorizedWrite,
    model: &ModelRef,
    branch: &str,
    bytes: &[u8],
    correlation: &str,
) -> Result<(), Failure> {
    let spec = SnapshotSpec::new(
        hf::the_ingested_revision_asset_path(model, branch),
        format!("{}/revision/{branch}", model.repo_id()),
        true,
        correlation.to_string(),
    );
    let published = bytes.to_vec();
    update_snapshot_in_state(state, authorized, &spec, move |_| {
        Ok::<SnapshotTransition, ()>(SnapshotTransition::Publish(published.clone()))
    })
    .await
    .map_err(|error| match error {
        crate::publication::SnapshotError::NotFound => Failure::the_absence(),
        crate::publication::SnapshotError::Contended { .. } => Failure::the_failure(
            StatusCode::CONFLICT,
            "the branch is being written by another writer",
        ),
        crate::publication::SnapshotError::Transform(_) => Failure::the_failure(
            StatusCode::INTERNAL_SERVER_ERROR,
            "the head of the branch could not be written",
        ),
        crate::publication::SnapshotError::Publication(error) => {
            Failure::from(RawApiError::from(error))
        }
    })?;
    let _ = published;
    Ok(())
}

/// Creates a branch.
///
/// A branch that does not exist starts empty: its head is the commit of an
/// empty tree, and the first commit that is made upon it moves it.
#[allow(clippy::too_many_arguments)]
async fn the_branch(
    state: &AppState,
    origin: &TheOrigin,
    authorized: &AuthorizedWrite,
    context: &VerifiedContext,
    repository: &RepositoryDescriptor,
    repository_key: &str,
    model: &ModelRef,
    branch: &str,
    correlation: &str,
) -> Result<Response, Failure> {
    if the_ingested_document_of(state, context, repository, model, branch)
        .await?
        .is_some()
    {
        return Err(Failure::the_failure(
            StatusCode::CONFLICT,
            "the branch already exists",
        ));
    }
    let commit = hf::the_commit_of(&[], None, "", Utc::now());
    let document = hf::the_ingested_document(model, &commit, Utc::now(), &[]);
    let bytes = serde_json::to_vec(&document).map_err(|_| {
        Failure::the_failure(
            StatusCode::INTERNAL_SERVER_ERROR,
            "the document of the branch could not be written",
        )
    })?;
    the_published_document(state, authorized, model, &commit, &bytes, correlation).await?;
    the_head_moved(state, authorized, model, branch, &bytes, correlation).await?;
    let path = format!(
        "{}/{}/branch/{}",
        the_base(repository_key),
        model.repo_id(),
        branch
    );
    let url = origin.url(&path).unwrap_or(path);
    Ok(json_response(
        StatusCode::OK,
        &json!({ "url": url, "commitOid": commit }),
        correlation,
    ))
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
                // The document vouches every file it names with the
                // digest of what the store holds NOW: each object is
                // re-hashed in bounded chunks, once on this path -- the
                // resolution's own verdict is about the cache, not
                // about this document.
                crate::resolution::verify_sha256_in_chunks(
                    the_content_store(state)?.as_ref(),
                    &served.asset.digest,
                    served.asset.size_bytes,
                )
                .await
                .map_err(|error| the_blob_error(&error))?;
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
        // The client that is not told which revision it wants asks for the
        // model: the head of the branch is what it gets, and it is the
        // upstream that says where the head is.
        Route::ApiModel(model) => {
            let revision = the_upstream_revision(
                state,
                context,
                repository,
                &upstream,
                &model,
                "main",
                correlation,
            )
            .await?;
            let document = hf::revision_document(
                &model,
                &revision.commit,
                the_moment(&revision),
                &revision.the_filenames(),
            );
            Ok(json_response(StatusCode::OK, &document, correlation))
        }
        // The tree of the upstream is not served: the proxy serves the
        // revision document and its files, and nothing else of the hub.
        Route::Tree(..) => Err(Failure::the_absence()),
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
    the_bytes(state, &asset, &meta, head, &None, range, correlation).await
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

#[cfg(test)]
mod method_tests {
    use super::*;

    const DIGEST: &str = "0000000000000000000000000000000000000000000000000000000000000000";

    #[tokio::test]
    async fn router_rejects_wrong_write_methods_before_effects_and_accepts_signed_bytes() {
        use crate::public_url::PublicUrl;
        use crate::quota::QuotaLimits;
        use crate::signed_url::{SignedUrls, SigningKey};
        use crate::upload_budget::{UploadBudgetLimits, test_support::UploadTestHarness};
        use hodei_hub::blob::BlobStore;
        use std::sync::{
            Arc,
            atomic::{AtomicUsize, Ordering},
        };
        use tower::ServiceExt;

        let signer = SignedUrls::new(vec![SigningKey::new("test", &[7; 32]).unwrap()], 60).unwrap();
        let harness = UploadTestHarness::new_wired(
            RepositoryFormat::Hf,
            "hf-hosted",
            json!({}),
            UploadBudgetLimits::for_body_limit(64 * 1024),
            QuotaLimits::default(),
            |state| {
                state
                    .with_signed_urls(signer)
                    .with_public_url(PublicUrl::of(Some("https://hf.invalid"), &[]).unwrap())
            },
        );
        let payload = b"method-bound-object";
        let digest = ContentDigest::of_bytes(payload);
        let model = "hodei/method-check";
        let base = "/hf/hf-hosted";
        let batch_path = format!("{base}/{model}.git/info/lfs/objects/batch");
        let request = |method: &str, path: &str, body: Body, authenticated: bool| {
            let mut builder = Request::builder()
                .method(method)
                .uri(path)
                .header(header::CONTENT_TYPE, "application/json");
            if authenticated {
                builder = builder.header(header::AUTHORIZATION, "Bearer test-token");
            }
            builder.body(body).unwrap()
        };
        let body_polls = Arc::new(AtomicUsize::new(0));
        let unread_body = || {
            let polls = body_polls.clone();
            Body::from_stream(futures_util::stream::once(async move {
                polls.fetch_add(1, Ordering::SeqCst);
                Ok::<_, std::io::Error>(Bytes::from_static(b"must-not-be-read"))
            }))
        };
        let routes = [
            (format!("{base}/api/repos/create"), "POST"),
            (format!("{base}/api/models/{model}/preupload/main"), "POST"),
            (batch_path.clone(), "POST"),
            (format!("{base}/api/models/{model}/commit/main"), "POST"),
            (format!("{base}/api/models/{model}/branch/main"), "POST"),
            (
                format!("{base}/lfs/verify/{model}/{}", digest.value),
                "POST",
            ),
            (
                format!("{base}/lfs/put/{model}/{}/{}", digest.value, payload.len()),
                "PUT",
            ),
        ];
        for (path, allowed) in routes {
            for method in ["GET", "HEAD", "POST", "PUT", "PATCH", "DELETE"] {
                if method == allowed {
                    continue;
                }
                for authenticated in [false, true] {
                    let response = harness
                        .router
                        .clone()
                        .oneshot(request(method, &path, unread_body(), authenticated))
                        .await
                        .unwrap();
                    assert_eq!(
                        response.status(),
                        StatusCode::METHOD_NOT_ALLOWED,
                        "{method} {path}"
                    );
                    assert_eq!(response.headers()[header::ALLOW], allowed);
                    if method == "HEAD" {
                        assert!(
                            axum::body::to_bytes(response.into_body(), 1024)
                                .await
                                .unwrap()
                                .is_empty()
                        );
                    }
                    assert_eq!(body_polls.load(Ordering::SeqCst), 0);
                    assert_eq!(harness.catalog.asset_count(), 0);
                    assert!(!harness.store.exists(&digest).await.unwrap());
                    assert!(harness.store.staging_entries().unwrap().is_empty());
                }
            }
        }
        let batch_body = json!({
            "operation": "upload",
            "objects": [{ "oid": digest.value, "size": payload.len() }],
        })
        .to_string();
        let response = harness
            .router
            .clone()
            .oneshot(request("POST", &batch_path, Body::from(batch_body), true))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let document: Value = serde_json::from_slice(
            &axum::body::to_bytes(response.into_body(), 16 * 1024)
                .await
                .unwrap(),
        )
        .unwrap();
        let upload = Url::parse(
            document["objects"][0]["actions"]["upload"]["href"]
                .as_str()
                .unwrap(),
        )
        .unwrap();
        let upload_path = format!("{}?{}", upload.path(), upload.query().unwrap());
        for method in ["GET", "HEAD", "POST", "PATCH", "DELETE"] {
            let response = harness
                .router
                .clone()
                .oneshot(request(method, &upload_path, unread_body(), false))
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::METHOD_NOT_ALLOWED);
            assert_eq!(response.headers()[header::ALLOW], "PUT");
            if method == "HEAD" {
                assert!(
                    axum::body::to_bytes(response.into_body(), 1024)
                        .await
                        .unwrap()
                        .is_empty()
                );
            }
        }
        for path in [
            upload_path.replace(
                &format!("/{}?", payload.len()),
                &format!("/{}?", payload.len() + 1),
            ),
            upload_path.replacen("/hf/hf-hosted/", "/hf/other-hosted/", 1),
            upload.path().to_string(),
        ] {
            let response = harness
                .router
                .clone()
                .oneshot(request("PUT", &path, unread_body(), false))
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::FORBIDDEN);
        }
        assert_eq!(body_polls.load(Ordering::SeqCst), 0);
        assert_eq!(harness.catalog.asset_count(), 0);
        assert!(!harness.store.exists(&digest).await.unwrap());
        assert!(harness.store.staging_entries().unwrap().is_empty());

        let response = harness
            .router
            .clone()
            .oneshot(request(
                "PUT",
                &upload_path,
                Body::from(payload.as_slice()),
                false,
            ))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(harness.store.get(&digest).await.unwrap(), payload);
        assert!(harness.store.staging_entries().unwrap().is_empty());
        let verify = Url::parse(
            document["objects"][0]["actions"]["verify"]["href"]
                .as_str()
                .unwrap(),
        )
        .unwrap();
        let verify_path = format!("{}?{}", verify.path(), verify.query().unwrap());
        let verify_body = json!({ "oid": digest.value, "size": payload.len() }).to_string();
        let response = harness
            .router
            .clone()
            .oneshot(request("POST", &verify_path, Body::from(verify_body), true))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(
            harness.catalog.asset_count(),
            0,
            "uploading bytes alone publishes no revision"
        );
        assert_eq!(harness.store.get(&digest).await.unwrap(), payload);
    }

    #[test]
    fn write_routes_accept_only_the_method_used_by_the_hub_client() {
        let paths = [
            ("api/repos/create".to_string(), "POST"),
            ("api/models/hodei/model/preupload/main".to_string(), "POST"),
            ("hodei/model.git/info/lfs/objects/batch".to_string(), "POST"),
            (format!("lfs/put/hodei/model/{DIGEST}/3"), "PUT"),
            (format!("lfs/verify/hodei/model/{DIGEST}"), "POST"),
            ("api/models/hodei/model/commit/main".to_string(), "POST"),
            ("api/models/hodei/model/branch/main".to_string(), "POST"),
        ];
        for (path, allowed) in paths {
            let route = hf::parse_write(&path).expect("a supported write route");
            for method in [
                "GET", "HEAD", "POST", "PUT", "PATCH", "DELETE", "OPTIONS", "TRACE",
            ] {
                let result =
                    require_write_method(&Method::from_bytes(method.as_bytes()).unwrap(), &route);
                if method == allowed {
                    assert!(result.is_ok(), "{method} {path}");
                } else {
                    let response = result.unwrap_err().into_response();
                    assert_eq!(
                        response.status(),
                        StatusCode::METHOD_NOT_ALLOWED,
                        "{method} {path}"
                    );
                    assert_eq!(response.headers()[header::ALLOW], allowed);
                }
            }
        }
    }

    #[tokio::test]
    async fn upload_handler_checks_the_request_method_without_consuming_the_body() {
        use crate::signed_url::{SignedUrls, SigningKey};
        let signer = SignedUrls::new(vec![SigningKey::new("test", &[7; 32]).unwrap()], 60).unwrap();
        let path = format!("/hf/hosted/lfs/put/hodei/model/{DIGEST}/3");
        let scope = Scope {
            method: "PUT",
            path: &path,
            repository: "hosted",
            account: "acme",
            subject: "alice",
        };
        let claims = signer.issue(&scope, 1_000).unwrap();
        for method in ["PUT", "POST", "PATCH", "DELETE", "GET", "HEAD"] {
            let request = Request::builder()
                .method(method)
                .uri(format!("{path}?{}", claims.to_query()))
                .body(Body::from("unconsumed"))
                .unwrap();
            let uri = OriginalUri(request.uri().clone());
            let result = verified_upload_claims(&signer, &request, &uri, "hosted", 1_001);
            if method == "PUT" {
                let accepted = result.expect("the legitimate PUT capability");
                assert_eq!(accepted.account, "acme");
                assert_eq!(accepted.subject, "alice");
            } else {
                assert_eq!(
                    result.unwrap_err().into_response().status(),
                    StatusCode::FORBIDDEN,
                    "{method} must not use a PUT signature"
                );
            }
            assert_eq!(
                axum::body::to_bytes(request.into_body(), 32).await.unwrap(),
                "unconsumed"
            );
        }
        for (request_path, repository, now) in [
            (format!("{path}0?{}", claims.to_query()), "hosted", 1_001),
            (format!("{path}?{}", claims.to_query()), "other", 1_001),
            (
                format!("{path}?{}", claims.to_query()),
                "hosted",
                claims.expires_at + crate::signed_url::CLOCK_SKEW_SECS + 1,
            ),
            (path.clone(), "hosted", 1_001),
        ] {
            let request = Request::builder()
                .method("PUT")
                .uri(request_path)
                .body(Body::empty())
                .unwrap();
            let uri = OriginalUri(request.uri().clone());
            assert_eq!(
                verified_upload_claims(&signer, &request, &uri, repository, now)
                    .unwrap_err()
                    .into_response()
                    .status(),
                StatusCode::FORBIDDEN
            );
        }
    }

    #[test]
    fn upload_capabilities_are_bound_to_the_actual_method_path_and_repository() {
        use crate::signed_url::{SignedUrls, SigningKey};
        let signer = SignedUrls::new(vec![SigningKey::new("test", &[7; 32]).unwrap()], 60).unwrap();
        let path = format!("/hf/hosted/lfs/put/hodei/model/{DIGEST}/3");
        let scope = Scope {
            method: "PUT",
            path: &path,
            repository: "hosted",
            account: "acme",
            subject: "alice",
        };
        let claims = signer.issue(&scope, 1_000).unwrap();
        assert!(
            signer
                .verify("PUT", &path, "hosted", &claims, 1_001)
                .is_ok()
        );
        for method in ["POST", "PATCH", "DELETE", "GET", "HEAD"] {
            assert!(
                signer
                    .verify(method, &path, "hosted", &claims, 1_001)
                    .is_err()
            );
        }
        assert!(
            signer
                .verify("PUT", &format!("{path}0"), "hosted", &claims, 1_001)
                .is_err()
        );
        assert!(
            signer
                .verify("PUT", &path, "other", &claims, 1_001)
                .is_err()
        );
        let expired_at = claims.expires_at + crate::signed_url::CLOCK_SKEW_SECS + 1;
        assert!(
            signer
                .verify("PUT", &path, "hosted", &claims, expired_at)
                .is_err()
        );
    }
}
