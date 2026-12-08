//! The **cargo** surface: `cargo publish` and the sparse resolution of
//! `cargo add` / `cargo build` against a Hodei repository.
//!
//! Lives at `/cargo/{repository}/...` and speaks the registry protocol in
//! its sparse variant: the grammar of paths and documents is in
//! `hodei_catalog::cargo` (pure) and here there is only what needs effects.
//!
//! Each published version leaves **two immutable assets**: the bytes of the
//! .crate at `{name}/-/{name}-{version}.crate` and its index line at
//! `{name}/-/index/{version}.json`. The index is assembled by listing those
//! documents, never by rewriting them: a published version is forever,
//! and two concurrent publishers cannot overwrite each other because each
//! one writes its own version.
//!
//! # Proxy
//!
//! A **proxy** cargo repository resolves against the sparse upstream its
//! configuration declares: a crate's index document is fetched from the
//! sparse path the client asked for (and served **byte for byte**, without
//! reordering or rewriting: the order and the cksums are the upstream's) and
//! the .crate is fetched through the `dl` template the upstream's config.json
//! declares. The index and the config are **metadata** revalidated by TTL
//! with the common proxy cache (an upstream yank shows up when the TTL
//! expires); the .crate is immutable content. The download verifies the
//! cksum its index line declares: bytes that do not match the index are not
//! served.
//!
//! The proxy **never publishes**: `cargo publish` against it is a 405. And a
//! name that a **hosted** repository of the account already knows is
//! reserved: the proxy blocks it and does not fall through to the upstream,
//! neither from cache nor live: the upstream cannot impersonate what the
//! hosted one already published.
//!
//! # Group
//!
//! A **group** cargo repository is an ordered list of members (hosted and
//! proxy) behind one sparse index. The composition is per crate and version,
//! and the download follows the line that won:
//!
//! - The members are walked in the order their configuration declares, and
//!   that order is the precedence: the first member that offers a version
//!   owns it — its index line, its checksum and its bytes. A later member
//!   that offers the same version with the same checksum adds nothing; with
//!   a **different** checksum the composition stops with an explicit 409:
//!   the members disagree about the bytes of one version, and serving the
//!   first arbitrarily would hide a disagreement the operator has to
//!   resolve.
//! - A name a **hosted** repository of the account already knows is
//!   reserved, exactly as it is for a standalone proxy: the proxy members of
//!   the group do not contribute anything for that crate (neither live nor
//!   from the cache), the hosted members still contribute theirs, and a
//!   group with no hosted answer for it answers 409. WHO holds the name is
//!   Cedar's secret to keep: a holder the principal cannot read is never
//!   named — for that caller the answer is indistinguishable from a crate
//!   nobody has, and the impersonation is blocked all the same.
//! - Cedar decides on the group **and** on each member: a member the
//!   principal cannot read is omitted from the walk, and the group never
//!   grants what the direct path would refuse — the trust channel admits
//!   the digests of a member's offering exactly as the member's direct
//!   path does.
//! - AVAILABILITY and INTEGRITY are typed, never guessed from a message. A
//!   member that cannot reach its upstream (offline, timeout, failed
//!   delivery) is a miss: the next member is tried, and the outage is only
//!   answered when nobody served what was asked; what a proxy member
//!   already holds in its cache keeps being served without network. A
//!   member whose content, transport or route fails an integrity or
//!   security rule (unverified bytes, excess or incomplete bodies, refused
//!   redirects, a forbidden egress route, a rotted cache blob) stops the
//!   walk: walking past a verdict about the bytes would serve what the
//!   member itself refused to vouch for.
//! - The `config.json` of the group is this service's: the client reads the
//!   composed index and downloads every version here, whatever member
//!   backs it. The group never publishes.

use axum::{
    body::Body,
    extract::{OriginalUri, State},
    http::{HeaderMap, HeaderValue, Method, StatusCode, header},
    response::{IntoResponse, Response},
};
use hodei_catalog::{
    CatalogError, PackageCoordinates, Publication, RepositoryDescriptor, RepositoryFormat,
    RepositoryMode,
    cargo::{self, CargoError, CompositionError, OfferedLine, Route},
};
use hodei_evidence::ContentDigest;
use hodei_hub::blob::BlobError;
use serde_json::{Value, json};
use url::Url;

use super::raw::{
    ProxyServed, RawApiError, apply_cache_headers, apply_common_headers, the_admission_error,
    the_blob_error, the_catalog, the_content_store, the_context, the_decision, the_proxy_asset,
    the_proxy_asset_at, the_publication_error, the_repository_in, write_the_content,
};
use super::raw_group::{Step, global_only, record_resolution, the_governed_leaves, trail_text};
use crate::app_state::AppState;
use crate::audit::AuditResult;
use crate::handlers::{correlation_id, record_audit};
use crate::public_url::TheOrigin;
use crate::raw::conditional;

/// What happens to a request that cannot be served.
#[derive(Debug)]
pub enum Failure {
    /// An error from the shared surface.
    Raw(RawApiError),
    /// An error from the cargo protocol.
    Cargo(CargoError),
    /// A status and a reason.
    Plain(StatusCode, String),
}

impl From<RawApiError> for Failure {
    fn from(error: RawApiError) -> Self {
        Self::Raw(error)
    }
}

impl From<CargoError> for Failure {
    fn from(error: CargoError) -> Self {
        Self::Cargo(error)
    }
}

impl Failure {
    fn plain(status: StatusCode, reason: &str) -> Self {
        Self::Plain(status, reason.to_string())
    }
}

impl IntoResponse for Failure {
    fn into_response(self) -> Response {
        let (status, message) = match self {
            Self::Raw(error) => error.the_verdict(),
            Self::Cargo(error) => (
                if matches!(error, CargoError::InvalidPath(_)) {
                    StatusCode::NOT_FOUND
                } else {
                    StatusCode::BAD_REQUEST
                },
                error.message(),
            ),
            Self::Plain(status, message) => (status, message),
        };
        let mut response = (status, axum::Json(json!({ "error": message }))).into_response();
        if status == StatusCode::UNAUTHORIZED {
            response
                .headers_mut()
                .insert(header::WWW_AUTHENTICATE, HeaderValue::from_static("Bearer"));
        }
        response
    }
}

/// The rest of the path of `/cargo/{repository}/{rest}`, undecoded:
/// the protocol rules are the only ones that may interpret a `%2f`.
fn the_split(uri: &OriginalUri) -> Result<(String, String), Failure> {
    let rest = uri
        .path()
        .strip_prefix("/cargo/")
        .ok_or(RawApiError::NotFound)?;
    let (repository, rest) = rest.split_once('/').ok_or(RawApiError::NotFound)?;
    if !crate::raw::path::valid_repository_name(repository) || rest.is_empty() {
        return Err(RawApiError::NotFound.into());
    }
    Ok((repository.to_string(), rest.to_string()))
}

/// The base URL of the index as the client sees it.
///
/// The origin is decided by the deployment and not by the request: the `Host` and
/// `X-Forwarded-Proto` of a request can be written by anyone, and
/// a URL the client moves is a URL the client poisons.
fn the_base(origin: &TheOrigin, repository: &str) -> Result<String, Failure> {
    origin
        .url(&format!("/cargo/{repository}"))
        .ok_or(RawApiError::BadRequest(
            "the public address of the registry is unknown: the Host header is missing or invalid",
        ))
        .map_err(Failure::from)
}

/// Cargo sends the token without a scheme: `Authorization: <jwt>`. The shared
/// surface only speaks Bearer, so the header is normalized here.
fn normalize_authorization(headers: &mut HeaderMap) {
    let raw = headers
        .get(header::AUTHORIZATION)
        .and_then(|value| value.to_str().ok())
        .filter(|value| {
            !value.is_empty()
                && !value.contains(' ')
                && !value.to_ascii_lowercase().starts_with("bearer")
        })
        .map(str::to_string);
    if let Some(token) = raw
        && let Ok(value) = HeaderValue::from_str(&format!("Bearer {token}"))
    {
        headers.insert(header::AUTHORIZATION, value);
    }
}

/// Any request to `/cargo/{repository}/...`.
pub async fn handle(
    State(state): State<AppState>,
    origin: TheOrigin,
    method: Method,
    uri: OriginalUri,
    mut headers: HeaderMap,
    request: axum::extract::Request<Body>,
) -> Result<Response, Failure> {
    normalize_authorization(&mut headers);
    let context = the_context(&state, &headers).await?;
    let correlation = correlation_id(&headers, &state.identity);
    let (repository_key, rest) = the_split(&uri)?;
    let route = Route::parse(&rest)?;
    let repository = the_repository_in(
        &state,
        &context,
        &repository_key,
        &[RepositoryFormat::Cargo],
    )
    .await?;

    let reading = method == Method::GET || method == Method::HEAD;
    let publishing = method == Method::PUT;
    match (&route, reading, publishing) {
        (Route::Config, true, _) => {
            the_decision(
                &state,
                &context,
                crate::actions::download_asset(),
                &repository,
            )?;
            // The config.json is ALWAYS this service's, also on a proxy:
            // the client downloads here, not from the upstream.
            let body = cargo::config_json(&the_base(&origin, &repository_key)?);
            Ok(json_response(StatusCode::OK, &body, None, &correlation))
        }
        (Route::Index { name }, true, _) => {
            let outcome = match repository.mode {
                RepositoryMode::Proxy => {
                    read_proxy_index(
                        &state,
                        &context,
                        &repository,
                        name,
                        method == Method::HEAD,
                        &correlation,
                    )
                    .await
                }
                RepositoryMode::Group => {
                    read_group_index(
                        &state,
                        &context,
                        &repository,
                        name,
                        method == Method::HEAD,
                        &headers,
                        &correlation,
                    )
                    .await
                }
                _ => {
                    read_index(
                        &state,
                        &context,
                        &repository,
                        name,
                        method == Method::HEAD,
                        &headers,
                        &correlation,
                    )
                    .await
                }
            };
            record_outcome(
                &state,
                &context,
                &repository_key,
                name,
                &outcome,
                &correlation,
            );
            outcome
        }
        (Route::Download { name, version }, true, _) => {
            let outcome = match repository.mode {
                RepositoryMode::Proxy => {
                    read_proxy_download(
                        &state,
                        &context,
                        &repository,
                        name,
                        version,
                        method == Method::HEAD,
                        &correlation,
                    )
                    .await
                }
                RepositoryMode::Group => {
                    read_group_download(
                        &state,
                        &context,
                        &repository,
                        name,
                        version,
                        method == Method::HEAD,
                        &correlation,
                    )
                    .await
                }
                _ => {
                    let asset_path = format!("{name}/-/{name}-{version}.crate");
                    read_crate(
                        &state,
                        &context,
                        repository.clone(),
                        &asset_path,
                        method == Method::HEAD,
                        &correlation,
                    )
                    .await
                }
            };
            record_outcome(
                &state,
                &context,
                &repository_key,
                name,
                &outcome,
                &correlation,
            );
            outcome
        }
        (Route::Publish, false, true) => {
            if repository.mode != RepositoryMode::Hosted {
                return Err(Failure::plain(
                    StatusCode::METHOD_NOT_ALLOWED,
                    "only a hosted cargo repository publishes: the upstream of a proxy is the \
                     only writer there, and a group has no bytes of its own",
                ));
            }
            publish(&state, &context, &repository, request, &correlation).await
        }
        (Route::Publish, false, _) => {
            Err(RawApiError::MethodNotAllowed("cargo publish is a PUT of the whole payload").into())
        }
        _ => Err(RawApiError::MethodNotAllowed("this cargo operation is not supported").into()),
    }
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

fn record_outcome(
    state: &AppState,
    context: &hodei_authz::VerifiedContext,
    repository: &str,
    name: &str,
    outcome: &Result<Response, Failure>,
    correlation: &str,
) {
    let result = match outcome {
        Ok(_) => AuditResult::Allowed,
        Err(Failure::Raw(RawApiError::Forbidden)) => AuditResult::Denied,
        Err(_) => AuditResult::Failed,
    };
    record_audit(
        state,
        context.principal().subject().as_str(),
        context.account().as_str(),
        "download",
        &format!("{repository}/{name}"),
        result,
        correlation,
    );
}

// ---------------------------------------------------------------------------
// Reads
// ---------------------------------------------------------------------------

/// The sparse index of a crate: the NDJSON concatenation of its lines,
/// ordered by version. There is no document to rewrite: it is assembled.
async fn read_index(
    state: &AppState,
    context: &hodei_authz::VerifiedContext,
    repository: &RepositoryDescriptor,
    name: &str,
    head: bool,
    headers: &HeaderMap,
    correlation: &str,
) -> Result<Response, Failure> {
    the_decision(state, context, crate::actions::download_asset(), repository)?;
    let (reader, _) = the_catalog(state)?;
    let store = the_content_store(state)?;
    let records = reader
        .assets_under(
            context.account().as_str(),
            &repository.repo_key,
            &cargo::Route::version_prefix(name),
        )
        .await
        .map_err(|error| Failure::from(the_publication_error_ref(&error)))?;

    let allowed = match crate::trust::servable(state, context.account().as_str(), repository).await
    {
        Ok(allowed) => allowed,
        Err(error) => return Err(the_admission_error(error).into()),
    };
    let mut lines: Vec<(semver::Version, Value)> = Vec::new();
    for record in records {
        let bytes = store
            .get(&record.digest)
            .await
            .map_err(|error| the_blob_error(&error))?;
        let line: Value = serde_json::from_slice(&bytes).map_err(|_| {
            Failure::plain(
                StatusCode::BAD_GATEWAY,
                "a stored index document is not a valid line",
            )
        })?;
        let version =
            semver::Version::parse(line["vers"].as_str().unwrap_or_default()).map_err(|_| {
                Failure::plain(
                    StatusCode::BAD_GATEWAY,
                    "a stored index document has an unusable version",
                )
            })?;
        if let Some(allowed) = &allowed
            && !line["cksum"]
                .as_str()
                .is_some_and(|cksum| allowed.contains(&cksum.to_lowercase()))
        {
            continue;
        }
        lines.push((version, line));
    }
    if lines.is_empty() {
        // The one canonical no-answer: the crate does not exist here, and
        // the verdict is the same the whole surface answers.
        return Err(RawApiError::NotFound.into());
    }
    lines.sort_by(|left, right| left.0.cmp(&right.0));
    let mut body = String::new();
    for (_, line) in &lines {
        body.push_str(&serde_json::to_string(line).expect("a line serializes"));
        body.push('\n');
    }
    let digest = ContentDigest::of_bytes(body.as_bytes());
    let etag = conditional::the_etag(&digest);
    if let Some(response) = conditional_read(&etag, headers, correlation, head, body.as_bytes())? {
        return Ok(response);
    }
    Ok(body_response(
        StatusCode::OK,
        body.into_bytes(),
        "application/json",
        &etag,
        correlation,
    ))
}

/// The bytes of a .crate, verified against its asset.
async fn read_crate(
    state: &AppState,
    context: &hodei_authz::VerifiedContext,
    repository: RepositoryDescriptor,
    asset_path: &str,
    head: bool,
    correlation: &str,
) -> Result<Response, Failure> {
    the_decision(
        state,
        context,
        crate::actions::download_asset(),
        &repository,
    )?;
    let resolved =
        super::raw::the_resolved_asset(state, context, repository, asset_path, correlation).await?;
    let super::raw::Resolved {
        asset,
        served,
        resolved_by: _,
        repository: backing,
    } = resolved;
    crate::trust::admit(state, context.account().as_str(), &backing, &asset.digest)
        .await
        .map_err(the_admission_error)?;
    let etag = conditional::the_etag(&asset.digest);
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

/// `If-None-Match` against the index etag: a 304 says it did not change.
fn conditional_read(
    etag: &str,
    headers: &HeaderMap,
    correlation: &str,
    head: bool,
    body: &[u8],
) -> Result<Option<Response>, Failure> {
    match conditional::the_read_condition(
        conditional::the_if_match(headers).as_deref(),
        conditional::the_if_none_match(headers).as_deref(),
        Some(etag),
    ) {
        conditional::ReadOutcome::Failed => Err(RawApiError::PreconditionFailed.into()),
        conditional::ReadOutcome::NotModified => {
            let mut response = StatusCode::NOT_MODIFIED.into_response();
            apply_common_headers(&mut response, etag, correlation);
            Ok(Some(response))
        }
        conditional::ReadOutcome::Serve => Ok(if head {
            let mut response = StatusCode::OK.into_response();
            apply_common_headers(&mut response, etag, correlation);
            if let Ok(value) = HeaderValue::from_str(&body.len().to_string()) {
                response.headers_mut().insert(header::CONTENT_LENGTH, value);
            }
            Some(response)
        } else {
            None
        }),
    }
}

fn body_response(
    status: StatusCode,
    body: Vec<u8>,
    content_type: &str,
    etag: &str,
    correlation: &str,
) -> Response {
    let mut response = (status, Body::from(body)).into_response();
    apply_common_headers(&mut response, etag, correlation);
    response.headers_mut().insert(
        header::CONTENT_TYPE,
        HeaderValue::from_str(content_type).expect("a content type"),
    );
    response.headers_mut().insert(
        header::HeaderName::from_static("x-content-type-options"),
        HeaderValue::from_static("nosniff"),
    );
    response
}

/// Publish: the version is immutable, and that is stated before writing anything.
async fn publish(
    state: &AppState,
    context: &hodei_authz::VerifiedContext,
    repository: &RepositoryDescriptor,
    request: axum::extract::Request<Body>,
    correlation: &str,
) -> Result<Response, Failure> {
    the_decision(state, context, crate::actions::upload_asset(), repository)?;
    if !repository.mode.accepts_client_writes() {
        return Err(
            RawApiError::MethodNotAllowed("this repository does not accept uploads").into(),
        );
    }
    let limit = state.max_body_size.saturating_add(1024 * 1024);
    let body = axum::body::to_bytes(request.into_body(), limit)
        .await
        .map_err(|_| Failure::Raw(RawApiError::PayloadTooLarge))?;
    let new = cargo::parse_publish(&body)?;
    let declared_name = new
        .header
        .get("name")
        .and_then(Value::as_str)
        .ok_or(CargoError::InvalidPayload("the header has no crate name"))?;
    let name = cargo::normalize(declared_name)?;
    let version = new
        .header
        .get("vers")
        .and_then(Value::as_str)
        .filter(|version| cargo::valid_version(version))
        .ok_or(CargoError::InvalidPayload(
            "the header has no version in strict semver",
        ))?
        .to_string();
    let cksum = cargo::cksum(new.file);

    let doc_path = cargo::Route::crate_asset_path(&name, &version);
    let crate_path = format!("{name}/-/{name}-{version}.crate");
    let (_, writer) = the_catalog(state)?;

    // An already-published version is forever: an identical one is a yes,
    // a different one is a no that explains why.
    if let Some(existing) = existing_line(state, context, &repository.repo_key, &doc_path).await? {
        if existing["cksum"].as_str() == Some(cksum.as_str()) {
            return Ok(json_response(
                StatusCode::OK,
                &json!({ "ok": true }),
                None,
                correlation,
            ));
        }
        return Err(Failure::plain(
            StatusCode::CONFLICT,
            &format!(
                "version {version} of {name} is already published; a published version is immutable"
            ),
        ));
    }

    let line = cargo::index_line(&new.header, &cksum)?;
    let line_bytes = serde_json::to_vec(&line).expect("a line serializes");

    // 1. The .crate bytes, swapped in before the catalog.
    let (crate_digest, crate_length) = write_the_content(
        state,
        context.account().as_str(),
        Body::from(new.file.to_vec()),
        None,
        None,
    )
    .await?;
    publish_asset(
        context,
        writer.as_ref(),
        repository,
        &crate_path,
        PackageCoordinates {
            package_name: name.clone(),
            package_version: version.clone(),
        },
        crate_digest,
        crate_length,
        &cksum_mismatch(&name, &version),
        correlation,
    )
    .await?;

    // 2. The index line, immutable like its version.
    let (doc_digest, doc_length) = write_the_content(
        state,
        context.account().as_str(),
        Body::from(line_bytes),
        None,
        None,
    )
    .await?;
    publish_asset(
        context,
        writer.as_ref(),
        repository,
        &doc_path,
        PackageCoordinates {
            package_name: format!("{name}#index"),
            package_version: version.clone(),
        },
        doc_digest,
        doc_length,
        &cksum_mismatch(&name, &version),
        correlation,
    )
    .await?;

    Ok(json_response(
        StatusCode::OK,
        &json!({ "ok": true }),
        None,
        correlation,
    ))
}

fn cksum_mismatch(name: &str, version: &str) -> String {
    format!("version {version} of {name} is already published; a published version is immutable")
}

async fn existing_line(
    state: &AppState,
    context: &hodei_authz::VerifiedContext,
    repository: &str,
    doc_path: &str,
) -> Result<Option<Value>, Failure> {
    let Some(asset) = super::raw::the_current_asset(state, context, repository, doc_path).await?
    else {
        return Ok(None);
    };
    let store = the_content_store(state)?;
    let bytes = store
        .get(&asset.digest)
        .await
        .map_err(|error| the_blob_error(&error))?;
    Ok(serde_json::from_slice(&bytes).ok())
}

/// Writes an immutable asset; a conflict with the same digest is the echo
/// of an interrupted publication, not a rewrite.
#[allow(clippy::too_many_arguments)]
async fn publish_asset(
    context: &hodei_authz::VerifiedContext,
    writer: &dyn hodei_catalog::ports::CatalogWriter,
    repository: &RepositoryDescriptor,
    asset_path: &str,
    coordinates: PackageCoordinates,
    digest: ContentDigest,
    size_bytes: u64,
    conflict_message: &str,
    correlation: &str,
) -> Result<(), Failure> {
    let publication = Publication {
        repository: repository.repo_key.clone(),
        asset_path: asset_path.to_string(),
        coordinates,
        digest,
        size_bytes,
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
        Ok(_) => Ok(()),
        Err(CatalogError::Conflict { .. }) => {
            Err(Failure::plain(StatusCode::CONFLICT, conflict_message))
        }
        Err(error) => Err(the_publication_error(&error).into()),
    }
}

/// The publication error of a list read: the list is not caused
/// by a conflict, but the same translator knows what each variant means.
///
/// The answer says what the catalog refused and never what the
/// catalog said about it: the detail of a storage failure is not the
/// client's business, and it does not travel in the body.
fn the_publication_error_ref(error: &CatalogError) -> RawApiError {
    match error {
        CatalogError::Denied { .. } => RawApiError::Forbidden,
        CatalogError::Missing { .. } => RawApiError::NotFound,
        CatalogError::Unavailable { .. }
        | CatalogError::Corrupt { .. }
        | CatalogError::SchemaMismatch { .. } => RawApiError::Internal,
        CatalogError::Conflict { .. } => {
            RawApiError::Conflict("the path already holds another content")
        }
        CatalogError::PreconditionFailed { .. } => RawApiError::PreconditionFailed,
        CatalogError::ModeNotImplemented { .. } => RawApiError::NotFound,
        CatalogError::InvalidRequest { .. } => {
            RawApiError::BadRequest("the publication is not well formed")
        }
    }
}

// ---------------------------------------------------------------------------
// Proxy
// ---------------------------------------------------------------------------

/// The reservation a hosted repository of the account holds for a crate.
///
/// That the name is reserved is a fact of the account — what an upstream
/// must never impersonate, whoever asks. Who holds it is **not**: a holder
/// the principal cannot read is invisible to the answer, which is then
/// indistinguishable from a crate nobody has.
struct Reservation {
    /// The holder, when the principal may read it.
    holder: Option<String>,
}

/// The name reserved by a hosted repository of the account, if any.
///
/// A crate that a **hosted** cargo repository of the same account already
/// knows (any asset under `{name}/`) is reserved: the proxy resolves
/// neither its index nor its download against the upstream, neither live
/// nor from the cache. An upstream that answered for a name the hosted one
/// already published would be an impersonation, and the silent fallback is
/// exactly what this surface does not do.
///
/// Cedar decides whether the holder may be **named**: the walk discovers
/// every holder of the account, and a repository the principal cannot read
/// still reserves the name — but the answer never says it exists.
async fn the_hosted_collision(
    state: &AppState,
    context: &hodei_authz::VerifiedContext,
    name: &str,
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
        .map_err(|error| Failure::from(the_publication_error_ref(&error)))?;
    let prefix = format!("{name}/");
    // Any holder reserves the name — the upstream is never consulted,
    // whoever calls — but only a holder the caller may SEE is named: one
    // it cannot read, or whose every crate the trust channel hides, is
    // invisible to the answer. The scan does not stop at the first
    // holder: a readable holder after an invisible one is still named.
    let mut invisible = false;
    for repository in repositories {
        if repository.format != RepositoryFormat::Cargo || repository.mode != RepositoryMode::Hosted
        {
            continue;
        }
        let known = reader
            .assets_under(account, &repository.repo_key, &prefix)
            .await
            .map_err(|error| Failure::from(the_publication_error_ref(&error)))?;
        if known.is_empty() {
            continue;
        }
        let readable =
            super::raw_group::can_read(state, context, &repository).map_err(Failure::from)?;
        if !readable {
            invisible = true;
            continue;
        }
        if the_crates_are_admitted(state, account, &repository, name, &known).await? {
            return Ok(Some(Reservation {
                holder: Some(repository.repo_key),
            }));
        }
        // Everything it holds under this name is hidden by the trust
        // channel: it reserves, and says nothing.
        invisible = true;
    }
    Ok(invisible.then_some(Reservation { holder: None }))
}

/// Whether at least one `.crate` record under `{name}/` is admitted.
///
/// The `.crate` asset record's own digest IS the crate checksum: admission
/// is decided straight from catalog records with zero `BlobStore` reads, so
/// multi-MB `.crate` tarballs are never loaded into RAM and a missing
/// unpromoted blob cannot abort the check.
fn any_crate_record_admitted(
    name: &str,
    records: &[hodei_catalog::AssetRecord],
    allowed: &std::collections::HashSet<String>,
) -> bool {
    let crate_prefix = format!("{name}/-/{name}-");
    records.iter().any(|record| {
        record.asset_path.starts_with(&crate_prefix)
            && record.asset_path.ends_with(".crate")
            && allowed.contains(&record.digest.value.to_lowercase())
    })
}

/// Whether at least one crate under the held prefix is admitted.
///
/// The `.crate` record's digest IS the crate checksum, and the trust
/// channel speaks of those checksums — index documents under
/// `{name}/-/index/` are ignored, so promoting an index document alone
/// never exposes a hidden holder.
async fn the_crates_are_admitted(
    state: &AppState,
    account: &str,
    repository: &RepositoryDescriptor,
    name: &str,
    records: &[hodei_catalog::AssetRecord],
) -> Result<bool, Failure> {
    match crate::trust::servable(state, account, repository).await {
        Ok(None) => Ok(true),
        Ok(Some(allowed)) => Ok(any_crate_record_admitted(name, records, &allowed)),
        Err(error) => Err(the_admission_error(error).into()),
    }
}

/// The reservation is blocked with a 409 that says who holds it — to a
/// caller who may read the holder. A holder it cannot read is never named:
/// the refusal is indistinguishable from an upstream that does not have
/// the crate.
async fn guard_against_hosted(
    state: &AppState,
    context: &hodei_authz::VerifiedContext,
    name: &str,
) -> Result<(), Failure> {
    if let Some(reserved) = the_hosted_collision(state, context, name).await? {
        if let Some(holder) = reserved.holder {
            return Err(Failure::plain(
                StatusCode::CONFLICT,
                &format!(
                    "the crate {name} is reserved by the hosted repository {holder}: \
                     the proxy does not resolve it from upstream"
                ),
            ));
        }
        // The one canonical no-answer: the same body, status and headers
        // a genuine upstream miss answers, so a hidden holder and an
        // absent crate are indistinguishable byte by byte.
        return Err(RawApiError::NotFound.into());
    }
    Ok(())
}

/// The sparse index of a crate on a proxy: the upstream's document, byte
/// for byte.
///
/// The cached path is the deterministic sparse path of the normalized
/// name: the same one the client computes. What the upstream answered is
/// served as is: the order of versions and the cksums are the upstream's,
/// and reordering them would rewrite a document the client verifies. It is
/// metadata: the TTL revalidates it, and an upstream yank shows up when the
/// revalidation brings it.
async fn read_proxy_index(
    state: &AppState,
    context: &hodei_authz::VerifiedContext,
    repository: &RepositoryDescriptor,
    name: &str,
    head: bool,
    correlation: &str,
) -> Result<Response, Failure> {
    the_decision(state, context, crate::actions::download_asset(), repository)?;
    let normalized = cargo::normalize(name)?;
    guard_against_hosted(state, context, &normalized).await?;
    let index_path = cargo::Route::index_path(&normalized)?;
    let served = the_proxy_asset(state, context, repository, &index_path, correlation).await?;
    let allowed = match crate::trust::servable(state, context.account().as_str(), repository).await
    {
        Ok(allowed) => allowed,
        Err(error) => return Err(the_admission_error(error).into()),
    };
    let Some(allowed) = allowed else {
        // Open channel (`servable` returned `Ok(None)`): no trust gate applies.
        return serve_admitted_proxy_document(state, served, head, correlation).await;
    };
    // On a trusted channel the direct proxy index speaks the same language as
    // the group: lines are admitted by their CRATE checksum, never by the
    // digest of the index document. An empty result is the one canonical
    // no-answer.
    let raw = proxy_bytes(state, &served.asset, false).await?;
    let text = std::str::from_utf8(&raw).map_err(|_| {
        Failure::plain(
            StatusCode::BAD_GATEWAY,
            "the index of the upstream is not text",
        )
    })?;
    let lines: Vec<OfferedLine> = cargo::parse_index_document(&normalized, text)
        .map_err(|error| Failure::plain(StatusCode::BAD_GATEWAY, &error.message()))?
        .into_iter()
        .filter(|line| allowed.contains(&line.cksum))
        .collect();
    if lines.is_empty() {
        return Err(RawApiError::NotFound.into());
    }
    let mut body = String::new();
    for offered in &lines {
        body.push_str(&serde_json::to_string(&offered.line).expect("a line serializes"));
        body.push('\n');
    }
    let digest = ContentDigest::of_bytes(body.as_bytes());
    let etag = conditional::the_etag(&digest);
    let length = body.len();
    let payload = if head { Vec::new() } else { body.into_bytes() };
    let mut response = body_response(
        StatusCode::OK,
        payload,
        "application/octet-stream",
        &etag,
        correlation,
    );
    apply_cache_headers(&mut response, &Some((served.status, served.provenance)));
    if head && let Ok(value) = HeaderValue::from_str(&length.to_string()) {
        response.headers_mut().insert(header::CONTENT_LENGTH, value);
    }
    Ok(response)
}

/// The download of a version on a proxy.
///
/// The upstream's index line states the cksum; the `dl` template of the
/// upstream's config.json states where the bytes come from. The download is
/// served only if the sha256 of the bytes is the one its line declares: an
/// upstream that delivers other bytes never serves the version.
async fn read_proxy_download(
    state: &AppState,
    context: &hodei_authz::VerifiedContext,
    repository: &RepositoryDescriptor,
    name: &str,
    version: &str,
    head: bool,
    correlation: &str,
) -> Result<Response, Failure> {
    the_decision(state, context, crate::actions::download_asset(), repository)?;
    let normalized = cargo::normalize(name)?;
    guard_against_hosted(state, context, &normalized).await?;
    let index_path = cargo::Route::index_path(&normalized)?;

    // The version's line: without it there is no download to verify. The
    // line is looked up even for a HEAD: the existence of the version is
    // checked all the same. On a trusted channel, only lines whose crate
    // checksum is admitted are visible — hidden lines never surface as a
    // conflict or leak their checksums.
    let index = the_proxy_asset(state, context, repository, &index_path, correlation).await?;
    let bytes = proxy_bytes(state, &index.asset, false).await?;
    let allowed = match crate::trust::servable(state, context.account().as_str(), repository).await
    {
        Ok(allowed) => allowed,
        Err(error) => return Err(the_admission_error(error).into()),
    };
    let cksum = match the_version_cksum(&normalized, &bytes, version, allowed.as_ref())? {
        TheDeclared::Declared(cksum) => cksum,
        TheDeclared::Absent => {
            if allowed.is_some()
                && matches!(
                    the_version_cksum(&normalized, &bytes, version, None),
                    Ok(TheDeclared::Declared(_) | TheDeclared::Contradictory { .. })
                )
            {
                // Best-effort cache warm: the unfiltered index declares this
                // version, so populate the .crate asset in the catalog so an
                // operator can inspect and promote it via `POST /api/v1/promotions`.
                // Any network, config or checksum failure is ignored and the
                // answer is unconditionally the canonical 404 so hidden state
                // never becomes an oracle.
                if let Some(upstream) = hodei_catalog::UpstreamConfig::of(&repository.config)
                    .ok()
                    .flatten()
                    && let Ok(url) = the_upstream_target(
                        state,
                        context,
                        repository,
                        &upstream,
                        &normalized,
                        version,
                        correlation,
                    )
                    .await
                {
                    let crate_path = format!("{normalized}/-/{normalized}-{version}.crate");
                    let _ = the_proxy_asset_at(
                        state,
                        context,
                        repository,
                        &crate_path,
                        Some(url),
                        None,
                        correlation,
                    )
                    .await;
                }
            }
            // The one canonical no-answer: byte for byte the verdict of a
            // genuine miss.
            return Err(RawApiError::NotFound.into());
        }
        TheDeclared::Contradictory { first, second } => {
            let conflict = CompositionError::VersionConflict {
                name: normalized.clone(),
                version: version.to_string(),
                first: repository.repo_key.clone(),
                first_cksum: first,
                second: repository.repo_key.clone(),
                second_cksum: second,
            };
            return Err(Failure::plain(StatusCode::CONFLICT, &conflict.message()));
        }
    };

    // The upstream's template: where the .crate lives according to what the
    // upstream itself declares.
    let upstream = hodei_catalog::UpstreamConfig::of(&repository.config)
        .ok()
        .flatten()
        .ok_or_else(|| Failure::plain(StatusCode::BAD_GATEWAY, "the proxy is not configured"))?;
    let url = the_upstream_target(
        state,
        context,
        repository,
        &upstream,
        &normalized,
        version,
        correlation,
    )
    .await?;

    let crate_path = format!("{normalized}/-/{normalized}-{version}.crate");
    let served = the_proxy_asset_at(
        state,
        context,
        repository,
        &crate_path,
        Some(url),
        None,
        correlation,
    )
    .await?;
    // Single trust gate for this download, running BEFORE the checksum check:
    // an unadmitted blob (even corrupted bytes from upstream) is hidden with
    // the canonical 404, never turning hidden state into a 502 oracle.
    crate::trust::admit(
        state,
        context.account().as_str(),
        repository,
        &served.asset.digest,
    )
    .await
    .map_err(the_admission_error)?;
    if served.asset.digest.value.to_lowercase() != cksum {
        tracing::warn!(
            target: "hodei_artifacts::cargo_proxy",
            repository = %repository.repo_key,
            crate = %normalized,
            version = %version,
            declared = %cksum,
            got = %served.asset.digest.value,
            "the upstream crate does not match the checksum of its index line"
        );
        return Err(Failure::plain(
            StatusCode::BAD_GATEWAY,
            "the upstream crate does not match the checksum declared by its index line",
        ));
    }
    serve_admitted_proxy_document(state, served, head, correlation).await
}

/// The sha256 that the version line declares in the upstream index.
///
/// The document is read the same way the composition reads it: blank
/// lines offer nothing, and a line that cannot be used — bad JSON, a
/// checksum that is not a sha256, a line for another crate — is an error,
/// never a silent skip. When `allowed` is `Some`, only lines whose crate
/// checksum is admitted participate: unadmitted lines are invisible.
#[derive(Debug, PartialEq, Eq)]
enum TheDeclared {
    /// The version is not in the document (or none of its lines are admitted).
    Absent,
    /// One line (or agreeing lines) declares the checksum of its bytes.
    Declared(String),
    /// More than one admitted line declares the version, and they disagree
    /// about the bytes: the same conflict the composed index refuses.
    Contradictory { first: String, second: String },
}

fn the_version_cksum(
    name: &str,
    index: &[u8],
    version: &str,
    allowed: Option<&std::collections::HashSet<String>>,
) -> Result<TheDeclared, Failure> {
    let text = std::str::from_utf8(index)
        .map_err(|_| Failure::plain(StatusCode::BAD_GATEWAY, "the upstream index is not text"))?;
    let parsed = semver::Version::parse(version).ok();
    let lines = cargo::parse_index_document(name, text)
        .map_err(|error| Failure::plain(StatusCode::BAD_GATEWAY, &error.message()))?;
    let declared: Vec<String> = lines
        .into_iter()
        .filter(|line| parsed.as_ref() == Some(&line.version))
        .filter(|line| allowed.is_none_or(|set| set.contains(&line.cksum)))
        .map(|line| line.cksum)
        .collect();
    let Some(first) = declared.first() else {
        return Ok(TheDeclared::Absent);
    };
    if let Some(second) = declared
        .iter()
        .find(|cksum| !cargo::same_checksum(first, cksum))
    {
        return Ok(TheDeclared::Contradictory {
            first: first.clone(),
            second: second.clone(),
        });
    }
    Ok(TheDeclared::Declared(first.clone()))
}

/// The download URL: the upstream's `dl` template, and if the upstream
/// declares no config.json, the tail the protocol appends to the base.
async fn the_upstream_target(
    state: &AppState,
    context: &hodei_authz::VerifiedContext,
    repository: &RepositoryDescriptor,
    upstream: &hodei_catalog::UpstreamConfig,
    name: &str,
    version: &str,
    correlation: &str,
) -> Result<Url, Failure> {
    let dl = match the_proxy_asset(state, context, repository, "config.json", correlation).await {
        Ok(served) => {
            let bytes = proxy_bytes(state, &served.asset, false).await?;
            cargo::the_upstream_dl(&serde_json::from_slice(&bytes).map_err(|_| {
                Failure::plain(StatusCode::BAD_GATEWAY, "the upstream config is not JSON")
            })?)
            .map(str::to_string)
        }
        Err(_) => None,
    }
    .unwrap_or_else(|| upstream.base.to_string());
    let template = cargo::download_url(&dl, name, version);
    if let Ok(absolute) = Url::parse(&template) {
        return Ok(absolute);
    }
    upstream
        .base
        .join(&template)
        .map_err(|_| Failure::plain(StatusCode::BAD_GATEWAY, "the upstream dl is not a URL"))
}

/// The verdict of a blob the proxy route could not read.
///
/// The bytes the store holds are not the bytes the digest names: that
/// is a verdict about the CONTENT, never an internal fault of this
/// service. The client is told the upstream is not to be trusted (a
/// bad gateway), and whoever composes across origins stops here
/// instead of walking past to another member.
fn the_proxy_blob_error(error: &BlobError) -> RawApiError {
    match error {
        BlobError::Corrupted { .. } | BlobError::DigestMismatch { .. } => {
            RawApiError::Untrustworthy("the cached content does not match the expected digest")
        }
        other => the_blob_error(other),
    }
}

/// The bytes of a document served by the proxy; a HEAD does not read them.
async fn proxy_bytes(
    state: &AppState,
    asset: &hodei_catalog::AssetRecord,
    head: bool,
) -> Result<Vec<u8>, Failure> {
    if head {
        return Ok(Vec::new());
    }
    let store = the_content_store(state)?;
    Ok(store
        .get(&asset.digest)
        .await
        .map_err(|error| the_proxy_blob_error(&error))?
        .to_vec())
}

/// Serves a proxy document whose trust gate has already been enforced by its
/// caller (`read_proxy_index` on an open channel where `trust::servable`
/// returned `Ok(None)`, or `read_proxy_download` immediately after
/// `trust::admit` on the crate digest).
async fn serve_admitted_proxy_document(
    state: &AppState,
    served: ProxyServed,
    head: bool,
    correlation: &str,
) -> Result<Response, Failure> {
    let etag = conditional::the_etag(&served.asset.digest);
    let bytes = proxy_bytes(state, &served.asset, head).await?;
    let mut response = body_response(
        StatusCode::OK,
        bytes,
        "application/octet-stream",
        &etag,
        correlation,
    );
    apply_cache_headers(&mut response, &Some((served.status, served.provenance)));
    if head {
        let length = served.asset.size_bytes as usize;
        if let Ok(value) = HeaderValue::from_str(&length.to_string()) {
            response.headers_mut().insert(header::CONTENT_LENGTH, value);
        }
    }
    Ok(response)
}

// ---------------------------------------------------------------------------
// Group
// ---------------------------------------------------------------------------

/// What one member of a group answers for a crate.
enum Offering {
    /// The lines of the crate's index the member holds.
    Lines(Vec<OfferedLine>),
    /// The member says with certainty that it does not have the crate.
    Missing,
    /// The member cannot reach its upstream and holds no verified copy:
    /// the next member is tried, and the error is remembered in case nobody
    /// serves anything.
    Offline(RawApiError),
}

/// The index lines of a crate as one member holds them.
///
/// A hosted member assembles its own published documents; a proxy member
/// brings the document of its upstream, byte for byte, whose lines are the
/// checksums its own downloads verify. A line nobody can read stops the
/// resolution: an index with a hole is not an index.
async fn the_member_offering(
    state: &AppState,
    context: &hodei_authz::VerifiedContext,
    member: &RepositoryDescriptor,
    normalized: &str,
    correlation: &str,
) -> Result<Offering, Failure> {
    match member.mode {
        RepositoryMode::Proxy => {
            let index_path = Route::index_path(normalized)?;
            match the_proxy_asset(state, context, member, &index_path, correlation).await {
                Ok(served) => {
                    let bytes = proxy_bytes(state, &served.asset, false).await?;
                    let text = std::str::from_utf8(&bytes).map_err(|_| {
                        Failure::plain(
                            StatusCode::BAD_GATEWAY,
                            "the index of the upstream is not text",
                        )
                    })?;
                    let mut lines =
                        cargo::parse_index_document(normalized, text).map_err(|error| {
                            Failure::plain(StatusCode::BAD_GATEWAY, &error.message())
                        })?;
                    // The trust channel speaks of CRATES: a line of the
                    // upstream is announced only when the bytes its
                    // checksum names are admitted — the digest of the
                    // document is not what the client consumes. A hidden
                    // document is neither an error nor a verdict about the
                    // walk: its unadmitted lines are simply not offered,
                    // and the next member is tried like with any miss.
                    match crate::trust::servable(state, context.account().as_str(), member).await {
                        Ok(None) => {}
                        Ok(Some(allowed)) => lines.retain(|line| allowed.contains(&line.cksum)),
                        Err(error) => return Err(the_admission_error(error).into()),
                    }
                    // A member that offers nothing servable does not have
                    // the crate for this caller: a miss, never a hit with
                    // nothing inside.
                    if lines.is_empty() {
                        return Ok(Offering::Missing);
                    }
                    Ok(Offering::Lines(lines))
                }
                Err(RawApiError::NotFound) => Ok(Offering::Missing),
                // AVAILABILITY is typed, not guessed from a message: the
                // proxy plane answers `Offline` when it cannot go out,
                // `GatewayTimeout` when the upstream does not answer in
                // time, and `BadGateway` when it fails to deliver. Those
                // are misses: the next member is tried, and the outage is
                // remembered in case nobody serves what was asked. The
                // integrity and security verdicts travel in
                // `Untrustworthy` and are NOT here — a member whose
                // content, transport or egress fails a rule stops the
                // resolution.
                Err(error @ RawApiError::Offline(_)) => Ok(Offering::Offline(error)),
                Err(RawApiError::GatewayTimeout) => Ok(Offering::Offline(RawApiError::Offline(
                    "the upstream of the member did not answer in time",
                ))),
                Err(RawApiError::BadGateway(reason)) => {
                    Ok(Offering::Offline(RawApiError::Offline(reason)))
                }
                Err(other) => Err(other.into()),
            }
        }
        _ => {
            let (reader, _) = the_catalog(state)?;
            let store = the_content_store(state)?;
            let records = reader
                .assets_under(
                    context.account().as_str(),
                    &member.repo_key,
                    &Route::version_prefix(normalized),
                )
                .await
                .map_err(|error| Failure::from(the_publication_error_ref(&error)))?;
            let mut lines = Vec::with_capacity(records.len());
            for record in records {
                let bytes = store
                    .get(&record.digest)
                    .await
                    .map_err(|error| the_blob_error(&error))?;
                let line: serde_json::Value = serde_json::from_slice(&bytes).map_err(|_| {
                    Failure::plain(
                        StatusCode::BAD_GATEWAY,
                        "a stored index document is not a valid line",
                    )
                })?;
                lines.push(
                    cargo::offered_line(normalized, &line).map_err(|error| {
                        Failure::plain(StatusCode::BAD_GATEWAY, &error.message())
                    })?,
                );
            }
            // The trust channel speaks of CRATES: a line is offered only
            // when the bytes its checksum names are admitted — the digest
            // of the index document is not what the client consumes, so
            // promoting it alone exposes nothing. The group never grants
            // what the direct path would refuse.
            match crate::trust::servable(state, context.account().as_str(), member).await {
                Ok(None) => {}
                Ok(Some(allowed)) => lines.retain(|line| allowed.contains(&line.cksum)),
                Err(error) => return Err(the_admission_error(error).into()),
            }
            // A hosted member without a servable line does not have the
            // crate for this caller: a miss, never a hit with nothing
            // inside.
            if lines.is_empty() {
                return Ok(Offering::Missing);
            }
            Ok(Offering::Lines(lines))
        }
    }
}

/// The leaves of a group for one crate, with the members the group's
/// namespace reservation left out and the judgement that denied them.
async fn the_group_leaves(
    state: &AppState,
    context: &hodei_authz::VerifiedContext,
    group: &RepositoryDescriptor,
    normalized: &str,
    trail: &mut Vec<(String, Step)>,
) -> Result<
    (
        Vec<RepositoryDescriptor>,
        Vec<String>,
        Option<hodei_catalog::Judgement>,
    ),
    Failure,
> {
    let (leaves, denied, judgement) = the_governed_leaves(state, context, group, normalized)
        .await
        .map_err(Failure::from)?;
    for key in &denied {
        trail.push((key.clone(), Step::Deny));
    }
    Ok((leaves, denied, judgement))
}

/// Why nobody served a crate, when nobody did.
///
/// The order is the order of the explanations: the reservation that can be
/// named, the namespace rule that denied the members, and only then the
/// outage — a member that is down is not the reason a reserved name is
/// refused. A reservation whose holder the principal cannot read is never
/// named: for that caller the answer is indistinguishable from a crate
/// nobody has.
fn the_unserved_error(
    group: &RepositoryDescriptor,
    reserved: Option<&Reservation>,
    offline: Option<RawApiError>,
    denied: &[String],
    judgement: Option<&hodei_catalog::Judgement>,
) -> Failure {
    if let Some(Reservation {
        holder: Some(holder),
    }) = reserved
    {
        return Failure::plain(
            StatusCode::CONFLICT,
            &format!(
                "the crate is reserved by the hosted repository {holder}: the group does \
                 not resolve it from its proxy members"
            ),
        );
    }
    if let Some(judgement) = judgement
        && !denied.is_empty()
    {
        return super::raw_group::the_group_reservation_explanation(group, judgement, denied)
            .into();
    }
    if let Some(error) = offline {
        return error.into();
    }
    // The one canonical no-answer: a crate nobody holds, a holder the
    // caller cannot read and a holder the trust channel hides answer
    // byte for byte the same verdict.
    RawApiError::NotFound.into()
}

/// The sparse index of a crate on a group: the composition of what its
/// members offer, each version owned by the first member in precedence that
/// declared it, in the order of the versions.
async fn read_group_index(
    state: &AppState,
    context: &hodei_authz::VerifiedContext,
    group: &RepositoryDescriptor,
    name: &str,
    head: bool,
    headers: &HeaderMap,
    correlation: &str,
) -> Result<Response, Failure> {
    the_decision(state, context, crate::actions::download_asset(), group)?;
    let normalized = cargo::normalize(name)?;
    let reserved = the_hosted_collision(state, context, &normalized).await?;
    let mut trail: Vec<(String, Step)> = Vec::new();
    let (leaves, denied, judgement) =
        the_group_leaves(state, context, group, &normalized, &mut trail).await?;

    let mut holdings: Vec<(String, Vec<OfferedLine>)> = Vec::new();
    let mut offline: Option<RawApiError> = None;
    for member in &leaves {
        let key = member.repo_key.clone();
        if let Err(error) = global_only(member) {
            trail.push((key, Step::Error));
            record_resolution(
                state,
                context,
                group,
                &normalized,
                &trail_text(&trail),
                false,
                correlation,
            );
            return Err(error.into());
        }
        if reserved.is_some() && member.mode == RepositoryMode::Proxy {
            // What a hosted repository of the account already published is
            // never asked of an upstream: the reservation outranks the
            // precedence of every proxy member, readable holder or not.
            trail.push((key, Step::Deny));
            continue;
        }
        match the_member_offering(state, context, member, &normalized, correlation).await {
            Ok(Offering::Lines(lines)) => {
                trail.push((key.clone(), Step::Hit));
                holdings.push((key, lines));
            }
            Ok(Offering::Missing) => trail.push((key, Step::Miss)),
            Ok(Offering::Offline(error)) => {
                trail.push((key, Step::Miss));
                // The FIRST outage is the one told: the others add noise
                // to the same fact.
                if offline.is_none() {
                    offline = Some(error);
                }
            }
            Err(error) => {
                trail.push((key, Step::Error));
                record_resolution(
                    state,
                    context,
                    group,
                    &normalized,
                    &trail_text(&trail),
                    false,
                    correlation,
                );
                return Err(error);
            }
        }
    }

    let contributions: Vec<(&str, &[OfferedLine])> = holdings
        .iter()
        .map(|(key, lines)| (key.as_str(), lines.as_slice()))
        .collect();
    let composed = match cargo::compose_index(&normalized, &contributions) {
        Ok(composed) => composed,
        Err(error @ CompositionError::VersionConflict { .. }) => {
            record_resolution(
                state,
                context,
                group,
                &normalized,
                &trail_text(&trail),
                false,
                correlation,
            );
            return Err(Failure::plain(StatusCode::CONFLICT, &error.message()));
        }
        Err(error) => {
            record_resolution(
                state,
                context,
                group,
                &normalized,
                &trail_text(&trail),
                false,
                correlation,
            );
            return Err(Failure::plain(StatusCode::BAD_GATEWAY, &error.message()));
        }
    };
    record_resolution(
        state,
        context,
        group,
        &normalized,
        &trail_text(&trail),
        !composed.is_empty(),
        correlation,
    );
    if composed.is_empty() {
        return Err(the_unserved_error(
            group,
            reserved.as_ref(),
            offline,
            &denied,
            judgement.as_ref(),
        ));
    }

    let mut body = String::new();
    let mut contributors: Vec<String> = Vec::new();
    for (offered, member) in &composed {
        body.push_str(&serde_json::to_string(&offered.line).expect("a line serializes"));
        body.push('\n');
        if !contributors.iter().any(|known| known == member) {
            contributors.push(member.clone());
        }
    }
    let digest = ContentDigest::of_bytes(body.as_bytes());
    let etag = conditional::the_etag(&digest);
    if let Some(response) = conditional_read(&etag, headers, correlation, head, body.as_bytes())? {
        return Ok(response);
    }
    let mut response = body_response(
        StatusCode::OK,
        body.into_bytes(),
        "application/json",
        &etag,
        correlation,
    );
    let resolved_by = (contributors.join(","), group.config.version);
    crate::resolution::apply_group_headers(&mut response, &Some(resolved_by));
    Ok(response)
}

/// The download of a version on a group: the members are walked in
/// precedence, and the version is served by the first member that declares
/// it — through that member's own path, so the bytes, their checksum and
/// their provenance come from the same origin the index line names.
///
/// A version that a later member declares with other bytes is a conflict,
/// and so is a member that declares it twice with other bytes of its own:
/// the download is refused with the same explicitness the index refuses
/// it — the first line is never a silent pick.
async fn read_group_download(
    state: &AppState,
    context: &hodei_authz::VerifiedContext,
    group: &RepositoryDescriptor,
    name: &str,
    version: &str,
    head: bool,
    correlation: &str,
) -> Result<Response, Failure> {
    the_decision(state, context, crate::actions::download_asset(), group)?;
    let normalized = cargo::normalize(name)?;
    let requested =
        semver::Version::parse(version).map_err(|_| Failure::from(RawApiError::NotFound))?;
    let reserved = the_hosted_collision(state, context, &normalized).await?;
    let mut trail: Vec<(String, Step)> = Vec::new();
    let (leaves, denied, judgement) =
        the_group_leaves(state, context, group, &normalized, &mut trail).await?;

    // The refusal the members themselves force, with the audit line of the
    // walk that found it: the trail line is read at the moment of the
    // refusal, because the walk keeps writing after it.
    fn the_conflict(
        state: &AppState,
        context: &hodei_authz::VerifiedContext,
        group: &RepositoryDescriptor,
        normalized: &str,
        trail_line: String,
        correlation: &str,
        conflict: CompositionError,
    ) -> Failure {
        record_resolution(
            state,
            context,
            group,
            normalized,
            &trail_line,
            false,
            correlation,
        );
        Failure::plain(StatusCode::CONFLICT, &conflict.message())
    }

    let mut offline: Option<RawApiError> = None;
    let mut owner: Option<(RepositoryDescriptor, String)> = None;
    for member in &leaves {
        let key = member.repo_key.clone();
        if let Err(error) = global_only(member) {
            trail.push((key, Step::Error));
            record_resolution(
                state,
                context,
                group,
                &normalized,
                &trail_text(&trail),
                false,
                correlation,
            );
            return Err(error.into());
        }
        if reserved.is_some() && member.mode == RepositoryMode::Proxy {
            trail.push((key, Step::Deny));
            continue;
        }
        match the_member_offering(state, context, member, &normalized, correlation).await {
            Ok(Offering::Lines(lines)) => {
                // Every line the member declares for the version: a member
                // that disagrees with ITSELF about the bytes is the same
                // conflict the index refuses, and the download refuses it
                // too — the first line is never a silent pick.
                let declared: Vec<&OfferedLine> = lines
                    .iter()
                    .filter(|line| line.version == requested)
                    .collect();
                if declared.is_empty() {
                    trail.push((key, Step::Miss));
                    continue;
                }
                let honest = &declared[0].cksum;
                if let Some(divergent) = declared
                    .iter()
                    .find(|line| !cargo::same_checksum(honest, &line.cksum))
                {
                    let trail_line = trail_text(&trail);
                    let conflict = CompositionError::VersionConflict {
                        name: normalized.clone(),
                        version: requested.to_string(),
                        first: key.clone(),
                        first_cksum: honest.clone(),
                        second: key,
                        second_cksum: divergent.cksum.clone(),
                    };
                    return Err(the_conflict(
                        state,
                        context,
                        group,
                        &normalized,
                        trail_line,
                        correlation,
                        conflict,
                    ));
                }
                match &owner {
                    None => {
                        trail.push((key.clone(), Step::Hit));
                        owner = Some((member.clone(), honest.clone()));
                    }
                    Some((first, held)) => {
                        if !cargo::same_checksum(held, honest) {
                            let trail_line = trail_text(&trail);
                            let conflict = CompositionError::VersionConflict {
                                name: normalized.clone(),
                                version: requested.to_string(),
                                first: first.repo_key.clone(),
                                first_cksum: held.clone(),
                                second: key.clone(),
                                second_cksum: honest.clone(),
                            };
                            return Err(the_conflict(
                                state,
                                context,
                                group,
                                &normalized,
                                trail_line,
                                correlation,
                                conflict,
                            ));
                        }
                        trail.push((key, Step::Miss));
                    }
                }
            }
            Ok(Offering::Missing) => trail.push((key, Step::Miss)),
            Ok(Offering::Offline(error)) => {
                trail.push((key, Step::Miss));
                // The FIRST outage is the one told: the others add noise
                // to the same fact.
                if offline.is_none() {
                    offline = Some(error);
                }
            }
            Err(error) => {
                trail.push((key, Step::Error));
                record_resolution(
                    state,
                    context,
                    group,
                    &normalized,
                    &trail_text(&trail),
                    false,
                    correlation,
                );
                return Err(error);
            }
        }
    }

    let Some((member, _)) = owner else {
        record_resolution(
            state,
            context,
            group,
            &normalized,
            &trail_text(&trail),
            false,
            correlation,
        );
        return Err(the_unserved_error(
            group,
            reserved.as_ref(),
            offline,
            &denied,
            judgement.as_ref(),
        ));
    };
    record_resolution(
        state,
        context,
        group,
        &normalized,
        &trail_text(&trail),
        true,
        correlation,
    );
    let asset_path = format!("{normalized}/-/{normalized}-{version}.crate");
    if member.mode == RepositoryMode::Proxy {
        // The member's own download path: the line of its upstream states
        // the checksum and its template states where the bytes come from,
        // and the bytes are verified against that line before they are
        // served.
        read_proxy_download(
            state,
            context,
            &member,
            &normalized,
            version,
            head,
            correlation,
        )
        .await
    } else {
        read_crate(state, context, member, &asset_path, head, correlation).await
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;

    use chrono::Utc;
    use hodei_catalog::{AssetRecord, PackageCoordinates};
    use hodei_evidence::ContentDigest;

    use super::*;

    fn hex(tag: &str) -> String {
        format!("{tag}{}", "0".repeat(64 - tag.len()))
    }

    fn record(path: &str, digest_hex: &str, size_bytes: u64) -> AssetRecord {
        AssetRecord {
            account: "acme".to_string(),
            repository: "cargo-trusted-hosted".to_string(),
            asset_path: path.to_string(),
            coordinates: PackageCoordinates {
                package_name: "demo".to_string(),
                package_version: "1.0.0".to_string(),
            },
            digest: ContentDigest::sha256(digest_hex),
            size_bytes,
            subject: None,
            updated_at: Utc::now(),
        }
    }

    /// The detail of a catalog failure does not travel in the body: the
    /// answer says what the catalog refused and nothing else.
    #[test]
    fn hsp434_the_catalog_detail_does_not_travel_in_the_body() {
        let error = super::the_publication_error_ref(&CatalogError::InvalidRequest {
            detail: "the storage said: dgraph query failed under /var/lib/dgraph".to_string(),
        });
        let (status, message) = error.the_verdict();
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert!(
            !message.contains("dgraph") && !message.contains("/var/lib"),
            "the internal detail does not travel in the body: {message}"
        );
    }

    #[test]
    fn hosted_crate_admission_reads_catalog_digests_without_touching_any_blob_store() {
        let doc_digest = hex("dd");
        let crate_digest = hex("cc");
        // No BlobStore is constructed or passed: admission is decided purely
        // from the catalog AssetRecords, even for multi-MB tarballs whose
        // blobs do not exist on disk.
        let records = vec![
            record("demo/-/index/1.0.0.json", &doc_digest, 256),
            record("demo/-/demo-1.0.0.crate", &crate_digest, 50 * 1024 * 1024),
        ];

        // Promoting only the index document digest never admits the crate.
        let doc_only: HashSet<String> = [doc_digest].into_iter().collect();
        assert!(!any_crate_record_admitted("demo", &records, &doc_only));

        // Empty grant set hides everything without failing on missing blobs.
        let none: HashSet<String> = HashSet::new();
        assert!(!any_crate_record_admitted("demo", &records, &none));

        // Promoting the .crate digest admits the holder (case-insensitive).
        let promoted: HashSet<String> = [crate_digest].into_iter().collect();
        assert!(any_crate_record_admitted("demo", &records, &promoted));

        let uppercase_records = vec![record(
            "demo/-/demo-1.0.0.crate",
            &hex("cc").to_uppercase(),
            1024,
        )];
        assert!(any_crate_record_admitted(
            "demo",
            &uppercase_records,
            &promoted
        ));
    }

    #[test]
    fn version_cksum_filters_by_admitted_digests_before_conflict_detection() {
        let a = hex("aa");
        let b = hex("bb");
        let doc = format!(
            "{{\"name\":\"demo\",\"vers\":\"1.0.0\",\"deps\":[],\"cksum\":\"{a}\",\"features\":{{}}}}\n\
             {{\"name\":\"demo\",\"vers\":\"1.0.0\",\"deps\":[],\"cksum\":\"{b}\",\"features\":{{}}}}\n"
        );

        // Open channel sees both lines and reports the contradiction.
        assert_eq!(
            the_version_cksum("demo", doc.as_bytes(), "1.0.0", None).expect("open"),
            TheDeclared::Contradictory {
                first: a.clone(),
                second: b.clone()
            }
        );

        // Trusted channel with ONLY A promoted: B is invisible, A is declared.
        let only_a: HashSet<String> = [a.clone()].into_iter().collect();
        assert_eq!(
            the_version_cksum("demo", doc.as_bytes(), "1.0.0", Some(&only_a)).expect("only a"),
            TheDeclared::Declared(a.clone())
        );

        // Trusted channel with NEITHER promoted: canonical Absent, no leak.
        let neither: HashSet<String> = HashSet::new();
        assert_eq!(
            the_version_cksum("demo", doc.as_bytes(), "1.0.0", Some(&neither)).expect("neither"),
            TheDeclared::Absent
        );

        // Trusted channel with BOTH promoted: contradiction among admitted lines.
        let both: HashSet<String> = [a.clone(), b.clone()].into_iter().collect();
        assert_eq!(
            the_version_cksum("demo", doc.as_bytes(), "1.0.0", Some(&both)).expect("both"),
            TheDeclared::Contradictory {
                first: a,
                second: b
            }
        );
    }

    /// The proxy route refuses the bytes that are not the bytes their
    /// digest names with an integrity verdict: the client is told the
    /// upstream is not to be trusted, and whoever composes across
    /// origins stops here instead of walking past it to another member.
    #[test]
    fn hsp423_the_proxy_route_refuses_corrupted_bytes_with_a_bad_gateway() {
        let expected = ContentDigest::of_bytes(b"the bytes the digest names");
        let found = ContentDigest::of_bytes(b"the bytes that are there");

        let corrupted = super::the_proxy_blob_error(&BlobError::Corrupted {
            expected: expected.clone(),
            found: found.clone(),
        });
        assert_eq!(
            corrupted.the_verdict().0,
            StatusCode::BAD_GATEWAY,
            "corrupted bytes are a verdict about the content, never an \
             internal fault: {corrupted:?}"
        );

        let mismatch = super::the_proxy_blob_error(&BlobError::DigestMismatch { expected, found });
        assert_eq!(
            mismatch.the_verdict().0,
            StatusCode::BAD_GATEWAY,
            "a digest that does not match the bytes is a verdict about the \
             content, never an internal fault: {mismatch:?}"
        );

        // The other verdicts of the route are untouched: a missing
        // document is still a miss and an unavailable store is still an
        // outage.
        assert_eq!(
            super::the_proxy_blob_error(&BlobError::NotFound)
                .the_verdict()
                .0,
            StatusCode::NOT_FOUND
        );
        assert_eq!(
            super::the_proxy_blob_error(&BlobError::Unavailable("the store is down".to_owned()))
                .the_verdict()
                .0,
            StatusCode::SERVICE_UNAVAILABLE
        );
    }
}
