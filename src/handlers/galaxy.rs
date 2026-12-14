//! The **galaxy** surface: `ansible-galaxy collection publish`, `install`
//! and `verify` of a real `ansible-galaxy` client against an Ansible
//! Galaxy repository of Hodei, spoken over the collections API v3.
//!
//! It lives in `/galaxy/{repository}/...` and speaks the dialect the
//! client fixes (`ansible/galaxy/api.py` of ansible-core 2.19.6): the
//! route table and the v3 documents are the ones `hodei_catalog::galaxy`
//! (pure, checked against the client source) serves, and here there are
//! only effects.
//!
//! The surface serves the collection documents from the catalog and the
//! artifact bytes from the CAS: one published collection is **one
//! immutable asset** whose path carries its identity,
//! `artifacts/{namespace}/{name}/{version}.tar.gz`, and whose digest is
//! the sha256 the version document declares to the client — the very one
//! the client checks (`Mismatch artifact hash with downloaded file`) when
//! it downloads. The identity itself is read on publish from the
//! `MANIFEST.json` the artifact carries inside.
//!
//! The modality served today is **hosted** and **proxy**: the proxy
//! resolves against the Galaxy server that its configuration declares, it
//! speaks the **collections** dialect of the API v3 (the legacy roles
//! API is not served), it never publishes and it never hands the client a
//! URL of the upstream: the temporary signed URL that the upstream
//! declares is followed **here**, under the egress policy of the service,
//! and the bytes that come back are checked against the sha256 the
//! upstream declared before they are served.
//!
//! The authentication is the one of the hub, mapped to the dialect: the
//! client sends its API key as `Authorization: Token <key>`, and the hub
//! verifies the key **as a bearer credential** of the principal. The
//! scoping by account is the one of the hub, not one of the format.
//!
//! Publication is synchronous. Its opaque task token is the existing SHA-256
//! content identity, not a separately scheduled job. Completion is reconstructed
//! from one matching Galaxy asset and its immutable version in the authorized
//! repository; the timestamp is the version's publication time. Missing or
//! withdrawn assets and arbitrary legacy UUIDs cannot attest completion, and
//! incomplete or ambiguous lookups are refused. Graph production wires catalog
//! search; custom compositions without it can still publish, but polling reports
//! the native unavailable error rather than inventing a completion.

use axum::{
    body::Body,
    extract::{FromRequest, OriginalUri, State},
    http::{HeaderMap, HeaderValue, Method, StatusCode, header},
    response::{IntoResponse, Response},
};
use base64::Engine;
use chrono::Utc;
use hodei_authz::{Credentials, VerifiedContext, verify_principal};
use hodei_catalog::{
    AssetRecord, CatalogError, ChecksumEvidence, PackageCoordinates, ProvenanceReceipt,
    Publication, ReceiptOutcome, RepositoryDescriptor, RepositoryFormat, RepositoryMode,
    UpstreamConfig,
    galaxy::{self, CollectionRef, DocumentKind, Route},
    proxy_cache::{CacheDecision, CacheEntry, Context, Known, decide, stale_allowed},
};
use hodei_evidence::domain::content::ContentDigest;
use hodei_hub::blob::BlobError;
use serde_json::{Value, json};
use url::Url;

use super::raw::{
    RawApiError, Resolved, apply_cache_headers, apply_common_headers, the_admission_error,
    the_blob_error, the_catalog, the_content_store, the_decision, the_publication_error,
    the_repository_in, the_resolved_asset, write_the_content,
};
use crate::app_state::AppState;
use crate::audit::AuditResult;
use crate::handlers::raw_group::{Step, record_resolution, trail_text};
use crate::handlers::{correlation_id, record_audit};
use crate::proxy::fetch::{FetchError, Fetched, NotModified, ProxyFetcher, Validators};
use crate::resolution::CacheStatus;

/// What happens with a request that cannot be served.
#[derive(Debug)]
pub enum Failure {
    /// An error of the shared surface.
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
        // The v3 dialect carries its errors in the shape the client turns
        // into its message: `errors[].detail`.
        let body = galaxy::error_document("unknown", &message);
        let mut response = (status, axum::Json(body)).into_response();
        if status == StatusCode::UNAUTHORIZED {
            response
                .headers_mut()
                .insert(header::WWW_AUTHENTICATE, HeaderValue::from_static("Token"));
        }
        response
    }
}

impl Failure {
    /// An error with a status, a protocol code and a reason.
    fn the_failure(status: StatusCode, code: &str, detail: &str) -> Self {
        let _ = code;
        Self::Plain(status, detail.to_string())
    }
}

/// The rest of the route of `/galaxy/{repository}/{rest}`, without
/// decoding: the protocol grammar rules are the only ones that may look
/// at a `%2f`.
fn the_split(uri: &OriginalUri) -> Result<(String, String), Failure> {
    let rest = uri
        .path()
        .strip_prefix("/galaxy/")
        .ok_or(RawApiError::NotFound)?;
    let (repository, rest) = rest.split_once('/').ok_or(RawApiError::NotFound)?;
    if !crate::raw::path::valid_repository_name(repository) || rest.is_empty() {
        return Err(RawApiError::NotFound.into());
    }
    Ok((repository.to_string(), rest.to_string()))
}

/// Any request of `/galaxy/{repository}/...`.
pub async fn handle(
    State(state): State<AppState>,
    method: Method,
    uri: OriginalUri,
    headers: HeaderMap,
    request: axum::extract::Request<Body>,
) -> Result<Response, Failure> {
    let correlation = correlation_id(&headers, &state.identity);
    let (repository_key, rest) = the_split(&uri)?;
    let Some(route) = galaxy::parse(&rest) else {
        return Err(RawApiError::NotFound.into());
    };

    let context = the_context(&state, &headers).await?;
    let repository = the_repository_in(
        &state,
        &context,
        &repository_key,
        &[RepositoryFormat::Galaxy],
    )
    .await?;

    let reading = method == Method::GET || method == Method::HEAD;
    let publishing = method == Method::POST;
    match (&route, reading, publishing) {
        (_, true, _) => {
            the_decision(
                &state,
                &context,
                crate::actions::download_asset(),
                &repository,
            )?;
            let read = TheRead {
                // The base of every URL the documents carry: the absolute
                // path of the repository surface, the one the client
                // `urljoin`s against its API root.
                base: format!("/galaxy/{repository_key}"),
                query: uri.query().unwrap_or_default(),
                head: method == Method::HEAD,
            };
            read_route(&state, &context, &repository, route, &read, &correlation).await
        }
        (Route::Publish, false, true) => {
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
                publish(&state, &context, &repository, request, &correlation).await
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
        _ => Err(RawApiError::MethodNotAllowed("this galaxy operation is not supported").into()),
    }
}

/// The principal verified out of the client credentials.
///
/// The dialect sends the API key as `Authorization: Token <key>`: the hub
/// verifies the key as a bearer credential of the principal, and the
/// scoping by account is the one the token carries. A key the hub can
/// verify is a verifiable credential; an identity that declares itself
/// without being verified is not an identity.
async fn the_context(state: &AppState, headers: &HeaderMap) -> Result<VerifiedContext, Failure> {
    let key = headers
        .get(header::AUTHORIZATION)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.strip_prefix("Token "))
        .map(str::trim)
        .filter(|key| !key.is_empty())
        .ok_or(Failure::the_failure(
            StatusCode::UNAUTHORIZED,
            "unauthorized",
            "the galaxy surface needs an API key: configure one with `--api-key`",
        ))?;
    match verify_principal(state.authenticator.as_ref(), &Credentials::bearer(key)).await {
        Ok(principal) => Ok(VerifiedContext::from_principal(principal)),
        Err(hodei_authz::AuthenticationError::ProviderUnavailable(_)) => {
            Err(RawApiError::Unavailable.into())
        }
        Err(_) => Err(Failure::the_failure(
            StatusCode::UNAUTHORIZED,
            "unauthorized",
            "the API key is not one this hub can verify",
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

/// What a read of the surface carries: the base of the URLs the documents
/// build, the query of the listing, and whether the answer wants a body.
struct TheRead<'a> {
    /// The absolute path of the repository surface.
    base: String,
    /// The query the client asked with.
    query: &'a str,
    /// A `HEAD` answers the same document without the bytes.
    head: bool,
}

async fn read_route(
    state: &AppState,
    context: &VerifiedContext,
    repository: &RepositoryDescriptor,
    route: Route,
    read: &TheRead<'_>,
    correlation: &str,
) -> Result<Response, Failure> {
    // A group composes its members: the identity of a version decides
    // which member answers, and the members never mix.
    if repository.mode == RepositoryMode::Group {
        return read_group(state, context, repository, route, read, correlation).await;
    }
    read_leaf(state, context, repository, route, read, correlation).await
}

/// The read of a repository that holds or mirrors content: the hosted and
/// the proxy surfaces.
///
/// A group asks a member through this: the member answers as it would
/// have answered alone, and the group does not translate what it says.
async fn read_leaf(
    state: &AppState,
    context: &VerifiedContext,
    repository: &RepositoryDescriptor,
    route: Route,
    read: &TheRead<'_>,
    correlation: &str,
) -> Result<Response, Failure> {
    // A proxy resolves against its upstream: the hosted listing is not
    // consulted, because what the upstream holds is not what this
    // repository holds.
    if repository.mode == RepositoryMode::Proxy {
        return read_proxy(state, context, repository, route, read, correlation).await;
    }
    read_member(state, context, repository, route, read, correlation).await
}

/// The read of a repository that holds the content: the hosted surface.
///
/// The group calls this for the member that owns the version the client
/// names, so that the bytes and the documents of a version are the ones
/// of that member and of no other.
async fn read_member(
    state: &AppState,
    context: &VerifiedContext,
    repository: &RepositoryDescriptor,
    route: Route,
    read: &TheRead<'_>,
    correlation: &str,
) -> Result<Response, Failure> {
    let base = &read.base;
    let head = read.head;
    match route {
        Route::ApiRoot => Ok(json_response(
            StatusCode::OK,
            &galaxy::api_root_document(),
            correlation,
        )),
        Route::CollectionDetail(reference) => {
            let records =
                assets_under(state, context, repository, &reference.asset_prefix()).await?;
            if records.is_empty() {
                return Err(Failure::the_failure(
                    StatusCode::NOT_FOUND,
                    "not_found",
                    &format!(
                        "the collection {}.{} is not in this repository",
                        reference.namespace, reference.name
                    ),
                ));
            }
            let (created_at, updated_at) = the_history_of(&records);
            Ok(json_response(
                StatusCode::OK,
                &galaxy::collection_document(base, &reference, created_at, updated_at),
                correlation,
            ))
        }
        Route::CollectionVersions(reference) => {
            let records =
                assets_under(state, context, repository, &reference.asset_prefix()).await?;
            let mut entries = the_version_entries(&reference, &records);
            // A collection nobody published has no versions page: an
            // empty 200 would tell the client the collection exists.
            if entries.is_empty() {
                return Err(Failure::the_failure(
                    StatusCode::NOT_FOUND,
                    "not_found",
                    &format!(
                        "the collection {}.{} is not in this repository",
                        reference.namespace, reference.name
                    ),
                ));
            }
            galaxy::the_sorted_versions(&mut entries);
            let page = galaxy::the_page_of(read.query);
            let start = page.offset.min(entries.len());
            let end = (page.offset + page.limit).min(entries.len());
            let window = &entries[start..end];
            // One more entry than the window says there is a page after
            // this one; the client follows the link and asks again.
            let next = if end < entries.len() {
                Some(galaxy::the_next_link(
                    base,
                    &reference,
                    galaxy::Page {
                        limit: page.limit,
                        offset: end,
                    },
                ))
            } else {
                None
            };
            Ok(json_response(
                StatusCode::OK,
                &galaxy::versions_page_document(base, &reference, window, page, next.as_deref()),
                correlation,
            ))
        }
        Route::CollectionVersion(reference, version) => {
            let Some(record) =
                the_version_asset(state, context, repository, &reference, &version).await?
            else {
                return Err(Failure::the_failure(
                    StatusCode::NOT_FOUND,
                    "not_found",
                    &format!(
                        "the version {version} of the collection {}.{} is not in this repository",
                        reference.namespace, reference.name
                    ),
                ));
            };
            let dependencies = the_dependencies_of(state, &record).await?;
            Ok(json_response(
                StatusCode::OK,
                &galaxy::version_document(
                    base,
                    &reference,
                    &version,
                    &record.digest.value,
                    record.size_bytes,
                    &dependencies,
                ),
                correlation,
            ))
        }
        Route::Artifact(digest, reference, version) => {
            // The URL carries the digest the version document declared:
            // one that does not name the content at the path is a URL
            // nobody built, not one to serve.
            let asset_path = reference.asset_path(&version);
            let resolved =
                the_resolved_asset(state, context, repository.clone(), &asset_path, correlation)
                    .await?;
            let Resolved {
                asset,
                served,
                resolved_by: _,
                repository: backing,
            } = resolved;
            if asset.digest.value != digest {
                return Err(RawApiError::NotFound.into());
            }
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
            let mut response = artifact_response(StatusCode::OK, bytes, &etag, correlation);
            apply_cache_headers(&mut response, &served);
            apply_common_headers(&mut response, &etag, correlation);
            if head && let Ok(value) = HeaderValue::from_str(&length.to_string()) {
                response.headers_mut().insert(header::CONTENT_LENGTH, value);
            }
            Ok(response)
        }
        Route::ImportTask(task) => {
            let published_at = the_publication_time(state, context, repository, &task).await?;
            Ok(json_response(
                StatusCode::OK,
                &galaxy::import_task_document(&task, published_at),
                correlation,
            ))
        }
        Route::Publish => {
            Err(RawApiError::MethodNotAllowed("this galaxy operation is not supported").into())
        }
    }
}

// Two results distinguish a unique publication from an ambiguous digest without
// walking the repository. A partial page never establishes uniqueness.
const RECEIPT_LOOKUP_LIMIT: usize = 2;

fn the_receipt_coordinates(hit: &hodei_catalog::search::SearchHit) -> Option<PackageCoordinates> {
    if hit.format != RepositoryFormat::Galaxy {
        return None;
    }
    let (namespace, name) = hit.package_name.split_once('.')?;
    if !galaxy::valid_namespace_name(namespace)
        || !galaxy::valid_namespace_name(name)
        || !galaxy::valid_version(&hit.package_version)
    {
        return None;
    }
    let reference = CollectionRef {
        namespace: namespace.into(),
        name: name.into(),
    };
    (hit.asset_path == reference.asset_path(&hit.package_version)).then(|| PackageCoordinates {
        package_name: hit.package_name.clone(),
        package_version: hit.package_version.clone(),
    })
}

/// Looks up publication evidence only inside the already authorized repository.
async fn the_publication_time(
    state: &AppState,
    context: &VerifiedContext,
    repository: &RepositoryDescriptor,
    task: &str,
) -> Result<chrono::DateTime<Utc>, Failure> {
    if !galaxy::valid_sha256(task) {
        return Err(RawApiError::NotFound.into());
    }
    let digest = ContentDigest::sha256(task.to_ascii_lowercase());
    let search = state
        .catalog_search
        .as_ref()
        .ok_or(RawApiError::Unavailable)?;
    let account = context.account().as_str();
    let query = hodei_catalog::search::SearchQuery::new()
        .with_repository(&repository.repo_key)
        .with_digest(digest.clone())
        .with_limit(RECEIPT_LOOKUP_LIMIT);
    let page = search
        .search(account, std::slice::from_ref(repository), &query)
        .await
        .map_err(|error| Failure::from(the_publication_error(&error)))?;
    if page.more
        || page.offset != 0
        || page.limit != RECEIPT_LOOKUP_LIMIT
        || page.results.len() > RECEIPT_LOOKUP_LIMIT
        || page.total.is_some_and(|total| total != page.results.len())
    {
        return Err(RawApiError::Conflict("the publication receipt lookup is incomplete").into());
    }
    let mut candidates = page.results.into_iter().filter_map(|hit| {
        if hit.repository != repository.repo_key || hit.digest != digest {
            return None;
        }
        the_receipt_coordinates(&hit).map(|coordinates| (hit, coordinates))
    });
    let Some((hit, coordinates)) = candidates.next() else {
        return Err(RawApiError::NotFound.into());
    };
    if candidates.next().is_some() {
        return Err(RawApiError::Conflict("the publication receipt is ambiguous").into());
    }
    let reader = state
        .catalog_reader
        .as_ref()
        .ok_or(RawApiError::Unavailable)?;
    // Search is a locator, not the publication evidence. Re-read the current
    // pointer and immutable version so a stale index cannot complete a receipt.
    let asset = reader
        .asset(account, &repository.repo_key, &hit.asset_path)
        .await
        .map_err(|error| Failure::from(the_publication_error(&error)))?;
    let version = reader
        .version(account, &repository.repo_key, &coordinates)
        .await
        .map_err(|error| Failure::from(the_publication_error(&error)))?;
    if asset.account != account
        || version.account != account
        || asset.repository != repository.repo_key
        || version.repository != repository.repo_key
        || asset.asset_path != hit.asset_path
        || asset.coordinates != coordinates
        || version.coordinates != coordinates
        || asset.digest != digest
        || version.digest != digest
        || asset.size_bytes != version.size_bytes
    {
        return Err(RawApiError::NotFound.into());
    }
    Ok(version.published_at)
}

// ---------------------------------------------------------------------------
// The group
// ---------------------------------------------------------------------------

/// How many pages of versions are read from a member of a group.
///
/// The listing of a collection is composed of the listings of the
/// members, and a member that has more versions than this is a member
/// this group does not read: the group says so instead of answering with
/// a listing that is not the whole one.
const MAX_MEMBER_PAGES: usize = 20;

/// The reservation of a collection that a hosted repository of the
/// account already holds.
struct Reservation {
    /// The repository that holds it, when the principal may name it.
    holder: Option<String>,
}

/// The members of a group, and the rules that apply to what they answer.
struct TheMembers {
    /// The members that are consulted, in the order of the precedence.
    leaves: Vec<RepositoryDescriptor>,
    /// The members the reservation of the group left out.
    denied: Vec<String>,
    /// The reservation that left them out.
    judgement: Option<hodei_catalog::Judgement>,
    /// Whether a hosted repository of the account already holds the
    /// collection: the proxy members do not answer for it.
    reserved: Option<Reservation>,
}

/// The members of a group, with the rules that apply to them.
///
/// The path the reservation of the group is judged on is the **namespace**
/// of the collection: the namespaces a group reserves are the namespaces
/// of the collections, and the namespace is the first segment of the
/// path.
///
/// A collection that a hosted repository of the account already holds is
/// reserved too: the proxy members of the group do not answer for it, so
/// no upstream ever impersonates what the account published.
async fn the_members(
    state: &AppState,
    context: &VerifiedContext,
    group: &RepositoryDescriptor,
    reference: &CollectionRef,
) -> Result<TheMembers, Failure> {
    let path = the_identity_of(reference);
    let (leaves, denied, judgement) =
        super::raw_group::the_governed_leaves(state, context, group, &path)
            .await
            .map_err(Failure::from)?;
    let reserved = the_hosted_collision(state, context, reference).await?;
    Ok(TheMembers {
        leaves,
        denied,
        judgement,
        reserved,
    })
}

/// The identity of a collection in the trail of a resolution.
fn the_identity_of(reference: &CollectionRef) -> String {
    format!("{}/{}", reference.namespace, reference.name)
}

/// The collection that a hosted repository of the account holds, if any.
///
/// A collection that a **hosted** galaxy repository of the same account
/// already knows is reserved: the proxy members of the group resolve
/// neither its versions nor its bytes against the upstream, neither live
/// nor from the cache. An upstream that answered for a collection the
/// hosted one already published would be an impersonation.
///
/// Cedar decides whether the holder may be **named**: the walk discovers
/// every holder of the account, and a repository the principal cannot read
/// still reserves the collection -- but the answer never says it exists.
async fn the_hosted_collision(
    state: &AppState,
    context: &VerifiedContext,
    reference: &CollectionRef,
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
    let prefix = format!("{}/", reference.asset_prefix());
    let mut invisible = false;
    for repository in repositories {
        if repository.format != RepositoryFormat::Galaxy
            || repository.mode != RepositoryMode::Hosted
        {
            continue;
        }
        let known = reader
            .assets_under(account, &repository.repo_key, &prefix)
            .await
            .map_err(|error| Failure::from(the_publication_error(&error)))?;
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

/// A read of a **group** galaxy repository.
///
/// The group stores nothing: it is an ordered list of repositories, and
/// what it serves is the composition of what they hold. The identity of
/// a version decides which member answers: the member that declares it
/// owns it, with its artifact, its digest and its signatures, and a
/// version never comes from two members.
///
/// The group never publishes: it holds no collection of its own, and
/// there is no upload it would accept.
async fn read_group(
    state: &AppState,
    context: &VerifiedContext,
    group: &RepositoryDescriptor,
    route: Route,
    read: &TheRead<'_>,
    correlation: &str,
) -> Result<Response, Failure> {
    match route {
        // The discovery is the group's: the client discovers the API it
        // speaks, and this surface speaks the collections API v3.
        Route::ApiRoot => Ok(json_response(
            StatusCode::OK,
            &galaxy::api_root_document(),
            correlation,
        )),
        // A group stores nothing: there is no upload here, and there is
        // no import task to wait for.
        Route::Publish | Route::ImportTask(_) => Err(Failure::the_failure(
            StatusCode::METHOD_NOT_ALLOWED,
            "not_supported",
            "a galaxy group does not publish collections",
        )),
        Route::CollectionDetail(reference) => {
            read_group_detail(state, context, group, &reference, read, correlation).await
        }
        Route::CollectionVersions(reference) => {
            read_group_versions(state, context, group, &reference, read, correlation).await
        }
        Route::CollectionVersion(reference, version) => {
            read_group_version(
                state,
                context,
                group,
                &reference,
                &version,
                read,
                correlation,
            )
            .await
        }
        Route::Artifact(digest, reference, version) => {
            read_group_artifact(
                state,
                context,
                group,
                &digest,
                &reference,
                &version,
                read,
                correlation,
            )
            .await
        }
    }
}

/// The document of a collection, as the group composes it.
///
/// The history of a collection is the history of what the members hold:
/// the day its content arrived and the day it moved last. Both are
/// composed from the members that declare it.
async fn read_group_detail(
    state: &AppState,
    context: &VerifiedContext,
    group: &RepositoryDescriptor,
    reference: &CollectionRef,
    read: &TheRead<'_>,
    correlation: &str,
) -> Result<Response, Failure> {
    let members = the_members(state, context, group, reference).await?;
    let (composed, contributors) =
        the_composed_versions(state, context, group, &members, reference, correlation).await?;
    if composed.is_empty() {
        record_resolution(
            state,
            context,
            group,
            &the_identity_of(reference),
            "",
            false,
            correlation,
        );
        return Err(the_unserved(group, reference, &members));
    }
    let (created_at, updated_at) = the_history_of_entries(&composed);
    let mut response = json_response(
        StatusCode::OK,
        &galaxy::collection_document(&read.base, reference, created_at, updated_at),
        correlation,
    );
    crate::resolution::apply_group_headers(
        &mut response,
        &Some((contributors.join(","), group.config.version)),
    );
    Ok(response)
}

/// The listing of the versions of a collection, as the group composes it.
///
/// The listing is the union of what the members declare, and each
/// version belongs to the member that owns it: the first one that
/// declares it. The page the client asked for is a page of that union.
async fn read_group_versions(
    state: &AppState,
    context: &VerifiedContext,
    group: &RepositoryDescriptor,
    reference: &CollectionRef,
    read: &TheRead<'_>,
    correlation: &str,
) -> Result<Response, Failure> {
    let members = the_members(state, context, group, reference).await?;
    let (composed, contributors) =
        the_composed_versions(state, context, group, &members, reference, correlation).await?;
    if composed.is_empty() {
        record_resolution(
            state,
            context,
            group,
            &the_identity_of(reference),
            "",
            false,
            correlation,
        );
        return Err(the_unserved(group, reference, &members));
    }
    let page = galaxy::the_page_of(read.query);
    let start = page.offset.min(composed.len());
    let end = (page.offset + page.limit).min(composed.len());
    let window = &composed[start..end];
    // One more entry than the window says there is a page after this
    // one; the client follows the link and asks again.
    let next = if end < composed.len() {
        Some(galaxy::the_next_link(
            &read.base,
            reference,
            galaxy::Page {
                limit: page.limit,
                offset: end,
            },
        ))
    } else {
        None
    };
    let document =
        galaxy::versions_page_document(&read.base, reference, window, page, next.as_deref());
    let mut response = json_response(StatusCode::OK, &document, correlation);
    crate::resolution::apply_group_headers(
        &mut response,
        &Some((contributors.join(","), group.config.version)),
    );
    Ok(response)
}

/// The document of one version, as the group serves it.
///
/// The version belongs to the member that declares it first, and the
/// document is built here with the **group's** base: the client stays
/// here, and the bytes it downloads are the ones of the member that
/// owns the version.
async fn read_group_version(
    state: &AppState,
    context: &VerifiedContext,
    group: &RepositoryDescriptor,
    reference: &CollectionRef,
    version: &str,
    read: &TheRead<'_>,
    correlation: &str,
) -> Result<Response, Failure> {
    let (owner, identity) =
        the_owner_of(state, context, group, reference, version, correlation).await?;
    // The dependencies of the version are the ones the owner declares:
    // the ones it read from the artifact, or the ones the upstream
    // declared. They are never the ones of another member.
    let dependencies = match identity.dependencies.clone() {
        Some(dependencies) => dependencies,
        None => json!({}),
    };
    let document = galaxy::version_document_with_signatures(
        &read.base,
        reference,
        version,
        &identity.digest,
        identity.size,
        &dependencies,
        &identity.signatures,
    );
    let mut response = json_response(StatusCode::OK, &document, correlation);
    crate::resolution::apply_group_headers(
        &mut response,
        &Some((owner.repo_key.clone(), group.config.version)),
    );
    Ok(response)
}

/// The bytes of a version, as the group serves them.
///
/// The bytes are the bytes of the member that owns the version: the
/// group asks that member, and the member answers as it would have
/// answered alone. The digest of the URL is the one the version
/// document declared, and the member checks the bytes against it.
#[allow(clippy::too_many_arguments)]
async fn read_group_artifact(
    state: &AppState,
    context: &VerifiedContext,
    group: &RepositoryDescriptor,
    digest: &str,
    reference: &CollectionRef,
    version: &str,
    read: &TheRead<'_>,
    correlation: &str,
) -> Result<Response, Failure> {
    let (owner, _) = the_owner_of(state, context, group, reference, version, correlation).await?;
    let route = Route::Artifact(digest.to_string(), reference.clone(), version.to_string());
    let mut response = read_leaf(state, context, &owner, route, read, correlation).await?;
    crate::resolution::apply_group_headers(
        &mut response,
        &Some((owner.repo_key.clone(), group.config.version)),
    );
    Ok(response)
}

/// The member that owns a version of a collection.
///
/// The members are asked in the order of the precedence of the group and
/// the first one that declares the version owns it. A version that two
/// members declare is a **collision of identity** when they do not
/// declare it the same way --a different digest or different signatures--,
/// and the group refuses it instead of composing one identity out of
/// two: the bytes of a version would depend on which member answered, and
/// a version whose bytes move is not a version.
async fn the_owner_of(
    state: &AppState,
    context: &VerifiedContext,
    group: &RepositoryDescriptor,
    reference: &CollectionRef,
    version: &str,
    correlation: &str,
) -> Result<(RepositoryDescriptor, galaxy::VersionIdentity), Failure> {
    let members = the_members(state, context, group, reference).await?;
    let mut trail: Vec<(String, Step)> = members
        .denied
        .iter()
        .map(|key| (key.clone(), Step::Deny))
        .collect();
    let mut declared: Vec<(RepositoryDescriptor, galaxy::VersionIdentity)> = Vec::new();
    for member in &members.leaves {
        let key = member.repo_key.clone();
        if members.reserved.is_some() && member.mode == RepositoryMode::Proxy {
            // The reservation outranks the precedence of every proxy
            // member, readable holder or not.
            trail.push((key, Step::Deny));
            continue;
        }
        let answer =
            match the_member_version(state, context, member, reference, version, correlation).await
            {
                Ok(answer) => answer,
                Err(error) => {
                    // The member failed: the resolution stops there. Jumping
                    // to the next member would serve content that perhaps is
                    // not what this one would have given.
                    trail.push((key, Step::Error));
                    record_resolution(
                        state,
                        context,
                        group,
                        &the_identity_of(reference),
                        &trail_text(&trail),
                        false,
                        correlation,
                    );
                    return Err(error);
                }
            };
        match answer {
            TheVersion::Declared(identity) => {
                trail.push((key.clone(), Step::Hit));
                declared.push((member.clone(), identity));
            }
            TheVersion::Missing => trail.push((key, Step::Miss)),
        }
    }
    let Some((owner, identity)) = declared.first().cloned() else {
        record_resolution(
            state,
            context,
            group,
            &the_identity_of(reference),
            &trail_text(&trail),
            false,
            correlation,
        );
        return Err(the_unserved(group, reference, &members));
    };
    for (member, other) in declared.iter().skip(1) {
        if !galaxy::the_same_identity(&identity, other) {
            return Err(Failure::the_failure(
                StatusCode::CONFLICT,
                "conflict",
                &format!(
                    "the version {version} of {} is declared with a different identity by {} and \
                     by {}: the group does not compose one identity out of two",
                    reference.fqcn(),
                    owner.repo_key,
                    member.repo_key
                ),
            ));
        }
    }
    record_resolution(
        state,
        context,
        group,
        &the_identity_of(reference),
        &trail_text(&trail),
        true,
        correlation,
    );
    Ok((owner, identity))
}

/// The versions of a collection that the members of a group declare.
///
/// The members are asked in the order of the precedence, and what they
/// declare is composed by it: each version belongs to the first member
/// that declares it.
async fn the_composed_versions(
    state: &AppState,
    context: &VerifiedContext,
    group: &RepositoryDescriptor,
    members: &TheMembers,
    reference: &CollectionRef,
    correlation: &str,
) -> Result<(Vec<galaxy::VersionEntry>, Vec<String>), Failure> {
    let mut trail: Vec<(String, Step)> = members
        .denied
        .iter()
        .map(|key| (key.clone(), Step::Deny))
        .collect();
    let mut contributions: Vec<Vec<galaxy::VersionEntry>> = Vec::new();
    let mut contributors: Vec<String> = Vec::new();
    for member in &members.leaves {
        let key = member.repo_key.clone();
        if members.reserved.is_some() && member.mode == RepositoryMode::Proxy {
            trail.push((key, Step::Deny));
            continue;
        }
        let answer = match the_member_versions(state, context, member, reference, correlation).await
        {
            Ok(answer) => answer,
            Err(error) => {
                trail.push((key, Step::Error));
                record_resolution(
                    state,
                    context,
                    group,
                    &the_identity_of(reference),
                    &trail_text(&trail),
                    false,
                    correlation,
                );
                return Err(error);
            }
        };
        match answer {
            TheVersions::Declared(entries) => {
                trail.push((key.clone(), Step::Hit));
                contributions.push(entries);
                contributors.push(key);
            }
            TheVersions::Missing => trail.push((key, Step::Miss)),
        }
    }
    Ok((galaxy::compose_versions(&contributions), contributors))
}

/// Why nobody served a collection, when nobody did.
///
/// The order is the order of the explanations: the reservation that can
/// be named, the namespace rule that denied the members, and only then
/// the absence.
fn the_unserved(
    group: &RepositoryDescriptor,
    reference: &CollectionRef,
    members: &TheMembers,
) -> Failure {
    if let Some(Reservation {
        holder: Some(holder),
    }) = &members.reserved
    {
        return Failure::the_failure(
            StatusCode::CONFLICT,
            "conflict",
            &format!(
                "the collection {} is reserved by the hosted repository {holder}: the group does \
                 not resolve it from its proxy members",
                reference.fqcn()
            ),
        );
    }
    if let Some(judgement) = &members.judgement
        && !members.denied.is_empty()
    {
        return super::raw_group::the_group_reservation_explanation(
            group,
            judgement,
            &members.denied,
        )
        .into();
    }
    RawApiError::NotFound.into()
}

/// What a member of a group says about the versions of a collection.
enum TheVersions {
    /// The versions it declares.
    Declared(Vec<galaxy::VersionEntry>),
    /// It says with certainty that it does not have the collection.
    Missing,
}

/// What a member of a group says about one version of a collection.
enum TheVersion {
    /// The version it declares, with its identity.
    Declared(galaxy::VersionIdentity),
    /// It says with certainty that it does not have the version.
    Missing,
}

/// The versions of a collection that a member declares.
///
/// A hosted member declares the versions it holds: one version is one
/// asset, `artifacts/{ns}/{name}/{version}.tar.gz`. A proxy member
/// declares the versions the upstream holds, and it is asked for all of
/// them: the listing the group composes is the union of the listings of
/// its members, and a listing that stops at the first page would not be
/// the listing of the member.
async fn the_member_versions(
    state: &AppState,
    context: &VerifiedContext,
    member: &RepositoryDescriptor,
    reference: &CollectionRef,
    correlation: &str,
) -> Result<TheVersions, Failure> {
    if member.mode == RepositoryMode::Proxy {
        return the_upstream_versions(state, context, member, reference, correlation).await;
    }
    let records = assets_under(state, context, member, &reference.asset_prefix()).await?;
    let entries = the_version_entries(reference, &records);
    Ok(if entries.is_empty() {
        TheVersions::Missing
    } else {
        TheVersions::Declared(entries)
    })
}

/// The versions of a collection that the upstream of a proxy member
/// declares.
///
/// The listing of a member is read **whole**: the group asks for the
/// pages one after another, with the page the upstream names, and what it
/// reads is contrasted with what the upstream declares.
///
/// The count an upstream declares means two things in the dialect: the
/// **total** of the collection (the collections API v3 of a Galaxy
/// server) or the **size of the window** the page serves (what this
/// release serves). The group does not choose: it refuses a listing only
/// when the upstream declares **more** versions than the group read, and
/// never the other way round, because a count that is smaller than what
/// was read is the window of a page and not a contradiction.
///
/// A listing that the group cannot prove whole is not a listing: the
/// group says that it cannot serve it, instead of answering with a
/// truncated one.
async fn the_upstream_versions(
    state: &AppState,
    context: &VerifiedContext,
    member: &RepositoryDescriptor,
    reference: &CollectionRef,
    correlation: &str,
) -> Result<TheVersions, Failure> {
    let upstream = the_upstream(member)?;
    let route = Route::CollectionVersions(reference.clone());
    let mut entries: Vec<galaxy::VersionEntry> = Vec::new();
    // The entries the pages carried: the count of what was read is over
    // the entries the upstream served, not over the ones this group
    // could use, so that an entry this group filtered out is not
    // mistaken for a listing that was cut.
    let mut read = 0usize;
    // The count the upstream declares, when it declares one. The count
    // of the **first** page is the one that describes the listing: a
    // count that grows while the group reads is an upstream that
    // published, not an upstream that contradicts itself.
    let mut declared: Option<usize> = None;
    // The page the group asks for: the first one is the group's own
    // page size, and the next ones are the pages the upstream names.
    let mut page = galaxy::Page {
        limit: galaxy::MAX_PAGE_SIZE,
        offset: 0,
    };
    // Whether the page being read is one the upstream named: a page the
    // group asked for on its own is a page whose end the upstream did
    // not state.
    let mut named = false;
    let mut more = false;
    for _ in 0..MAX_MEMBER_PAGES {
        let (asset_path, url) = the_document_target(&upstream, &route, page)?;
        let document = match the_document(
            state,
            context,
            member,
            &upstream,
            DocumentKind::Versions,
            &asset_path,
            url,
            correlation,
        )
        .await
        {
            Ok(document) => document,
            // A 404 from an upstream means that it does not have the
            // collection: it is a MISS, not a failure. A 404 in a page
            // that is not the first one is not a miss: the first page
            // answered, and the listing it announced cannot be read.
            Err(Failure::Raw(RawApiError::NotFound)) if page.offset == 0 => {
                return Ok(TheVersions::Missing);
            }
            Err(Failure::Raw(RawApiError::NotFound)) => {
                return Err(the_truncated_listing());
            }
            Err(error) => return Err(error),
        };
        let served = the_entries_of(&document.document);
        let carried = galaxy::the_upstream_versions(&document.document)
            .map(|entries| entries.len())
            .unwrap_or(0);
        read += carried;
        entries.extend(served);
        if declared.is_none() {
            declared = galaxy::the_upstream_count(&document.document);
        }
        // The upstream says whether there is a page after this one and,
        // when it declares a count, how many versions there are: the
        // group reads until the count is covered. A page the upstream
        // names is a page there is, whatever the count says.
        let next = galaxy::the_upstream_next(&document.document);
        more = next.is_some() || declared.is_some_and(|count| read < count);
        if !more {
            // The upstream says that there is no page after this one.
            // Without a count, a page that is full is not the end of the
            // listing: the group cannot know that there are no more, and
            // a listing it cannot prove whole is not served. A short
            // page is the last one by the convention of the pagination,
            // and a page the upstream named is the end of what it
            // enumerated.
            if declared.is_none() && carried == page.limit && !named {
                return Err(the_unproven_listing());
            }
            break;
        }
        if carried == 0 {
            // The upstream says that there are more versions and serves
            // none: the listing cannot be read whole.
            return Err(the_truncated_listing());
        }
        // The pagination is the upstream's: the group asks for the page
        // the upstream names, with its limit and its offset, so that the
        // windows it asks for never overlap and never leave a hole. A
        // page the upstream does not name is a page the group advances
        // by itself, with its own size.
        let served_end = page.offset + carried;
        let next_page = next.and_then(galaxy::the_next_page_of);
        page = match next_page {
            // The page the upstream names has to continue the one the
            // group read: a page that overlaps it repeats entries, and a
            // page that starts after it loses them.
            Some(next) if next.offset != served_end => {
                return Err(the_broken_pagination());
            }
            Some(next) => next,
            None => galaxy::Page {
                limit: page.limit,
                offset: served_end,
            },
        };
        named = next_page.is_some();
    }
    if more {
        // The listing of the member is longer than what this group reads:
        // the group says so instead of answering with a listing that is
        // not the whole one.
        return Err(the_truncated_listing());
    }
    // What the group read cannot be less than what the upstream
    // declares: an upstream that announces more versions than it serves
    // describes a listing that this group did not read whole. The other
    // way round is not a contradiction: the count of a page is the size
    // of the window it serves.
    if let Some(count) = declared
        && read < count
    {
        return Err(the_truncated_listing());
    }
    Ok(if entries.is_empty() {
        TheVersions::Missing
    } else {
        TheVersions::Declared(entries)
    })
}

/// The answer of a listing that this group cannot read whole.
///
/// A listing that is cut is not a listing: the client would resolve
/// against a set of versions that is not the upstream's, and the
/// resolution would depend on how far the reading got.
fn the_truncated_listing() -> Failure {
    Failure::the_failure(
        StatusCode::BAD_GATEWAY,
        "invalid",
        "the upstream declares a listing that this group cannot read whole",
    )
}

/// The answer of a listing that this group cannot prove whole.
///
/// An upstream that says nothing about how many versions there are and
/// names no page after the one it serves leaves the group without any
/// evidence that the listing ends there.
fn the_unproven_listing() -> Failure {
    Failure::the_failure(
        StatusCode::BAD_GATEWAY,
        "invalid",
        "the upstream does not say whether the listing ends at the page it served",
    )
}

/// The answer of a listing whose pages do not line up.
///
/// The page the upstream names has to continue the one the group read: a
/// page that overlaps it repeats entries, and a page that starts after
/// it loses them.
fn the_broken_pagination() -> Failure {
    Failure::the_failure(
        StatusCode::BAD_GATEWAY,
        "invalid",
        "the upstream names a page that does not continue the listing this group read",
    )
}

/// The entries of a page of versions, as the group reads them.
fn the_entries_of(document: &Value) -> Vec<galaxy::VersionEntry> {
    let Some(entries) = galaxy::the_upstream_versions(document) else {
        return Vec::new();
    };
    entries
        .iter()
        .filter_map(|entry| {
            let version = entry.get("version").and_then(Value::as_str)?;
            Some(galaxy::VersionEntry {
                version: version.to_string(),
                created_at: the_date_of(entry.get("created_at")),
            })
        })
        .collect()
}

/// The date a listing declares.
///
/// A date that is not a date is not one: the entry keeps the moment the
/// epoch names, and the listing says that nothing happened before it.
fn the_date_of(value: Option<&Value>) -> chrono::DateTime<Utc> {
    value
        .and_then(Value::as_str)
        .and_then(|text| chrono::DateTime::parse_from_rfc3339(text).ok())
        .map(|at| at.with_timezone(&Utc))
        .unwrap_or_else(|| chrono::DateTime::from_timestamp(0, 0).expect("the epoch is a moment"))
}

/// The identity of a version that a member declares.
///
/// A hosted member declares the digest of the asset it holds and no
/// signature: a collection published here is not signed. A proxy member
/// declares what the upstream declares: the digest, the size, the
/// dependencies and the signatures.
async fn the_member_version(
    state: &AppState,
    context: &VerifiedContext,
    member: &RepositoryDescriptor,
    reference: &CollectionRef,
    version: &str,
    correlation: &str,
) -> Result<TheVersion, Failure> {
    if member.mode == RepositoryMode::Proxy {
        return the_upstream_version(state, context, member, reference, version, correlation).await;
    }
    let Some(record) = the_version_asset(state, context, member, reference, version).await? else {
        return Ok(TheVersion::Missing);
    };
    // The dependencies of a hosted version are the ones its artifact
    // carries: they are read from the artifact itself, and only for the
    // member that owns the version.
    let dependencies = the_dependencies_of(state, &record).await?;
    Ok(TheVersion::Declared(galaxy::VersionIdentity {
        digest: record.digest.value.clone(),
        size: record.size_bytes,
        dependencies: Some(dependencies),
        signatures: json!([]),
    }))
}

/// The identity of a version that the upstream of a proxy member
/// declares.
async fn the_upstream_version(
    state: &AppState,
    context: &VerifiedContext,
    member: &RepositoryDescriptor,
    reference: &CollectionRef,
    version: &str,
    correlation: &str,
) -> Result<TheVersion, Failure> {
    let upstream = the_upstream(member)?;
    let route = Route::CollectionVersion(reference.clone(), version.to_string());
    let (asset_path, url) = the_document_target(
        &upstream,
        &route,
        galaxy::Page {
            limit: galaxy::MAX_PAGE_SIZE,
            offset: 0,
        },
    )?;
    let document = match the_document(
        state,
        context,
        member,
        &upstream,
        DocumentKind::Version,
        &asset_path,
        url,
        correlation,
    )
    .await
    {
        Ok(document) => document,
        // A 404 from an upstream means that it does not have that
        // version: it is a MISS, not a failure.
        Err(Failure::Raw(RawApiError::NotFound)) => return Ok(TheVersion::Missing),
        Err(error) => return Err(error),
    };
    let Some(digest) = galaxy::the_upstream_digest(&document.document) else {
        return Err(Failure::the_failure(
            StatusCode::BAD_GATEWAY,
            "invalid",
            "the upstream does not declare the sha256 of the artifact",
        ));
    };
    Ok(TheVersion::Declared(galaxy::VersionIdentity {
        digest,
        size: document
            .document
            .pointer("/artifact/size")
            .and_then(Value::as_u64)
            .unwrap_or(0),
        dependencies: document
            .document
            .pointer("/metadata/dependencies")
            .cloned()
            .or_else(|| Some(json!({}))),
        signatures: document
            .document
            .get("signatures")
            .cloned()
            .unwrap_or_else(|| json!([])),
    }))
}

/// The assets under a prefix, in the account of the principal.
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

/// The history of a collection: the day it arrived and the day its
/// content moved last. The client reads the modified one to decide
/// whether its cached listing is stale.
fn the_history_of(records: &[AssetRecord]) -> (chrono::DateTime<Utc>, chrono::DateTime<Utc>) {
    let mut created_at = records
        .iter()
        .map(|record| record.updated_at)
        .min()
        .unwrap_or_else(Utc::now);
    let mut updated_at = records
        .iter()
        .map(|record| record.updated_at)
        .max()
        .unwrap_or(created_at);
    if updated_at < created_at {
        (created_at, updated_at) = (updated_at, created_at);
    }
    (created_at, updated_at)
}

/// The history of a collection, as the group composes it.
///
/// The history of what the members hold is the history of the
/// collection: the day its oldest version arrived and the day its newest
/// one was published.
fn the_history_of_entries(
    entries: &[galaxy::VersionEntry],
) -> (chrono::DateTime<Utc>, chrono::DateTime<Utc>) {
    let mut created_at = entries
        .iter()
        .map(|entry| entry.created_at)
        .min()
        .unwrap_or_else(Utc::now);
    let mut updated_at = entries
        .iter()
        .map(|entry| entry.created_at)
        .max()
        .unwrap_or(created_at);
    if updated_at < created_at {
        (created_at, updated_at) = (updated_at, created_at);
    }
    (created_at, updated_at)
}

/// The version entries of a collection, out of its assets. One version is
/// one asset: `artifacts/{ns}/{name}/{version}.tar.gz`, the path the
/// publish chose and nothing else.
fn the_version_entries(
    reference: &CollectionRef,
    records: &[AssetRecord],
) -> Vec<galaxy::VersionEntry> {
    let prefix = format!("{}/", reference.asset_prefix());
    let mut entries = Vec::new();
    for record in records {
        let Some(rest) = record.asset_path.strip_prefix(&prefix) else {
            continue;
        };
        let Some(version) = rest.strip_suffix(".tar.gz") else {
            continue;
        };
        if !galaxy::valid_version(version) {
            continue;
        }
        entries.push(galaxy::VersionEntry {
            version: version.to_string(),
            created_at: record.updated_at,
        });
    }
    entries
}

/// The asset of one version of a collection, if it is there.
async fn the_version_asset(
    state: &AppState,
    context: &VerifiedContext,
    repository: &RepositoryDescriptor,
    reference: &CollectionRef,
    version: &str,
) -> Result<Option<AssetRecord>, Failure> {
    let asset_path = reference.asset_path(version);
    let (reader, _) = the_catalog(state)?;
    match reader
        .asset(
            context.account().as_str(),
            &repository.repo_key,
            &asset_path,
        )
        .await
    {
        // The metadata of a version names its digest: what the channel does
        // not admit is not there.
        Ok(record) => Ok(super::raw::the_admitted(
            state,
            context.account().as_str(),
            repository,
            vec![record],
        )
        .await?
        .pop()),
        Err(CatalogError::Missing { .. }) => Ok(None),
        Err(error) => Err(Failure::from(the_publication_error(&error))),
    }
}

/// The dependencies a version declares, read from the artifact itself.
///
/// The manifest travels inside the artifact and the artifact is
/// immutable: reading it again gives the dependencies of the published
/// bytes, not ones the catalog remembered out of another life.
async fn the_dependencies_of(state: &AppState, record: &AssetRecord) -> Result<Value, Failure> {
    let store = the_content_store(state)?;
    let bytes = store
        .get(&record.digest)
        .await
        .map_err(|error| the_blob_error(&error))?
        .to_vec();
    Ok(galaxy::the_collection_identity(&bytes)
        .map(|identity| identity.dependencies)
        .unwrap_or_else(|| json!({})))
}

fn artifact_response(status: StatusCode, body: Vec<u8>, etag: &str, correlation: &str) -> Response {
    let mut response = (status, Body::from(body)).into_response();
    response.headers_mut().insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("application/octet-stream"),
    );
    response.headers_mut().insert(
        header::HeaderName::from_static("x-content-type-options"),
        HeaderValue::from_static("nosniff"),
    );
    apply_common_headers(&mut response, etag, correlation);
    response
}

// ---------------------------------------------------------------------------
// Publish
// ---------------------------------------------------------------------------

/// The publish: the client sends a multipart form with the artifact and
/// the sha256 it computed for it, and the hub stores the artifact only
/// when the bytes are the ones the form declared and the artifact is a
/// collection this release can read.
///
/// The import runs synchronously. A successful commit returns its existing
/// content digest as the opaque task; polling separately checks the publication
/// records, and cannot reconstruct arbitrary task UUIDs returned in the past.
async fn publish(
    state: &AppState,
    context: &VerifiedContext,
    repository: &RepositoryDescriptor,
    request: axum::extract::Request<Body>,
    correlation: &str,
) -> Result<Response, Failure> {
    let (declared_sha256, bytes) = the_publish_form(state, request).await?;

    // The sha256 the form declared is checked **at the commit**: the
    // write only lands in the store when the bytes are the ones the
    // client said it was sending, the same promise the artifact URL
    // carries later on.
    let declared = ContentDigest::sha256(&declared_sha256);
    if !declared.is_well_formed() {
        return Err(Failure::the_failure(
            StatusCode::BAD_REQUEST,
            "invalid",
            "the sha256 of the publish form is not a sha256",
        ));
    }
    let (digest, length) = write_the_content(
        state,
        context.account().as_str(),
        Body::from(bytes.clone()),
        Some(declared),
        None,
    )
    .await
    .map_err(|error| match error {
        RawApiError::BadRequest(_) => Failure::the_failure(
            StatusCode::BAD_REQUEST,
            "invalid",
            "the artifact does not match the sha256 the form declared",
        ),
        other => other.into(),
    })?;

    let identity = match galaxy::the_collection_identity_checked(&bytes) {
        Ok(identity) => identity,
        // A small upload that inflates past the limit is a decompression
        // bomb, not a malformed form: it is refused as too large.
        Err(galaxy::IdentityError::TooLarge) => {
            return Err(Failure::the_failure(
                StatusCode::PAYLOAD_TOO_LARGE,
                "too_large",
                "the artifact expands past the limit this hub reads",
            ));
        }
        Err(galaxy::IdentityError::Unreadable) => {
            return Err(Failure::the_failure(
                StatusCode::BAD_REQUEST,
                "invalid",
                "the artifact does not carry a MANIFEST.json this release can read",
            ));
        }
    };
    let reference = CollectionRef {
        namespace: identity.namespace.clone(),
        name: identity.name.clone(),
    };
    let asset_path = reference.asset_path(&identity.version);
    let coordinates = PackageCoordinates {
        package_name: identity.fqcn(),
        package_version: identity.version.clone(),
    };

    let (_, writer) = the_catalog(state)?;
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
        Ok(outcome) => Ok(json_response(
            StatusCode::OK,
            &galaxy::publish_document(&outcome.asset.digest.value),
            correlation,
        )),
        Err(CatalogError::Conflict { .. }) => Err(Failure::the_failure(
            StatusCode::CONFLICT,
            "conflict",
            &format!(
                "the version {} of the collection {} is already published with another content",
                identity.version,
                identity.fqcn()
            ),
        )),
        Err(error) => Err(Failure::from(the_publication_error(&error))),
    }
}

/// The fields of the publish form: the sha256 the client computed and the
/// artifact bytes. The client sends the file as `file` and the digest as
/// `sha256`, and nothing else matters.
async fn the_publish_form(
    state: &AppState,
    request: axum::extract::Request<Body>,
) -> Result<(String, Vec<u8>), Failure> {
    let mut multipart = axum::extract::Multipart::from_request(request, &state)
        .await
        .map_err(|_| {
            Failure::the_failure(
                StatusCode::BAD_REQUEST,
                "invalid",
                "the publish is not a multipart form",
            )
        })?;
    let limit = state.max_body_size;
    let mut sha256: Option<String> = None;
    let mut file: Option<Vec<u8>> = None;
    let mut total = 0usize;
    while let Some(mut field) = multipart.next_field().await.map_err(|_| {
        Failure::the_failure(
            StatusCode::BAD_REQUEST,
            "invalid",
            "the publish form cannot be read",
        )
    })? {
        let name = field.name().unwrap_or_default().to_string();
        // The client writes the artifact the MIME way: the part carries
        // `Content-Transfer-Encoding: base64` and the bytes of the part
        // are the base64 of the artifact. The transfer encoding is part
        // of the dialect, not of the transport: the artifact is what the
        // part declares, not the bytes of the part as they come.
        let encoded = field
            .headers()
            .get("content-transfer-encoding")
            .and_then(|value| value.to_str().ok())
            .map(|value| value.trim().eq_ignore_ascii_case("base64"))
            .unwrap_or(false);
        let mut bytes = Vec::new();
        while let Some(chunk) = field.chunk().await.map_err(|_| {
            Failure::the_failure(
                StatusCode::BAD_REQUEST,
                "invalid",
                "the publish form cannot be read",
            )
        })? {
            total += chunk.len();
            if total > limit {
                return Err(RawApiError::PayloadTooLarge.into());
            }
            bytes.extend_from_slice(&chunk);
        }
        if name == "sha256" {
            sha256 = Some(String::from_utf8_lossy(&bytes).trim().to_string());
        } else if name == "file" && file.is_none() {
            let content = if encoded {
                // The base64 the client writes is wrapped in CRLF lines,
                // the wrapping MIME does: the alphabet is the standard
                // one, and the line breaks are not part of it.
                let compact: Vec<u8> = bytes
                    .into_iter()
                    .filter(|byte| !byte.is_ascii_whitespace())
                    .collect();
                base64::engine::general_purpose::STANDARD
                    .decode(&compact)
                    .map_err(|_| {
                        Failure::the_failure(
                            StatusCode::BAD_REQUEST,
                            "invalid",
                            "the artifact of the publish form is not the base64 it declared",
                        )
                    })?
            } else {
                bytes
            };
            file = Some(content);
        }
    }
    match (sha256, file) {
        (Some(sha256), Some(file)) => Ok((sha256, file)),
        _ => Err(Failure::the_failure(
            StatusCode::BAD_REQUEST,
            "invalid",
            "the publish form carries no sha256 or no file",
        )),
    }
}

// ---------------------------------------------------------------------------
// The proxy
// ---------------------------------------------------------------------------

/// The upstream of a galaxy proxy repository.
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
                "not_configured",
                "this galaxy proxy declares no upstream to resolve against",
            )
        })
}

/// The URL of a path in the upstream.
///
/// The base is the one the configuration declares and the path is the one
/// the grammar validated: the segments are pushed one by one, so that no
/// path can change the host, the scheme or escape the base.
fn the_upstream_url(upstream: &UpstreamConfig, path: &str) -> Result<Url, Failure> {
    if path
        .split('/')
        .any(|segment| segment == "." || segment == "..")
    {
        return Err(Failure::the_failure(
            StatusCode::BAD_GATEWAY,
            "not_configured",
            "the upstream has no clean path to address",
        ));
    }
    // The path of the base is kept and the path of the grammar is
    // appended to it: the segments are the ones the grammar validated,
    // so no path can change the host, the scheme or escape the base.
    let base = upstream.base.path().trim_end_matches('/');
    let mut url = upstream.base.clone();
    url.set_path(&format!("{base}/{path}"));
    Ok(url)
}

/// The URL of the artifact, as the upstream declares it.
///
/// The URL of the upstream may be absolute: it names the host that
/// serves the artifact, which is not always the host that served the
/// document, and it may carry the signature that makes it temporary.
/// The proxy asks for it and never hands it to the client.
///
/// A URL with no scheme is a path of the upstream: it is joined to the
/// base, and only its path is kept, so that it cannot change the host.
fn the_artifact_url(upstream: &UpstreamConfig, declared: &str) -> Result<Url, Failure> {
    let invalid = || {
        Failure::the_failure(
            StatusCode::BAD_GATEWAY,
            "invalid",
            "the upstream declares an artifact URL that is not one",
        )
    };
    match Url::parse(declared) {
        Ok(url) if url.scheme().is_empty() => upstream.base.join(url.path()).map_err(|_| invalid()),
        Ok(url) => Ok(url),
        Err(_) => upstream.base.join(declared).map_err(|_| invalid()),
    }
}

/// The asset path and the URL of a document of the upstream.
fn the_document_target(
    upstream: &UpstreamConfig,
    route: &Route,
    page: galaxy::Page,
) -> Result<(String, Url), Failure> {
    let Some(path) = route.the_upstream_path() else {
        return Err(Failure::the_failure(
            StatusCode::NOT_FOUND,
            "not_found",
            "this galaxy route has no document in the upstream",
        ));
    };
    let asset_path = match route {
        Route::CollectionVersions(reference) => galaxy::the_versions_asset_path(reference, page),
        _ => route.the_asset_path().ok_or_else(|| {
            Failure::the_failure(
                StatusCode::NOT_FOUND,
                "not_found",
                "this galaxy route has no document of its own",
            )
        })?,
    };
    let mut url = the_upstream_url(upstream, &path)?;
    // The pagination is the upstream's to read: it is asked with the
    // page the client asked for.
    if let Route::CollectionVersions(_) = route {
        url.set_query(Some(&format!(
            "limit={}&offset={}",
            page.limit, page.offset
        )));
    }
    Ok((asset_path, url))
}

/// How many receipts are read on the hot path of the proxy.
const RECEIPTS_READ_ON_THE_HOT_PATH: usize = 32;

/// The largest document of the dialect this proxy reads in memory.
///
/// The documents of the dialect are metadata: they are small, and a body
/// that is not is not one. The body is read whole --the dialect is JSON
/// and it is parsed as a whole-- and it is read in memory, because what
/// the upstream sends may carry a credential and it must not reach the
/// store.
///
/// The buffer is bounded twice: by this cap and by the budget the
/// upstream declares (`max_bytes`), which the guard of the body also
/// enforces. A body that passes neither is refused.
const MAX_DOCUMENT_BYTES: usize = 1_048_576;

/// The document of the upstream, as the proxy reads it.
///
/// The body is read in memory, checked and parsed, and it does not
/// leave the function that read it: an upstream's document may carry a
/// credential --the temporary signed URL where the artifact is-- and
/// this release does not keep it.
struct TheSentDocument {
    /// The document as the upstream sent it.
    document: Value,
    /// Where it came from: origin and path, without query nor
    /// credentials.
    source_url: String,
    /// The redirects that were followed.
    redirects: u8,
    /// The entity tag the upstream declared.
    etag: Option<String>,
    /// The `Last-Modified` the upstream declared.
    last_modified: Option<String>,
}

/// What the upstream answered to a document.
enum TheUpstream {
    /// The document itself.
    Sent(TheSentDocument),
    /// The upstream confirms the one it sent before (`304`).
    Confirmed(NotModified),
}

/// The document of the upstream, read in memory and verified.
///
/// The body is read here, checked (the size the upstream announced and
/// the checksum it declared) and parsed here: it does not leave this
/// function, because an upstream's document may carry a credential and
/// this release does not keep it.
async fn the_upstream_document(
    fetcher: &ProxyFetcher,
    upstream: &UpstreamConfig,
    url: Url,
    validators: Option<&Validators>,
) -> Result<TheUpstream, Failure> {
    let fetched = fetcher
        .open_conditional_with_token(upstream, url, Some("application/json"), validators, None)
        .await
        .map_err(|error| Failure::from(the_fetch_failure(error)))?;
    let mut opened = match fetched {
        Fetched::Content(opened) => *opened,
        Fetched::Unauthorized { challenge } => {
            return Err(Failure::from(the_fetch_failure(FetchError::Unauthorized(
                challenge.unwrap_or_default(),
            ))));
        }
        Fetched::NotModified(confirmation) => return Ok(TheUpstream::Confirmed(confirmation)),
    };
    // The bytes are checked before anything is done with them: the size
    // the upstream announced and the checksum it declared.
    let mut guard = opened.guard(upstream.require_checksum);
    let mut body = Vec::new();
    while let Some(chunk) = opened.chunk().await.map_err(the_fetch_failure)? {
        if body.len().saturating_add(chunk.len()) > MAX_DOCUMENT_BYTES {
            return Err(Failure::from(RawApiError::Untrustworthy(
                "the upstream document is larger than this proxy reads",
            )));
        }
        guard.push(chunk.len()).map_err(the_fetch_failure)?;
        body.extend_from_slice(&chunk);
    }
    let computed = ContentDigest::of_bytes(&body);
    guard.finish(&computed.value).map_err(the_fetch_failure)?;
    let document = serde_json::from_slice(&body).map_err(|_| {
        Failure::the_failure(
            StatusCode::BAD_GATEWAY,
            "invalid",
            "the upstream did not answer with a galaxy document",
        )
    })?;
    Ok(TheUpstream::Sent(TheSentDocument {
        document,
        source_url: opened.source_url(),
        redirects: opened.redirects(),
        etag: opened.etag().map(str::to_string),
        last_modified: opened.last_modified().map(str::to_string),
    }))
}

/// What a failure of the egress means for the answer.
///
/// The same reading the shared seam gives: what is a verdict about the
/// upstream is never an availability failure, and what is only an
/// availability failure is never a verdict.
///
/// Only the unreachability, the rate limiting (`429`) and the server
/// errors (`5xx`) of the upstream are delivery failures. Every other
/// status (`403`, `407`, an unsolicited `304`, anything else) is a
/// **refusal** of the upstream, and it fails closed as a verdict: a
/// composer across origins must stop there instead of walking past it
/// to a less trusted member.
fn the_fetch_failure(error: FetchError) -> RawApiError {
    match error {
        FetchError::NotFound | FetchError::OutOfScope => RawApiError::NotFound,
        FetchError::Busy => RawApiError::Unavailable,
        FetchError::Timeout => RawApiError::GatewayTimeout,
        FetchError::Offline => {
            RawApiError::Offline("the proxy is offline and does not reach any upstream")
        }
        FetchError::Egress(_)
        | FetchError::Redirect(_)
        | FetchError::BadResponse(_)
        | FetchError::Credential
        | FetchError::Unauthorized(_) => {
            RawApiError::Untrustworthy("the upstream could not be asked the way this service asks")
        }
        FetchError::ChecksumMismatch | FetchError::ChecksumMissing => {
            RawApiError::Untrustworthy("the upstream content could not be verified")
        }
        FetchError::Truncated | FetchError::TooLarge => {
            RawApiError::Untrustworthy("the upstream content is incomplete or too large")
        }
        FetchError::Unreachable | FetchError::Status(429 | 500..=599) => {
            RawApiError::BadGateway("the upstream did not deliver")
        }
        FetchError::Status(403 | 407) => {
            RawApiError::Untrustworthy("the upstream refused the request")
        }
        FetchError::Status(304) => {
            RawApiError::Untrustworthy("the upstream answered an unsolicited 304")
        }
        FetchError::Status(_) => {
            RawApiError::Untrustworthy("the upstream refused the request with an unexpected status")
        }
    }
}

/// The document of the upstream, kept by the proxy.
///
/// It is the **representation** the proxy writes: the fields the
/// dialect is built from, and nothing else. The upstream's document
/// carries a temporary signed URL where the artifact is, and that URL is
/// a credential: it is followed here and it is never written.
struct TheKeptDocument {
    /// The document as the proxy keeps and serves it.
    document: Value,
    /// The temporary URL the upstream declared, when it was asked just
    /// now.
    ///
    /// It is a credential: it lives in the request that needs it, and it
    /// is never written anywhere.
    download: Option<String>,
    /// How it was served.
    status: CacheStatus,
    /// The upstream and the moment it confirmed it, when the document
    /// was served from the cache without asking the upstream.
    provenance: Option<(String, String)>,
}

/// The trust gate of the proxy: a proxy is a repository too, and its
/// channel decides whether this digest may be served.
///
/// The gate is asked about the digest that is **served**: the
/// representation the proxy keeps, and not the upstream's document,
/// which is not kept at all.
///
/// The digest of the representation is **not** the digest of the
/// upstream's document: a concession of the trusted channel that named
/// the upstream's document does not match the representation, and it
/// has to be issued again for the digest of the representation. The
/// concession of the artifact --the sha256 the upstream declared-- is
/// not affected: the artifact is the upstream's, byte for byte.
async fn the_admitted(
    state: &AppState,
    context: &VerifiedContext,
    repository: &RepositoryDescriptor,
    digest: &ContentDigest,
) -> Result<(), Failure> {
    crate::trust::admit(state, context.account().as_str(), repository, digest)
        .await
        .map_err(the_admission_error)?;
    Ok(())
}

/// The document the cache holds, if it holds one this release wrote.
///
/// What is served from the cache is a representation of the proxy's own:
/// a document the upstream sent may carry a credential, and this
/// release does not serve it from there.
///
/// An entry that is not one is **not deleted**: it stays in the store
/// and in the ledger, and it is replaced in place when the document is
/// asked again. Deleting what a deployment wrote before is not this
/// release's affair.
async fn the_kept_document(
    state: &AppState,
    kind: DocumentKind,
    asset: &AssetRecord,
) -> Result<Option<Value>, Failure> {
    let store = the_content_store(state)?;
    let bytes = match store.get(&asset.digest).await {
        Ok(bytes) => bytes.to_vec(),
        // An entry whose bytes are not there is not a representation:
        // the document is asked again.
        Err(BlobError::NotFound) => return Ok(None),
        Err(error) => return Err(the_blob_error(&error).into()),
    };
    let Ok(document) = serde_json::from_slice::<Value>(&bytes) else {
        return Ok(None);
    };
    // A representation is a function of the upstream's document, and
    // applying it again changes nothing: what the proxy wrote is
    // recognized as what the proxy wrote.
    if galaxy::the_sanitized_document(kind, &document) != document {
        return Ok(None);
    }
    Ok(Some(document))
}

/// The document of the upstream, resolved for the proxy.
///
/// The upstream is asked only when the cache does not hold the
/// document, and what it sends is read in memory: its bytes are
/// verified (the size it announced and the checksum it declared) and
/// parsed, and only the **representation** the proxy writes is kept.
/// The upstream's own document --which carries the temporary signed URL
/// of the artifact-- is never written to the store.
///
/// What is kept has an identity of its own: the digest of the
/// representation, which is not the digest of the upstream's document,
/// and the receipt that backs it says that the checksum was computed
/// here --never that the upstream declared it-- because the bytes that
/// are kept are not the bytes the upstream sent.
///
/// **What a deployment before this release left behind** is not deleted:
/// the document the upstream sent, that it kept in the store and in the
/// ledger, stays there. It is not served --the cache only serves a
/// representation of this release-- and it is replaced in place when
/// the document is asked again, and the question is then made
/// unconditionally so that the upstream's confirmation cannot keep it.
#[allow(clippy::too_many_arguments)]
async fn the_document(
    state: &AppState,
    context: &VerifiedContext,
    repository: &RepositoryDescriptor,
    upstream: &UpstreamConfig,
    kind: DocumentKind,
    asset_path: &str,
    url: Url,
    correlation: &str,
) -> Result<TheKeptDocument, Failure> {
    let plane = state.proxy_plane.as_ref().ok_or_else(|| {
        Failure::from(RawApiError::NotImplemented(
            "this service has no egress for remote proxies",
        ))
    })?;
    // What the repository reserved for itself is never served from an
    // upstream.
    if let Some(policy) = crate::resolution::the_namespace_policy(&repository.config)? {
        let judgement = policy.judge(repository.format, asset_path);
        if judgement.is_reserved() {
            return Err(RawApiError::ReservedNamespace(
                crate::resolution::the_reservation_explanation(
                    &judgement,
                    &crate::resolution::the_upstream_names(&repository.config),
                ),
            )
            .into());
        }
    }
    let account = context.account().as_str();
    let current =
        crate::resolution::the_current_asset_in(state, account, &repository.repo_key, asset_path)
            .await?;
    let receipts = match &current {
        Some(_) => plane
            .ledger
            .latest_receipts(
                account,
                &repository.repo_key,
                asset_path,
                RECEIPTS_READ_ON_THE_HOT_PATH,
            )
            .await
            .map_err(|error| the_publication_error(&error))?,
        None => Vec::new(),
    };
    let entry = current
        .as_ref()
        .map(|asset| CacheEntry::of(&asset.digest, asset.size_bytes, &receipts));
    // Whether there was something at the path: what is there may be
    // replaced, and it is not deleted.
    let had_content = current.is_some();
    let config_version = repository.config.version;
    let policy = Context {
        format: repository.format,
        policy: &upstream.cache,
        asset_path,
        upstream_id: &upstream.id,
        in_scope: upstream.in_scope(asset_path),
        config_version,
        offline: upstream.cache.offline || plane.is_offline(),
        now: Utc::now(),
        kind: None,
    };
    let decision = decide(&policy, entry.as_ref());
    let confirmed = |entry: Option<&CacheEntry>| {
        entry
            .and_then(|entry| entry.confirmation.as_ref())
            .map(|confirmation| {
                (
                    confirmation.upstream_id.clone(),
                    confirmation.at.to_rfc3339(),
                )
            })
    };

    // What the cache holds is served only when it is a representation
    // this release wrote: a document the upstream sent may carry a
    // credential, and it is not served from there.
    let mut known: Option<Known> = None;
    match decision {
        CacheDecision::OutOfScope => return Err(RawApiError::NotFound.into()),
        CacheDecision::Fresh => {
            let Some(asset) = current.as_ref() else {
                return Err(RawApiError::Internal.into());
            };
            if let Some(document) = the_kept_document(state, kind, asset).await? {
                plane.metrics.record_hit();
                the_admitted(state, context, repository, &asset.digest).await?;
                return Ok(TheKeptDocument {
                    document,
                    download: None,
                    status: CacheStatus::Hit,
                    provenance: None,
                });
            }
            // What is there is not a representation of this release: it
            // is asked again, and what comes is written over it.
        }
        CacheDecision::OfflineServe => {
            let Some(asset) = current.as_ref() else {
                return Err(RawApiError::Internal.into());
            };
            // The copy is checked before it is served: what is served
            // offline is what was verified.
            let store = the_content_store(state)?;
            if let Err(error) = store.verify(&asset.digest).await {
                tracing::error!(
                    target: "hodei_artifacts::proxy",
                    repository = %repository.repo_key,
                    path = asset_path,
                    error = %error,
                    "the cached document failed its integrity check"
                );
                plane.metrics.record_offline_miss();
                return Err(RawApiError::Untrustworthy(
                    "the cached content failed its integrity check",
                )
                .into());
            }
            match the_kept_document(state, kind, asset).await? {
                Some(document) => {
                    plane.metrics.record_offline_hit();
                    the_admitted(state, context, repository, &asset.digest).await?;
                    return Ok(TheKeptDocument {
                        document,
                        download: None,
                        status: CacheStatus::Offline,
                        provenance: confirmed(entry.as_ref()),
                    });
                }
                None => {
                    plane.metrics.record_offline_miss();
                    return Err(RawApiError::Offline(
                        "the proxy is offline and does not hold a verified copy of that content",
                    )
                    .into());
                }
            }
        }
        CacheDecision::OfflineMiss => {
            plane.metrics.record_offline_miss();
            return Err(RawApiError::Offline(
                "the proxy is offline and does not hold a verified copy of that content",
            )
            .into());
        }
        CacheDecision::Quarantined => {
            plane.metrics.record_quarantined();
            return Err(RawApiError::Untrustworthy(
                "the upstream content is withheld pending review",
            )
            .into());
        }
        CacheDecision::Fetch => {}
        CacheDecision::Revalidate(revalidation) => {
            // What is held is asked again, and it is asked again
            // **conditionally** only when what is held is a
            // representation of this release. An entry that is not one
            // --a document the upstream sent, that a deployment before
            // this release kept-- is asked **unconditionally**: a
            // confirmation would keep the entry that is not one.
            let kept = match current.as_ref() {
                Some(asset) => the_kept_document(state, kind, asset).await?,
                None => None,
            };
            if kept.is_some() {
                known = Some(revalidation);
            }
        }
    }

    // The upstream is asked for the document: its answer is read in
    // memory and verified, and only the representation of it is kept.
    let validators = known.as_ref().and_then(|known| {
        let validators = Validators {
            etag: known.etag.clone(),
            last_modified: known.last_modified.clone(),
        };
        (!validators.is_empty()).then_some(validators)
    });
    plane.metrics.record_upstream_request();
    let sent = match the_upstream_document(&plane.fetcher, upstream, url, validators.as_ref()).await
    {
        Ok(TheUpstream::Sent(sent)) => sent,
        Ok(TheUpstream::Confirmed(confirmation)) => {
            // The upstream confirms the document it sent before. The
            // representation is a function of that document, so it is the
            // same one that is already there.
            if validators.is_none() {
                return Err(Failure::the_failure(
                    StatusCode::BAD_GATEWAY,
                    "invalid",
                    "the upstream answered an unsolicited confirmation",
                ));
            }
            let Some(known) = known.as_ref() else {
                return Err(RawApiError::Internal.into());
            };
            let Some(asset) = current.as_ref() else {
                return Err(RawApiError::Internal.into());
            };
            let Some(document) = the_kept_document(state, kind, asset).await? else {
                return Err(RawApiError::Untrustworthy(
                    "the cached document is not one this release wrote",
                )
                .into());
            };
            let receipt = ProvenanceReceipt {
                id: format!("prv-{}", uuid::Uuid::new_v4()),
                account: account.to_string(),
                repository: repository.repo_key.clone(),
                asset_path: asset_path.to_string(),
                upstream_id: upstream.id.clone(),
                source_url: confirmation.source_url,
                config_version,
                digest: known.digest.clone(),
                size_bytes: known.size_bytes,
                checksum: known
                    .checksum
                    .clone()
                    .unwrap_or(ChecksumEvidence::ComputedOnly),
                status: 304,
                redirects: confirmation.redirects,
                etag: confirmation.etag.or_else(|| known.etag.clone()),
                last_modified: confirmation
                    .last_modified
                    .or_else(|| known.last_modified.clone()),
                outcome: ReceiptOutcome::Revalidated,
                actor: context.principal().subject().as_str().to_string(),
                correlation_id: correlation.to_string(),
                fetched_at: Utc::now(),
            };
            plane
                .ledger
                .record(&receipt)
                .await
                .map_err(|error| the_publication_error(&error))?;
            plane.metrics.record_revalidated();
            the_admitted(state, context, repository, &known.digest).await?;
            return Ok(TheKeptDocument {
                document,
                download: None,
                status: CacheStatus::Revalidated,
                provenance: None,
            });
        }
        Err(error) => {
            plane.metrics.record_upstream_error();
            // The stale document is served when the policy allows it and
            // the upstream failed: what is there is verified, and it is
            // better than nothing.
            if let Some(asset) = current.as_ref()
                && let Some(held) = entry.as_ref()
                && stale_allowed(&policy, held)
                && let Some(document) = the_kept_document(state, kind, asset).await?
            {
                plane.metrics.record_stale();
                the_admitted(state, context, repository, &asset.digest).await?;
                return Ok(TheKeptDocument {
                    document,
                    download: None,
                    status: CacheStatus::Stale,
                    provenance: confirmed(entry.as_ref()),
                });
            }
            return Err(error);
        }
    };

    // The representation the proxy writes: the fields the dialect is
    // built from, and nothing else.
    let kept = galaxy::the_sanitized_document(kind, &sent.document);
    let bytes = serde_json::to_vec(&kept).map_err(|_| {
        Failure::the_failure(
            StatusCode::INTERNAL_SERVER_ERROR,
            "invalid",
            "the representation of the document could not be written",
        )
    })?;
    // Only the representation is written: the bytes the upstream sent
    // are not, and they may carry a credential.
    let (digest, length) = write_the_content(state, account, Body::from(bytes), None, None).await?;
    let same = known.as_ref().is_some_and(|known| known.digest == digest);
    if !same {
        // The representation is published at the path of the document,
        // with an identity of its own: the digest of the representation
        // is not the digest of the upstream's document.
        let (_, writer) = the_catalog(state)?;
        let publication = Publication {
            repository: repository.repo_key.clone(),
            asset_path: asset_path.to_string(),
            coordinates: PackageCoordinates {
                package_name: asset_path.to_string(),
                package_version: digest.value.clone(),
            },
            digest: digest.clone(),
            size_bytes: length,
            tags: Vec::new(),
            actor: context.principal().subject().as_str().to_string(),
            correlation_id: correlation.to_string(),
            overwrite: current.is_some(),
            precondition: None,
            subject: None,
        };
        match writer.publish(account, publication).await {
            Ok(_) => {}
            Err(CatalogError::Conflict { .. }) if current.is_none() => {}
            Err(error) => return Err(the_publication_error(&error).into()),
        }
    }
    let receipt = ProvenanceReceipt {
        id: format!("prv-{}", uuid::Uuid::new_v4()),
        account: account.to_string(),
        repository: repository.repo_key.clone(),
        asset_path: asset_path.to_string(),
        upstream_id: upstream.id.clone(),
        // Where the document came from, without the query: a signed URL
        // does not travel in a receipt.
        source_url: sent.source_url,
        config_version,
        digest: digest.clone(),
        size_bytes: length,
        // The bytes that are kept are not the ones the upstream sent: the
        // checksum it declared is of its own body, and it does not vouch
        // for these.
        checksum: ChecksumEvidence::ComputedOnly,
        status: 200,
        redirects: sent.redirects,
        etag: sent.etag,
        last_modified: sent.last_modified,
        outcome: if same {
            ReceiptOutcome::Revalidated
        } else {
            ReceiptOutcome::Fetched
        },
        actor: context.principal().subject().as_str().to_string(),
        correlation_id: correlation.to_string(),
        fetched_at: Utc::now(),
    };
    plane
        .ledger
        .record(&receipt)
        .await
        .map_err(|error| the_publication_error(&error))?;
    let status = if same {
        plane.metrics.record_revalidated();
        CacheStatus::Revalidated
    } else if had_content {
        // There was something at the path and what came is not the same
        // thing: it was refreshed, even when the entry that was there
        // was not a representation and the question was unconditional.
        plane.metrics.record_refreshed();
        CacheStatus::Refreshed
    } else {
        plane.metrics.record_miss();
        CacheStatus::Miss
    };
    // The trust gate: a proxy is a repository too, and its channel
    // decides whether this digest may be served.
    the_admitted(state, context, repository, &digest).await?;
    Ok(TheKeptDocument {
        document: kept,
        // The temporary URL the upstream declares: it is read here and it
        // is not kept anywhere.
        download: galaxy::the_upstream_download_url(&sent.document).map(str::to_string),
        status,
        provenance: None,
    })
}

/// The artifact as the cache holds it, if it holds it and may serve it.
///
/// The lookup does not go out: the download of an artifact that is
/// already held works with no upstream at all --and with no temporary
/// URL to renew-- which is what makes the second download of a
/// collection work when the upstream is gone.
///
/// The bytes that are there are the ones the upstream declared for this
/// version: other bytes are not this artifact, and they are not served.
async fn the_cached_artifact(
    state: &AppState,
    context: &VerifiedContext,
    repository: &RepositoryDescriptor,
    upstream: &UpstreamConfig,
    asset_path: &str,
    declared: &str,
) -> Result<Option<(AssetRecord, CacheStatus, Option<(String, String)>)>, Failure> {
    let plane = state.proxy_plane.as_ref().ok_or_else(|| {
        Failure::from(RawApiError::NotImplemented(
            "this service has no egress for remote proxies",
        ))
    })?;
    let account = context.account().as_str();
    let Some(current) =
        crate::resolution::the_current_asset_in(state, account, &repository.repo_key, asset_path)
            .await?
    else {
        return Ok(None);
    };
    if current.digest.value != declared {
        return Ok(None);
    }
    let receipts = plane
        .ledger
        .latest_receipts(
            account,
            &repository.repo_key,
            asset_path,
            RECEIPTS_READ_ON_THE_HOT_PATH,
        )
        .await
        .map_err(|error| the_publication_error(&error))?;
    let entry = CacheEntry::of(&current.digest, current.size_bytes, &receipts);
    let policy = Context {
        format: repository.format,
        policy: &upstream.cache,
        asset_path,
        upstream_id: &upstream.id,
        in_scope: upstream.in_scope(asset_path),
        config_version: repository.config.version,
        offline: upstream.cache.offline || plane.is_offline(),
        now: Utc::now(),
        kind: None,
    };
    match decide(&policy, Some(&entry)) {
        CacheDecision::Fresh => {
            plane.metrics.record_hit();
            Ok(Some((current, CacheStatus::Hit, None)))
        }
        CacheDecision::OfflineServe => {
            // The copy is checked before it is served: what is served
            // offline is what was verified.
            let store = the_content_store(state)?;
            if let Err(error) = store.verify(&current.digest).await {
                tracing::error!(
                    target: "hodei_artifacts::proxy",
                    repository = %repository.repo_key,
                    path = asset_path,
                    error = %error,
                    "the cached artifact failed its integrity check"
                );
                plane.metrics.record_offline_miss();
                return Ok(None);
            }
            plane.metrics.record_offline_hit();
            let provenance = entry.confirmation.as_ref().map(|confirmation| {
                (
                    confirmation.upstream_id.clone(),
                    confirmation.at.to_rfc3339(),
                )
            });
            Ok(Some((current, CacheStatus::Offline, provenance)))
        }
        _ => Ok(None),
    }
}

/// The URL the upstream declares for the artifact, asked again.
///
/// The URL is temporary and it is not kept: it is read when the bytes
/// have to be fetched, and it is read again when the one that was read
/// has expired.
async fn the_renewed_download(
    fetcher: &ProxyFetcher,
    upstream: &UpstreamConfig,
    document_url: &Url,
) -> Result<String, Failure> {
    let fetched = the_upstream_document(fetcher, upstream, document_url.clone(), None).await?;
    let TheUpstream::Sent(sent) = fetched else {
        return Err(Failure::the_failure(
            StatusCode::BAD_GATEWAY,
            "invalid",
            "the upstream did not declare where the artifact is",
        ));
    };
    galaxy::the_upstream_download_url(&sent.document)
        .map(str::to_string)
        .ok_or_else(|| {
            Failure::the_failure(
                StatusCode::BAD_GATEWAY,
                "invalid",
                "the upstream does not declare where the artifact is",
            )
        })
}

/// The bytes of the artifact, resolved through the proxy plane.
///
/// The digest the upstream declared is the digest the bytes must have:
/// the artifact of a version is immutable, and bytes that are not the
/// ones the upstream declared are neither published nor served.
async fn the_artifact(
    state: &AppState,
    context: &VerifiedContext,
    repository: &RepositoryDescriptor,
    asset_path: &str,
    url: Url,
    expect_digest: &str,
    correlation: &str,
) -> Result<crate::resolution::ProxyServed, Failure> {
    Ok(crate::resolution::the_proxy_asset_as_verified(
        state,
        context.account().as_str(),
        context.principal().subject().as_str(),
        repository,
        asset_path,
        Some(url),
        Some("application/octet-stream"),
        Some(expect_digest),
        false,
        correlation,
    )
    .await?)
}

/// A read of a **proxy** galaxy repository.
///
/// The upstream is asked for the very route the client asked for, and what
/// it answers is what the client reads: the versions are the upstream's,
/// the sha256 of the artifact is the upstream's, and the signatures are
/// the upstream's. What is **not** the upstream's are the links and the
/// download URL: they are the proxy's, so that the client stays here and
/// never sees a temporary URL of the upstream.
async fn read_proxy(
    state: &AppState,
    context: &VerifiedContext,
    repository: &RepositoryDescriptor,
    route: Route,
    read: &TheRead<'_>,
    correlation: &str,
) -> Result<Response, Failure> {
    let upstream = the_upstream(repository)?;
    let base = &read.base;
    match &route {
        // The discovery is the proxy's: the client discovers the API it
        // speaks, and this surface speaks the collections API v3.
        Route::ApiRoot => Ok(json_response(
            StatusCode::OK,
            &galaxy::api_root_document(),
            correlation,
        )),
        // A proxy holds what another one holds: there is no upload here,
        // and there is no import task to wait for.
        Route::Publish | Route::ImportTask(_) => Err(Failure::the_failure(
            StatusCode::METHOD_NOT_ALLOWED,
            "not_supported",
            "a galaxy proxy does not publish collections",
        )),
        Route::CollectionDetail(reference) => {
            let (asset_path, url) = the_document_target(
                &upstream,
                &route,
                galaxy::Page {
                    limit: galaxy::MAX_PAGE_SIZE,
                    offset: 0,
                },
            )?;
            let document = the_document(
                state,
                context,
                repository,
                &upstream,
                DocumentKind::Collection,
                &asset_path,
                url,
                correlation,
            )
            .await?;
            let mut response = json_response(
                StatusCode::OK,
                &galaxy::the_proxy_collection_document(base, reference, &document.document),
                correlation,
            );
            apply_cache_headers(
                &mut response,
                &Some((document.status, document.provenance.clone())),
            );
            Ok(response)
        }
        Route::CollectionVersions(reference) => {
            let page = galaxy::the_page_of(read.query);
            let (asset_path, url) = the_document_target(&upstream, &route, page)?;
            let document = the_document(
                state,
                context,
                repository,
                &upstream,
                DocumentKind::Versions,
                &asset_path,
                url,
                correlation,
            )
            .await?;
            let mut response = json_response(
                StatusCode::OK,
                &galaxy::the_proxy_versions_document(base, reference, &document.document, page),
                correlation,
            );
            apply_cache_headers(
                &mut response,
                &Some((document.status, document.provenance.clone())),
            );
            Ok(response)
        }
        Route::CollectionVersion(reference, version) => {
            let (asset_path, url) = the_document_target(
                &upstream,
                &route,
                galaxy::Page {
                    limit: galaxy::MAX_PAGE_SIZE,
                    offset: 0,
                },
            )?;
            let document = the_document(
                state,
                context,
                repository,
                &upstream,
                DocumentKind::Version,
                &asset_path,
                url,
                correlation,
            )
            .await?;
            let Some(kept) =
                galaxy::the_proxy_version_document(base, reference, version, &document.document)
            else {
                return Err(Failure::the_failure(
                    StatusCode::BAD_GATEWAY,
                    "invalid",
                    "the upstream does not declare the sha256 of the artifact",
                ));
            };
            let mut response = json_response(StatusCode::OK, &kept, correlation);
            apply_cache_headers(
                &mut response,
                &Some((document.status, document.provenance.clone())),
            );
            Ok(response)
        }
        Route::Artifact(digest, reference, version) => {
            // The URL the client asks for carries the digest the
            // upstream declared: the bytes that are served are the ones
            // of that very version.
            let asset_path = reference.asset_path(version);
            let (document_path, document_url) = the_document_target(
                &upstream,
                &Route::CollectionVersion(reference.clone(), version.clone()),
                galaxy::Page {
                    limit: galaxy::MAX_PAGE_SIZE,
                    offset: 0,
                },
            )?;
            // The version document: what the upstream declared about the
            // artifact. It is read from the cache when it is there, and
            // the upstream is asked only when it is not.
            let document = the_document(
                state,
                context,
                repository,
                &upstream,
                DocumentKind::Version,
                &document_path,
                document_url.clone(),
                correlation,
            )
            .await?;
            let Some(declared) = galaxy::the_upstream_digest(&document.document) else {
                return Err(Failure::the_failure(
                    StatusCode::BAD_GATEWAY,
                    "invalid",
                    "the upstream does not declare the sha256 of the artifact",
                ));
            };
            if declared != *digest {
                // The URL names a content the upstream does not
                // declare: it is a URL nobody built, not one to serve.
                return Err(RawApiError::NotFound.into());
            }
            // The bytes: the cache first, and the upstream only when it
            // does not hold them. The second download of a collection
            // works with no upstream at all.
            let (asset, status, provenance) = match the_cached_artifact(
                state,
                context,
                repository,
                &upstream,
                &asset_path,
                &declared,
            )
            .await?
            {
                Some(held) => held,
                None => {
                    // The upstream is asked for the bytes. The temporary
                    // URL it declares is renewed here: it is not kept,
                    // and a URL that has expired is of no use.
                    let download = match document.download.clone() {
                        Some(download) => download,
                        None => {
                            the_renewed_download(the_fetcher(state)?, &upstream, &document_url)
                                .await?
                        }
                    };
                    let url = the_artifact_url(&upstream, &download)?;
                    let served = match the_artifact(
                        state,
                        context,
                        repository,
                        &asset_path,
                        url,
                        &declared,
                        correlation,
                    )
                    .await
                    {
                        Ok(served) => served,
                        Err(first) => {
                            // The URL the upstream declares may be
                            // temporary: it is asked again and the
                            // artifact is asked with the URL it declares
                            // now.
                            let renewed =
                                the_renewed_download(the_fetcher(state)?, &upstream, &document_url)
                                    .await;
                            let Ok(download) = renewed else {
                                return Err(first);
                            };
                            let url = the_artifact_url(&upstream, &download)?;
                            the_artifact(
                                state,
                                context,
                                repository,
                                &asset_path,
                                url,
                                &declared,
                                correlation,
                            )
                            .await?
                        }
                    };
                    (served.asset, served.status, served.provenance)
                }
            };
            // The trust gate: a proxy is a repository too, and its
            // channel decides whether this digest may be served.
            crate::trust::admit(state, context.account().as_str(), repository, &asset.digest)
                .await
                .map_err(the_admission_error)?;
            let etag = crate::raw::conditional::the_etag(&asset.digest);
            let bytes = if read.head {
                Vec::new()
            } else {
                let store = the_content_store(state)?;
                store
                    .get(&asset.digest)
                    .await
                    .map_err(|error| the_blob_error(&error))?
                    .to_vec()
            };
            let length = if read.head {
                asset.size_bytes as usize
            } else {
                bytes.len()
            };
            let mut response = artifact_response(StatusCode::OK, bytes, &etag, correlation);
            apply_cache_headers(&mut response, &Some((status, provenance)));
            apply_common_headers(&mut response, &etag, correlation);
            if read.head
                && let Ok(value) = HeaderValue::from_str(&length.to_string())
            {
                response.headers_mut().insert(header::CONTENT_LENGTH, value);
            }
            Ok(response)
        }
    }
}

/// The egress client of the proxy plane.
fn the_fetcher(state: &AppState) -> Result<&ProxyFetcher, Failure> {
    state
        .proxy_plane
        .as_ref()
        .map(|plane| &plane.fetcher)
        .ok_or_else(|| {
            Failure::from(RawApiError::NotImplemented(
                "this service has no egress for remote proxies",
            ))
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    use std::collections::HashMap;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Arc, Mutex};

    use axum::body::to_bytes;
    use hodei_catalog::search::{SearchHit, SearchPage, SearchQuery};
    use hodei_catalog::{
        AssetDeletion, AssetDisposition, BlobReference, CatalogReader, CatalogSearch,
        CatalogWriter, DigestScope, MutableTag, PackageVersion, PublishOutcome, ReferrerRecord,
        RepositoryConfig, TrustState, galaxy as galaxy_dialect,
    };
    use tower::ServiceExt;

    use crate::quota::QuotaLimits;
    use crate::upload_budget::UploadBudgetLimits;
    use crate::upload_budget::test_support::UploadTestHarness;

    const THE_REPOSITORY: &str = "collections";
    const OTHER_REPOSITORY: &str = "other";
    const THE_TOKEN: &str = "Token test-token";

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

    #[derive(Default)]
    struct ReceiptCatalogState {
        repos: HashMap<(String, String), RepositoryDescriptor>,
        assets: HashMap<(String, String, String), AssetRecord>,
        versions: HashMap<(String, String, String, String), PackageVersion>,
        search_hits_override: Option<Vec<SearchHit>>,
    }

    /// Self-contained in-memory catalog double supporting both asset/version
    /// reads and digest-indexed search for receipt verification tests.
    #[derive(Default)]
    struct GalaxyReceiptCatalog {
        state: Mutex<ReceiptCatalogState>,
        truncated: AtomicBool,
    }

    impl GalaxyReceiptCatalog {
        fn add_hosted_repo(&self, account: &str, repo_key: &str) {
            let now = Utc::now();
            let descriptor = RepositoryDescriptor {
                repo_key: repo_key.to_string(),
                account: account.to_string(),
                hrn: kernel::Hrn::from_string(&format!(
                    "hrn:hodei:artifacts:eu:{account}:repository/{repo_key}"
                ))
                .expect("valid hrn"),
                format: RepositoryFormat::Galaxy,
                mode: RepositoryMode::Hosted,
                config: RepositoryConfig {
                    version: 1,
                    digest_scope: DigestScope::Global,
                    config_settings: json!({}),
                },
                created_at: now,
                updated_at: now,
            };
            self.state
                .lock()
                .unwrap()
                .repos
                .insert((account.to_string(), repo_key.to_string()), descriptor);
        }
    }

    #[async_trait::async_trait]
    impl CatalogReader for GalaxyReceiptCatalog {
        async fn repository(
            &self,
            principal_account: &str,
            repo_key: &str,
        ) -> Result<RepositoryDescriptor, CatalogError> {
            self.state
                .lock()
                .unwrap()
                .repos
                .get(&(principal_account.to_string(), repo_key.to_string()))
                .cloned()
                .ok_or_else(|| CatalogError::Missing {
                    kind: "repository",
                    key: repo_key.to_string(),
                })
        }

        async fn assets_under(
            &self,
            principal_account: &str,
            repository: &str,
            prefix: &str,
        ) -> Result<Vec<AssetRecord>, CatalogError> {
            let mut found: Vec<AssetRecord> = self
                .state
                .lock()
                .unwrap()
                .assets
                .values()
                .filter(|asset| {
                    asset.account == principal_account
                        && asset.repository == repository
                        && asset.asset_path.starts_with(prefix)
                })
                .cloned()
                .collect();
            found.sort_by(|left, right| left.asset_path.cmp(&right.asset_path));
            Ok(found)
        }

        async fn asset(
            &self,
            principal_account: &str,
            repository: &str,
            asset_path: &str,
        ) -> Result<AssetRecord, CatalogError> {
            self.state
                .lock()
                .unwrap()
                .assets
                .get(&(
                    principal_account.to_string(),
                    repository.to_string(),
                    asset_path.to_string(),
                ))
                .cloned()
                .ok_or_else(|| CatalogError::Missing {
                    kind: "asset",
                    key: asset_path.to_string(),
                })
        }

        async fn version(
            &self,
            principal_account: &str,
            repository: &str,
            coordinates: &PackageCoordinates,
        ) -> Result<PackageVersion, CatalogError> {
            self.state
                .lock()
                .unwrap()
                .versions
                .get(&(
                    principal_account.to_string(),
                    repository.to_string(),
                    coordinates.package_name.clone(),
                    coordinates.package_version.clone(),
                ))
                .cloned()
                .ok_or_else(|| CatalogError::Missing {
                    kind: "version",
                    key: format!(
                        "{}@{}",
                        coordinates.package_name, coordinates.package_version
                    ),
                })
        }

        async fn tag(
            &self,
            _: &str,
            _: &str,
            tag_name: &str,
        ) -> Result<MutableTag, CatalogError> {
            Err(CatalogError::Missing {
                kind: "tag",
                key: tag_name.to_string(),
            })
        }

        async fn reference(
            &self,
            _: &str,
            _: &str,
            asset_path: &str,
        ) -> Result<BlobReference, CatalogError> {
            Err(CatalogError::Missing {
                kind: "reference",
                key: asset_path.to_string(),
            })
        }

        async fn tags(&self, _: &str, _: &str) -> Result<Vec<MutableTag>, CatalogError> {
            Ok(Vec::new())
        }

        async fn referrers(
            &self,
            _: &str,
            _: &str,
            _: &ContentDigest,
        ) -> Result<Vec<ReferrerRecord>, CatalogError> {
            Ok(Vec::new())
        }
    }

    #[async_trait::async_trait]
    impl CatalogWriter for GalaxyReceiptCatalog {
        async fn create_repository(
            &self,
            principal_account: &str,
            descriptor: RepositoryDescriptor,
        ) -> Result<RepositoryDescriptor, CatalogError> {
            self.state.lock().unwrap().repos.insert(
                (principal_account.to_string(), descriptor.repo_key.clone()),
                descriptor.clone(),
            );
            Ok(descriptor)
        }

        async fn update_config(
            &self,
            principal_account: &str,
            repo_key: &str,
            config: RepositoryConfig,
        ) -> Result<RepositoryDescriptor, CatalogError> {
            let mut guard = self.state.lock().unwrap();
            let repo = guard
                .repos
                .get_mut(&(principal_account.to_string(), repo_key.to_string()))
                .ok_or_else(|| CatalogError::Missing {
                    kind: "repository",
                    key: repo_key.to_string(),
                })?;
            repo.config = config;
            Ok(repo.clone())
        }

        async fn publish(
            &self,
            principal_account: &str,
            publication: Publication,
        ) -> Result<PublishOutcome, CatalogError> {
            let mut guard = self.state.lock().unwrap();
            let asset_key = (
                principal_account.to_string(),
                publication.repository.clone(),
                publication.asset_path.clone(),
            );
            if let Some(existing) = guard.assets.get(&asset_key)
                && !publication.overwrite
                && existing.digest != publication.digest
            {
                return Err(CatalogError::Conflict {
                    kind: "asset",
                    key: publication.asset_path,
                    detail: "immutable version already published".into(),
                });
            }
            let now = Utc::now();
            let created = !guard.assets.contains_key(&asset_key);
            let version = PackageVersion {
                account: principal_account.to_string(),
                repository: publication.repository.clone(),
                coordinates: publication.coordinates.clone(),
                digest: publication.digest.clone(),
                size_bytes: publication.size_bytes,
                published_at: now,
            };
            let asset = AssetRecord {
                account: principal_account.to_string(),
                repository: publication.repository.clone(),
                asset_path: publication.asset_path.clone(),
                coordinates: publication.coordinates.clone(),
                digest: publication.digest.clone(),
                size_bytes: publication.size_bytes,
                subject: publication.subject.clone(),
                updated_at: now,
            };
            let reference = BlobReference {
                account: principal_account.to_string(),
                repository: publication.repository.clone(),
                asset_path: publication.asset_path.clone(),
                digest: publication.digest.clone(),
                scope: DigestScope::Global,
                size_bytes: publication.size_bytes,
                trust_state: TrustState::Quarantined,
                updated_at: now,
            };
            guard.assets.insert(asset_key, asset.clone());
            guard.versions.insert(
                (
                    principal_account.to_string(),
                    publication.repository,
                    publication.coordinates.package_name,
                    publication.coordinates.package_version,
                ),
                version.clone(),
            );
            Ok(PublishOutcome {
                version,
                asset,
                reference,
                created,
                disposition: if created {
                    AssetDisposition::Created
                } else {
                    AssetDisposition::Replaced
                },
            })
        }

        async fn move_tag(
            &self,
            _: &str,
            _: &str,
            tag_name: &str,
            _: PackageCoordinates,
        ) -> Result<MutableTag, CatalogError> {
            Err(CatalogError::Missing {
                kind: "tag",
                key: tag_name.to_string(),
            })
        }

        async fn move_asset(
            &self,
            _: &str,
            _: &str,
            asset_path: &str,
            _: PackageCoordinates,
        ) -> Result<AssetRecord, CatalogError> {
            Err(CatalogError::Missing {
                kind: "asset",
                key: asset_path.to_string(),
            })
        }

        async fn delete_asset(
            &self,
            _: &str,
            _: &str,
            _: &str,
            _: &str,
            _: &str,
        ) -> Result<AssetDeletion, CatalogError> {
            Ok(AssetDeletion {
                removed: false,
                released: Vec::new(),
                versions_removed: 0,
                settled: true,
                partial: false,
            })
        }
    }

    #[async_trait::async_trait]
    impl CatalogSearch for GalaxyReceiptCatalog {
        async fn repositories(
            &self,
            principal_account: &str,
        ) -> Result<Vec<RepositoryDescriptor>, CatalogError> {
            Ok(self
                .state
                .lock()
                .unwrap()
                .repos
                .values()
                .filter(|repo| repo.account == principal_account)
                .cloned()
                .collect())
        }

        async fn search(
            &self,
            principal_account: &str,
            repositories: &[RepositoryDescriptor],
            query: &SearchQuery,
        ) -> Result<SearchPage, CatalogError> {
            let guard = self.state.lock().unwrap();
            let mut hits: Vec<SearchHit> = if let Some(override_hits) = &guard.search_hits_override
            {
                override_hits.clone()
            } else {
                guard
                    .assets
                    .values()
                    .filter(|asset| asset.account == principal_account)
                    .filter(|asset| {
                        repositories
                            .iter()
                            .any(|repo| repo.repo_key == asset.repository)
                    })
                    .filter(|asset| {
                        query
                            .repository
                            .as_ref()
                            .is_none_or(|repo| repo == &asset.repository)
                    })
                    .filter(|asset| {
                        query
                            .digest
                            .as_ref()
                            .is_none_or(|digest| digest == &asset.digest)
                    })
                    .map(|asset| SearchHit {
                        repository: asset.repository.clone(),
                        format: RepositoryFormat::Galaxy,
                        asset_path: asset.asset_path.clone(),
                        package_name: asset.coordinates.package_name.clone(),
                        package_version: asset.coordinates.package_version.clone(),
                        digest: asset.digest.clone(),
                        size_bytes: asset.size_bytes,
                        trust_state: TrustState::Quarantined,
                        updated_at: asset.updated_at,
                    })
                    .collect()
            };
            hits.sort_by(|left, right| left.asset_path.cmp(&right.asset_path));
            let total = hits.len();
            let truncated = self.truncated.load(Ordering::SeqCst);
            let start = query.offset.min(total);
            let end = (start + query.limit).min(total);
            Ok(SearchPage {
                total: (!truncated).then_some(total),
                more: truncated || end < total,
                limit: query.limit,
                offset: query.offset,
                results: hits[start..end].to_vec(),
            })
        }
    }

    struct GalaxyFixture {
        harness: UploadTestHarness,
        catalog: Arc<GalaxyReceiptCatalog>,
    }

    fn galaxy_fixture(with_search: bool) -> GalaxyFixture {
        let catalog = Arc::new(GalaxyReceiptCatalog::default());
        catalog.add_hosted_repo("acme", THE_REPOSITORY);
        catalog.add_hosted_repo("acme", OTHER_REPOSITORY);
        let reader = Arc::clone(&catalog) as Arc<dyn CatalogReader>;
        let writer = Arc::clone(&catalog) as Arc<dyn CatalogWriter>;
        let search = with_search.then(|| Arc::clone(&catalog) as Arc<dyn CatalogSearch>);
        let harness = UploadTestHarness::new_wired(
            RepositoryFormat::Galaxy,
            THE_REPOSITORY,
            json!({}),
            the_roomy_limits(),
            QuotaLimits::default(),
            move |state| {
                let state = state.with_catalog(reader, writer);
                if let Some(search) = search {
                    state.with_catalog_search(search)
                } else {
                    state
                }
            },
        );
        GalaxyFixture { harness, catalog }
    }

    fn collection_artifact(namespace: &str, name: &str, version: &str) -> Vec<u8> {
        let manifest = json!({
            "collection_info": {
                "namespace": namespace,
                "name": name,
                "version": version,
                "dependencies": {},
            },
        })
        .to_string()
        .into_bytes();
        let mut header = [0u8; 512];
        let member = b"MANIFEST.json";
        header[..member.len()].copy_from_slice(member);
        let size_field = format!("{:0>11o}", manifest.len());
        header[124..124 + size_field.len()].copy_from_slice(size_field.as_bytes());
        header[156] = b'0';
        let padding = (512 - (manifest.len() % 512)) % 512;
        let mut tar = Vec::with_capacity(512 + manifest.len() + padding + 512);
        tar.extend_from_slice(&header);
        tar.extend_from_slice(&manifest);
        tar.extend(std::iter::repeat_n(0u8, padding));
        tar.extend_from_slice(&[0u8; 512]);
        tar
    }

    async fn send_galaxy(
        harness: &UploadTestHarness,
        method: Method,
        uri: &str,
        body: Body,
        content_type: Option<&str>,
    ) -> Response {
        let mut builder = axum::http::Request::builder()
            .method(method)
            .uri(uri)
            .header(header::HOST, HeaderValue::from_static("127.0.0.1:3000"))
            .header(header::AUTHORIZATION, HeaderValue::from_static(THE_TOKEN));
        if let Some(content_type) = content_type {
            builder = builder.header(
                header::CONTENT_TYPE,
                HeaderValue::from_str(content_type).expect("valid content type"),
            );
        }
        harness
            .router
            .clone()
            .oneshot(builder.body(body).expect("valid request"))
            .await
            .expect("response")
    }

    async fn body_bytes(response: Response) -> Vec<u8> {
        to_bytes(response.into_body(), 8 * 1024 * 1024)
            .await
            .expect("response body")
            .to_vec()
    }

    fn publish_form(artifact: &[u8], declared_sha256: &str) -> (Body, String) {
        let boundary = "galaxy-publish-boundary";
        let mut body = format!(
            "--{boundary}\r\nContent-Disposition: form-data; name=\"sha256\"\r\n\r\n{declared_sha256}\r\n--{boundary}\r\nContent-Disposition: form-data; name=\"file\"; filename=\"hodei-demo-1.0.0.tar.gz\"\r\nContent-Type: application/octet-stream\r\n\r\n"
        )
        .into_bytes();
        body.extend_from_slice(artifact);
        body.extend_from_slice(format!("\r\n--{boundary}--\r\n").as_bytes());
        (
            Body::from(body),
            format!("multipart/form-data; boundary={boundary}"),
        )
    }

    async fn publish_collection(fixture: &GalaxyFixture) -> String {
        let artifact = collection_artifact("hodei", "demo", "1.0.0");
        let digest = ContentDigest::of_bytes(&artifact).value;
        let (body, content_type) = publish_form(&artifact, &digest);
        let response = send_galaxy(
            &fixture.harness,
            Method::POST,
            &format!("/galaxy/{THE_REPOSITORY}/api/v3/artifacts/collections/"),
            body,
            Some(&content_type),
        )
        .await;
        assert_eq!(response.status(), StatusCode::OK);
        let document: Value = serde_json::from_slice(&body_bytes(response).await).expect("json");
        assert_eq!(document, galaxy_dialect::publish_document(&digest));
        digest
    }

    /// Publishing returns the committed SHA-256 content digest as the task, and
    /// polling resolves it to the immutable catalog publication timestamp.
    #[tokio::test]
    async fn published_task_resolves_to_committed_digest_and_publication_time() {
        let fixture = galaxy_fixture(true);
        let digest = publish_collection(&fixture).await;

        let published_at = "2020-01-02T03:04:05Z"
            .parse::<chrono::DateTime<Utc>>()
            .expect("valid timestamp");
        {
            let mut guard = fixture.catalog.state.lock().unwrap();
            for version in guard.versions.values_mut() {
                version.published_at = published_at;
            }
        }

        let uri = format!("/galaxy/{THE_REPOSITORY}/api/v3/imports/collections/{digest}/");
        let get = send_galaxy(&fixture.harness, Method::GET, &uri, Body::empty(), None).await;
        assert_eq!(get.status(), StatusCode::OK);
        let receipt: Value = serde_json::from_slice(&body_bytes(get).await).expect("receipt json");
        assert_eq!(
            receipt,
            galaxy_dialect::import_task_document(&digest, published_at)
        );

        let head = send_galaxy(&fixture.harness, Method::HEAD, &uri, Body::empty(), None).await;
        assert_eq!(head.status(), StatusCode::OK);
        assert_eq!(body_bytes(head).await, Vec::<u8>::new());
    }

    /// Unknown digests, legacy unlinked UUIDs, other repositories and absent
    /// search wiring never fabricate a completed receipt.
    #[tokio::test]
    async fn unknown_legacy_and_unscoped_tasks_are_rejected_honestly() {
        let fixture = galaxy_fixture(true);
        let digest = publish_collection(&fixture).await;

        for task in [
            "0".repeat(64),
            "a".repeat(32),
            "838d1308-a8f4-402c-95cb-7823f3806cd8".to_string(),
        ] {
            let uri = format!("/galaxy/{THE_REPOSITORY}/api/v3/imports/collections/{task}/");
            let get = send_galaxy(&fixture.harness, Method::GET, &uri, Body::empty(), None).await;
            assert_eq!(get.status(), StatusCode::NOT_FOUND, "{task}");
            let doc: Value = serde_json::from_slice(&body_bytes(get).await).expect("error json");
            assert!(doc["errors"][0]["detail"].is_string());
            assert!(doc.get("state").is_none());
            assert!(doc.get("finished_at").is_none());

            let head = send_galaxy(&fixture.harness, Method::HEAD, &uri, Body::empty(), None).await;
            assert_eq!(head.status(), StatusCode::NOT_FOUND, "{task} HEAD");
            assert_eq!(body_bytes(head).await, Vec::<u8>::new());
        }

        // Repository scoping: a digest published in `collections` does not resolve in `other`.
        let other_uri = format!("/galaxy/{OTHER_REPOSITORY}/api/v3/imports/collections/{digest}/");
        let other =
            send_galaxy(&fixture.harness, Method::GET, &other_uri, Body::empty(), None).await;
        assert_eq!(other.status(), StatusCode::NOT_FOUND);

        // Without catalog search, publication still succeeds while polling returns 503.
        let no_search = galaxy_fixture(false);
        let digest_no_search = publish_collection(&no_search).await;
        let poll_uri =
            format!("/galaxy/{THE_REPOSITORY}/api/v3/imports/collections/{digest_no_search}/");
        let unavailable = send_galaxy(
            &no_search.harness,
            Method::GET,
            &poll_uri,
            Body::empty(),
            None,
        )
        .await;
        assert_eq!(unavailable.status(), StatusCode::SERVICE_UNAVAILABLE);
    }

    /// Ambiguous digests, truncated search pages and stale index hits referencing
    /// withdrawn assets refuse completion instead of inventing a receipt.
    #[tokio::test]
    async fn ambiguous_truncated_and_stale_lookups_refuse_completion() {
        let fixture = galaxy_fixture(true);
        let digest = publish_collection(&fixture).await;
        let uri = format!("/galaxy/{THE_REPOSITORY}/api/v3/imports/collections/{digest}/");

        // Truncated page -> 409 Conflict
        fixture.catalog.truncated.store(true, Ordering::SeqCst);
        let truncated = send_galaxy(&fixture.harness, Method::GET, &uri, Body::empty(), None).await;
        assert_eq!(truncated.status(), StatusCode::CONFLICT);
        fixture.catalog.truncated.store(false, Ordering::SeqCst);

        // Two distinct versions sharing the same digest -> 409 Conflict
        {
            let mut guard = fixture.catalog.state.lock().unwrap();
            let mut duplicate = guard.assets.values().next().unwrap().clone();
            duplicate.asset_path = "artifacts/hodei/second/1.0.0.tar.gz".into();
            duplicate.coordinates.package_name = "hodei.second".into();
            guard.assets.insert(
                (
                    "acme".into(),
                    THE_REPOSITORY.into(),
                    duplicate.asset_path.clone(),
                ),
                duplicate,
            );
        }
        let ambiguous = send_galaxy(&fixture.harness, Method::GET, &uri, Body::empty(), None).await;
        assert_eq!(ambiguous.status(), StatusCode::CONFLICT);

        // Stale search index pointing to a withdrawn asset -> 404 Not Found
        {
            let mut guard = fixture.catalog.state.lock().unwrap();
            let stale_hit = SearchHit {
                repository: THE_REPOSITORY.into(),
                format: RepositoryFormat::Galaxy,
                asset_path: "artifacts/hodei/demo/1.0.0.tar.gz".into(),
                package_name: "hodei.demo".into(),
                package_version: "1.0.0".into(),
                digest: ContentDigest::sha256(digest.clone()),
                size_bytes: 1024,
                trust_state: TrustState::Quarantined,
                updated_at: Utc::now(),
            };
            guard.assets.clear();
            guard.search_hits_override = Some(vec![stale_hit]);
        }
        let stale = send_galaxy(&fixture.harness, Method::GET, &uri, Body::empty(), None).await;
        assert_eq!(stale.status(), StatusCode::NOT_FOUND);
    }
}
