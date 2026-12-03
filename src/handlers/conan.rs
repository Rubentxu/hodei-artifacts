//! The **conan** surface: `conan upload` and the resolution of
//! `conan install` from a Conan 2 client against a Hodei repository
//! used as a remote.
//!
//! Lives at `/conan/{repository}/...` and speaks the Conan 2 remote
//! dialect with revisions: the route table and the documents are fixed by
//! `hodei_catalog::conan` (pure, checked against client 2.20.1), and
//! here there are only effects.
//!
//! Each file the client uploads leaves **one immutable asset** whose path
//! carries its recipe revision, its `package_id` and its package revision:
//! `recipes/{n}/{v}/{u}/{c}/{rrev}/{file}` and
//! `packages/{n}/{v}/{u}/{c}/{rrev}/{pid}/{prev}/{file}`. The binaries of
//! two `package_id`s of the same recipe live under different prefixes, and the
//! revisions are versioned identifiers that the server keeps
//! opaque: nothing derives `package_id` from the name or equates version with
//! binary.
//!
//! # Proxy
//!
//! A **proxy** conan repository resolves against the Conan 2 remote that its
//! configuration declares: the route the client asks for is the route the
//! upstream is asked for, and what the upstream answers is what is served --
//! the recipe, the `package_id`, the package revision and the manifests are
//! the upstream's, never rewritten and never mixed with another revision.
//! The bytes of a file live where the hosted surface puts them
//! (`recipes/...` and `packages/...`): the identity of a file is the
//! revision that owns it, and it does not depend on the modality of the
//! repository that holds it. The documents of the dialect (the latest
//! revision, the listing of the revisions, the snapshot of the files) live
//! under `documents/conan/...`, because the upstream republishes them when
//! it publishes a revision: they are metadata and not content.
//!
//! The proxy **never publishes**: `conan upload` against it is a 405. And
//! the proxy **never runs a recipe**: the recipe revision, the `package_id`
//! and the package revision are the ones the upstream declares, and the
//! service checks that the bytes it holds are the ones of that very
//! revision.
//!
//! Authentication is the hub's: the client requests a token with Basic at
//! `/v2/users/authenticate`, and the hub verifies the password **as a
//! bearer credential** and returns it as the token. The token the client
//! stores and sends as `Bearer` is a verifiable credential of the
//! principal, so per-account scoping is the hub's, not its own.

use axum::{
    body::Body,
    extract::{OriginalUri, State},
    http::{HeaderMap, HeaderValue, Method, StatusCode, header},
    response::{IntoResponse, Response},
};
use base64::Engine;
use chrono::{DateTime, Utc};
use hodei_authz::{Credentials, VerifiedContext, verify_principal};
use hodei_catalog::{
    AssetRecord, CatalogError, PackageCoordinates, Publication, RepositoryDescriptor,
    RepositoryFormat, RepositoryMode, UpstreamConfig,
    conan::{self, RecipeRef, Route},
};
use serde_json::{Value, json};
use sha2::Digest as _;
use url::Url;

use super::raw::{
    RawApiError, Resolved, apply_cache_headers, apply_common_headers, the_admission_error,
    the_blob_error, the_content_store, the_context, the_decision, the_proxy_asset_at,
    the_publication_error, the_repository_in, the_resolved_asset, write_the_content,
};
use crate::app_state::AppState;
use crate::audit::AuditResult;
use crate::handlers::{correlation_id, record_audit};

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

impl Failure {
    /// A status and a reason of its own.
    fn plain(status: StatusCode, reason: &str) -> Self {
        Self::Plain(status, reason.to_string())
    }
}

impl IntoResponse for Failure {
    fn into_response(self) -> Response {
        let (status, message) = match self {
            Self::Raw(error) => error.the_verdict(),
            Self::Plain(status, message) => (status, message),
        };
        let mut response = (status, axum::Json(json!({ "error": message }))).into_response();
        if status == StatusCode::UNAUTHORIZED {
            response
                .headers_mut()
                .insert(header::WWW_AUTHENTICATE, HeaderValue::from_static("Basic"));
        }
        response
    }
}

/// The capabilities header: the only thing the client reads from the ping.
///
/// The dialect is fixed by the client: without the header, the remote "does not look like
/// a Conan remote" and the client refuses. `checksum_deploy` is not
/// promised: Artifactory's deduplication is another upload dialect
/// that is not spoken here.
const CAPABILITIES: &str = "revisions";

/// The rest of the path of `/conan/{repository}/{rest}`, undecoded:
/// the protocol rules are the only ones that may interpret a `%2f`.
fn the_split(uri: &OriginalUri) -> Result<(String, String), Failure> {
    let rest = uri
        .path()
        .strip_prefix("/conan/")
        .ok_or(RawApiError::NotFound)?;
    let (repository, rest) = rest.split_once('/').ok_or(RawApiError::NotFound)?;
    if !crate::raw::path::valid_repository_name(repository) || rest.is_empty() {
        return Err(RawApiError::NotFound.into());
    }
    Ok((repository.to_string(), rest.to_string()))
}

/// Any request to `/conan/{repository}/...`.
pub async fn handle(
    State(state): State<AppState>,
    method: Method,
    uri: OriginalUri,
    headers: HeaderMap,
    request: axum::extract::Request<Body>,
) -> Result<Response, Failure> {
    let correlation = correlation_id(&headers, &state.identity);
    let (repository_key, rest) = the_split(&uri)?;
    let Some(route) = conan::parse(&rest) else {
        return Err(RawApiError::NotFound.into());
    };

    // The ping has no resource or account: it is the remote's introduction, and
    // the client requests it before having a token. Without it there is no remote.
    if route == Route::Ping {
        return Ok(ping_response(&correlation));
    }

    // Authentication belongs to the remote, not to a repository: the client
    // exchanges its password for a token before knowing which repositories
    // exist, and check_credentials verifies a token, not a resource.
    match route {
        Route::Authenticate => return the_token(&state, &headers, &correlation).await,
        Route::CheckCredentials => {
            the_context(&state, &headers).await?;
            return Ok(text_response(StatusCode::OK, "", &correlation));
        }
        _ => {}
    }

    let context = the_context(&state, &headers).await?;
    let repository = the_repository_in(
        &state,
        &context,
        &repository_key,
        &[RepositoryFormat::Conan],
    )
    .await?;

    let reading = method == Method::GET || method == Method::HEAD;
    let publishing = method == Method::PUT;
    match (&route, reading, publishing) {
        (_, true, _) => {
            the_decision(
                &state,
                &context,
                crate::actions::download_asset(),
                &repository,
            )?;
            read_route(
                &state,
                &context,
                &repository,
                route,
                uri.query().unwrap_or_default(),
                method == Method::HEAD,
                &correlation,
            )
            .await
        }
        (Route::RecipeFile(_, _, _) | Route::PackageFile(_, _, _, _, _), false, true) => {
            let outcome = async {
                the_decision(
                    &state,
                    &context,
                    crate::actions::upload_asset(),
                    &repository,
                )?;
                if !repository.mode.accepts_client_writes() {
                    return Err(RawApiError::MethodNotAllowed(
                        "this repository does not accept uploads",
                    )
                    .into());
                }
                put_file(&state, &context, &repository, route, request, &correlation).await
            }
            .await;
            // Every write leaves a trace, accepted or not.
            let result = match &outcome {
                Ok(_) => AuditResult::Allowed,
                Err(Failure::Raw(RawApiError::Forbidden)) => AuditResult::Denied,
                Err(_) => AuditResult::Failed,
            };
            record_audit(
                &state,
                context.principal().subject().as_str(),
                context.account().as_str(),
                "publish",
                &format!("{repository_key}/{rest}"),
                result,
                &correlation,
            );
            outcome
        }
        _ => Err(RawApiError::MethodNotAllowed("this conan operation is not supported").into()),
    }
}

/// The ping: the client reads the capabilities from the header and nothing else.
fn ping_response(correlation: &str) -> Response {
    let mut response = (StatusCode::OK, Body::from("ping")).into_response();
    response.headers_mut().insert(
        header::HeaderName::from_static("x-conan-server-capabilities"),
        HeaderValue::from_static(CAPABILITIES),
    );
    apply_common_headers(&mut response, "\"ping\"", correlation);
    response
}

/// The password-for-token exchange.
///
/// The client sends Basic `{user}:{password}`; the hub verifies the
/// password **as the principal's bearer credential** and returns it as
/// the token the client will store and send as `Bearer`. A token that
/// the hub can verify is a verifiable credential: per-account
/// scoping is not invented here, the principal puts it inside the token. The
/// Basic user is decorative: the identity lives in the token, and an
/// identity that is declared without being verified is not an identity.
async fn the_token(
    state: &AppState,
    headers: &HeaderMap,
    correlation: &str,
) -> Result<Response, Failure> {
    let raw = headers
        .get(header::AUTHORIZATION)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.strip_prefix("Basic "))
        .ok_or(Failure::Plain(
            StatusCode::UNAUTHORIZED,
            "the conan authentication needs Basic credentials".to_string(),
        ))?;
    let decoded = base64::engine::general_purpose::STANDARD
        .decode(raw.trim())
        .ok()
        .and_then(|bytes| String::from_utf8(bytes).ok())
        .ok_or(Failure::Plain(
            StatusCode::UNAUTHORIZED,
            "the Basic credentials are not decodable".to_string(),
        ))?;
    let password = decoded
        .split_once(':')
        .map(|(_, password)| password)
        .ok_or(Failure::Plain(
            StatusCode::UNAUTHORIZED,
            "the Basic credentials carry no password".to_string(),
        ))?;
    match verify_principal(state.authenticator.as_ref(), &Credentials::bearer(password)).await {
        Ok(_) => Ok(text_response(StatusCode::OK, password, correlation)),
        Err(_) => Err(Failure::Plain(
            StatusCode::UNAUTHORIZED,
            "wrong user or password".to_string(),
        )),
    }
}

/// A plain-text response: the dialect of authenticate and of
/// check_credentials is text, not JSON.
fn text_response(status: StatusCode, body: &str, correlation: &str) -> Response {
    let mut response = (status, Body::from(body.to_string())).into_response();
    response.headers_mut().insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("text/plain; charset=utf-8"),
    );
    apply_common_headers(&mut response, "\"text\"", correlation);
    response
}

fn json_response(status: StatusCode, value: &Value, correlation: &str) -> Response {
    let mut response = (status, axum::Json(value.clone())).into_response();
    apply_common_headers(&mut response, "\"json\"", correlation);
    response
}

// ---------------------------------------------------------------------------
// Reads
// ---------------------------------------------------------------------------

async fn read_route(
    state: &AppState,
    context: &VerifiedContext,
    repository: &RepositoryDescriptor,
    route: Route,
    query: &str,
    head: bool,
    correlation: &str,
) -> Result<Response, Failure> {
    // A proxy resolves against its upstream: the hosted listing is not
    // consulted, because what the upstream holds is not what this
    // repository holds.
    if repository.mode == RepositoryMode::Proxy {
        return read_proxy(state, context, repository, route, query, head, correlation).await;
    }
    match route {
        Route::Search => {
            let records = assets_under(state, context, repository, "recipes/").await?;
            let mut references: Vec<RecipeRef> = records
                .iter()
                .filter(|record| record.asset_path.ends_with("/conanfile.py"))
                .filter_map(|record| the_recipe_of(&record.asset_path))
                .collect();
            references.sort_by_key(RecipeRef::render);
            references.dedup_by_key(|reference| reference.render());
            let pattern = conan::the_query_of(query);
            let matched: Vec<RecipeRef> = references
                .into_iter()
                .filter(|reference| {
                    pattern
                        .as_deref()
                        .map(|pattern| conan::the_search_matches(pattern, reference))
                        .unwrap_or(true)
                })
                .collect();
            Ok(json_response(
                StatusCode::OK,
                &conan::search_document(&matched),
                correlation,
            ))
        }
        Route::RecipeLatest(reference) => {
            let revisions = recipe_revisions(state, context, repository, &reference).await?;
            let (revision, time) = revisions.last().ok_or(RawApiError::NotFound)?.clone();
            Ok(json_response(
                StatusCode::OK,
                &conan::revision_document(&revision, time),
                correlation,
            ))
        }
        Route::RecipeRevisions(reference) => {
            let revisions = recipe_revisions(state, context, repository, &reference).await?;
            if revisions.is_empty() {
                return Err(RawApiError::NotFound.into());
            }
            Ok(json_response(
                StatusCode::OK,
                &conan::revisions_document(&revisions),
                correlation,
            ))
        }
        Route::RecipeSnapshot(reference, revision) => {
            let files = recipe_files(state, context, repository, &reference, &revision).await?;
            Ok(json_response(
                StatusCode::OK,
                &conan::snapshot_document(&files),
                correlation,
            ))
        }
        Route::RecipeFile(reference, revision, file) => {
            let path = reference.recipe_file_path(&revision, &file);
            read_asset(state, context, repository, &path, head, correlation).await
        }
        Route::PackageIds(reference, revision) | Route::PackageSearch(reference, revision) => {
            let prefix = reference.packages_prefix(&revision);
            let records = assets_under(state, context, repository, &prefix).await?;
            let mut ids: Vec<String> = records
                .iter()
                .filter_map(|record| the_segment(&record.asset_path, 6))
                .collect();
            ids.sort();
            ids.dedup();
            let document: Value = ids
                .into_iter()
                .map(|id| (id, json!({})))
                .collect::<serde_json::Map<_, _>>()
                .into();
            Ok(json_response(StatusCode::OK, &document, correlation))
        }
        Route::PackageLatest(reference, revision, package_id) => {
            let revisions = package_revisions(
                state,
                context,
                repository,
                &reference,
                &revision,
                &package_id,
            )
            .await?;
            let (package_revision, time) = revisions.last().ok_or(RawApiError::NotFound)?.clone();
            Ok(json_response(
                StatusCode::OK,
                &conan::revision_document(&package_revision, time),
                correlation,
            ))
        }
        Route::PackageRevisions(reference, revision, package_id) => {
            let revisions = package_revisions(
                state,
                context,
                repository,
                &reference,
                &revision,
                &package_id,
            )
            .await?;
            if revisions.is_empty() {
                return Err(RawApiError::NotFound.into());
            }
            Ok(json_response(
                StatusCode::OK,
                &conan::revisions_document(&revisions),
                correlation,
            ))
        }
        Route::PackageSnapshot(reference, revision, package_id, package_revision) => {
            let files = package_files(
                state,
                context,
                repository,
                &reference,
                &revision,
                &package_id,
                &package_revision,
            )
            .await?;
            Ok(json_response(
                StatusCode::OK,
                &conan::snapshot_document(&files),
                correlation,
            ))
        }
        Route::PackageFile(reference, revision, package_id, package_revision, file) => {
            let path =
                reference.package_file_path(&revision, &package_id, &package_revision, &file);
            read_asset(state, context, repository, &path, head, correlation).await
        }
        Route::Ping | Route::Authenticate | Route::CheckCredentials => {
            Err(RawApiError::MethodNotAllowed("this conan operation is not supported").into())
        }
    }
}

/// The `index` segment of an asset path, if it has the form the
/// protocol writes.
///
/// `recipes/{n}/{v}/{u}/{c}/{rrev}/{file}` and
/// `packages/{n}/{v}/{u}/{c}/{rrev}/{pid}/{prev}/{file}`: the position belongs
/// to the protocol, not to the string, and a path that lacks it is not a
/// reference of this dialect.
fn the_segment(path: &str, index: usize) -> Option<String> {
    path.split('/').nth(index).map(str::to_string)
}

/// The reference of a recipe from its asset path.
fn the_recipe_of(path: &str) -> Option<RecipeRef> {
    let parts: Vec<&str> = path.split('/').collect();
    if parts.len() < 6 || parts[0] != "recipes" {
        return None;
    }
    Some(RecipeRef {
        name: parts[1].to_string(),
        version: parts[2].to_string(),
        user: parts[3].to_string(),
        channel: parts[4].to_string(),
    })
}

/// The assets under a prefix, in the principal's account.
async fn assets_under(
    state: &AppState,
    context: &VerifiedContext,
    repository: &RepositoryDescriptor,
    prefix: &str,
) -> Result<Vec<AssetRecord>, Failure> {
    let (reader, _) = super::raw::the_catalog(state)?;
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

/// The recipe revisions of a recipe, with the time of their first upload.
///
/// A revision is the sum of its files, and the time that identifies it
/// is that of the first one to arrive: a revision listing does not rewrite
/// history, it orders it.
async fn recipe_revisions(
    state: &AppState,
    context: &VerifiedContext,
    repository: &RepositoryDescriptor,
    reference: &RecipeRef,
) -> Result<Vec<(String, DateTime<Utc>)>, Failure> {
    let records = assets_under(state, context, repository, &reference.recipe_prefix()).await?;
    Ok(the_revisions_of(&records, 5))
}

/// The package revisions of a `package_id`, with the time of their first
/// upload.
async fn package_revisions(
    state: &AppState,
    context: &VerifiedContext,
    repository: &RepositoryDescriptor,
    reference: &RecipeRef,
    revision: &str,
    package_id: &str,
) -> Result<Vec<(String, DateTime<Utc>)>, Failure> {
    let records = assets_under(
        state,
        context,
        repository,
        &reference.package_prefix(revision, package_id),
    )
    .await?;
    Ok(the_revisions_of(&records, 7))
}

/// Groups the assets by their revision segment and orders by time.
fn the_revisions_of(
    records: &[AssetRecord],
    revision_index: usize,
) -> Vec<(String, DateTime<Utc>)> {
    let mut revisions: Vec<(String, DateTime<Utc>)> = Vec::new();
    for record in records {
        let Some(revision) = the_segment(&record.asset_path, revision_index) else {
            continue;
        };
        match revisions.iter_mut().find(|(known, _)| *known == revision) {
            Some((_, time)) => *time = (*time).min(record.updated_at),
            None => revisions.push((revision, record.updated_at)),
        }
    }
    revisions.sort_by_key(|(_, time)| *time);
    revisions
}

/// The files of a recipe revision: the relative path and its size.
async fn recipe_files(
    state: &AppState,
    context: &VerifiedContext,
    repository: &RepositoryDescriptor,
    reference: &RecipeRef,
    revision: &str,
) -> Result<Vec<(String, u64)>, Failure> {
    let prefix = reference.revision_prefix(revision);
    the_files_under(state, context, repository, &prefix).await
}

/// The files of a package revision: the relative path and its size.
async fn package_files(
    state: &AppState,
    context: &VerifiedContext,
    repository: &RepositoryDescriptor,
    reference: &RecipeRef,
    revision: &str,
    package_id: &str,
    package_revision: &str,
) -> Result<Vec<(String, u64)>, Failure> {
    let prefix = reference.package_revision_prefix(revision, package_id, package_revision);
    the_files_under(state, context, repository, &prefix).await
}

/// The files under a prefix, with their path relative to the prefix.
async fn the_files_under(
    state: &AppState,
    context: &VerifiedContext,
    repository: &RepositoryDescriptor,
    prefix: &str,
) -> Result<Vec<(String, u64)>, Failure> {
    let records = assets_under(state, context, repository, prefix).await?;
    let boundary = format!("{prefix}/");
    Ok(records
        .into_iter()
        .filter_map(|record| {
            let file = record.asset_path.strip_prefix(&boundary)?.to_string();
            Some((file, record.size_bytes))
        })
        .collect())
}

/// The bytes of an asset, verified against its catalog row.
async fn read_asset(
    state: &AppState,
    context: &VerifiedContext,
    repository: &RepositoryDescriptor,
    asset_path: &str,
    head: bool,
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
    crate::trust::admit(state, context.account().as_str(), &backing, &asset.digest)
        .await
        .map_err(the_admission_error)?;
    let etag = crate::raw::conditional::the_etag(&asset.digest);
    let bytes = if head {
        Vec::new()
    } else {
        let store = the_content_store(state)?;
        store
            .get(&asset.digest)
            .await
            .map_err(|error| the_blob_error(&error))?
            .to_vec()
    };
    let length = if head {
        asset.size_bytes as usize
    } else {
        bytes.len()
    };
    let mut response = body_response(
        StatusCode::OK,
        bytes,
        "application/octet-stream",
        &etag,
        correlation,
    );
    apply_cache_headers(&mut response, &served);
    apply_common_headers(&mut response, &etag, correlation);
    if head && let Ok(value) = HeaderValue::from_str(&length.to_string()) {
        response.headers_mut().insert(header::CONTENT_LENGTH, value);
    }
    Ok(response)
}

fn body_response(
    status: StatusCode,
    body: Vec<u8>,
    content_type: &str,
    etag: &str,
    correlation: &str,
) -> Response {
    let mut response = (status, Body::from(body)).into_response();
    if let Ok(value) = HeaderValue::from_str(content_type) {
        response.headers_mut().insert(header::CONTENT_TYPE, value);
    }
    response.headers_mut().insert(
        header::HeaderName::from_static("x-content-type-options"),
        HeaderValue::from_static("nosniff"),
    );
    apply_common_headers(&mut response, etag, correlation);
    response
}

// ---------------------------------------------------------------------------
// Proxy
// ---------------------------------------------------------------------------

/// The proxy read: the upstream's answer, kept and served as it is.
///
/// The route the client asked for is the route the upstream is asked
/// for: the proxy does not translate the dialect, it forwards it. What
/// comes back is what is served --the recipe revision, the
/// `package_id`, the package revision and the manifests are the
/// upstream's-- and the bytes of a file are kept under the path that
/// names their revision, so that two revisions never share a byte.
///
/// The scope of the upstream's configuration is what says which assets
/// may be requested at all: an asset outside the scope is not even
/// asked for.
async fn read_proxy(
    state: &AppState,
    context: &VerifiedContext,
    repository: &RepositoryDescriptor,
    route: Route,
    query: &str,
    head: bool,
    correlation: &str,
) -> Result<Response, Failure> {
    let upstream = UpstreamConfig::of(&repository.config)
        .ok()
        .flatten()
        .ok_or_else(|| Failure::plain(StatusCode::BAD_GATEWAY, "the proxy is not configured"))?;
    let (asset_path, url) = the_upstream_target(&upstream, &route, query)?;
    // The client reads the documents as JSON and refuses anything else:
    // the type is the one the dialect declares, not the one the upstream
    // happened to answer with.
    let content_type = if conan::is_content_path(&asset_path) {
        "application/octet-stream"
    } else {
        "application/json"
    };
    let served = the_proxy_asset_at(
        state,
        context,
        repository,
        &asset_path,
        Some(url),
        Some(content_type),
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
    let etag = crate::raw::conditional::the_etag(&served.asset.digest);
    let bytes = if head {
        Vec::new()
    } else {
        let store = the_content_store(state)?;
        store
            .get(&served.asset.digest)
            .await
            .map_err(|error| the_blob_error(&error))?
            .to_vec()
    };
    let length = if head {
        served.asset.size_bytes as usize
    } else {
        bytes.len()
    };
    let mut response = body_response(StatusCode::OK, bytes, content_type, &etag, correlation);
    apply_cache_headers(&mut response, &Some((served.status, served.provenance)));
    apply_common_headers(&mut response, &etag, correlation);
    if head && let Ok(value) = HeaderValue::from_str(&length.to_string()) {
        response.headers_mut().insert(header::CONTENT_LENGTH, value);
    }
    Ok(response)
}

/// The asset path of a route and the URL the upstream is asked for.
///
/// The asset path is where the bytes are kept and the URL is what is
/// requested: the two are different things, and the URL is always built
/// from the base that the configuration declares.
fn the_upstream_target(
    upstream: &UpstreamConfig,
    route: &Route,
    query: &str,
) -> Result<(String, Url), Failure> {
    if let Route::Search = route {
        let mut url = the_upstream_url(upstream, "v2/conans/search")?;
        // The pattern travels in the query, and the query is the
        // upstream's to read: it is forwarded as it came.
        if !query.is_empty() {
            url.set_query(Some(query));
        }
        return Ok((the_search_asset_path(query), url));
    }
    let asset_path = route.the_asset_path().ok_or_else(|| {
        Failure::plain(
            StatusCode::NOT_FOUND,
            "this conan route has no asset of its own",
        )
    })?;
    let path = route.the_upstream_path().ok_or_else(|| {
        Failure::plain(
            StatusCode::NOT_FOUND,
            "this conan route has no path in the upstream",
        )
    })?;
    Ok((asset_path, the_upstream_url(upstream, &path)?))
}

/// The URL of a path in the upstream.
///
/// The base is the one that the configuration declares and the path is
/// the one that the grammar validated: the segments are pushed one by
/// one, so that no path can change the host, the scheme or escape the
/// base.
fn the_upstream_url(upstream: &UpstreamConfig, path: &str) -> Result<Url, Failure> {
    let mut url = upstream.base.clone();
    {
        let Ok(mut segments) = url.path_segments_mut() else {
            return Err(Failure::plain(
                StatusCode::BAD_GATEWAY,
                "the upstream has no path to address",
            ));
        };
        // The base ends in `/`: the last empty segment is removed so that
        // the path does not generate a `//`.
        segments.pop_if_empty();
        for segment in path.split('/') {
            if segment.is_empty() || segment == "." || segment == ".." {
                return Err(Failure::plain(
                    StatusCode::BAD_GATEWAY,
                    "the path of the upstream is not clean",
                ));
            }
            segments.push(segment);
        }
    }
    Ok(url)
}

/// The asset path of a search.
///
/// The pattern is in the query and the query is not a path: the path
/// names the pattern by its digest, so that two searches never share a
/// document and the same search always does.
fn the_search_asset_path(query: &str) -> String {
    let digest = sha2::Sha256::digest(query.as_bytes());
    let hex: String = digest.iter().map(|byte| format!("{byte:02x}")).collect();
    format!("{}search/{hex}", conan::DOCUMENTS_PREFIX)
}

// ---------------------------------------------------------------------------
// Writes
// ---------------------------------------------------------------------------

/// The catalog coordinates for ONE conan file.
///
/// The catalog identifies content by (name, version) and that
/// identity is immutable: each file of the dialect is its own
/// content, so its version carries its whole conan identity --the
/// revision, the `package_id` and the package revision when it
/// has one--. The name remains that of the conan recipe: it is what the
/// format calls a package.
fn the_file_coordinates(
    reference: &RecipeRef,
    revision: &str,
    package_id: Option<&str>,
    package_revision: Option<&str>,
    _sources: Option<&str>,
    file: &str,
) -> PackageCoordinates {
    let mut version = format!(
        "{}@{}/{}#{}",
        reference.version, reference.user, reference.channel, revision
    );
    if let Some(package_id) = package_id {
        version.push_str(&format!("#{package_id}"));
    }
    if let Some(package_revision) = package_revision {
        version.push_str(&format!("#{package_revision}"));
    }
    version.push_str(&format!("#{file}"));
    PackageCoordinates {
        package_name: reference.name.clone(),
        package_version: version,
    }
}

/// The upload of a file: the path is determined by the revision the
/// client declares, and the content is immutable.
///
/// Resending the same thing is an echo of an interrupted upload, not a
/// rewrite: the same digest at the same address is a yes. Different
/// content at the same address is a no, because revisions are
/// versioned identifiers: an `rrev`/`prev` that changes bytes is not
/// a revision, it is another one.
async fn put_file(
    state: &AppState,
    context: &VerifiedContext,
    repository: &RepositoryDescriptor,
    route: Route,
    request: axum::extract::Request<Body>,
    correlation: &str,
) -> Result<Response, Failure> {
    let (asset_path, coordinates, what) = match route {
        Route::RecipeFile(reference, revision, file) => {
            let coordinates = the_file_coordinates(&reference, &revision, None, None, None, &file);
            (
                reference.recipe_file_path(&revision, &file),
                coordinates,
                format!("recipe {} rrev {revision}", reference.render()),
            )
        }
        Route::PackageFile(reference, revision, package_id, package_revision, file) => {
            let coordinates = the_file_coordinates(
                &reference,
                &revision,
                Some(&package_id),
                Some(&package_revision),
                None,
                &file,
            );
            (
                reference.package_file_path(&revision, &package_id, &package_revision, &file),
                coordinates,
                format!(
                    "package {} rrev {revision} pid {package_id} prev {package_revision}",
                    reference.render()
                ),
            )
        }
        _ => return Err(RawApiError::MethodNotAllowed("only conan files can be uploaded").into()),
    };

    let limit = state.max_body_size.saturating_add(1024 * 1024);
    let body = axum::body::to_bytes(request.into_body(), limit)
        .await
        .map_err(|_| Failure::Raw(RawApiError::PayloadTooLarge))?;

    let (digest, length) = write_the_content(
        state,
        context.account().as_str(),
        Body::from(body.to_vec()),
        None,
        None,
    )
    .await?;

    let (_, writer) = super::raw::the_catalog(state)?;
    let publication = Publication {
        repository: repository.repo_key.clone(),
        asset_path,
        coordinates,
        digest,
        size_bytes: length,
        tags: Vec::new(),
        actor: context.principal().subject().as_str().to_string(),
        correlation_id: correlation.to_string(),
        overwrite: false,
        precondition: None,
        subject: None,
    };
    match writer
        .publish(context.account().as_str(), publication)
        .await
    {
        Ok(_) => Ok(text_response(StatusCode::OK, "", correlation)),
        Err(CatalogError::Conflict { .. }) => Err(Failure::Plain(
            StatusCode::CONFLICT,
            format!("{what} is already published with another content"),
        )),
        Err(error) => Err(Failure::from(the_publication_error(&error))),
    }
}
