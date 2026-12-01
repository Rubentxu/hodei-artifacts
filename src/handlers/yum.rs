//! The **yum** surface: the RPM repository that a real `dnf` can
//! read and write against a Hodei hosted repository.
//!
//! Lives at `/yum/{repository}/...` and speaks the `createrepo_c`
//! format: the grammar of containers, indexes and paths is
//! in `hodei_catalog::yum` (pure) and here there is only what needs
//! effects: the store, the catalog and the OpenPGP signature of `repomd.xml`.
//!
//! Each published `.rpm` leaves **two immutable assets**: the bytes at
//! `pool/{file}.rpm` and its `<package>` record at that same path with
//! a `.record` suffix. The `primary` index is assembled by listing records,
//! never by rewriting a shared document: a published version
//! is forever and two concurrent publishers cannot overwrite each other.
//! If an outage leaves the `.rpm` without a record, the package is invisible to
//! dnf, never corrupt.
//!
//! In **proxy** mode the repository does not store what is published in it:
//! it fetches the repodata from its upstream and serves it **as is**, with the upstream's
//! signature and key, and checks the checksum each metadata file
//! declares before serving it. A proxy does not rebuild foreign repodata:
//! what is signed is what is served.

use std::collections::{HashMap, VecDeque};

use axum::{
    body::Body,
    extract::{OriginalUri, State},
    http::{HeaderMap, HeaderValue, Method, StatusCode, header},
    response::{IntoResponse, Response},
};
use hodei_catalog::{
    BlobLocation, PackageCoordinates, RepositoryDescriptor, RepositoryFormat, RepositoryMode,
    RpmCasReference, RpmRepomdChecksum, RpmRepositorySnapshot, RpmSnapshotKey, RpmSnapshotStore,
    UpstreamConfig,
    yum::{self, GroupRoute, PackageEntry, Route, UpstreamRoute, YumError},
};
use hodei_evidence::{ContentDigest, DigestAlgorithm};
use serde_json::json;
use sha2::Digest as _;

use super::raw::{
    RawApiError, apply_cache_headers, epoch_moment, hex_of, publish_system_asset,
    serve_system_bytes, system_body_response, the_admission_error, the_blob_error, the_catalog,
    the_content_store, the_context, the_current_asset, the_decision, the_publication_error,
    the_repository_in, the_resolved_asset, write_the_content,
};
use crate::app_state::AppState;
use crate::audit::AuditResult;
use crate::handlers::apt::normalize_authorization;
use crate::handlers::{correlation_id, record_audit};
use crate::raw::conditional;

/// What happens to a yum request that cannot be served.
#[derive(Debug)]
pub enum Failure {
    /// An error from the shared surface.
    Raw(RawApiError),
    /// An error from the rpm format.
    Yum(YumError),
    /// A status and a reason.
    Plain(StatusCode, String),
}

impl From<RawApiError> for Failure {
    fn from(error: RawApiError) -> Self {
        Self::Raw(error)
    }
}

impl From<YumError> for Failure {
    fn from(error: YumError) -> Self {
        Self::Yum(error)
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
            Self::Yum(error) => (
                if matches!(error, YumError::BadIdentity(_)) {
                    StatusCode::NOT_FOUND
                } else {
                    StatusCode::BAD_REQUEST
                },
                error.to_string(),
            ),
            Self::Plain(status, message) => (status, message),
        };
        (status, axum::Json(json!({ "error": message }))).into_response()
    }
}

/// The rest of the path of `/yum/{repository}/{rest}`, undecoded:
/// dnf does not escape names and the grammar is the only one that interprets it.
fn the_split(uri: &OriginalUri) -> Result<(String, String), Failure> {
    let rest = uri
        .path()
        .strip_prefix("/yum/")
        .ok_or(RawApiError::NotFound)?;
    let (repository, rest) = rest.split_once('/').ok_or(RawApiError::NotFound)?;
    if !crate::raw::path::valid_repository_name(repository) || rest.is_empty() {
        return Err(RawApiError::NotFound.into());
    }
    Ok((repository.to_string(), rest.to_string()))
}

/// Any request to `/yum/{repository}/...`.
pub async fn handle(
    State(state): State<AppState>,
    method: Method,
    uri: OriginalUri,
    mut headers: HeaderMap,
    request: axum::extract::Request<Body>,
) -> Result<Response, Failure> {
    // dnf accepts the credential in the URL userinfo, just like apt:
    // `Basic` is also normalized to `Bearer` here.
    normalize_authorization(&mut headers);
    let context = the_context(&state, &headers).await?;
    let correlation = correlation_id(&headers, &state.identity);
    let (repository_key, rest) = the_split(&uri)?;
    let repository =
        the_repository_in(&state, &context, &repository_key, &[RepositoryFormat::Rpm]).await?;
    // The mode decides the grammar: a proxy does not rebuild foreign repodata,
    // and a hosted repository does not serve an upstream's layout.
    if repository.mode == RepositoryMode::Proxy {
        return proxy(
            &state,
            &context,
            &repository,
            &rest,
            &method,
            &headers,
            &correlation,
        )
        .await;
    }
    if repository.mode == RepositoryMode::Group {
        return group(
            &state,
            &context,
            &repository,
            &rest,
            &method,
            &headers,
            &correlation,
        )
        .await;
    }
    let route = Route::parse(&rest)?;

    let reading = method == Method::GET || method == Method::HEAD;
    let publishing = method == Method::PUT;
    match (&route, reading, publishing) {
        (Route::Key, true, _) => {
            the_decision(
                &state,
                &context,
                crate::actions::download_asset(),
                &repository,
            )?;
            let document = state.metadata_signer.key_asc().map_err(|error| {
                Failure::plain(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    &format!("the yum key document could not be produced: {error}"),
                )
            })?;
            Ok(serve_system_bytes(
                document.into_bytes(),
                "application/pgp-keys",
                &headers,
                head_of(&method),
                &correlation,
            )?)
        }
        (Route::Repomd, true, _) => {
            the_decision(
                &state,
                &context,
                crate::actions::download_asset(),
                &repository,
            )?;
            let bytes = repomd_bytes(&state, &context, &repository).await?;
            serve(
                bytes,
                "application/xml",
                &headers,
                head_of(&method),
                &correlation,
            )
        }
        (Route::RepomdSignature, true, _) => {
            the_decision(
                &state,
                &context,
                crate::actions::download_asset(),
                &repository,
            )?;
            let repomd = repomd_bytes(&state, &context, &repository).await?;
            let signature = state
                .metadata_signer
                .sign_detached(&repomd)
                .map_err(|error| {
                    Failure::plain(
                        StatusCode::INTERNAL_SERVER_ERROR,
                        &format!("the repomd could not be signed: {error}"),
                    )
                })?;
            serve(
                signature,
                "application/pgp-signature",
                &headers,
                head_of(&method),
                &correlation,
            )
        }
        (Route::Primary { checksum }, true, _) => {
            the_decision(
                &state,
                &context,
                crate::actions::download_asset(),
                &repository,
            )?;
            let (gz, _, _) = primary_bytes(&state, &context, &repository).await?;
            // The name is the digest of what is served: if it does not
            // match, that file does not exist in this repository.
            if checksum != &hex_of(sha2::Sha256::digest(&gz).as_slice()) {
                return Err(RawApiError::NotFound.into());
            }
            serve(
                gz,
                "application/x-gzip",
                &headers,
                head_of(&method),
                &correlation,
            )
        }
        (Route::Pool { path }, true, _) => {
            let outcome = read_rpm(
                &state,
                &context,
                &repository,
                path,
                method == Method::HEAD,
                &correlation,
            )
            .await;
            record_read(
                &state,
                &context,
                &repository_key,
                path,
                &outcome,
                &correlation,
            );
            outcome
        }
        (Route::Pool { path }, false, true) => {
            upload(&state, &context, &repository, path, request, &correlation).await
        }
        (_, false, true) => Err(RawApiError::MethodNotAllowed(
            "only .rpm files under pool/ can be uploaded to a yum repository",
        )
        .into()),
        _ => Err(RawApiError::MethodNotAllowed("this yum operation is not supported").into()),
    }
}

fn head_of(method: &Method) -> bool {
    method == Method::HEAD
}

/// Serves an already-authorized and already-produced metadata document.
fn serve(
    bytes: Vec<u8>,
    content_type: &str,
    headers: &HeaderMap,
    head: bool,
    correlation: &str,
) -> Result<Response, Failure> {
    Ok(serve_system_bytes(
        bytes,
        content_type,
        headers,
        head,
        correlation,
    )?)
}

// ---------------------------------------------------------------------------
// Proxy
// ---------------------------------------------------------------------------

/// The **proxy** branch: the repository does not store what is published in it,
/// it fetches it from its upstream and serves it as is.
///
/// A proxy does not rebuild foreign repodata: the `repomd.xml` that is
/// served is the upstream's, with the upstream's signature and the upstream's
/// key. Rebuilding it would produce a document that the signature
/// covering it does not sign.
async fn proxy(
    state: &AppState,
    context: &hodei_authz::VerifiedContext,
    repository: &RepositoryDescriptor,
    rest: &str,
    method: &Method,
    headers: &HeaderMap,
    correlation: &str,
) -> Result<Response, Failure> {
    let route = UpstreamRoute::parse(rest)?;
    let head = method == Method::HEAD;
    if !head && method != Method::GET {
        return Err(
            RawApiError::MethodNotAllowed("a proxy repository does not accept uploads").into(),
        );
    }
    match route {
        UpstreamRoute::Key => {
            the_decision(state, context, crate::actions::download_asset(), repository)?;
            let upstream = the_upstream(repository)?;
            let Some(armor) = upstream.gpg_key_armor else {
                // The hub's key is no use here: it would make the verification of the
                // upstream's signature fail with an error that
                // says nothing. Without the upstream's key there is nothing to
                // serve, and it says why.
                return Err(Failure::plain(
                    StatusCode::NOT_FOUND,
                    "the upstream key is not configured",
                ));
            };
            Ok(serve_system_bytes(
                armor.into_bytes(),
                "application/pgp-keys",
                headers,
                head,
                correlation,
            )?)
        }
        UpstreamRoute::Repomd => {
            proxy_asset(
                state,
                context,
                repository,
                ProxyAssetRequest {
                    asset_path: rest,
                    content_type: "application/xml",
                    head,
                    headers,
                    correlation,
                },
            )
            .await
        }
        UpstreamRoute::RepomdSignature => {
            proxy_asset(
                state,
                context,
                repository,
                ProxyAssetRequest {
                    asset_path: rest,
                    content_type: "application/pgp-signature",
                    head,
                    headers,
                    correlation,
                },
            )
            .await
        }
        UpstreamRoute::Asset { path } => {
            proxy_asset(
                state,
                context,
                repository,
                ProxyAssetRequest {
                    asset_path: &path,
                    content_type: content_type_of(&path),
                    head,
                    headers,
                    correlation,
                },
            )
            .await
        }
    }
}

/// The upstream declared by the repository's configuration.
///
/// A configuration that is not understood does not degrade to "no upstream": a
/// proxy without an upstream has nothing to serve, and this is said plainly.
fn the_upstream(repository: &RepositoryDescriptor) -> Result<UpstreamConfig, Failure> {
    UpstreamConfig::of(&repository.config)
        .ok()
        .flatten()
        .ok_or_else(|| Failure::plain(StatusCode::BAD_GATEWAY, "the proxy is not configured"))
}

/// The content type of an upstream path.
///
/// The real client looks at the type: a `.gz` served as plain text is not
/// what `dnf` expects of a compressed index.
fn content_type_of(path: &str) -> &'static str {
    if path.ends_with(".rpm") {
        "application/x-rpm"
    } else if path.ends_with(".gz") {
        "application/x-gzip"
    } else if path.ends_with(".xz") {
        "application/x-xz"
    } else if path.ends_with(".xml") {
        "application/xml"
    } else if path.ends_with(".asc") {
        "application/pgp-signature"
    } else {
        "application/octet-stream"
    }
}

struct ProxyAssetRequest<'a> {
    asset_path: &'a str,
    content_type: &'a str,
    head: bool,
    headers: &'a HeaderMap,
    correlation: &'a str,
}

/// The upstream content served as is, with its provenance.
///
/// The checksum is verified **before** serving: a metadata file that does not
/// meet what its name (or the `repomd` that declares it) announces is not
/// served, because a client that received it would see a corrupt metadata file
/// as if it were good.
async fn proxy_asset(
    state: &AppState,
    context: &hodei_authz::VerifiedContext,
    repository: &RepositoryDescriptor,
    request: ProxyAssetRequest<'_>,
) -> Result<Response, Failure> {
    let ProxyAssetRequest {
        asset_path,
        content_type,
        head,
        headers,
        correlation,
    } = request;
    the_decision(state, context, crate::actions::download_asset(), repository)?;
    let upstream = the_upstream(repository)?;
    // A path outside the upstream's scopes does not exist for this
    // proxy: it is not asked for and not served.
    let url = upstream.target(asset_path).ok_or(RawApiError::NotFound)?;
    if asset_path.starts_with("repodata/") {
        return serve_rpm_snapshot_asset(
            state,
            context,
            repository,
            ProxyAssetRequest {
                asset_path,
                content_type,
                head,
                headers,
                correlation,
            },
            asset_path == "repodata/repomd.xml",
        )
        .await;
    }
    let expected =
        the_expected_checksum(state, context, repository, asset_path, correlation).await?;
    let served = if let Some(expected) = expected.as_deref() {
        super::raw::the_proxy_asset_verified(
            state,
            context,
            repository,
            asset_path,
            Some(expected),
            false,
            correlation,
        )
        .await?
    } else {
        super::raw::the_proxy_asset_at(
            state,
            context,
            repository,
            asset_path,
            Some(url),
            Some(content_type),
            correlation,
        )
        .await?
    };
    // The trust gate: a proxy is also a repository, and its
    // channel decides whether that digest may be served. Without this question, a
    // proxy on the trusted channel would serve content without a grant.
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
    if let Some(expected) = expected
        && expected != hex_of(sha2::Sha256::digest(&bytes).as_slice())
    {
        return Err(Failure::plain(
            StatusCode::BAD_GATEWAY,
            "the upstream content does not match the checksum it declares",
        ));
    }
    let length = if head {
        served.asset.size_bytes as usize
    } else {
        bytes.len()
    };
    let body = if head { Vec::new() } else { bytes };
    let etag = conditional::the_etag(&served.asset.digest);
    let mut response = system_body_response(StatusCode::OK, body, content_type, &etag, correlation);
    apply_cache_headers(&mut response, &Some((served.status, served.provenance)));
    if head && let Ok(value) = HeaderValue::from_str(&length.to_string()) {
        response.headers_mut().insert(header::CONTENT_LENGTH, value);
    }
    Ok(response)
}

/// Returns the durable RPM snapshot store or fails closed.
fn rpm_snapshots(state: &AppState) -> Result<&dyn RpmSnapshotStore, Failure> {
    state.rpm_snapshot_store.as_deref().ok_or_else(|| {
        Failure::plain(
            StatusCode::SERVICE_UNAVAILABLE,
            "durable RPM snapshots are not configured",
        )
    })
}

fn rpm_snapshot_key(
    context: &hodei_authz::VerifiedContext,
    repository: &RepositoryDescriptor,
    upstream: &UpstreamConfig,
) -> RpmSnapshotKey {
    RpmSnapshotKey {
        account: context.account().as_str().to_owned(),
        repository: repository.repo_key.clone(),
        upstream_id: upstream.id.clone(),
    }
}

async fn serve_rpm_snapshot_asset(
    state: &AppState,
    context: &hodei_authz::VerifiedContext,
    repository: &RepositoryDescriptor,
    request: ProxyAssetRequest<'_>,
    refresh: bool,
) -> Result<Response, Failure> {
    let ProxyAssetRequest {
        asset_path,
        content_type,
        head,
        headers,
        correlation,
    } = request;
    let upstream = the_upstream(repository)?;
    let store = rpm_snapshots(state)?;
    let key = rpm_snapshot_key(context, repository, &upstream);
    let mut snapshot = store.current_rpm_snapshot(&key).await.map_err(|_| {
        Failure::plain(
            StatusCode::SERVICE_UNAVAILABLE,
            "the RPM snapshot store is unavailable",
        )
    })?;
    let plane = state.proxy_plane.as_ref().ok_or_else(|| {
        Failure::plain(
            StatusCode::SERVICE_UNAVAILABLE,
            "the proxy fetcher is unavailable",
        )
    })?;
    let offline = upstream.cache.offline || plane.is_offline();
    if snapshot.is_none() || (refresh && !offline) {
        if offline {
            return Err(Failure::plain(
                StatusCode::SERVICE_UNAVAILABLE,
                "no committed RPM snapshot is available offline",
            ));
        }
        snapshot = Some(
            refresh_rpm_snapshot(state, context, repository, &upstream, &key, correlation).await?,
        );
    }
    let snapshot = snapshot.ok_or_else(|| {
        Failure::plain(
            StatusCode::SERVICE_UNAVAILABLE,
            "no committed RPM snapshot is available",
        )
    })?;
    let reference = if asset_path == "repodata/repomd.xml" {
        Some(&snapshot.repomd)
    } else if asset_path == "repodata/repomd.xml.asc" {
        Some(&snapshot.signature)
    } else {
        snapshot
            .checksums
            .iter()
            .find(|entry| entry.location == asset_path)
            .map(|entry| &entry.content)
    };
    // Only what the committed, signed repomd declares is served. A metadata
    // path nobody declared does not exist for this proxy, and the upstream is
    // not asked for it.
    let Some(reference) = reference else {
        return Err(RawApiError::NotFound.into());
    };
    crate::trust::admit(
        state,
        context.account().as_str(),
        repository,
        &reference.location.digest,
    )
    .await
    .map_err(the_admission_error)?;
    let bytes = the_content_store(state)?
        .get(&reference.location.digest)
        .await
        .map_err(|error| the_blob_error(&error))?;
    let mut response =
        serve_system_bytes(bytes.to_vec(), content_type, headers, head, correlation)?;
    crate::resolution::apply_cache_headers(
        &mut response,
        &Some((
            if offline {
                crate::resolution::CacheStatus::Offline
            } else {
                crate::resolution::CacheStatus::Hit
            },
            None,
        )),
    );
    Ok(response)
}

async fn stage_rpm_metadata(
    state: &AppState,
    upstream: &UpstreamConfig,
    path: &str,
    accept: &str,
) -> Result<crate::proxy::resolution::StagedContent, Failure> {
    let plane = state.proxy_plane.as_ref().ok_or_else(|| {
        Failure::plain(
            StatusCode::SERVICE_UNAVAILABLE,
            "the proxy fetcher is unavailable",
        )
    })?;
    let blobs = the_content_store(state)?;
    crate::proxy::resolution::stage_asset(
        &plane.fetcher,
        blobs.as_ref(),
        upstream,
        path,
        Some(accept),
    )
    .await
    .map_err(|_| Failure::plain(StatusCode::BAD_GATEWAY, "upstream metadata fetch failed"))
}

/// Why a refresh of the signed RPM metadata was refused.
///
/// Every refusal is audited, logged with a stable code and answered `502` with
/// a diagnostic: the client never receives a half-refreshed or unverified
/// generation, and the committed snapshot is left as it was.
fn refuse_rpm_snapshot(
    state: &AppState,
    context: &hodei_authz::VerifiedContext,
    repository: &RepositoryDescriptor,
    correlation: &str,
    code: &'static str,
    detail: &str,
) -> Failure {
    tracing::warn!(
        target: "hodei_artifacts::proxy",
        repository = %repository.repo_key,
        code,
        "the signed RPM metadata was refused"
    );
    record_audit(
        state,
        context.principal().subject().as_str(),
        context.account().as_str(),
        "artifacts:VerifyMirrorMetadata",
        &format!("{}/repodata", repository.repo_key),
        AuditResult::Denied,
        correlation,
    );
    Failure::plain(StatusCode::BAD_GATEWAY, &format!("{code}: {detail}"))
}

/// The pure verdict of a signed revision against the committed snapshot.
#[derive(Debug, PartialEq, Eq)]
enum RevisionVerdict {
    /// Nothing committed yet, or a strictly higher revision: it may advance.
    Advance,
    /// The very generation that is committed.
    Unchanged,
    /// A lower revision than the committed one.
    Rollback,
    /// The committed revision with different repomd bytes.
    Equivocation,
}

fn judge_revision(
    current: Option<&RpmRepositorySnapshot>,
    revision: u64,
    repomd_digest: &ContentDigest,
) -> RevisionVerdict {
    match current {
        None => RevisionVerdict::Advance,
        Some(current) if revision < current.upstream_revision => RevisionVerdict::Rollback,
        Some(current) if revision == current.upstream_revision => {
            if &current.repomd_digest == repomd_digest {
                RevisionVerdict::Unchanged
            } else {
                RevisionVerdict::Equivocation
            }
        }
        Some(_) => RevisionVerdict::Advance,
    }
}

/// Fetches a whole signed generation into staging and commits it atomically.
///
/// Order matters: the repomd and its signature are staged first and verified
/// against the key pinned in the repository configuration; the signed
/// `revision` is judged against the committed snapshot (rollback and
/// equivocation are refused **before** any other metadata is fetched); every
/// metadata file the signed repomd declares is staged and checked against the
/// declared checksum; only then does one compare-and-swap move the pointer.
/// Any failure leaves the previous snapshot untouched.
async fn refresh_rpm_snapshot(
    state: &AppState,
    context: &hodei_authz::VerifiedContext,
    repository: &RepositoryDescriptor,
    upstream: &UpstreamConfig,
    key: &RpmSnapshotKey,
    correlation: &str,
) -> Result<RpmRepositorySnapshot, Failure> {
    use std::collections::HashSet;

    let refuse = |code: &'static str, detail: &str| {
        refuse_rpm_snapshot(state, context, repository, correlation, code, detail)
    };
    let unavailable = |_| {
        Failure::plain(
            StatusCode::SERVICE_UNAVAILABLE,
            "the RPM snapshot store is unavailable",
        )
    };
    let store = rpm_snapshots(state)?;
    let blobs = the_content_store(state)?;
    let repomd = stage_rpm_metadata(state, upstream, "repodata/repomd.xml", "application/xml")
        .await
        .map_err(|_| refuse("E_RPM_FETCH", "the upstream repomd could not be fetched"))?;
    let signature = stage_rpm_metadata(
        state,
        upstream,
        "repodata/repomd.xml.asc",
        "application/pgp-signature",
    )
    .await
    .map_err(|_| {
        refuse(
            "E_RPM_FETCH",
            "the upstream repomd signature could not be fetched",
        )
    })?;
    let repomd_bytes = blobs
        .get(&repomd.digest)
        .await
        .map_err(|error| the_blob_error(&error))?;
    let signature_bytes = blobs
        .get(&signature.digest)
        .await
        .map_err(|error| the_blob_error(&error))?;
    let key_armor = upstream.gpg_key_armor.as_deref().ok_or_else(|| {
        refuse(
            "E_RPM_SIGNATURE",
            "the upstream signing key is not configured",
        )
    })?;
    crate::openpgp::MetadataSigner::verify_detached(&repomd_bytes, &signature_bytes, key_armor)
        .map_err(|_| {
            refuse(
                "E_RPM_SIGNATURE",
                "the upstream repomd signature is invalid for the pinned key",
            )
        })?;
    let repomd_text = std::str::from_utf8(&repomd_bytes)
        .map_err(|_| refuse("E_RPM_REPOMD", "the signed repomd is not valid UTF-8"))?;
    let revision = yum::repomd_revision(repomd_text).ok_or_else(|| {
        refuse(
            "E_RPM_NO_REVISION",
            "the signed repomd revision is missing or not a decimal u64",
        )
    })?;

    let current = store.current_rpm_snapshot(key).await.map_err(unavailable)?;
    match judge_revision(current.as_ref(), revision, &repomd.digest) {
        RevisionVerdict::Unchanged => {
            // The same signed generation again: nothing to fetch, nothing to
            // commit. The committed snapshot is the answer.
            return current.ok_or_else(|| {
                Failure::plain(
                    StatusCode::SERVICE_UNAVAILABLE,
                    "the committed RPM snapshot is missing",
                )
            });
        }
        RevisionVerdict::Rollback => {
            let accepted = current.map_or(0, |snapshot| snapshot.upstream_revision);
            return Err(refuse(
                "E_RPM_ROLLBACK",
                &format!(
                    "the signed repomd revision {revision} is older than the committed {accepted}: rollback refused"
                ),
            ));
        }
        RevisionVerdict::Equivocation => {
            return Err(refuse(
                "E_RPM_EQUIVOCATION",
                &format!(
                    "the upstream signed two different repomd documents with revision {revision}"
                ),
            ));
        }
        RevisionVerdict::Advance => {}
    }
    crate::trust::admit(
        state,
        context.account().as_str(),
        repository,
        &repomd.digest,
    )
    .await
    .map_err(the_admission_error)?;
    crate::trust::admit(
        state,
        context.account().as_str(),
        repository,
        &signature.digest,
    )
    .await
    .map_err(the_admission_error)?;

    let declared = yum::declared_metadata(repomd_text);
    let primary = yum::declared_primary(repomd_text).ok_or_else(|| {
        refuse(
            "E_RPM_REPOMD",
            "the signed repomd declares no primary metadata",
        )
    })?;
    if declared.is_empty() || declared.len() > 512 {
        return Err(refuse(
            "E_RPM_REPOMD",
            "the signed repomd metadata declaration count is invalid",
        ));
    }
    let mut seen = HashSet::new();
    let mut checksums = Vec::with_capacity(declared.len());
    let mut primary_ref = None;
    for entry in declared {
        if !entry.location.starts_with("repodata/") || !seen.insert(entry.location.clone()) {
            return Err(refuse(
                "E_RPM_REPOMD",
                "the signed repomd contains an invalid or duplicate metadata path",
            ));
        }
        let staged = stage_rpm_metadata(
            state,
            upstream,
            &entry.location,
            content_type_of(&entry.location),
        )
        .await
        .map_err(|_| {
            refuse(
                "E_RPM_FETCH",
                &format!(
                    "the metadata {} declared by the signed repomd could not be fetched completely",
                    entry.location
                ),
            )
        })?;
        let expected = ContentDigest {
            algorithm: DigestAlgorithm::Sha256,
            value: entry.checksum.to_ascii_lowercase(),
        };
        if staged.digest != expected {
            return Err(refuse(
                "E_RPM_CHECKSUM",
                &format!(
                    "the upstream metadata {} does not match the signed repomd checksum",
                    entry.location
                ),
            ));
        }
        crate::trust::admit(
            state,
            context.account().as_str(),
            repository,
            &staged.digest,
        )
        .await
        .map_err(the_admission_error)?;
        let content = RpmCasReference {
            location: BlobLocation::new(
                context.account().as_str(),
                repository.config.digest_scope,
                staged.digest.clone(),
            ),
            size_bytes: staged.size_bytes,
        };
        let is_primary = entry.location == primary.location;
        if is_primary {
            if entry.checksum != primary.checksum || primary_ref.is_some() {
                return Err(refuse(
                    "E_RPM_REPOMD",
                    "the signed repomd primary declaration is ambiguous",
                ));
            }
            primary_ref = Some(content.clone());
        }
        checksums.push(RpmRepomdChecksum {
            data_type: if is_primary { "primary" } else { "metadata" }.to_owned(),
            location: entry.location,
            checksum: expected,
            content,
        });
    }
    let primary_ref =
        primary_ref.ok_or_else(|| refuse("E_RPM_REPOMD", "the primary metadata was not staged"))?;
    let reference = |digest: ContentDigest, size_bytes: u64| RpmCasReference {
        location: BlobLocation::new(
            context.account().as_str(),
            repository.config.digest_scope,
            digest,
        ),
        size_bytes,
    };
    let repomd_ref = reference(repomd.digest.clone(), repomd.size_bytes);
    let generation = current
        .as_ref()
        .map_or(0, |snapshot| snapshot.generation)
        .checked_add(1)
        .ok_or_else(|| {
            Failure::plain(
                StatusCode::INTERNAL_SERVER_ERROR,
                "the RPM generation overflowed",
            )
        })?;
    let snapshot = RpmRepositorySnapshot {
        generation,
        upstream_revision: revision,
        repomd_digest: repomd.digest.clone(),
        repomd: repomd_ref,
        signature: reference(signature.digest, signature.size_bytes),
        primary: primary_ref,
        checksums,
    };
    let expected_generation = current.as_ref().map(|snapshot| snapshot.generation);
    if store
        .publish_rpm_snapshot(key, expected_generation, snapshot.clone())
        .await
        .is_err()
    {
        // Losing the compare-and-swap to a concurrent refresh of the same
        // signed generation is not a failure; anything else is refused and
        // the committed snapshot stays as it was.
        let winner = store.current_rpm_snapshot(key).await.map_err(unavailable)?;
        return match winner {
            Some(winner)
                if winner.upstream_revision == revision
                    && winner.repomd_digest == snapshot.repomd_digest =>
            {
                Ok(winner)
            }
            _ => Err(refuse(
                "E_RPM_COMMIT",
                "the durable store refused the signed generation; the committed snapshot is unchanged",
            )),
        };
    }
    let committed = store
        .current_rpm_snapshot(key)
        .await
        .map_err(unavailable)?
        .ok_or_else(|| {
            Failure::plain(
                StatusCode::SERVICE_UNAVAILABLE,
                "the committed RPM snapshot is missing",
            )
        })?;
    if committed.upstream_revision != revision || committed.repomd_digest != snapshot.repomd_digest
    {
        return Err(refuse(
            "E_RPM_COMMIT",
            "the committed snapshot does not match the fetched generation",
        ));
    }
    Ok(committed)
}

/// The checksum the bytes of a path must meet.
///
/// RPM packages are checked against the committed primary metadata. Metadata
/// with a content-addressed name is checked against that name; other metadata
/// is served only when the committed `repomd.xml` declares it. Undeclared
/// packages and metadata are not fetched from the upstream.
async fn the_expected_checksum(
    state: &AppState,
    context: &hodei_authz::VerifiedContext,
    repository: &RepositoryDescriptor,
    asset_path: &str,
    correlation: &str,
) -> Result<Option<String>, Failure> {
    // The `repomd` and its signature are served as is: the client verifies them,
    // with the upstream's key.
    if asset_path == "repodata/repomd.xml" || asset_path == "repodata/repomd.xml.asc" {
        return Ok(None);
    }
    if asset_path.ends_with(".rpm") {
        return the_expected_package_checksum(state, context, repository, asset_path).await;
    }
    if !asset_path.starts_with("repodata/") {
        return Ok(None);
    }
    if let Some(declared) = yum::checksum_of_name(asset_path) {
        return Ok(Some(declared));
    }
    let repomd = the_cached_repomd(state, context, repository, correlation).await?;
    match repomd
        .as_deref()
        .and_then(|repomd| yum::declared_checksum(repomd, asset_path))
    {
        Some(declared) => Ok(Some(declared)),
        None => Err(RawApiError::NotFound.into()),
    }
}

async fn the_expected_package_checksum(
    state: &AppState,
    context: &hodei_authz::VerifiedContext,
    repository: &RepositoryDescriptor,
    asset_path: &str,
) -> Result<Option<String>, Failure> {
    let upstream = the_upstream(repository)?;
    let key = rpm_snapshot_key(context, repository, &upstream);
    let snapshot = rpm_snapshots(state)?
        .current_rpm_snapshot(&key)
        .await
        .map_err(|_| {
            Failure::plain(
                StatusCode::SERVICE_UNAVAILABLE,
                "the RPM snapshot store is unavailable",
            )
        })?
        .ok_or_else(|| {
            Failure::plain(
                StatusCode::BAD_GATEWAY,
                "a committed RPM snapshot is required to verify package bytes",
            )
        })?;
    let primary_location = snapshot
        .checksums
        .iter()
        .find(|entry| entry.data_type == "primary")
        .map(|entry| entry.location.as_str())
        .ok_or_else(|| {
            Failure::plain(
                StatusCode::BAD_GATEWAY,
                "the committed RPM snapshot has no primary metadata location",
            )
        })?;
    let compressed = the_content_store(state)?
        .get(&snapshot.primary.location.digest)
        .await
        .map_err(|error| the_blob_error(&error))?;
    let primary_xml = yum::decode_primary(primary_location, &compressed, state.max_body_size)
        .map_err(|_| {
            Failure::plain(
                StatusCode::BAD_GATEWAY,
                "the committed primary metadata cannot be decoded safely",
            )
        })?;
    yum::declared_package_checksum(&primary_xml, asset_path)
        .map_err(|_| {
            Failure::plain(
                StatusCode::BAD_GATEWAY,
                "the committed primary package checksum is invalid",
            )
        })?
        .map(Some)
        .ok_or_else(|| {
            Failure::plain(
                StatusCode::NOT_FOUND,
                "the package is not declared by the committed primary metadata",
            )
        })
}

/// The `repomd.xml` the service has, with what it declares.
///
/// The document comes from an upstream: it is read from the content store, by
/// the digest the catalog has for that path. If the service does not
/// have it yet, it is fetched: the client requests it first, and without it there is no
/// metadata that can be declared.
async fn the_cached_repomd(
    state: &AppState,
    context: &hodei_authz::VerifiedContext,
    repository: &RepositoryDescriptor,
    _correlation: &str,
) -> Result<Option<String>, Failure> {
    let upstream = the_upstream(repository)?;
    let key = rpm_snapshot_key(context, repository, &upstream);
    let Some(snapshot) = rpm_snapshots(state)?
        .current_rpm_snapshot(&key)
        .await
        .map_err(|_| {
            Failure::plain(
                StatusCode::SERVICE_UNAVAILABLE,
                "the RPM snapshot store is unavailable",
            )
        })?
    else {
        return Ok(None);
    };
    let bytes = the_content_store(state)?
        .get(&snapshot.repomd.location.digest)
        .await
        .map_err(|error| the_blob_error(&error))?;
    Ok(String::from_utf8(bytes.to_vec()).ok())
}

// ---------------------------------------------------------------------------
// Group
// ---------------------------------------------------------------------------

const MAX_RECENT_PRIMARIES: usize = 8;

/// Atomic, signed `repodata` snapshot for a YUM/DNF group repository.
#[derive(Clone)]
struct GroupSnapshot {
    config_version: u64,
    member_keys: Vec<String>,
    primary_sha: String,
    primary_gz: Vec<u8>,
    repomd_xml: Vec<u8>,
    repomd_asc: Vec<u8>,
}

/// Per-group snapshot state stored on `AppState` so `repomd.xml`,
/// `repomd.xml.asc`, and `{sha256}-primary.xml.gz` never mix generations.
#[derive(Default)]
pub(crate) struct GroupSnapshotCache {
    current: Option<GroupSnapshot>,
    recent_primaries: VecDeque<(String, Vec<u8>)>,
}

/// Handles `/yum/{group}/...` for `RepositoryMode::Group`.
///
/// A group aggregates admitted packages from its members in precedence order,
/// generates a deterministic `primary.xml.gz` and `repomd.xml`, signs
/// `repomd.xml.asc` with Hodei's own distribution key (`state.metadata_signer`),
/// and serves `key.asc` from Hodei (never an upstream key).
async fn group(
    state: &AppState,
    context: &hodei_authz::VerifiedContext,
    repository: &RepositoryDescriptor,
    rest: &str,
    method: &Method,
    headers: &HeaderMap,
    correlation: &str,
) -> Result<Response, Failure> {
    let head = head_of(method);
    if !head && method != Method::GET {
        return Err(
            RawApiError::MethodNotAllowed("a group repository does not accept uploads").into(),
        );
    }
    let route = GroupRoute::parse(rest)?;
    match route {
        GroupRoute::Key => {
            the_decision(state, context, crate::actions::download_asset(), repository)?;
            let document = state.metadata_signer.key_asc().map_err(|error| {
                Failure::plain(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    &format!("the yum key document could not be produced: {error}"),
                )
            })?;
            Ok(serve_system_bytes(
                document.into_bytes(),
                "application/pgp-keys",
                headers,
                head,
                correlation,
            )?)
        }
        GroupRoute::Repomd => {
            the_decision(state, context, crate::actions::download_asset(), repository)?;
            let snapshot =
                build_and_publish_group_snapshot(state, context, repository, correlation).await?;
            Ok(serve_system_bytes(
                snapshot.repomd_xml,
                "application/xml",
                headers,
                head,
                correlation,
            )?)
        }
        GroupRoute::RepomdSignature => {
            the_decision(state, context, crate::actions::download_asset(), repository)?;
            let snapshot = match cached_group_snapshot(state, context, repository).await? {
                Some(snapshot) => snapshot,
                None => {
                    build_and_publish_group_snapshot(state, context, repository, correlation)
                        .await?
                }
            };
            Ok(serve_system_bytes(
                snapshot.repomd_asc,
                "application/pgp-signature",
                headers,
                head,
                correlation,
            )?)
        }
        GroupRoute::Primary { checksum } => {
            the_decision(state, context, crate::actions::download_asset(), repository)?;
            let gz = get_group_primary(state, context, repository, &checksum, correlation).await?;
            Ok(serve_system_bytes(
                gz,
                "application/x-gzip",
                headers,
                head,
                correlation,
            )?)
        }
        GroupRoute::Package { path } => {
            let outcome = read_rpm(state, context, repository, &path, head, correlation).await;
            record_read(
                state,
                context,
                &repository.repo_key,
                &path,
                &outcome,
                correlation,
            );
            outcome
        }
    }
}

async fn cached_group_snapshot(
    state: &AppState,
    context: &hodei_authz::VerifiedContext,
    repository: &RepositoryDescriptor,
) -> Result<Option<GroupSnapshot>, Failure> {
    let account = context.account().as_str();
    let leaves = match super::raw_group::the_leaves(state, context, repository).await {
        Ok(leaves) => leaves,
        Err(error) => {
            invalidate_group_snapshot(state, account, &repository.repo_key).await;
            return Err(error.into());
        }
    };
    let member_keys: Vec<String> = leaves
        .iter()
        .map(|member| member.repo_key.clone())
        .collect();
    let cache = state.yum_group_snapshots.read().await;
    Ok(cache
        .get(&(account.to_string(), repository.repo_key.clone()))
        .and_then(|entry| entry.current.as_ref())
        .filter(|snapshot| {
            snapshot.config_version == repository.config.version
                && snapshot.member_keys == member_keys
        })
        .cloned())
}

async fn invalidate_group_snapshot(state: &AppState, account: &str, group_key: &str) {
    let mut cache = state.yum_group_snapshots.write().await;
    cache.remove(&(account.to_string(), group_key.to_string()));
}

async fn build_and_publish_group_snapshot(
    state: &AppState,
    context: &hodei_authz::VerifiedContext,
    repository: &RepositoryDescriptor,
    correlation: &str,
) -> Result<GroupSnapshot, Failure> {
    let account = context.account().as_str();
    let leaves = match super::raw_group::the_leaves(state, context, repository).await {
        Ok(leaves) => leaves,
        Err(error) => {
            invalidate_group_snapshot(state, account, &repository.repo_key).await;
            return Err(error.into());
        }
    };
    let member_keys: Vec<String> = leaves.iter().map(|m| m.repo_key.clone()).collect();
    let mut member_entries = Vec::with_capacity(leaves.len());
    let mut max_timestamp = repository.created_at.timestamp().max(0) as u64;

    for member in &leaves {
        let collected = match member.mode {
            RepositoryMode::Hosted => collect_hosted_entries(state, context, member).await,
            RepositoryMode::Proxy => {
                collect_proxy_entries(state, context, member, correlation).await
            }
            RepositoryMode::Group => Err(Failure::Raw(RawApiError::Unavailable)),
        };
        match collected {
            Ok((entries, member_ts)) => {
                max_timestamp = max_timestamp.max(member_ts);
                member_entries.push(entries);
            }
            Err(error) => {
                // Fail closed on unavailable origin, trust rejection, or corrupt metadata:
                // invalidate any previously cached snapshot so stale/partial state is never served.
                invalidate_group_snapshot(state, account, &repository.repo_key).await;
                return Err(error);
            }
        }
    }

    let merged = yum::merge_package_entries(&member_entries);
    let bodies: Vec<&str> = merged.iter().map(|entry| entry.xml.as_str()).collect();
    let document = yum::primary_document(&bodies).into_bytes();
    let gz = gzip_bytes(&document)?;

    let gz_sha = hex_of(&sha2::Sha256::digest(&gz));
    let xml_sha = hex_of(&sha2::Sha256::digest(&document));
    let entry = yum::RepodataEntry {
        kind: "primary",
        location: &yum::primary_location(&gz_sha),
        checksum: &gz_sha,
        size: gz.len() as u64,
        open_checksum: &xml_sha,
        open_size: document.len() as u64,
        timestamp: max_timestamp,
    };
    let repomd_xml = yum::repomd_document(max_timestamp, &[entry]).into_bytes();
    let repomd_asc = match state.metadata_signer.sign_detached(&repomd_xml) {
        Ok(sig) => sig,
        Err(error) => {
            invalidate_group_snapshot(state, account, &repository.repo_key).await;
            return Err(Failure::plain(
                StatusCode::INTERNAL_SERVER_ERROR,
                &format!("the repomd could not be signed: {error}"),
            ));
        }
    };

    let snapshot = GroupSnapshot {
        config_version: repository.config.version,
        member_keys: member_keys.clone(),
        primary_sha: gz_sha.clone(),
        primary_gz: gz.clone(),
        repomd_xml,
        repomd_asc,
    };

    let mut cache = state.yum_group_snapshots.write().await;
    let entry_cache = cache
        .entry((account.to_string(), repository.repo_key.clone()))
        .or_default();
    if let Some(prev) = &entry_cache.current
        && (prev.config_version != snapshot.config_version
            || prev.member_keys != snapshot.member_keys)
    {
        entry_cache.recent_primaries.clear();
    }
    if !entry_cache
        .recent_primaries
        .iter()
        .any(|(sha, _)| sha == &gz_sha)
    {
        if entry_cache.recent_primaries.len() >= MAX_RECENT_PRIMARIES {
            entry_cache.recent_primaries.pop_front();
        }
        entry_cache.recent_primaries.push_back((gz_sha, gz));
    }
    entry_cache.current = Some(snapshot.clone());

    Ok(snapshot)
}

async fn get_group_primary(
    state: &AppState,
    context: &hodei_authz::VerifiedContext,
    repository: &RepositoryDescriptor,
    checksum: &str,
    correlation: &str,
) -> Result<Vec<u8>, Failure> {
    let account = context.account().as_str();
    let leaves = match super::raw_group::the_leaves(state, context, repository).await {
        Ok(leaves) => leaves,
        Err(error) => {
            invalidate_group_snapshot(state, account, &repository.repo_key).await;
            return Err(error.into());
        }
    };
    let member_keys: Vec<String> = leaves.iter().map(|m| m.repo_key.clone()).collect();
    {
        let cache = state.yum_group_snapshots.read().await;
        if let Some(entry_cache) = cache.get(&(account.to_string(), repository.repo_key.clone()))
            && let Some(current) = &entry_cache.current
            && current.config_version == repository.config.version
            && current.member_keys == member_keys
        {
            if current.primary_sha == checksum {
                return Ok(current.primary_gz.clone());
            }
            if let Some((_, gz)) = entry_cache
                .recent_primaries
                .iter()
                .find(|(sha, _)| sha == checksum)
            {
                return Ok(gz.clone());
            }
        }
    }

    let snapshot =
        build_and_publish_group_snapshot(state, context, repository, correlation).await?;
    if snapshot.primary_sha == checksum {
        Ok(snapshot.primary_gz)
    } else {
        Err(RawApiError::NotFound.into())
    }
}

async fn collect_hosted_entries(
    state: &AppState,
    context: &hodei_authz::VerifiedContext,
    member: &RepositoryDescriptor,
) -> Result<(Vec<PackageEntry>, u64), Failure> {
    let account = context.account().as_str();
    let (reader, _) = the_catalog(state)?;
    let store = the_content_store(state)?;
    let found = reader
        .assets_under(account, &member.repo_key, "pool/")
        .await
        .map_err(|error| Failure::from(the_publication_error(&error)))?;

    let mut rpm_assets = HashMap::new();
    let mut record_assets = Vec::new();
    for asset in found {
        if asset.asset_path.ends_with(".record") {
            record_assets.push(asset);
        } else if asset.asset_path.ends_with(".rpm") {
            rpm_assets.insert(asset.asset_path.clone(), asset);
        }
    }

    let mut entries = Vec::new();
    let mut max_ts = 0u64;
    for record_asset in record_assets {
        let Some(rpm_path) = record_asset.asset_path.strip_suffix(".record") else {
            continue;
        };
        let Some(rpm_asset) = rpm_assets.get(rpm_path) else {
            continue;
        };
        if crate::trust::admit(state, account, member, &rpm_asset.digest)
            .await
            .is_err()
        {
            continue;
        }
        let bytes = store
            .get(&record_asset.digest)
            .await
            .map_err(|error| the_blob_error(&error))?;
        let body = String::from_utf8(bytes.to_vec()).map_err(|_| {
            Failure::plain(
                StatusCode::BAD_GATEWAY,
                "a stored index record is not valid text",
            )
        })?;
        entries.extend(yum::parse_package_entries(&body)?);
        max_ts = max_ts.max(record_asset.updated_at.timestamp().max(0) as u64);
    }
    Ok((entries, max_ts))
}

async fn collect_proxy_entries(
    state: &AppState,
    context: &hodei_authz::VerifiedContext,
    member: &RepositoryDescriptor,
    correlation: &str,
) -> Result<(Vec<PackageEntry>, u64), Failure> {
    let account = context.account().as_str();
    let upstream = the_upstream(member)?;
    let repomd_path = "repodata/repomd.xml";
    let repomd_url = upstream.target(repomd_path).ok_or(RawApiError::NotFound)?;
    let repomd_served = super::raw::the_proxy_asset_at(
        state,
        context,
        member,
        repomd_path,
        Some(repomd_url),
        Some("application/xml"),
        correlation,
    )
    .await?;
    crate::trust::admit(state, account, member, &repomd_served.asset.digest)
        .await
        .map_err(the_admission_error)?;

    let store = the_content_store(state)?;
    let repomd_bytes = store
        .get(&repomd_served.asset.digest)
        .await
        .map_err(|error| the_blob_error(&error))?;
    let upstream_key = upstream.gpg_key_armor.as_deref().ok_or_else(|| {
        Failure::plain(
            StatusCode::BAD_GATEWAY,
            "the upstream signing key is not configured",
        )
    })?;
    let signature_path = "repodata/repomd.xml.asc";
    let signature_url = upstream
        .target(signature_path)
        .ok_or(RawApiError::NotFound)?;
    let signature_served = super::raw::the_proxy_asset_at(
        state,
        context,
        member,
        signature_path,
        Some(signature_url),
        Some("application/pgp-signature"),
        correlation,
    )
    .await?;
    crate::trust::admit(state, account, member, &signature_served.asset.digest)
        .await
        .map_err(the_admission_error)?;
    let signature_bytes = store
        .get(&signature_served.asset.digest)
        .await
        .map_err(|error| the_blob_error(&error))?;
    crate::openpgp::MetadataSigner::verify_detached(&repomd_bytes, &signature_bytes, upstream_key)
        .map_err(|_| {
            Failure::plain(
                StatusCode::BAD_GATEWAY,
                "the upstream repomd.xml signature is invalid",
            )
        })?;
    let repomd_str = String::from_utf8(repomd_bytes.to_vec()).map_err(|_| {
        Failure::plain(
            StatusCode::BAD_GATEWAY,
            "the upstream repomd.xml is not valid UTF-8",
        )
    })?;

    let primary = yum::declared_primary(&repomd_str).ok_or_else(|| {
        Failure::plain(
            StatusCode::BAD_GATEWAY,
            "the upstream repomd.xml lacks a primary metadata entry",
        )
    })?;
    if let Some(name_sha) = yum::checksum_of_name(&primary.location)
        && name_sha != primary.checksum
    {
        return Err(Failure::plain(
            StatusCode::BAD_GATEWAY,
            "the upstream primary metadata checksum conflicts with its filename",
        ));
    }

    let primary_url = upstream
        .target(&primary.location)
        .ok_or(RawApiError::NotFound)?;
    let primary_served = super::raw::the_proxy_asset_at(
        state,
        context,
        member,
        &primary.location,
        Some(primary_url),
        Some(content_type_of(&primary.location)),
        correlation,
    )
    .await?;
    crate::trust::admit(state, account, member, &primary_served.asset.digest)
        .await
        .map_err(the_admission_error)?;

    let primary_bytes = store
        .get(&primary_served.asset.digest)
        .await
        .map_err(|error| the_blob_error(&error))?;
    if hex_of(sha2::Sha256::digest(&primary_bytes).as_slice()) != primary.checksum {
        return Err(Failure::plain(
            StatusCode::BAD_GATEWAY,
            "the upstream primary metadata does not match the checksum it declares",
        ));
    }

    let xml_bytes = if primary.location.ends_with(".gz") {
        gunzip_bytes(&primary_bytes)?
    } else {
        primary_bytes.to_vec()
    };
    if let Some(open_sha) = &primary.open_checksum
        && hex_of(sha2::Sha256::digest(&xml_bytes).as_slice()) != *open_sha
    {
        return Err(Failure::plain(
            StatusCode::BAD_GATEWAY,
            "the upstream primary metadata does not match the open-checksum it declares",
        ));
    }
    let xml_str = String::from_utf8(xml_bytes).map_err(|_| {
        Failure::plain(
            StatusCode::BAD_GATEWAY,
            "the upstream primary metadata is not valid UTF-8",
        )
    })?;
    let entries = yum::parse_package_entries(&xml_str)?;
    let ts = primary
        .timestamp
        .unwrap_or_else(|| primary_served.asset.updated_at.timestamp().max(0) as u64);
    Ok((entries, ts))
}

fn gzip_bytes(bytes: &[u8]) -> Result<Vec<u8>, Failure> {
    use std::io::Write as _;
    let mut encoder = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
    encoder
        .write_all(bytes)
        .map_err(|_| Failure::plain(StatusCode::INTERNAL_SERVER_ERROR, "the gzip failed"))?;
    encoder
        .finish()
        .map_err(|_| Failure::plain(StatusCode::INTERNAL_SERVER_ERROR, "the gzip failed"))
}

fn gunzip_bytes(bytes: &[u8]) -> Result<Vec<u8>, Failure> {
    use std::io::Read as _;
    let mut decoder = flate2::read::GzDecoder::new(bytes);
    let mut out = Vec::new();
    decoder.read_to_end(&mut out).map_err(|_| {
        Failure::plain(
            StatusCode::BAD_GATEWAY,
            "the upstream primary metadata gzip could not be decoded",
        )
    })?;
    Ok(out)
}

// ---------------------------------------------------------------------------
// Reads
// ---------------------------------------------------------------------------

/// An index record stored next to its binary: the `<package>`
/// record and the moment of its publication.
struct StoredRecord {
    updated_at: chrono::DateTime<chrono::Utc>,
    body: String,
}

/// The index records of the repository, in the path order that
/// the catalog maintains: the list never rewrites anything, it only reads immutable
/// records already published.
async fn records(
    state: &AppState,
    context: &hodei_authz::VerifiedContext,
    repository: &RepositoryDescriptor,
) -> Result<Vec<StoredRecord>, Failure> {
    let (reader, _) = the_catalog(state)?;
    let store = the_content_store(state)?;
    let found = reader
        .assets_under(context.account().as_str(), &repository.repo_key, "pool/")
        .await
        .map_err(|error| Failure::from(the_publication_error(&error)))?;
    let mut out = Vec::new();
    for asset in found
        .into_iter()
        .filter(|asset| asset.asset_path.ends_with(".record"))
    {
        let bytes = store
            .get(&asset.digest)
            .await
            .map_err(|error| the_blob_error(&error))?;
        let body = String::from_utf8(bytes.to_vec()).map_err(|_| {
            Failure::plain(
                StatusCode::BAD_GATEWAY,
                "a stored index record is not valid text",
            )
        })?;
        out.push(StoredRecord {
            updated_at: asset.updated_at,
            body,
        });
    }
    Ok(out)
}

/// The `primary.xml` and its gzip, of the current state. The gz's sum is the
/// name under which it is served: two reads of the same state give the
/// same document, the same sum and the same path. The revision comes
/// from the last published moment, not from the clock.
async fn primary_bytes(
    state: &AppState,
    context: &hodei_authz::VerifiedContext,
    repository: &RepositoryDescriptor,
) -> Result<(Vec<u8>, Vec<u8>, u64), Failure> {
    use std::io::Write as _;
    let all = records(state, context, repository).await?;
    let bodies: Vec<&str> = all.iter().map(|record| record.body.as_str()).collect();
    let document = yum::primary_document(&bodies).into_bytes();
    let moment = all
        .iter()
        .map(|record| record.updated_at)
        .max()
        .unwrap_or_else(epoch_moment)
        .timestamp() as u64;
    let mut encoder = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
    encoder
        .write_all(&document)
        .map_err(|_| Failure::plain(StatusCode::INTERNAL_SERVER_ERROR, "the gzip failed"))?;
    let gz = encoder
        .finish()
        .map_err(|_| Failure::plain(StatusCode::INTERNAL_SERVER_ERROR, "the gzip failed"))?;
    Ok((gz, document, moment))
}

/// The `repomd.xml` document of the repository: it fixes the exact sum of the
/// gz that is served, and its revision is that of the state.
async fn repomd_bytes(
    state: &AppState,
    context: &hodei_authz::VerifiedContext,
    repository: &RepositoryDescriptor,
) -> Result<Vec<u8>, Failure> {
    let (gz, document, moment) = primary_bytes(state, context, repository).await?;
    let gz_sha = hex_of(&sha2::Sha256::digest(&gz));
    let xml_sha = hex_of(&sha2::Sha256::digest(&document));
    let entry = yum::RepodataEntry {
        kind: "primary",
        location: &yum::primary_location(&gz_sha),
        checksum: &gz_sha,
        size: gz.len() as u64,
        open_checksum: &xml_sha,
        open_size: document.len() as u64,
        timestamp: moment,
    };
    Ok(yum::repomd_document(moment, &[entry]).into_bytes())
}

/// The bytes of an `.rpm`, verified against its asset and the repository's
/// trust gate.
async fn read_rpm(
    state: &AppState,
    context: &hodei_authz::VerifiedContext,
    repository: &RepositoryDescriptor,
    asset_path: &str,
    head: bool,
    correlation: &str,
) -> Result<Response, Failure> {
    the_decision(state, context, crate::actions::download_asset(), repository)?;
    let resolved =
        the_resolved_asset(state, context, repository.clone(), asset_path, correlation).await?;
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
    let mut response = system_body_response(
        StatusCode::OK,
        bytes,
        "application/x-rpm",
        &etag,
        correlation,
    );
    apply_cache_headers(&mut response, &served);
    if head && let Ok(value) = HeaderValue::from_str(&length.to_string()) {
        response.headers_mut().insert(header::CONTENT_LENGTH, value);
    }
    Ok(response)
}

fn record_read(
    state: &AppState,
    context: &hodei_authz::VerifiedContext,
    repository: &str,
    path: &str,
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
        &format!("{repository}/{path}"),
        result,
        correlation,
    );
}

// ---------------------------------------------------------------------------
// Writes
// ---------------------------------------------------------------------------

/// Upload an `.rpm`: the header dictates the path, and the path dictates the two
/// assets. First the bytes are swapped in, then the binary is published and
/// lastly its record: interrupted halfway, the record does not exist and
/// the package stays invisible, never lying.
async fn upload(
    state: &AppState,
    context: &hodei_authz::VerifiedContext,
    repository: &RepositoryDescriptor,
    asset_path: &str,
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
    let metadata = yum::parse_rpm(&body)?;

    let expected = yum::pool_path_for(&metadata)?;
    if expected != asset_path {
        return Err(Failure::plain(
            StatusCode::CONFLICT,
            &format!("the pool path for this package must be {expected}"),
        ));
    }

    let (_, writer) = the_catalog(state)?;
    let record_path = yum::record_path_for(asset_path);

    // 1. The .rpm bytes, swapped in before the catalog.
    let (rpm_digest, rpm_size) = write_the_content(
        state,
        context.account().as_str(),
        Body::from(body.to_vec()),
        None,
        None,
    )
    .await?;
    let record = yum::package_record(&metadata, asset_path, rpm_size, &rpm_digest.value);
    let record_bytes = record.into_bytes();
    // 2. The record bytes.
    let (record_digest, record_size) = write_the_content(
        state,
        context.account().as_str(),
        Body::from(record_bytes.clone()),
        None,
        None,
    )
    .await?;

    let existing_rpm = the_current_asset(state, context, &repository.repo_key, asset_path).await?;
    let existing_record =
        the_current_asset(state, context, &repository.repo_key, &record_path).await?;

    // The version is forever: an identical one is the echo or the resumption
    // of an interrupted publication, a different one is a no with an
    // explanation.
    let rpm_already = existing_rpm
        .as_ref()
        .map(|asset| asset.digest == rpm_digest)
        .unwrap_or(false);
    let record_already = existing_record
        .as_ref()
        .map(|asset| asset.digest == record_digest)
        .unwrap_or(false);
    if existing_rpm.is_some() && !rpm_already {
        return Err(Failure::plain(
            StatusCode::CONFLICT,
            &format!(
                "{} is already published with other bytes; a published version is immutable",
                metadata.name
            ),
        ));
    }
    if existing_record.is_some() && !record_already {
        return Err(Failure::plain(
            StatusCode::CONFLICT,
            &format!(
                "the index record of {} is already published with other bytes; it is immutable",
                metadata.name
            ),
        ));
    }
    if rpm_already && record_already {
        return Ok(axum::Json(json!({ "ok": true })).into_response());
    }

    if !rpm_already {
        publish_system_asset(
            context,
            writer.as_ref(),
            repository,
            asset_path,
            PackageCoordinates {
                package_name: metadata.name.clone(),
                package_version: format!("{}-{}", metadata.version, metadata.release),
            },
            rpm_digest.clone(),
            rpm_size,
            &format!(
                "{} is already published; a published version is immutable",
                metadata.name
            ),
            correlation,
        )
        .await?;
    }
    if !record_already {
        publish_system_asset(
            context,
            writer.as_ref(),
            repository,
            &record_path,
            PackageCoordinates {
                package_name: format!("{}#record", metadata.name),
                package_version: format!("{}-{}", metadata.version, metadata.release),
            },
            record_digest,
            record_size,
            &format!(
                "the index record of {} is already published; it is immutable",
                metadata.name
            ),
            correlation,
        )
        .await?;
    }

    Ok(axum::Json(json!({ "ok": true })).into_response())
}

#[cfg(test)]
mod rpm_snapshot_judgement_tests {
    use super::*;
    use hodei_catalog::DigestScope;

    fn digest(seed: &str) -> ContentDigest {
        ContentDigest {
            algorithm: DigestAlgorithm::Sha256,
            value: seed.repeat(64)[..64].to_owned(),
        }
    }

    fn committed(revision: u64, seed: &str) -> RpmRepositorySnapshot {
        let reference = RpmCasReference {
            location: BlobLocation::new("a", DigestScope::AccountPartitioned, digest(seed)),
            size_bytes: 1,
        };
        RpmRepositorySnapshot {
            generation: 1,
            upstream_revision: revision,
            repomd_digest: digest(seed),
            repomd: reference.clone(),
            signature: reference.clone(),
            primary: reference,
            checksums: Vec::new(),
        }
    }

    #[test]
    fn a_signed_revision_is_judged_against_the_committed_snapshot() {
        let current = committed(10, "a");
        assert_eq!(
            judge_revision(None, 1, &digest("a")),
            RevisionVerdict::Advance
        );
        assert_eq!(
            judge_revision(Some(&current), 11, &digest("b")),
            RevisionVerdict::Advance
        );
        assert_eq!(
            judge_revision(Some(&current), 10, &digest("a")),
            RevisionVerdict::Unchanged
        );
        assert_eq!(
            judge_revision(Some(&current), 10, &digest("b")),
            RevisionVerdict::Equivocation
        );
        assert_eq!(
            judge_revision(Some(&current), 9, &digest("b")),
            RevisionVerdict::Rollback
        );
    }
}
