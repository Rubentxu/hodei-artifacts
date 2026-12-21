//! Shared application resolution seam for repository protocols.
//!
//! Protocol handlers (`raw`, `npm`, `pypi`, and others) share a small set of
//! application-level operations:
//! - authenticating a caller into a typed [`VerifiedContext`],
//! - resolving a repository in the caller's verified account,
//! - evaluating a Cedar policy decision (`Permit` / `Deny` / `Indeterminate`)
//!   without ever degrading `Denied`/`Forbidden` into `404`,
//! - looking up assets in the catalog and CAS content store (write gating and
//!   optimistic publication live in [`crate::publication`] behind its
//!   [`crate::publication::AuthorizedWrite`] witness),
//! - resolving assets across hosted, proxy, and group repositories with
//!   explicit origin, outcome, and digest types.
//!
//! Each protocol retains its own route parsing, response serialization, and
//! protocol-specific semantics.

use std::borrow::Cow;
use std::sync::Arc;

use axum::{
    body::Body,
    http::{HeaderMap, HeaderName, HeaderValue, StatusCode, header},
    response::{IntoResponse, Response},
};
use futures_util::StreamExt;
use hodei_authz::{
    AuthorizationOutcome, Credentials, VerifiedContext, model::ActionId, verify_principal,
};
use hodei_catalog::{
    AssetRecord, CatalogError, CatalogReader, CatalogWriter, DigestScope, PackageCoordinates,
    Publication, RepositoryDescriptor, RepositoryFormat, RepositoryMode,
};
use hodei_evidence::domain::content::ContentDigest;
use hodei_hub::blob::{BlobError, BlobStore, CommitExpectation};
use hodei_hub::verified_read::VerifiedLeaseHandle;
use sha2::{Digest, Sha256};
use url::Url;

use crate::app_state::AppState;
use crate::handlers::bearer_token;
use crate::raw::range;

/// Number of recent receipts inspected on the proxy hot path.
const RECEIPTS_READ_ON_THE_HOT_PATH: usize = 32;

/// Correlation header name.
const CORRELATION_HEADER: &str = "x-request-id";

/// Errors produced by the shared resolution seam and mapped to HTTP status codes.
#[derive(Debug)]
pub enum ResolutionError {
    /// Missing or invalid credentials.
    Unauthorized,
    /// Cedar denied the requested action on the resource.
    Forbidden,
    /// The requested repository or asset does not exist in this scope.
    NotFound,
    /// Malformed request path, header, or body.
    BadRequest(&'static str),
    /// Conditional request precondition failed.
    PreconditionFailed,
    /// Requested byte range is not satisfiable.
    RangeNotSatisfiable(u64),
    /// Request body exceeds the configured maximum size.
    PayloadTooLarge,
    /// Account quota refused the upload.
    Quota(crate::quota::QuotaRefusal),
    /// Target path already holds different content and cannot be overwritten.
    Conflict(&'static str),
    /// Required catalog, store, or identity provider is unavailable.
    Unavailable,
    /// The deployment never wired a private spool place for the verified
    /// reads (HSP-405): verified serving is refused -- never fallen back
    /// to an unverified read, never moved to a shared temp directory.
    VerifiedSpoolUnwired,
    /// The spool budget of the data plane stayed saturated past the
    /// backpressure window (HSP-405/HSP-403): the explicit negative of a
    /// strict read, with the `Retry-After` the budget advertised.
    SpoolSaturated {
        /// Seconds to wait, when the budget declared them.
        retry_after_secs: Option<u64>,
    },
    /// Operation or configuration is not supported in this release.
    NotImplemented(&'static str),
    /// HTTP method is not allowed for this repository or route.
    MethodNotAllowed(&'static str),
    /// Upstream proxy failed to deliver usable content.
    BadGateway(&'static str),
    /// Upstream proxy timed out.
    GatewayTimeout,
    /// Proxy is offline and holds no verified cached copy.
    Offline(&'static str),
    /// The content cannot be trusted: an integrity or security rule failed
    /// on what the upstream delivered or on what the cache holds. This is
    /// never an availability problem: whoever composes across origins must
    /// stop here instead of walking past to another member.
    Untrustworthy(&'static str),
    /// Path falls under a reserved namespace and is blocked from public upstreams.
    ReservedNamespace(String),
    /// The admission pipeline refused to publish the digest (HSP-153).
    Admission(AdmissionRefusal),
    /// An answer whose message was only known at runtime.
    ///
    /// The status and the message travel with the error and the
    /// message dies with it: a message built at runtime is never
    /// leaked for the life of the process, and it never carries the
    /// internal detail of the layer that produced it.
    Runtime {
        /// The status the answer carries.
        status: StatusCode,
        /// The message the client reads.
        message: Cow<'static, str>,
    },
    /// Unexpected internal failure.
    Internal,
}

/// Why the admission pipeline did not admit a digest.
///
/// `quarantine` (the evidence is there and the gate said no) is a 403,
/// `denied` (tampering proven) a 422, and `pending` (it could not be known:
/// UNKNOWN is not PASS) a 503 with `Retry-After`: the three are told apart and
/// none of them is a 404.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AdmissionRefusal {
    /// `quarantine`, `denied` or `pending`.
    pub state: &'static str,
    /// The reasons, joined.
    pub reasons: String,
}

/// Seconds a client waits before retrying a `pending` admission.
const ADMISSION_RETRY_AFTER_SECS: u64 = 30;

impl ResolutionError {
    /// An answer whose message was only known at runtime.
    ///
    /// The message travels with the error and dies with it: nothing is
    /// leaked for the life of the process.
    pub fn runtime(status: StatusCode, message: impl Into<Cow<'static, str>>) -> Self {
        Self::Runtime {
            status,
            message: message.into(),
        }
    }

    /// Returns the canonical HTTP status code and plain message for this error.
    pub(crate) fn the_verdict(&self) -> (StatusCode, String) {
        match self {
            Self::Unauthorized => (StatusCode::UNAUTHORIZED, "unauthorized".to_string()),
            Self::Forbidden => (StatusCode::FORBIDDEN, "forbidden".to_string()),
            Self::NotFound => (StatusCode::NOT_FOUND, "not found".to_string()),
            Self::BadRequest(reason) => (StatusCode::BAD_REQUEST, reason.to_string()),
            Self::PreconditionFailed => (
                StatusCode::PRECONDITION_FAILED,
                "precondition failed".to_string(),
            ),
            Self::RangeNotSatisfiable(_) => (
                StatusCode::RANGE_NOT_SATISFIABLE,
                "the range is not satisfiable".to_string(),
            ),
            Self::PayloadTooLarge => (
                StatusCode::PAYLOAD_TOO_LARGE,
                "the content is larger than this service accepts".to_string(),
            ),
            Self::Quota(refusal) => match refusal {
                crate::quota::QuotaRefusal::StorageOver { .. } => (
                    StatusCode::PAYLOAD_TOO_LARGE,
                    "the content would take this account past its stored quota".to_string(),
                ),
                crate::quota::QuotaRefusal::UploadsSaturated { .. } => (
                    StatusCode::TOO_MANY_REQUESTS,
                    "this account already has as many uploads in flight as it may have".to_string(),
                ),
            },
            Self::Conflict(reason) => (StatusCode::CONFLICT, reason.to_string()),
            Self::Unavailable => (
                StatusCode::SERVICE_UNAVAILABLE,
                "the surface is not available".to_string(),
            ),
            Self::VerifiedSpoolUnwired => (
                StatusCode::SERVICE_UNAVAILABLE,
                "verified serving is not available: this deployment did not                  wire a private spool for it"
                    .to_string(),
            ),
            Self::SpoolSaturated { .. } => (
                StatusCode::SERVICE_UNAVAILABLE,
                "the spool budget of the data plane is saturated; the strict                  read does not degrade"
                    .to_string(),
            ),
            Self::NotImplemented(reason) => (StatusCode::NOT_IMPLEMENTED, reason.to_string()),
            Self::MethodNotAllowed(reason) => (StatusCode::METHOD_NOT_ALLOWED, reason.to_string()),
            Self::BadGateway(reason) => (StatusCode::BAD_GATEWAY, reason.to_string()),
            Self::Untrustworthy(reason) => (StatusCode::BAD_GATEWAY, reason.to_string()),
            Self::GatewayTimeout => (
                StatusCode::GATEWAY_TIMEOUT,
                "the upstream did not answer in time".to_string(),
            ),
            Self::Offline(reason) => (StatusCode::SERVICE_UNAVAILABLE, reason.to_string()),
            Self::ReservedNamespace(reason) => (StatusCode::FORBIDDEN, reason.clone()),
            Self::Admission(refusal) => (
                match refusal.state {
                    "quarantine" => StatusCode::FORBIDDEN,
                    "denied" => StatusCode::UNPROCESSABLE_ENTITY,
                    _ => StatusCode::SERVICE_UNAVAILABLE,
                },
                format!("admission {}: {}", refusal.state, refusal.reasons),
            ),
            Self::Runtime { status, message } => (*status, message.to_string()),
            Self::Internal => (
                StatusCode::INTERNAL_SERVER_ERROR,
                "internal error".to_string(),
            ),
        }
    }

    /// Returns the `Retry-After` seconds when the error is due to upload saturation.
    pub(crate) fn the_retry_after(&self) -> Option<u64> {
        match self {
            Self::Quota(crate::quota::QuotaRefusal::UploadsSaturated { retry_after_secs }) => {
                Some(*retry_after_secs)
            }
            Self::Admission(refusal) if refusal.state == "pending" => {
                Some(ADMISSION_RETRY_AFTER_SECS)
            }
            // The spool budget's own hint travels whole: what the budget
            // advertised is what the client gets (HSP-405 review P3-1).
            Self::SpoolSaturated { retry_after_secs } => *retry_after_secs,
            _ => None,
        }
    }
}

impl IntoResponse for ResolutionError {
    fn into_response(self) -> Response {
        let unsatisfiable = match &self {
            Self::RangeNotSatisfiable(length) => Some(*length),
            _ => None,
        };
        let retry_after = self.the_retry_after();
        let (status, body) = self.the_verdict();
        let mut response = (status, body).into_response();
        if let Some(seconds) = retry_after
            && let Ok(value) = HeaderValue::from_str(&seconds.to_string())
        {
            response.headers_mut().insert(header::RETRY_AFTER, value);
        }
        if status == StatusCode::UNAUTHORIZED {
            response
                .headers_mut()
                .insert(header::WWW_AUTHENTICATE, HeaderValue::from_static("Bearer"));
        }
        if let Some(length) = unsatisfiable
            && let Ok(value) = HeaderValue::from_str(&range::the_unsatisfiable_range(length))
        {
            response.headers_mut().insert(header::CONTENT_RANGE, value);
        }
        response
    }
}

/// Explicit Cedar policy decision for a repository action.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PolicyDecision {
    pub action: ActionId,
    pub outcome: AuthorizationOutcome,
    pub repository_revision: u64,
}

/// How a proxy served a resolved asset.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CacheStatus {
    /// Served from a fresh cache entry without contacting the upstream.
    Hit,
    /// Fetched from the upstream because no cached entry existed.
    Miss,
    /// Expired cache entry revalidated with the upstream (same bytes).
    Revalidated,
    /// Expired cache entry refreshed with new bytes from the upstream.
    Refreshed,
    /// Upstream failed; stale entry served within the configured window.
    Stale,
    /// Service is offline; verified cached entry served with receipt provenance.
    Offline,
}

impl CacheStatus {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::Hit => "hit",
            Self::Miss => "miss",
            Self::Revalidated => "revalidated",
            Self::Refreshed => "refreshed",
            Self::Stale => "stale",
            Self::Offline => "offline",
        }
    }
}

/// Content resolved from a proxy repository, ready for trust admission.
#[derive(Debug, Clone)]
pub struct ProxyServed {
    pub asset: AssetRecord,
    pub status: CacheStatus,
    /// Upstream identifier and confirmation timestamp when served stale or offline.
    pub provenance: Option<(String, String)>,
}

impl ProxyServed {
    fn new(asset: AssetRecord, status: CacheStatus) -> Self {
        Self {
            asset,
            status,
            provenance: None,
        }
    }
}

/// Explicit origin of a resolved asset.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ResolutionOrigin {
    /// Served directly from a hosted repository.
    Hosted,
    /// Served from a proxy repository.
    Proxy {
        status: CacheStatus,
        provenance: Option<(String, String)>,
    },
    /// Served from a group repository via a winning member.
    Group {
        member: String,
        group_version: u64,
        proxy: Option<(CacheStatus, Option<(String, String)>)>,
    },
}

impl ResolutionOrigin {
    /// Returns proxy cache status and provenance if this resolution came from a proxy.
    pub fn proxy_served(&self) -> Option<(CacheStatus, Option<(String, String)>)> {
        match self {
            Self::Hosted => None,
            Self::Proxy { status, provenance } => Some((*status, provenance.clone())),
            Self::Group { proxy, .. } => proxy.clone(),
        }
    }

    /// Returns the winning group member key and group config version if resolved via a group.
    pub fn group_member(&self) -> Option<(&str, u64)> {
        match self {
            Self::Group {
                member,
                group_version,
                ..
            } => Some((member.as_str(), *group_version)),
            Self::Hosted | Self::Proxy { .. } => None,
        }
    }
}

/// Explicit outcome of resolving an asset path against a repository.
#[derive(Debug, Clone)]
pub struct ResolvedAsset {
    pub asset: AssetRecord,
    pub digest: ContentDigest,
    pub origin: ResolutionOrigin,
    pub repository: RepositoryDescriptor,
}

/// Legacy flat view of a resolved asset used by handlers not yet migrated to [`ResolvedAsset`].
pub(crate) struct Resolved {
    pub(crate) asset: AssetRecord,
    pub(crate) served: Option<(CacheStatus, Option<(String, String)>)>,
    pub(crate) resolved_by: Option<(String, u64)>,
    pub(crate) repository: RepositoryDescriptor,
}

impl From<ResolvedAsset> for Resolved {
    fn from(resolved: ResolvedAsset) -> Self {
        let served = resolved.origin.proxy_served();
        let resolved_by = resolved
            .origin
            .group_member()
            .map(|(member, version)| (member.to_string(), version));
        Self {
            asset: resolved.asset,
            served,
            resolved_by,
            repository: resolved.repository,
        }
    }
}

/// Explicit outcome of writing content into the CAS store.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WrittenContent {
    pub digest: ContentDigest,
    pub length: u64,
}

/// Read/write catalog pair from `AppState`.
pub(crate) type TheCatalog<'a> = (&'a Arc<dyn CatalogReader>, &'a Arc<dyn CatalogWriter>);

/// Returns the catalog reader and writer, or `Unavailable` if not mounted.
pub(crate) fn the_catalog(state: &AppState) -> Result<TheCatalog<'_>, ResolutionError> {
    let reader = state
        .catalog_reader
        .as_ref()
        .ok_or(ResolutionError::Unavailable)?;
    let writer = state
        .catalog_writer
        .as_ref()
        .ok_or(ResolutionError::Unavailable)?;
    Ok((reader, writer))
}

/// Returns the CAS blob store, or `Unavailable` if not mounted.
pub(crate) fn the_content_store(state: &AppState) -> Result<&Arc<dyn BlobStore>, ResolutionError> {
    state
        .content_store
        .as_ref()
        .ok_or(ResolutionError::Unavailable)
}

/// Authenticates a Bearer token from HTTP headers into a [`VerifiedContext`].
pub(crate) async fn the_context(
    state: &AppState,
    headers: &HeaderMap,
) -> Result<VerifiedContext, ResolutionError> {
    let token = bearer_token(headers).ok_or(ResolutionError::Unauthorized)?;
    verify_credential_context(state, &token).await
}

/// Verifies a raw credential string into a [`VerifiedContext`].
pub(crate) async fn verify_credential_context(
    state: &AppState,
    credential: &str,
) -> Result<VerifiedContext, ResolutionError> {
    let principal = match verify_principal(
        state.authenticator.as_ref(),
        &Credentials::bearer(credential),
    )
    .await
    {
        Ok(principal) => principal,
        Err(hodei_authz::AuthenticationError::ProviderUnavailable(_)) => {
            return Err(ResolutionError::Unavailable);
        }
        Err(_) => return Err(ResolutionError::Unauthorized),
    };
    Ok(VerifiedContext::from_principal(principal))
}

/// Resolves a repository in the caller's verified account, checking format,
/// release mode, and digest scope.
pub(crate) async fn the_repository_in(
    state: &AppState,
    context: &VerifiedContext,
    repository: &str,
    served: &[RepositoryFormat],
) -> Result<RepositoryDescriptor, ResolutionError> {
    the_repository_of(state, context.account().as_str(), repository, served).await
}

/// [`the_repository_in`] for an account that is known by its name: the
/// capability URLs carry a signed account, not a verified principal.
pub(crate) async fn the_repository_of(
    state: &AppState,
    account: &str,
    repository: &str,
    served: &[RepositoryFormat],
) -> Result<RepositoryDescriptor, ResolutionError> {
    let (reader, _) = the_catalog(state)?;
    let descriptor = match reader.repository(account, repository).await {
        Ok(descriptor) => descriptor,
        Err(CatalogError::Missing { .. }) | Err(CatalogError::Denied { .. }) => {
            return Err(ResolutionError::NotFound);
        }
        Err(_) => return Err(ResolutionError::Unavailable),
    };
    let served_format = served.contains(&descriptor.format);
    if !served_format || !descriptor.mode.is_served_by_this_release() {
        return Err(ResolutionError::NotFound);
    }
    if descriptor.config.digest_scope != DigestScope::Global {
        return Err(ResolutionError::NotImplemented(
            "this service serves the content of a repository only in the global scope",
        ));
    }
    Ok(descriptor)
}

/// Evaluates Cedar authorization for `action` on `repository`, returning an
/// explicit [`PolicyDecision`] on `Permit` and `Forbidden` (403) on `Deny`.
///
/// A `Deny` decision never degrades to `NotFound` (404).
pub(crate) fn authorize_repository(
    authorize_resource: &crate::authorization::AuthorizeResourceUseCase,
    context: &VerifiedContext,
    action: ActionId,
    repository: &RepositoryDescriptor,
) -> Result<PolicyDecision, ResolutionError> {
    // The trusted namespace and tags travel with the request so ABAC
    // policies can read them; a scope that cannot be built is Indeterminate.
    let outcome = authorize_resource
        .execute_repository(context.clone(), action.clone(), repository)
        .map_err(|_| ResolutionError::Internal)?;
    match &outcome {
        AuthorizationOutcome::Permit => Ok(PolicyDecision {
            action,
            outcome,
            repository_revision: repository.config.version,
        }),
        AuthorizationOutcome::Deny(_) => Err(ResolutionError::Forbidden),
        AuthorizationOutcome::Indeterminate(_) => Err(ResolutionError::Internal),
    }
}

/// Evaluates Cedar authorization for `action` on `repository`.
pub(crate) fn the_decision(
    state: &AppState,
    context: &VerifiedContext,
    action: ActionId,
    repository: &RepositoryDescriptor,
) -> Result<(), ResolutionError> {
    authorize_repository(&state.authorize_resource, context, action, repository).map(|_| ())
}

/// Maps a trust admission refusal into a [`ResolutionError`].
pub(crate) fn the_admission_error(admission: crate::trust::Admission) -> ResolutionError {
    match admission {
        crate::trust::Admission::Hidden => ResolutionError::NotFound,
        crate::trust::Admission::Unavailable => ResolutionError::Unavailable,
    }
}

/// The records of a listing that the channel of the repository admits.
///
/// A listing or a metadata document exposes the digest, the size and the
/// existence of what it names. In the trusted channel a digest without a
/// concession is hidden as if it did not exist, so it cannot appear in a
/// listing either: the records the channel does not admit are dropped.
pub(crate) async fn the_admitted(
    state: &AppState,
    account: &str,
    repository: &RepositoryDescriptor,
    records: Vec<AssetRecord>,
) -> Result<Vec<AssetRecord>, ResolutionError> {
    let mut admitted = Vec::with_capacity(records.len());
    for record in records {
        match crate::trust::admit(state, account, repository, &record.digest).await {
            Ok(()) => admitted.push(record),
            Err(crate::trust::Admission::Hidden) => {}
            Err(other) => return Err(the_admission_error(other)),
        }
    }
    Ok(admitted)
}

/// Looks up the current asset record at `asset_path` in `repository`.
pub(crate) async fn the_current_asset(
    state: &AppState,
    context: &VerifiedContext,
    repository: &str,
    asset_path: &str,
) -> Result<Option<AssetRecord>, ResolutionError> {
    the_current_asset_in(state, context.account().as_str(), repository, asset_path).await
}

/// [`the_current_asset`] for an account that is known by its name: the
/// capability URLs carry a signed account, not a verified principal.
pub(crate) async fn the_current_asset_in(
    state: &AppState,
    account: &str,
    repository: &str,
    asset_path: &str,
) -> Result<Option<AssetRecord>, ResolutionError> {
    let (reader, _) = the_catalog(state)?;
    match reader.asset(account, repository, asset_path).await {
        Ok(asset) => Ok(Some(asset)),
        Err(CatalogError::Missing { .. }) => Ok(None),
        Err(_) => Err(ResolutionError::Unavailable),
    }
}

/// Extracts the namespace reservation policy from a repository configuration.
pub(crate) fn the_namespace_policy(
    config: &hodei_catalog::RepositoryConfig,
) -> Result<Option<hodei_catalog::NamespacePolicy>, ResolutionError> {
    hodei_catalog::NamespacePolicy::of(config).map_err(|error| {
        tracing::warn!(error = %error, "the namespace policy of a repository cannot be read");
        ResolutionError::Unavailable
    })
}

/// Extracts configured upstream identifiers for reservation diagnostics.
pub(crate) fn the_upstream_names(config: &hodei_catalog::RepositoryConfig) -> Vec<String> {
    hodei_catalog::UpstreamConfig::of(config)
        .ok()
        .flatten()
        .map(|upstream| vec![upstream.id])
        .unwrap_or_default()
}

/// Formats a deterministic explanation when a reserved namespace blocks proxy egress.
pub(crate) fn the_reservation_explanation(
    judgement: &hodei_catalog::Judgement,
    sources: &[String],
) -> String {
    let hodei_catalog::Judgement::Reserved { matched, alias_of } = judgement else {
        return "the path is not under a reserved namespace".to_string();
    };
    let mut text = format!("the namespace {matched} is reserved and is never served from ");
    match sources {
        [] => text.push_str("its upstream"),
        [one] => text.push_str(&format!("the public upstream {one}")),
        many => {
            let names = many.join(", ");
            text.push_str(&format!("the public upstreams {names}"));
        }
    }
    if let Some(alias) = alias_of {
        text.push_str(&format!(
            " (the request names it as {alias}, which normalizes to the same namespace)"
        ));
    }
    text
}

/// Resolves an asset path through a proxy repository.
pub(crate) async fn the_proxy_asset(
    state: &AppState,
    context: &VerifiedContext,
    repository: &RepositoryDescriptor,
    asset_path: &str,
    correlation: &str,
) -> Result<ProxyServed, ResolutionError> {
    the_proxy_asset_at(
        state,
        context,
        repository,
        asset_path,
        None,
        None,
        correlation,
    )
    .await
}

/// Resolves an asset path through a proxy repository with an explicit upstream URL
/// and `Accept` header.
pub(crate) async fn the_proxy_asset_at(
    state: &AppState,
    context: &VerifiedContext,
    repository: &RepositoryDescriptor,
    asset_path: &str,
    url: Option<Url>,
    accept: Option<&str>,
    correlation: &str,
) -> Result<ProxyServed, ResolutionError> {
    the_proxy_asset_as(
        state,
        context.account().as_str(),
        context.principal().subject().as_str(),
        repository,
        asset_path,
        url,
        accept,
        correlation,
    )
    .await
}

/// Resolves a proxy asset against an expected digest, refreshing the cache when needed.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn the_proxy_asset_verified(
    state: &AppState,
    context: &VerifiedContext,
    repository: &RepositoryDescriptor,
    asset_path: &str,
    expect_digest: Option<&str>,
    force_fetch: bool,
    correlation: &str,
) -> Result<ProxyServed, ResolutionError> {
    the_proxy_asset_as_verified(
        state,
        context.account().as_str(),
        context.principal().subject().as_str(),
        repository,
        asset_path,
        None,
        None,
        expect_digest,
        force_fetch,
        correlation,
    )
    .await
}

/// [`the_proxy_asset_at`] for a caller known by account and actor names.
///
/// The proxy needs nothing else of the principal: the account scopes the
/// catalog and the cache, and the actor is the name on the receipt. A
/// capability URL carries exactly those two, signed.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn the_proxy_asset_as(
    state: &AppState,
    account: &str,
    actor: &str,
    repository: &RepositoryDescriptor,
    asset_path: &str,
    url: Option<Url>,
    accept: Option<&str>,
    correlation: &str,
) -> Result<ProxyServed, ResolutionError> {
    the_proxy_asset_as_verified(
        state,
        account,
        actor,
        repository,
        asset_path,
        url,
        accept,
        None,
        false,
        correlation,
    )
    .await
}

/// Resolves an asset while enforcing an expected digest and optional refresh.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn the_proxy_asset_as_verified(
    state: &AppState,
    account: &str,
    actor: &str,
    repository: &RepositoryDescriptor,
    asset_path: &str,
    url: Option<Url>,
    accept: Option<&str>,
    expect_digest: Option<&str>,
    force_fetch: bool,
    correlation: &str,
) -> Result<ProxyServed, ResolutionError> {
    use hodei_catalog::proxy_cache::{CacheDecision, CacheEntry, Context, decide, stale_allowed};

    use crate::proxy::cache::PathKey;

    if let Some(policy) = the_namespace_policy(&repository.config)? {
        let judgement = policy.judge(repository.format, asset_path);
        if judgement.is_reserved() {
            tracing::warn!(
                target: "hodei_artifacts::proxy",
                repository = %repository.repo_key,
                path = asset_path,
                "a reserved namespace is not served from the proxy upstream"
            );
            return Err(ResolutionError::ReservedNamespace(
                the_reservation_explanation(&judgement, &the_upstream_names(&repository.config)),
            ));
        }
    }

    let plane = state
        .proxy_plane
        .as_ref()
        .ok_or(ResolutionError::NotImplemented(
            "this service has no egress for remote proxies",
        ))?;
    if repository.format == RepositoryFormat::Maven2
        && !crate::handlers::maven::admits_path(repository, asset_path)?
    {
        return Err(ResolutionError::NotFound);
    }
    let store = the_content_store(state)?;
    let current = the_current_asset_in(state, account, &repository.repo_key, asset_path).await?;
    let digest_mismatch = expect_digest.is_some_and(|expected| {
        current
            .as_ref()
            .is_some_and(|asset| asset.digest.value != expected)
    });

    let upstream = match hodei_catalog::UpstreamConfig::of(&repository.config) {
        Ok(Some(upstream)) => upstream,
        _ => {
            return match current {
                Some(asset) if !digest_mismatch => Ok(ProxyServed::new(asset, CacheStatus::Hit)),
                // A configuration error and a digest the cache cannot
                // vouch for: integrity verdicts, never an outage.
                Some(_) => Err(ResolutionError::Untrustworthy(
                    "the cached content does not match the expected digest",
                )),
                None => Err(ResolutionError::Untrustworthy(
                    "the proxy is not configured",
                )),
            };
        }
    };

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
    let config_version = repository.config.version;
    let decision_context = Context {
        format: repository.format,
        policy: &upstream.cache,
        asset_path,
        upstream_id: &upstream.id,
        in_scope: upstream.in_scope(asset_path),
        config_version,
        offline: upstream.cache.offline || plane.is_offline(),
        now: chrono::Utc::now(),
        kind: None,
    };
    let decision = decide(&decision_context, entry.as_ref());
    tracing::debug!(
        target: "hodei_artifacts::proxy",
        repository = %repository.repo_key,
        path = asset_path,
        decision = ?std::mem::discriminant(&decision),
        "the proxy decided what to do with the path"
    );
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

    let known = match decision {
        CacheDecision::OutOfScope => return Err(ResolutionError::NotFound),
        CacheDecision::Fresh => {
            if !digest_mismatch && !force_fetch {
                plane.metrics.record_hit();
                let asset = current.ok_or(ResolutionError::Internal)?;
                return Ok(ProxyServed::new(asset, CacheStatus::Hit));
            }
            None
        }
        CacheDecision::OfflineServe => {
            let asset = current.ok_or(ResolutionError::Internal)?;
            if digest_mismatch {
                plane.metrics.record_offline_miss();
                // The copy is corrupt: an integrity failure, not an
                // outage. Whoever composes across origins must not treat
                // it as "this member does not have it".
                return Err(ResolutionError::Untrustworthy(
                    "the cached content does not match the expected digest",
                ));
            }
            // The copy is checked before it is served -- ONCE, by whoever
            // consumes it: the strict read verifies digest and length
            // before its first byte where the serving goes through it,
            // the content store's verifying read checks the digest where
            // the dialect serves its own bytes, and a metadata consumer
            // that vouches the digests of others re-verifies each object
            // it names. Hashing the blob here too would verify the
            // served ones twice.
            plane.metrics.record_offline_hit();
            return Ok(ProxyServed {
                provenance: confirmed(entry.as_ref()),
                ..ProxyServed::new(asset, CacheStatus::Offline)
            });
        }
        CacheDecision::OfflineMiss => {
            plane.metrics.record_offline_miss();
            return Err(ResolutionError::Offline(
                "the proxy is offline and does not hold a verified copy of that content",
            ));
        }
        CacheDecision::Quarantined if digest_mismatch || force_fetch => None,
        CacheDecision::Quarantined => {
            plane.metrics.record_quarantined();
            // The refusal of the admission pipeline is a security verdict,
            // not an outage: it stops whoever composes across origins.
            return Err(ResolutionError::Untrustworthy(
                "the upstream content is withheld pending review",
            ));
        }
        CacheDecision::Fetch => None,
        CacheDecision::Revalidate(_) if digest_mismatch || force_fetch => None,
        CacheDecision::Revalidate(known) => Some(known),
    };

    let key = PathKey::of(account, &repository.repo_key, asset_path);
    if current.is_none()
        && plane
            .negatives
            .contains(&key, config_version, std::time::Instant::now())
    {
        plane.metrics.record_negative_hit();
        return Err(ResolutionError::NotFound);
    }

    let (_, writer) = the_catalog(state)?;
    let overwrite = current.is_some();
    let flight = plane
        .flights
        .run((key.clone(), config_version), || {
            fetch_and_publish(
                plane,
                store.as_ref(),
                writer.as_ref(),
                &upstream,
                repository,
                asset_path,
                account,
                actor,
                correlation,
                known.as_ref(),
                overwrite,
                url,
                accept,
                expect_digest,
            )
        })
        .await;
    if flight.is_followed() {
        plane.metrics.record_coalesced();
    }

    use crate::proxy::resolution::Outcome;
    let status = match flight.into_inner() {
        Ok(Outcome::Stored(_)) if known.is_none() => {
            plane.metrics.record_miss();
            plane.negatives.forget(&key);
            CacheStatus::Miss
        }
        Ok(Outcome::Stored(_)) => {
            plane.metrics.record_refreshed();
            CacheStatus::Refreshed
        }
        Ok(Outcome::Unchanged(_)) => {
            plane.metrics.record_revalidated();
            CacheStatus::Revalidated
        }
        Ok(Outcome::Quarantined(receipt)) => {
            plane.metrics.record_quarantined();
            tracing::warn!(
                target: "hodei_artifacts::proxy",
                repository = %repository.repo_key,
                path = asset_path,
                receipt = %receipt.id,
                "the upstream offered other bytes for immutable content: withheld"
            );
            return Err(ResolutionError::Untrustworthy(
                "the upstream content is withheld pending review",
            ));
        }
        Err(failure) => {
            if failure == crate::proxy::cache::ProxyFailure::NotFound && current.is_none() {
                plane.negatives.remember(
                    &key,
                    config_version,
                    std::time::Duration::from_secs(upstream.cache.negative_secs),
                    std::time::Instant::now(),
                );
            }
            if failure.is_upstream_error()
                && !digest_mismatch
                && let Some(asset) = current
                && entry
                    .as_ref()
                    .is_some_and(|entry| stale_allowed(&decision_context, entry))
            {
                plane.metrics.record_stale();
                tracing::warn!(
                    target: "hodei_artifacts::proxy",
                    repository = %repository.repo_key,
                    path = asset_path,
                    error = %failure,
                    "the upstream failed: serving the stale content"
                );
                return Ok(ProxyServed {
                    provenance: confirmed(entry.as_ref()),
                    ..ProxyServed::new(asset, CacheStatus::Stale)
                });
            }
            return Err(the_proxy_error(&failure));
        }
    };

    let asset = the_current_asset_in(state, account, &repository.repo_key, asset_path)
        .await?
        .ok_or(ResolutionError::Unavailable)?;
    if expect_digest.is_some_and(|expected| asset.digest.value != expected) {
        return Err(ResolutionError::Untrustworthy(
            "the resolved content does not match the expected digest",
        ));
    }
    Ok(ProxyServed::new(asset, status))
}

#[allow(clippy::too_many_arguments)]
async fn fetch_and_publish(
    plane: &crate::proxy::ProxyPlane,
    store: &dyn BlobStore,
    writer: &dyn CatalogWriter,
    upstream: &hodei_catalog::UpstreamConfig,
    repository: &RepositoryDescriptor,
    asset_path: &str,
    account: &str,
    actor: &str,
    correlation: &str,
    known: Option<&hodei_catalog::proxy_cache::Known>,
    overwrite: bool,
    url: Option<Url>,
    accept: Option<&str>,
    expect_digest: Option<&str>,
) -> crate::proxy::FlightResult {
    use crate::proxy::resolution::{self, Outcome};

    plane.metrics.record_upstream_request();
    let request = resolution::Resolution {
        account,
        repository: &repository.repo_key,
        asset_path,
        upstream,
        config_version: repository.config.version,
        actor,
        correlation_id: correlation,
        accept,
        authorization: None,
        expect_digest,
        digest_path_prefix: None,
    };
    let outcome = match url {
        Some(url) => {
            resolution::resolve_url(
                &plane.fetcher,
                store,
                plane.ledger.as_ref(),
                &request,
                known,
                url,
            )
            .await
        }
        None => {
            resolution::resolve(
                &plane.fetcher,
                store,
                plane.ledger.as_ref(),
                &request,
                known,
            )
            .await
        }
    }
    .map_err(|error| {
        tracing::warn!(
            target: "hodei_artifacts::proxy",
            repository = %repository.repo_key,
            error = %error,
            "the proxy could not resolve the content"
        );
        let failure = the_proxy_failure(error);
        if failure.is_upstream_error() {
            plane.metrics.record_upstream_error();
        }
        failure
    })?;

    if let Outcome::Stored(resolved) = &outcome {
        let publication = Publication {
            repository: repository.repo_key.clone(),
            asset_path: asset_path.to_string(),
            coordinates: PackageCoordinates {
                package_name: asset_path.to_string(),
                package_version: resolved.digest.value.clone(),
            },
            digest: resolved.digest.clone(),
            size_bytes: resolved.size_bytes,
            tags: Vec::new(),
            actor: actor.to_string(),
            correlation_id: correlation.to_string(),
            overwrite,
            precondition: None,
            subject: None,
        };
        match writer.publish(account, publication).await {
            Ok(_) => {}
            Err(CatalogError::Conflict { .. }) if !overwrite => {}
            Err(error) => {
                return Err(crate::proxy::cache::ProxyFailure::Local(the_local_failure(
                    &the_publication_error(&error),
                )));
            }
        }
    }
    Ok(outcome)
}

fn the_proxy_failure(
    error: crate::proxy::resolution::ResolveError,
) -> crate::proxy::cache::ProxyFailure {
    use crate::proxy::cache::ProxyFailure;
    use crate::proxy::fetch::FetchError;
    use crate::proxy::resolution::ResolveError;

    match error {
        ResolveError::Fetch(FetchError::NotFound) => ProxyFailure::NotFound,
        ResolveError::Fetch(FetchError::Busy) => ProxyFailure::Busy,
        ResolveError::Fetch(FetchError::Timeout) => ProxyFailure::Timeout,
        ResolveError::Fetch(FetchError::OutOfScope) => ProxyFailure::OutOfScope,
        ResolveError::Fetch(FetchError::Offline) => ProxyFailure::Offline,
        // The egress policy, a refused redirect and a malformed response
        // are integrity or security verdicts about the upstream: they
        // travel typed, never as an availability failure.
        ResolveError::Fetch(FetchError::Egress(_)) => {
            ProxyFailure::Untrustworthy("the egress policy does not allow that upstream")
        }
        ResolveError::Fetch(FetchError::Redirect(reason)) => ProxyFailure::Untrustworthy(reason),
        ResolveError::Fetch(FetchError::BadResponse(reason)) => ProxyFailure::Untrustworthy(reason),
        // A credential the upstream rejects is a configuration and trust
        // failure of THIS route: jumping to another member would resolve
        // from a less trusted origin because this one said no.
        ResolveError::Fetch(FetchError::Credential | FetchError::Unauthorized(_)) => {
            ProxyFailure::Untrustworthy("the upstream rejects the credential of this service")
        }
        ResolveError::Fetch(FetchError::ChecksumMismatch | FetchError::ChecksumMissing) => {
            ProxyFailure::Unverified
        }
        ResolveError::Fetch(FetchError::Truncated | FetchError::TooLarge) => {
            ProxyFailure::Incomplete
        }
        // Only network unreachability, rate-limiting (429) and 5xx server
        // errors are genuine availability/delivery failures. Every other HTTP
        // status (403 Forbidden, 407 Proxy Auth Required, unsolicited or
        // cross-origin 304, other 4xx/3xx) is an authorization or protocol
        // refusal and fails closed as Untrustworthy so a group never walks
        // past it to a less trusted member.
        //
        // Full FetchError::Status mapping (preceding fetch.rs handling keeps
        // 200 content, 401 Unauthorized, same-origin conditional 304,
        // 301/302/303/307/308 redirects, and 404/410 NotFound):
        // - 429 | 500..=599 -> UpstreamFailed (BadGateway, availability)
        // - 403 | 407       -> Untrustworthy (upstream refused the request)
        // - 304             -> Untrustworthy (unsolicited or cross-origin 304)
        // - other           -> Untrustworthy (fail closed on unexpected status)
        ResolveError::Fetch(FetchError::Unreachable | FetchError::Status(429 | 500..=599)) => {
            ProxyFailure::UpstreamFailed
        }
        ResolveError::Fetch(FetchError::Status(403 | 407)) => {
            ProxyFailure::Untrustworthy("the upstream refused the request")
        }
        ResolveError::Fetch(FetchError::Status(304)) => {
            ProxyFailure::Untrustworthy("the upstream answered an unsolicited 304")
        }
        ResolveError::Fetch(FetchError::Status(_)) => ProxyFailure::Untrustworthy(
            "the upstream refused the request with an unexpected status",
        ),
        ResolveError::Blob(error) => {
            ProxyFailure::Local(the_local_failure(&the_blob_error(&error)))
        }
        ResolveError::Ledger(error) => {
            ProxyFailure::Local(the_local_failure(&the_publication_error(&error)))
        }
    }
}

fn the_local_failure(error: &ResolutionError) -> crate::proxy::cache::LocalFailure {
    use crate::proxy::cache::LocalFailure;
    match error {
        ResolutionError::Unavailable => LocalFailure::Unavailable,
        ResolutionError::Conflict(_)
        | ResolutionError::PreconditionFailed
        | ResolutionError::Forbidden
        | ResolutionError::BadRequest(_) => LocalFailure::Rejected,
        _ => LocalFailure::Internal,
    }
}

fn the_proxy_error(failure: &crate::proxy::cache::ProxyFailure) -> ResolutionError {
    use crate::proxy::cache::{LocalFailure, ProxyFailure};
    match failure {
        ProxyFailure::NotFound | ProxyFailure::OutOfScope => ResolutionError::NotFound,
        ProxyFailure::Busy => ResolutionError::Unavailable,
        ProxyFailure::Timeout => ResolutionError::GatewayTimeout,
        // The egress policy is a security verdict: typed, never an
        // availability failure a composer could walk past.
        ProxyFailure::NotReachable => {
            ResolutionError::Untrustworthy("the upstream is not reachable from this service")
        }
        ProxyFailure::Unverified => {
            ResolutionError::Untrustworthy("the upstream content could not be verified")
        }
        ProxyFailure::Incomplete => {
            ResolutionError::Untrustworthy("the upstream content is incomplete or too large")
        }
        ProxyFailure::Untrustworthy(reason) => ResolutionError::Untrustworthy(reason),
        ProxyFailure::UpstreamFailed => ResolutionError::BadGateway("the upstream did not deliver"),
        ProxyFailure::Offline => ResolutionError::Offline(
            "the proxy is offline and does not hold a verified copy of that content",
        ),
        ProxyFailure::Local(LocalFailure::Unavailable) => ResolutionError::Unavailable,
        ProxyFailure::Local(LocalFailure::Internal) => ResolutionError::Internal,
        ProxyFailure::Local(LocalFailure::Rejected) => {
            ResolutionError::Conflict("the publication of the upstream content was rejected")
        }
    }
}

/// Resolves an asset path according to the repository mode (hosted, proxy, or group),
/// returning an explicit [`ResolvedAsset`].
pub(crate) async fn resolve_asset(
    state: &AppState,
    context: &VerifiedContext,
    repository: RepositoryDescriptor,
    asset_path: &str,
    correlation: &str,
) -> Result<ResolvedAsset, ResolutionError> {
    if repository.mode == RepositoryMode::Group {
        let version = repository.config.version;
        let resolution = crate::handlers::raw_group::the_group_asset(
            state,
            context,
            &repository,
            asset_path,
            correlation,
        )
        .await;
        crate::handlers::raw_group::record_resolution(
            state,
            context,
            &repository,
            asset_path,
            &resolution.trail_line(),
            resolution.outcome.is_ok(),
            correlation,
        );
        let won = resolution.outcome?;
        let digest = won.asset.digest.clone();
        Ok(ResolvedAsset {
            asset: won.asset,
            digest,
            origin: ResolutionOrigin::Group {
                member: won.member.repo_key.clone(),
                group_version: version,
                proxy: won.served,
            },
            repository: won.member,
        })
    } else if repository.mode == RepositoryMode::Proxy {
        let served = the_proxy_asset(state, context, &repository, asset_path, correlation).await?;
        let digest = served.asset.digest.clone();
        Ok(ResolvedAsset {
            asset: served.asset,
            digest,
            origin: ResolutionOrigin::Proxy {
                status: served.status,
                provenance: served.provenance,
            },
            repository,
        })
    } else {
        let asset = the_current_asset(state, context, &repository.repo_key, asset_path)
            .await?
            .ok_or(ResolutionError::NotFound)?;
        let digest = asset.digest.clone();
        Ok(ResolvedAsset {
            asset,
            digest,
            origin: ResolutionOrigin::Hosted,
            repository,
        })
    }
}

/// Resolves an asset path and returns the legacy [`Resolved`] view.
pub(crate) async fn the_resolved_asset(
    state: &AppState,
    context: &VerifiedContext,
    repository: RepositoryDescriptor,
    asset_path: &str,
    correlation: &str,
) -> Result<Resolved, ResolutionError> {
    resolve_asset(state, context, repository, asset_path, correlation)
        .await
        .map(Resolved::from)
}

// The seam of the verified read is the contract the serving lanes take
// (HSP-409 OCI, HSP-410 Raw, HSP-411 APM/HF converge on it). The
// service lanes 409 (OCI) and 410 (Raw) adopted it today: the OCI
// blobs and the raw GET and Range are served through this reader, and
// the compiler sees both callers. The remaining lanes adopt the same
// functions, not variants of them.
/// The largest content the verified read serves through the reserved
/// buffer of the small route (HSP-405): at or under it, the LST-01
/// verdict and the lease of the joint RAM pool; above it, the private
/// spool under the staging disk gate.
pub(crate) const THE_VERIFIED_SMALL_BYTES: u64 = 1024 * 1024;

/// The strict reader of the transfer seam (HSP-405).
///
/// Built per request over the content store and the data-plane budget:
/// strict is the only contract it carries, the gate draws the joint
/// budget (buffer from the RAM pool, spool from the staging disk gate)
/// and no authorization state travels inside -- the trust and the Cedar
/// verdicts were taken by the caller **before** the first byte is read,
/// and nothing here caches or extends them.
pub(crate) fn the_verified_reader(
    state: &AppState,
) -> Result<hodei_hub::verified_read::VerifiedReader, ResolutionError> {
    let gate: Arc<dyn hodei_hub::verified_read::VerifiedReadGate> =
        Arc::clone(&state.upload_budget) as _;
    the_verified_reader_of(
        Arc::clone(the_content_store(state)?),
        Some(gate),
        state.verified_spool_dir.clone(),
    )
}

/// The seam's reader over its ingredients, with the unwired-spool
/// verdict where it is testable: the strict read spools privately or
/// does not run -- an unwired spool place is the named refusal, never a
/// shared temp directory and never an unverified fallback.
pub(crate) fn the_verified_reader_of(
    store: Arc<dyn BlobStore>,
    gate: Option<Arc<dyn hodei_hub::verified_read::VerifiedReadGate>>,
    spool_dir: Option<std::path::PathBuf>,
) -> Result<hodei_hub::verified_read::VerifiedReader, ResolutionError> {
    let Some(spool_dir) = spool_dir else {
        return Err(ResolutionError::VerifiedSpoolUnwired);
    };
    Ok(hodei_hub::verified_read::VerifiedReader::strict(
        store,
        gate,
        spool_dir,
        THE_VERIFIED_SMALL_BYTES,
    ))
}

/// Translates a verified-read verdict into the seam's error, and no
/// further: the port keeps its own names, the HTTP adapter speaks in
/// statuses.
pub(crate) fn the_verified_error(
    error: &hodei_hub::verified_read::VerifiedReadError,
) -> ResolutionError {
    use hodei_hub::verified_read::VerifiedReadError as TheError;
    match error {
        TheError::Store(BlobError::NotFound) => ResolutionError::NotFound,
        TheError::Store(BlobError::Corrupted { .. })
        | TheError::Store(BlobError::DigestMismatch { .. }) => ResolutionError::Untrustworthy(
            "the stored object no longer matches the digest it is named by",
        ),
        // The source contradicted the length the read declared: the
        // verdict is about the content, never about the client's range --
        // a whole read with no interval asked is not an unsatisfiable
        // range, and whoever composes across origins must stop here.
        TheError::LengthContradiction { .. } => ResolutionError::Untrustworthy(
            "the source served a length that contradicts the one the content is named by",
        ),
        // A length verdict of the store is the range verdict: the
        // interval the client asked for does not exist in the content
        // the metadata names.
        TheError::Store(BlobError::LengthMismatch { found, .. }) => {
            ResolutionError::RangeNotSatisfiable(*found)
        }
        TheError::Store(_) => ResolutionError::Unavailable,
        // The explicit negatives: the content does not fit the declared
        // spool, or the gate is saturated. Never a degraded read; the
        // saturation keeps the budget's `Retry-After` hint whole.
        TheError::SpoolExceeds | TheError::BufferExceeds => ResolutionError::PayloadTooLarge,
        TheError::SpoolSaturated { retry_after_secs } => ResolutionError::SpoolSaturated {
            retry_after_secs: *retry_after_secs,
        },
        TheError::SpoolWrite(_) => ResolutionError::Unavailable,
        // The other contract is disabled at birth; no handler reaches it.
        TheError::TrustedStreamingDisabled => ResolutionError::Internal,
    }
}

/// The verified content as a response body (HSP-405).
///
/// Every byte in the stream comes from **what was verified**: the small
/// route hands the verdict's own buffer out -- its reservation bound to
/// the frame, alive until the last owner of the bytes dies -- and the
/// large route reads the verified spool in bounded chunks from ONE
/// identity-proved descriptor. A serving failure after the headers
/// -- a vanished spool, a short read -- is an **aborted transfer**: the
/// stream ends in an error and the client sees a cut body, never a
/// padded one. The budget lease travels inside the body and dies with
/// it, at completion or at cancellation.
pub(crate) fn the_verified_body(content: hodei_hub::verified_read::VerifiedContent) -> Body {
    the_verified_window_body(content, None)
}

/// The window of the verified content as a response body: the interval a
/// strict range serves, carved from **what was verified** -- never from
/// the source again. `None` serves the whole.
pub(crate) fn the_verified_window_body(
    content: hodei_hub::verified_read::VerifiedContent,
    window: Option<(u64, u64)>,
) -> Body {
    use bytes::Bytes;
    use hodei_hub::verified_read::{VerifiedContent as TheContent, VerifiedSpool};
    let total = content.the_length();
    let (offset, length) = match window {
        None => (0, total),
        Some((offset, length)) => {
            debug_assert!(offset + length <= total, "the window was validated");
            (offset.min(total), length.min(total.saturating_sub(offset)))
        }
    };
    match content {
        TheContent::InMemory {
            mut bytes, lease, ..
        } => {
            // The window of the verdict's own buffer, one frame. The
            // lease travels INSIDE the frame: the bytes can outlive the
            // stream that emitted them -- a clone, a connection buffer
            // -- and the reservation dies only when the last owner of
            // the bytes dies, never before.
            bytes.drain(..offset as usize);
            bytes.truncate(length as usize);
            let frame = TheOwnedFrame {
                bytes,
                lease: Some(VerifiedLeaseHandle::of(lease)),
            };
            let stream = futures_util::stream::once(async move {
                Ok::<Bytes, std::io::Error>(Bytes::from_owner(frame))
            });
            Body::from_stream(stream)
        }
        TheContent::OnSpool(spool) => {
            // Bounded chunks of the verified spool, from the window's
            // origin to its end, one in flight, read from ONE descriptor
            // the serving opened by the private name and proved once
            // against the verification's identity: no per-fragment
            // reopening.
            //
            // Each frame carries its OWN reservation, for exactly its
            // bytes, reserved by the serving before it allocated and
            // attached to the returned Bytes: a frame can outlive the
            // serving that read it -- a clone, a connection buffer --
            // and several retained frames draw several reservations,
            // counted in bytes by the gate. The spool reservation
            // itself dies with the serving.
            let end = offset + length;
            let stream = futures_util::stream::try_unfold(
                TheSpoolWindow::Closed(spool, offset, end),
                move |state: TheSpoolWindow| async move {
                    match state {
                        TheSpoolWindow::Closed(spool, offset, end) => {
                            if offset >= end {
                                return Ok(None);
                            }
                            let mut serving = spool
                                .the_serving()
                                .await
                                .map_err(|error| std::io::Error::other(error.to_string()))?;
                            let wanted = VerifiedSpool::the_chunk_bytes().min(end - offset);
                            let bytes = serving
                                .the_interval(offset, wanted)
                                .await
                                .map_err(|error| std::io::Error::other(error.to_string()))?;
                            if bytes.is_empty() {
                                return Err(std::io::Error::other(
                                    "the verified spool ended before its verified length",
                                ));
                            }
                            let served = bytes.len() as u64;
                            Ok(Some((
                                bytes,
                                TheSpoolWindow::Open(serving, offset + served, end),
                            )))
                        }
                        TheSpoolWindow::Open(mut serving, offset, end) => {
                            if offset >= end {
                                return Ok(None);
                            }
                            let wanted = VerifiedSpool::the_chunk_bytes().min(end - offset);
                            let bytes = serving
                                .the_interval(offset, wanted)
                                .await
                                .map_err(|error| std::io::Error::other(error.to_string()))?;
                            if bytes.is_empty() {
                                return Err(std::io::Error::other(
                                    "the verified spool ended before its verified length",
                                ));
                            }
                            let served = bytes.len() as u64;
                            Ok(Some((
                                bytes,
                                TheSpoolWindow::Open(serving, offset + served, end),
                            )))
                        }
                    }
                },
            );
            Body::from_stream(stream)
        }
    }
}

/// The verified blocks of a serving: the whole content or a window of
/// it.
///
/// The blocks come from the per-fragment route: each one is verified
/// WHOLE against the sealed table before it is handed out, and the
/// frames keep their global memory reservation through the last Bytes owner.
/// Retained frames may coexist with a reserved successor and native transport;
/// the per-request block bound is not a one-block global memory promise.
/// There is no content-proportional spool or disk.
pub(crate) enum TheVerifiedBlocks {
    /// The whole content, block by block.
    Whole(hodei_hub::verified_manifest::VerifiedBlockStream),
    /// A window of the content, block by block.
    Window(hodei_hub::verified_manifest::VerifiedWindowStream),
}

impl TheVerifiedBlocks {
    /// The next verified chunk of the serving, or `None` when it is
    /// over.
    async fn the_next(
        &mut self,
    ) -> Result<Option<bytes::Bytes>, hodei_hub::integrity_manifest::IntegrityManifestError> {
        match self {
            Self::Whole(stream) => stream.the_next_block().await,
            Self::Window(stream) => stream.the_next_chunk().await,
        }
    }
}

/// The body of a serving that comes from verified blocks.
///
/// Every frame of the stream is a block that was verified before it
/// left the route, and the frames are the only bytes the client sees.
/// A block that does not check ends the transfer with an error: the
/// client sees a cut body, never a padded one, and never a byte of the
/// block that failed.
pub(crate) fn the_verified_blocks_body(blocks: TheVerifiedBlocks) -> Body {
    use bytes::Bytes;
    let stream = futures_util::stream::unfold(blocks, |mut blocks| async move {
        match blocks.the_next().await {
            Ok(Some(chunk)) => Some((Ok::<Bytes, std::io::Error>(chunk), blocks)),
            Ok(None) => None,
            Err(error) => Some((Err(std::io::Error::other(error.to_string())), blocks)),
        }
    });
    Body::from_stream(stream)
}

/// The serving state of one spool window: the spool until its ONE
/// descriptor is opened, and the descriptor from then on -- whatever
/// the exit, the dropped state takes the private file and the spool
/// reservation with it; each emitted frame carries its own reservation
/// until its last owner dies.
enum TheSpoolWindow {
    /// The verified spool, not yet opened for serving.
    Closed(hodei_hub::verified_read::VerifiedSpool, u64, u64),
    /// The descriptor is open; the chunks flow from it.
    Open(hodei_hub::verified_read::VerifiedSpoolServing, u64, u64),
}

/// The owner of one response frame: the verified bytes and the
/// reservation that names them, dying together -- with the LAST owner
/// of the bytes, however many clones the connection takes and however
/// long the frame outlives the stream that emitted it.
struct TheOwnedFrame {
    bytes: Vec<u8>,
    /// Held for its RAII -- the reservation dies when the last clone of
    /// the frame dies -- and holds no readable facts.
    #[allow(dead_code)]
    lease: Option<VerifiedLeaseHandle>,
}

impl AsRef<[u8]> for TheOwnedFrame {
    fn as_ref(&self) -> &[u8] {
        &self.bytes
    }
}

/// Verifies a CAS object without allocating its entire contents.
pub(crate) async fn verify_sha256_in_chunks(
    store: &dyn BlobStore,
    digest: &ContentDigest,
    expected_size: u64,
) -> Result<(), BlobError> {
    const CHUNK_SIZE: u64 = 1024 * 1024;
    if !store.exists(digest).await? {
        return Err(BlobError::NotFound);
    }
    let size = store.length(digest).await?;
    if size != expected_size {
        return Err(BlobError::LengthMismatch {
            expected: expected_size,
            found: size,
        });
    }
    let mut hasher = Sha256::new();
    let mut offset = 0;
    while offset < size {
        let length = (size - offset).min(CHUNK_SIZE);
        let chunk = store.read_range(digest, offset, length).await?;
        if chunk.len() as u64 != length {
            return Err(BlobError::LengthMismatch {
                expected: length,
                found: chunk.len() as u64,
            });
        }
        hasher.update(&chunk);
        offset += length;
    }
    let found = ContentDigest::sha256(hex_of(&hasher.finalize()));
    if &found != digest {
        return Err(BlobError::Corrupted {
            expected: digest.clone(),
            found,
        });
    }
    Ok(())
}

/// Streams a request body into the CAS blob store while enforcing size limits,
/// account quotas, declared digests, and immutability rules.
pub(crate) async fn write_content(
    state: &AppState,
    account: &str,
    body: Body,
    declared: Option<ContentDigest>,
    refuse_replacement: Option<&ContentDigest>,
) -> Result<WrittenContent, ResolutionError> {
    let store = the_content_store(state)?;
    let written = write_the_stream(
        store.as_ref(),
        &state.quota,
        account,
        body,
        declared,
        refuse_replacement,
        state.max_body_size,
    )
    .await?;
    // The per-fragment evidence of the published content: sealed and
    // registered when the deployment opted in. The seal reads the
    // content once, after the publication committed, and the
    // registration is the anchor the reads will check the evidence
    // against.
    seal_the_evidence(state, store.as_ref(), &written.digest, written.length).await;
    Ok(written)
}

/// Seals the per-fragment evidence of a published content and
/// registers it in the authority.
///
/// The evidence is written only after the seal's verdicts -- the full
/// SHA-256 and the length -- and the registration is the last word
/// (HSP-501): the table is published under its immutable hash name
/// before the anchor that names it, so a seal that cannot be
/// registered leaves a first publication with no evidence -- its
/// reads take the strict route -- and a reseal leaves the previous
/// evidence standing and readable.
///
/// A failure here never unpublishes anything: the content is
/// published, and the strict route is the conservative answer for a
/// content without evidence. The failure is recorded, never swallowed.
async fn seal_the_evidence(
    state: &AppState,
    store: &dyn BlobStore,
    digest: &ContentDigest,
    length: u64,
) {
    let route = state.manifest_route;
    if !route.enabled || length < route.min_bytes {
        return;
    }
    let Some(authority) = state.manifest_authority.as_ref() else {
        return;
    };
    match hodei_hub::integrity_manifest::seal_registered(
        store,
        authority.as_ref(),
        digest,
        length,
        route.block_bytes,
    )
    .await
    {
        Ok(manifest) => {
            tracing::info!(
                digest = %digest.value,
                length,
                blocks = manifest.block_hashes.len(),
                block_bytes = route.block_bytes,
                "the per-fragment evidence of the published content is sealed and registered"
            );
        }
        Err(error) => {
            tracing::warn!(
                digest = %digest.value,
                length,
                %error,
                "the per-fragment evidence of the published content could not be sealed: \
                 any previous evidence keeps serving its reads, and content without \
                 evidence keeps the strict route"
            );
        }
    }
}

/// The write itself, store against store: the piece [`write_content`]
/// runs for every upload, with the store and the quota ledger it was
/// wired with. It is the seam the write-route witnesses read offline
/// (HSP-414 AC4): a store, a quota ledger, and the body -- no AppState.
pub(crate) async fn write_the_stream(
    store: &dyn BlobStore,
    quota: &crate::quota::QuotaGate,
    account: &str,
    body: Body,
    declared: Option<ContentDigest>,
    refuse_replacement: Option<&ContentDigest>,
    max_body_size: usize,
) -> Result<WrittenContent, ResolutionError> {
    let mut ticket = quota
        .begin(account, None)
        .await
        .map_err(the_quota_admission)?;
    // The write strategy's strongest precondition travels here (HSP-412):
    // a DECLARED digest is known before any byte moves, so the store may
    // open its upload straight on the CAS key -- the direct multipart
    // route -- wherever its capability matrix accredits every
    // precondition. Undeclared content keeps the ordinary session: the
    // route stays with the store, and the commit validates the digest
    // exactly as always.
    let mut session = match &declared {
        Some(expected) => store
            .begin_declared(expected)
            .await
            .map_err(|error| the_blob_error(&error))?,
        None => store
            .begin()
            .await
            .map_err(|error| the_blob_error(&error))?,
    };
    // THE SINGLE OWNER (HSP-414 AC1): the session's own hasher is the
    // only SHA-256 this upload starts. Every byte this loop hands the
    // session is hashed exactly once, inside the session, and the
    // identity is read back from it -- no second walk of the bytes, no
    // second hasher in this function. `write_content` only ever opens
    // fresh sessions, so the session's digest covers every byte.
    let mut length: u64 = 0;
    let limit = max_body_size as u64;

    let mut stream = body.into_data_stream();
    while let Some(chunk) = stream.next().await {
        let chunk = chunk.map_err(|_| ResolutionError::BadRequest("the body could not be read"))?;
        length = length.saturating_add(chunk.len() as u64);
        if length > limit {
            let _ = session.abort().await;
            return Err(ResolutionError::PayloadTooLarge);
        }
        if let Err(admission) = ticket.admit(length).await {
            let _ = session.abort().await;
            return Err(the_quota_admission(admission));
        }
        session
            .append(&chunk)
            .await
            .map_err(|error| the_blob_error(&error))?;
    }

    let found = session.the_digest();
    if let Some(declared) = declared
        && declared != found
    {
        // The mismatch is named BEFORE any publication: the session dies
        // and no reference to the content is ever visible.
        let _ = session.abort().await;
        return Err(ResolutionError::BadRequest(
            "the content does not match the declared digest",
        ));
    }

    if let Some(current) = refuse_replacement
        && &found != current
    {
        let _ = session.abort().await;
        return Err(ResolutionError::Conflict(
            "the path already holds another content",
        ));
    }

    // HSP-507 unified protocol, as in every writer: whether the CAS
    // already held these bytes decides settle-vs-adopt -- never the
    // charge itself, which the digest receipt arbitrates.
    let already_had = match store.exists(&found).await {
        Ok(exists) => exists,
        Err(error) => {
            let _ = session.abort().await;
            return Err(the_blob_error(&error));
        }
    };
    // The durable intent is declared before the CAS commit, so a
    // crash between commit and settlement reconciles without a new
    // upload instead of stranding the charge.
    if let Err(admission) = ticket
        .declare_content(
            &found.value,
            length,
            if already_had {
                crate::quota::ContentTransition::Adopt
            } else {
                crate::quota::ContentTransition::Settle
            },
        )
        .await
    {
        let _ = session.abort().await;
        return Err(the_quota_admission(admission));
    }

    let digest = session
        .commit(CommitExpectation {
            digest: found.clone(),
            length,
        })
        .await
        .map_err(|error| the_blob_error(&error))?;
    // HSP-497 + HSP-507: settle by digest, not by an existence guess
    // taken before the commit -- concurrent writers and crash retries
    // reconcile to exactly one charge for the physical bytes. Bytes
    // the CAS already held are adopted instead: a legacy charge is
    // adopted at zero, never charged again for its missing receipt.
    if already_had {
        ticket
            .adopt_content(&digest.value, length)
            .await
            .map_err(the_quota_admission)?;
    } else {
        ticket
            .settle_content(&digest.value, length)
            .await
            .map_err(the_quota_admission)?;
    }
    crate::publication::reconcile_pending_content_best_effort_with(store, quota).await;
    Ok(WrittenContent { digest, length })
}

/// Streams a request body into the CAS blob store, returning `(digest, length)`.
pub(crate) async fn write_the_content(
    state: &AppState,
    account: &str,
    body: Body,
    declared: Option<ContentDigest>,
    refuse_replacement: Option<&ContentDigest>,
) -> Result<(ContentDigest, u64), ResolutionError> {
    let written = write_content(state, account, body, declared, refuse_replacement).await?;
    Ok((written.digest, written.length))
}

/// Maps the verdict of the quota into a [`ResolutionError`].
///
/// The refusal of the quota is the quota's own verdict (`413` or `429`).
/// An authority that cannot answer is something else: the deployment
/// does not know whether the account may store the bytes, and it says
/// so (`503`) instead of guessing.
pub(crate) fn the_quota_admission(admission: crate::quota::QuotaAdmission) -> ResolutionError {
    match admission {
        crate::quota::QuotaAdmission::Refused(refusal) => ResolutionError::Quota(refusal),
        crate::quota::QuotaAdmission::Unavailable(_) => ResolutionError::Unavailable,
    }
}

/// Maps a blob store error into a [`ResolutionError`].
pub(crate) fn the_blob_error(error: &BlobError) -> ResolutionError {
    match error {
        BlobError::NotFound => ResolutionError::NotFound,
        BlobError::Corrupted { .. }
        | BlobError::LengthMismatch { .. }
        | BlobError::DigestMismatch { .. }
        | BlobError::UnsupportedAlgorithm(_) => ResolutionError::Internal,
        BlobError::SessionClosed => ResolutionError::Internal,
        BlobError::Unavailable(_) => ResolutionError::Unavailable,
    }
}

/// Maps a catalog publication error into a [`ResolutionError`].
pub(crate) fn the_publication_error(error: &CatalogError) -> ResolutionError {
    match error {
        CatalogError::Missing { .. } => ResolutionError::NotFound,
        CatalogError::Denied { .. } => ResolutionError::Forbidden,
        CatalogError::Conflict { .. } => {
            ResolutionError::Conflict("the path already holds another content")
        }
        CatalogError::PreconditionFailed { .. } => ResolutionError::PreconditionFailed,
        CatalogError::InvalidRequest { .. } => {
            ResolutionError::BadRequest("the publication is not well formed")
        }
        CatalogError::ModeNotImplemented { .. } => ResolutionError::NotFound,
        CatalogError::SchemaMismatch { .. } | CatalogError::Corrupt { .. } => {
            ResolutionError::Internal
        }
        CatalogError::Unavailable { .. } => ResolutionError::Unavailable,
    }
}

/// Applies `ETag` and `X-Request-Id` headers to an HTTP response.
pub(crate) fn apply_common_headers(response: &mut Response, etag: &str, correlation: &str) {
    if let Ok(value) = HeaderValue::from_str(etag) {
        response.headers_mut().insert(header::ETAG, value);
    }
    if let Ok(value) = HeaderValue::from_str(correlation) {
        response
            .headers_mut()
            .insert(HeaderName::from_static(CORRELATION_HEADER), value);
    }
}

/// Applies proxy cache headers (`X-Hodei-Cache`, `X-Hodei-Upstream`, `X-Hodei-Confirmed-At`).
pub(crate) fn apply_cache_headers(
    response: &mut Response,
    served: &Option<(CacheStatus, Option<(String, String)>)>,
) {
    let Some((status, provenance)) = served else {
        return;
    };
    response.headers_mut().insert(
        header::HeaderName::from_static("x-hodei-cache"),
        HeaderValue::from_static(status.as_str()),
    );
    if let Some((upstream, confirmed_at)) = provenance {
        if let Ok(value) = HeaderValue::from_str(upstream) {
            response
                .headers_mut()
                .insert(header::HeaderName::from_static("x-hodei-upstream"), value);
        }
        if let Ok(value) = HeaderValue::from_str(confirmed_at) {
            response.headers_mut().insert(
                header::HeaderName::from_static("x-hodei-confirmed-at"),
                value,
            );
        }
    }
}

/// Applies group resolution headers (`X-Hodei-Resolved-From`, `X-Hodei-Group-Version`).
pub(crate) fn apply_group_headers(response: &mut Response, resolved_by: &Option<(String, u64)>) {
    let Some((member, version)) = resolved_by else {
        return;
    };
    if let Ok(value) = HeaderValue::from_str(member) {
        response
            .headers_mut()
            .insert(HeaderName::from_static("x-hodei-resolved-from"), value);
    }
    response.headers_mut().insert(
        HeaderName::from_static("x-hodei-group-version"),
        HeaderValue::from(*version),
    );
}

/// Applies both proxy cache headers and group resolution headers from a [`ResolutionOrigin`].
pub(crate) fn apply_origin_headers(response: &mut Response, origin: &ResolutionOrigin) {
    apply_cache_headers(response, &origin.proxy_served());
    let resolved_by = origin
        .group_member()
        .map(|(member, version)| (member.to_string(), version));
    apply_group_headers(response, &resolved_by);
}

/// Encodes bytes as lowercase hexadecimal.
pub(crate) fn hex_of(bytes: &[u8]) -> String {
    use std::fmt::Write;
    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        let _ = write!(out, "{byte:02x}");
    }
    out
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use async_trait::async_trait;
    use axum::http::StatusCode;
    use hodei_authz::{
        AccountId, AuthenticationError, AuthorizationOutcome, AuthorizationRequest, Credentials,
        DenyReason, IndeterminateReason, PrincipalAuthenticator, PrincipalClaims, PrincipalId,
        VerifiedContext, verify_principal,
    };
    use hodei_catalog::{
        DigestScope, RepositoryConfig, RepositoryDescriptor, RepositoryFormat, RepositoryMode,
    };
    use kernel::Hrn as CanonicalHrn;

    use super::authorize_repository;
    use super::{CacheStatus, ResolutionError, ResolutionOrigin, the_publication_error};
    use crate::authorization::{AuthorizeResourceUseCase, AuthorizerPort};

    struct RangeOnlyStore {
        length: u64,
        exists: bool,
        ranges: std::sync::atomic::AtomicUsize,
    }

    #[async_trait]
    impl super::BlobStore for RangeOnlyStore {
        async fn put(&self, _: &[u8]) -> Result<super::ContentDigest, super::BlobError> {
            unreachable!()
        }
        async fn get(&self, _: &super::ContentDigest) -> Result<Vec<u8>, super::BlobError> {
            panic!("whole-object read")
        }
        async fn exists(&self, _: &super::ContentDigest) -> Result<bool, super::BlobError> {
            Ok(self.exists)
        }
        async fn begin(
            &self,
        ) -> Result<Box<dyn hodei_hub::blob::BlobWriteSession>, super::BlobError> {
            unreachable!()
        }
        async fn get_with(
            &self,
            _: &super::ContentDigest,
            _: hodei_hub::blob::ReadPolicy,
        ) -> Result<Vec<u8>, super::BlobError> {
            panic!("whole-object read")
        }
        async fn length(&self, _: &super::ContentDigest) -> Result<u64, super::BlobError> {
            Ok(self.length)
        }
        async fn read_range(
            &self,
            _: &super::ContentDigest,
            _: u64,
            length: u64,
        ) -> Result<Vec<u8>, super::BlobError> {
            assert!(length <= 1024 * 1024);
            self.ranges
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            Ok(vec![7; length as usize])
        }
        async fn verify(&self, _: &super::ContentDigest) -> Result<(), super::BlobError> {
            panic!("whole-object verify")
        }
    }

    #[tokio::test]
    async fn hf_cas_verification_uses_bounded_ranges_and_checks_absence() {
        use sha2::{Digest, Sha256};
        let size = 3 * 1024 * 1024 + 17;
        let mut hasher = Sha256::new();
        for _ in 0..3 {
            hasher.update(vec![7; 1024 * 1024]);
        }
        hasher.update([7; 17]);
        let digest = super::ContentDigest::sha256(super::hex_of(&hasher.finalize()));
        let store = RangeOnlyStore {
            length: size,
            exists: true,
            ranges: std::sync::atomic::AtomicUsize::new(0),
        };
        super::verify_sha256_in_chunks(&store, &digest, size)
            .await
            .unwrap();
        assert_eq!(store.ranges.load(std::sync::atomic::Ordering::Relaxed), 4);
        assert!(
            super::verify_sha256_in_chunks(&store, &digest, size - 1)
                .await
                .is_err()
        );
        let incorrect = super::ContentDigest::sha256("0".repeat(64));
        assert!(matches!(
            super::verify_sha256_in_chunks(&store, &incorrect, size).await,
            Err(super::BlobError::Corrupted { .. })
        ));
        let missing = RangeOnlyStore {
            length: 0,
            exists: false,
            ranges: std::sync::atomic::AtomicUsize::new(0),
        };
        let empty = super::ContentDigest::sha256(super::hex_of(&Sha256::digest([])));
        assert!(matches!(
            super::verify_sha256_in_chunks(&missing, &empty, 0).await,
            Err(super::BlobError::NotFound)
        ));
    }

    struct PermitAuthorizer;
    impl AuthorizerPort for PermitAuthorizer {
        fn authorize(&self, _request: &AuthorizationRequest) -> AuthorizationOutcome {
            AuthorizationOutcome::Permit
        }
    }

    struct DenyAuthorizer;
    impl AuthorizerPort for DenyAuthorizer {
        fn authorize(&self, _request: &AuthorizationRequest) -> AuthorizationOutcome {
            AuthorizationOutcome::Deny(DenyReason::NoMatchingPolicy)
        }
    }

    struct IndeterminateAuthorizer;
    impl AuthorizerPort for IndeterminateAuthorizer {
        fn authorize(&self, _request: &AuthorizationRequest) -> AuthorizationOutcome {
            AuthorizationOutcome::Indeterminate(IndeterminateReason::EvaluationError)
        }
    }

    struct StaticAuth;
    #[async_trait]
    impl PrincipalAuthenticator for StaticAuth {
        async fn authenticate(
            &self,
            _credentials: &Credentials,
        ) -> Result<PrincipalClaims, AuthenticationError> {
            Ok(PrincipalClaims::new(
                PrincipalId::new("hrn:hodei:iam::acme:User/alice").unwrap(),
                AccountId::new("acme").unwrap(),
            ))
        }
    }

    async fn test_context() -> VerifiedContext {
        VerifiedContext::from_principal(
            verify_principal(&StaticAuth, &Credentials::bearer("token"))
                .await
                .unwrap(),
        )
    }

    fn test_repository() -> RepositoryDescriptor {
        let now = chrono::Utc::now();
        RepositoryDescriptor {
            repo_key: "npm-hosted".to_string(),
            account: "acme".to_string(),
            hrn: CanonicalHrn::from_string("hrn:hodei:artifacts:eu:acme:repository/npm-hosted")
                .unwrap(),
            format: RepositoryFormat::Npm,
            mode: RepositoryMode::Hosted,
            config: RepositoryConfig {
                version: 7,
                digest_scope: DigestScope::Global,
                config_settings: serde_json::json!({}),
            },
            created_at: now,
            updated_at: now,
        }
    }

    /// The use case of the decision over a fixed authorizer: the decision
    /// needs nothing of the application state but this.
    fn test_use_case(authorizer: Arc<dyn AuthorizerPort>) -> AuthorizeResourceUseCase {
        AuthorizeResourceUseCase::new(authorizer)
    }

    #[tokio::test]
    async fn permit_decision_carries_policy_revision_and_outcome() {
        let use_case = test_use_case(Arc::new(PermitAuthorizer));
        let context = test_context().await;
        let repository = test_repository();

        let decision = authorize_repository(
            &use_case,
            &context,
            crate::actions::download_asset(),
            &repository,
        )
        .expect("permit should succeed");

        assert_eq!(decision.outcome, AuthorizationOutcome::Permit);
        assert_eq!(decision.repository_revision, 7);
        assert_eq!(decision.action, crate::actions::download_asset());
    }

    #[tokio::test]
    async fn deny_decision_never_degrades_to_not_found() {
        let use_case = test_use_case(Arc::new(DenyAuthorizer));
        let context = test_context().await;
        let repository = test_repository();

        let error = authorize_repository(
            &use_case,
            &context,
            crate::actions::download_asset(),
            &repository,
        )
        .expect_err("deny must fail with Forbidden");

        assert!(matches!(error, ResolutionError::Forbidden));
        assert_eq!(error.the_verdict().0, StatusCode::FORBIDDEN);
    }

    #[tokio::test]
    async fn indeterminate_decision_never_degrades_to_not_found() {
        let use_case = test_use_case(Arc::new(IndeterminateAuthorizer));
        let context = test_context().await;
        let repository = test_repository();

        let error = authorize_repository(
            &use_case,
            &context,
            crate::actions::download_asset(),
            &repository,
        )
        .expect_err("indeterminate must fail with Internal");

        assert!(matches!(error, ResolutionError::Internal));
        assert_eq!(error.the_verdict().0, StatusCode::INTERNAL_SERVER_ERROR);
    }

    #[test]
    fn catalog_denied_never_degrades_to_not_found() {
        let error = the_publication_error(&hodei_catalog::CatalogError::Denied {
            action: "read",
            kind: "repository",
            key: "npm-hosted".to_string(),
            reason: "policy denied".to_string(),
        });
        assert!(matches!(error, ResolutionError::Forbidden));
        assert_eq!(error.the_verdict().0, StatusCode::FORBIDDEN);
    }

    #[test]
    fn resolution_origin_exposes_typed_proxy_and_group_details() {
        let hosted = ResolutionOrigin::Hosted;
        assert_eq!(hosted.proxy_served(), None);
        assert_eq!(hosted.group_member(), None);

        let proxy = ResolutionOrigin::Proxy {
            status: CacheStatus::Hit,
            provenance: None,
        };
        assert_eq!(proxy.proxy_served(), Some((CacheStatus::Hit, None)));
        assert_eq!(proxy.group_member(), None);

        let group = ResolutionOrigin::Group {
            member: "npm-proxy".to_string(),
            group_version: 3,
            proxy: Some((CacheStatus::Miss, None)),
        };
        assert_eq!(group.proxy_served(), Some((CacheStatus::Miss, None)));
        assert_eq!(group.group_member(), Some(("npm-proxy", 3)));
    }

    #[test]
    fn only_delivery_failures_become_bad_gateway_and_refusals_become_untrustworthy() {
        use super::{the_proxy_error, the_proxy_failure};
        use crate::proxy::fetch::FetchError;
        use crate::proxy::resolution::ResolveError;

        for error in [
            FetchError::Unreachable,
            FetchError::Status(429),
            FetchError::Status(500),
            FetchError::Status(502),
            FetchError::Status(503),
            FetchError::Status(599),
        ] {
            let mapped = the_proxy_error(&the_proxy_failure(ResolveError::Fetch(error)));
            assert!(
                matches!(mapped, ResolutionError::BadGateway(_)),
                "delivery failure should map to BadGateway, got {mapped:?}"
            );
        }

        for error in [
            FetchError::Status(403),
            FetchError::Status(407),
            FetchError::Status(304),
            FetchError::Status(400),
            FetchError::Status(418),
            FetchError::Credential,
            FetchError::Unauthorized("Bearer".to_string()),
        ] {
            let mapped = the_proxy_error(&the_proxy_failure(ResolveError::Fetch(error)));
            assert!(
                matches!(mapped, ResolutionError::Untrustworthy(_)),
                "authorization/protocol refusal must fail closed as Untrustworthy, got {mapped:?}"
            );
        }
    }

    /// The verified read of the transfer seam (HSP-405): the strict
    /// verdicts, the error translation and the body adapter, on the
    /// native store, with a counting double for bytes and operations.
    mod the_verified_read_seam {
        use std::sync::Arc;
        use std::sync::atomic::{AtomicU64, Ordering};
        use std::time::Duration;

        use axum::body::to_bytes;
        use hodei_hub::blob::{BlobError, BlobStore, FileBlobStore, ReadPolicy, ReadRequest};
        use hodei_hub::verified_read::{VerifiedReadError, VerifiedReader};
        use tempfile::TempDir;

        use super::super::{THE_VERIFIED_SMALL_BYTES, the_verified_body, the_verified_error};
        use crate::upload_budget::{
            BudgetProfile, DataPlaneLimits, UploadBudget, UploadBudgetLimits,
        };

        /// A deterministic pattern above the small limit: the spool
        /// route carries the verdict.
        fn the_large_content() -> Vec<u8> {
            (0u8..=255).cycle().take(2 * 1024 * 1024).collect()
        }

        /// A deterministic pattern under the small limit: the reserved
        /// buffer carries the verdict.
        fn the_small_content() -> Vec<u8> {
            (0u8..=255).cycle().take(4096).collect()
        }

        /// The joint budget of the tests: a pool that fits the traffic,
        /// a spool ceiling the tests pick, zero wait (fail closed at
        /// once), a finite `Retry-After`.
        // Spool-route tests pass a pool above the transport ceiling
        // (HSP-506): verification reserves it before the first chunk.
        fn the_budget(max_spool_bytes: usize, pool: usize) -> UploadBudget {
            UploadBudget::the_joint_budget(
                UploadBudgetLimits {
                    max_metadata_bytes: 1024 * 1024,
                    max_payload_bytes: 64 * 1024 * 1024,
                    max_in_flight_bytes: pool,
                    max_concurrent_uploads: 4,
                    acquire_timeout: Duration::ZERO,
                    retry_after_secs: 2,
                },
                DataPlaneLimits {
                    profile: BudgetProfile::Balanced,
                    max_concurrent_validations: 1,
                    max_multipart_sessions: 1,
                    max_multipart_bytes: 1024,
                    max_maintenance_transfers: 1,
                    max_maintenance_bytes: 512,
                    max_concurrent_per_account: 2,
                    max_spool_bytes,
                    replicas: 1,
                    per_replica_bytes: pool,
                },
            )
        }

        /// The counting double: a native file store that counts whole
        /// reads, range reads and session chunks. The verified body must
        /// never move it.
        struct CountingStore {
            inner: FileBlobStore,
            get_with_calls: AtomicU64,
            range_calls: AtomicU64,
            session_opens: AtomicU64,
            session_chunks: Arc<AtomicU64>,
        }

        impl CountingStore {
            fn over(inner: FileBlobStore) -> Arc<Self> {
                Arc::new(Self {
                    inner,
                    get_with_calls: AtomicU64::new(0),
                    range_calls: AtomicU64::new(0),
                    session_opens: AtomicU64::new(0),
                    session_chunks: Arc::new(AtomicU64::new(0)),
                })
            }

            fn the_snapshot(&self) -> (u64, u64, u64, u64) {
                (
                    self.get_with_calls.load(Ordering::SeqCst),
                    self.range_calls.load(Ordering::SeqCst),
                    self.session_opens.load(Ordering::SeqCst),
                    self.session_chunks.load(Ordering::SeqCst),
                )
            }

            /// How many times the store was asked for content at all:
            /// verification reads included, serving reads there are none.
            fn the_content_asks(&self) -> u64 {
                let (whole, ranges, opens, chunks) = self.the_snapshot();
                whole + ranges + opens + chunks
            }
        }

        #[async_trait::async_trait]
        impl BlobStore for CountingStore {
            async fn put(&self, bytes: &[u8]) -> Result<super::super::ContentDigest, BlobError> {
                self.inner.put(bytes).await
            }

            async fn get(
                &self,
                digest: &super::super::ContentDigest,
            ) -> Result<Vec<u8>, BlobError> {
                self.inner.get(digest).await
            }

            async fn exists(
                &self,
                digest: &super::super::ContentDigest,
            ) -> Result<bool, BlobError> {
                self.inner.exists(digest).await
            }

            async fn begin(&self) -> Result<Box<dyn hodei_hub::blob::BlobWriteSession>, BlobError> {
                self.inner.begin().await
            }

            async fn get_with(
                &self,
                digest: &super::super::ContentDigest,
                policy: ReadPolicy,
            ) -> Result<Vec<u8>, BlobError> {
                self.get_with_calls.fetch_add(1, Ordering::SeqCst);
                self.inner.get_with(digest, policy).await
            }

            async fn length(&self, digest: &super::super::ContentDigest) -> Result<u64, BlobError> {
                self.inner.length(digest).await
            }

            async fn read_range(
                &self,
                digest: &super::super::ContentDigest,
                offset: u64,
                length: u64,
            ) -> Result<Vec<u8>, BlobError> {
                self.range_calls.fetch_add(1, Ordering::SeqCst);
                self.inner.read_range(digest, offset, length).await
            }

            async fn open_read(
                &self,
                digest: &super::super::ContentDigest,
                request: ReadRequest,
            ) -> Result<Box<dyn hodei_hub::blob::BlobReadSession>, BlobError> {
                self.session_opens.fetch_add(1, Ordering::SeqCst);
                let inner = self.inner.open_read(digest, request).await?;
                Ok(Box::new(CountingSession {
                    inner,
                    chunks: Arc::clone(&self.session_chunks),
                }))
            }

            fn opens_read_sessions(&self) -> bool {
                self.inner.opens_read_sessions()
            }

            async fn verify(&self, digest: &super::super::ContentDigest) -> Result<(), BlobError> {
                self.inner.verify(digest).await
            }
        }

        /// The counting session: every served chunk is one ask more.
        struct CountingSession {
            inner: Box<dyn hodei_hub::blob::BlobReadSession>,
            chunks: Arc<AtomicU64>,
        }

        #[async_trait::async_trait]
        impl hodei_hub::blob::BlobReadSession for CountingSession {
            fn the_info(&self) -> &hodei_hub::blob::ReadSessionInfo {
                self.inner.the_info()
            }

            async fn next_chunk(&mut self) -> Result<Option<bytes::Bytes>, BlobError> {
                let chunk = self.inner.next_chunk().await?;
                if chunk.is_some() {
                    self.chunks.fetch_add(1, Ordering::SeqCst);
                }
                Ok(chunk)
            }

            fn bytes_read(&self) -> u64 {
                self.inner.bytes_read()
            }

            async fn close(&mut self) -> Result<(), BlobError> {
                self.inner.close().await
            }
        }

        /// The strict reader of the tests: counting store, joint budget,
        /// temporal spool.
        async fn the_reader(
            store: Arc<CountingStore>,
            budget: UploadBudget,
        ) -> (VerifiedReader, TempDir) {
            let spool = TempDir::new().expect("the spool directory");
            let gate: Arc<dyn hodei_hub::verified_read::VerifiedReadGate> = Arc::new(budget);
            let reader =
                VerifiedReader::strict(store, Some(gate), spool.path(), THE_VERIFIED_SMALL_BYTES);
            (reader, spool)
        }

        /// The store and its temporal directory: the directory stays
        /// alive while the tuple lives, the blob behind the store with it.
        async fn a_store_with(
            content: &[u8],
        ) -> (Arc<CountingStore>, TempDir, super::super::ContentDigest) {
            let directory = TempDir::new().expect("the temporal directory");
            let store = FileBlobStore::new(directory.path()).expect("the store");
            let digest = store.put(content).await.expect("the content is stored");
            (CountingStore::over(store), directory, digest)
        }

        /// A corruption of equal size behind the store's own path.
        fn the_same_size_mutation(store: &FileBlobStore, digest: &super::super::ContentDigest) {
            let path = store.the_path_of(digest);
            let mut bytes = std::fs::read(&path).expect("the stored blob");
            let mid = bytes.len() / 2;
            bytes[mid] ^= 0xff;
            std::fs::write(&path, &bytes).expect("the tampered blob");
        }

        #[tokio::test]
        async fn a_corrupted_large_object_is_untrustworthy_with_zero_bytes_served() {
            let content = the_large_content();
            let (store, _directory, digest) = a_store_with(&content).await;
            the_same_size_mutation(&store.inner, &digest);

            let (reader, spool) = the_reader(
                Arc::clone(&store),
                the_budget(8 * 1024 * 1024, 16 * 1024 * 1024),
            )
            .await;
            let answer = reader
                .the_range(&digest, Some(content.len() as u64), 1000, 5000)
                .await;
            let error = answer.expect_err("the corruption is a refusal");
            assert!(
                matches!(
                    the_verified_error(&error),
                    super::super::ResolutionError::Untrustworthy(_)
                ),
                "the corruption translates to Untrustworthy, got {:?}",
                the_verified_error(&error)
            );
            // The refusal never built a body: the client sees no bytes,
            // and the spool of the refused read is gone.
            drop(reader);
            let leftovers = std::fs::read_dir(spool.path())
                .expect("the spool directory")
                .count();
            assert_eq!(leftovers, 0, "a refused read leaves no private spool");
        }

        #[tokio::test]
        async fn a_healthy_range_serves_the_window_from_the_verified_spool() {
            let content = the_large_content();
            let (store, _directory, digest) = a_store_with(&content).await;
            let (reader, spool) =
                the_reader(store, the_budget(8 * 1024 * 1024, 16 * 1024 * 1024)).await;

            let content = reader
                .the_range(&digest, Some(content.len() as u64), 1000, 5000)
                .await
                .expect("the verified range");
            let body = super::super::the_verified_window_body(content, Some((1000, 5000)));
            let served = to_bytes(body, usize::MAX).await.expect("the body");
            assert_eq!(&served[..], &the_large_content()[1000..6000]);
            drop(spool);
        }

        #[tokio::test]
        async fn the_store_stays_silent_while_the_verified_body_flows() {
            let content = the_large_content();
            let (store, _directory, digest) = a_store_with(&content).await;
            let (reader, spool) = the_reader(
                Arc::clone(&store),
                the_budget(8 * 1024 * 1024, 16 * 1024 * 1024),
            )
            .await;

            let content = reader
                .the_range(&digest, Some(content.len() as u64), 0, 64 * 1024)
                .await
                .expect("the verified range");
            // The verdict is in; the serving must not ask the store
            // again: the verified spool is the only origin left.
            let before = store.the_content_asks();
            let body = super::super::the_verified_window_body(content, Some((0, 64 * 1024)));
            let served = to_bytes(body, usize::MAX).await.expect("the body");
            assert_eq!(served.len(), 64 * 1024);
            let after = store.the_content_asks();
            assert_eq!(
                before, after,
                "the serving read behind the client's back: the origins mixed"
            );
            drop(spool);
        }

        #[tokio::test]
        async fn a_large_object_past_the_spool_ceiling_is_payload_too_large() {
            let content = the_large_content();
            let (store, _directory, digest) = a_store_with(&content).await;
            // The spool ceiling is far below the content: the explicit
            // negative, never a degraded read.
            let (reader, _spool) = the_reader(store, the_budget(4096, 4 * 1024 * 1024)).await;
            let answer = reader.the_whole(&digest, Some(content.len() as u64)).await;
            let error = answer.expect_err("the ceiling is the refusal");
            assert!(
                matches!(
                    the_verified_error(&error),
                    super::super::ResolutionError::PayloadTooLarge
                ),
                "the ceiling translates to PayloadTooLarge, got {:?}",
                the_verified_error(&error)
            );
        }

        #[tokio::test]
        async fn a_saturated_spool_gate_is_the_named_saturation_verdict() {
            let content = the_large_content();
            let (store, _directory, digest) = a_store_with(&content).await;
            let budget = the_budget(64 * 1024 * 1024, 4 * 1024 * 1024);
            // The gate is taken: the whole ceiling is out on a live lease.
            let _the_held_lease = budget
                .acquire_spool(64 * 1024 * 1024)
                .await
                .expect("the whole spool");
            let (reader, _spool) = the_reader(store, budget).await;
            let answer = reader.the_whole(&digest, Some(content.len() as u64)).await;
            let error = answer.expect_err("the saturation is the refusal");
            let translated = the_verified_error(&error);
            assert!(
                matches!(
                    translated,
                    super::super::ResolutionError::SpoolSaturated {
                        retry_after_secs: Some(2)
                    }
                ),
                "the saturation is the named verdict with the budget's own \
                 hint (the test budget advertises 2), got {translated:?}"
            );
            assert_eq!(translated.the_retry_after(), Some(2));
        }

        #[tokio::test]
        async fn a_small_corrupted_object_is_untrustworthy_through_the_lsto1_route() {
            let content = the_small_content();
            let (store, _directory, digest) = a_store_with(&content).await;
            the_same_size_mutation(&store.inner, &digest);

            let (reader, _spool) =
                the_reader(store, the_budget(64 * 1024 * 1024, 4 * 1024 * 1024)).await;
            let answer = reader.the_whole(&digest, Some(content.len() as u64)).await;
            let error = answer.expect_err("the corruption is a refusal");
            assert!(
                matches!(error, VerifiedReadError::Store(BlobError::Corrupted { .. })),
                "the small route is the LST-01 verdict: {error:?}"
            );
            assert!(
                matches!(
                    the_verified_error(&error),
                    super::super::ResolutionError::Untrustworthy(_)
                ),
                "the corruption translates to Untrustworthy"
            );
        }

        /// The unwired spool place is the named refusal: the seam
        /// refuses verified serving instead of moving it to a shared
        /// temp directory or falling back to anything unverified.
        #[test]
        fn an_unwired_spool_place_is_a_named_refusal_not_a_fallback() {
            let directory = TempDir::new().expect("the temporal directory");
            let store = FileBlobStore::new(directory.path()).expect("the store");
            let budget = the_budget(1024 * 1024, 1024 * 1024);
            let gate: Arc<dyn hodei_hub::verified_read::VerifiedReadGate> = Arc::new(budget);
            let unwired = super::super::the_verified_reader_of(Arc::new(store), Some(gate), None);
            assert!(
                matches!(
                    unwired,
                    Err(super::super::ResolutionError::VerifiedSpoolUnwired)
                ),
                "the unwired spool is VerifiedSpoolUnwired: {unwired:?}"
            );
        }

        /// The saturation verdict keeps the budget's `Retry-After` hint
        /// whole, on the error and on the HTTP adapter (review P3-1).
        #[test]
        fn the_saturation_verdict_keeps_the_retry_after_hint() {
            let error = VerifiedReadError::SpoolSaturated {
                retry_after_secs: Some(9),
            };
            let translated = the_verified_error(&error);
            assert!(
                matches!(
                    translated,
                    super::super::ResolutionError::SpoolSaturated {
                        retry_after_secs: Some(9)
                    }
                ),
                "the hint travels in the seam error: {translated:?}"
            );
            assert_eq!(
                translated.the_retry_after(),
                Some(9),
                "the hint reaches the Retry-After header"
            );
            let silent = the_verified_error(&VerifiedReadError::SpoolSaturated {
                retry_after_secs: None,
            });
            assert_eq!(silent.the_retry_after(), None, "no hint, no header");
        }

        /// The verdict of a source that contradicted the declared length
        /// is about the content: it reaches the client as the integrity
        /// verdict, never as an unsatisfiable range -- a whole read with
        /// no interval asked is not the client's fault.
        #[test]
        fn a_source_contradiction_is_the_integrity_verdict_never_a_range() {
            let translated = the_verified_error(&VerifiedReadError::LengthContradiction {
                expected: 100,
                found: 40,
            });
            assert!(
                matches!(translated, super::super::ResolutionError::Untrustworthy(_)),
                "the contradiction is the integrity verdict: {translated:?}"
            );
            assert_ne!(
                translated.the_verdict().0,
                axum::http::StatusCode::RANGE_NOT_SATISFIABLE,
                "the contradiction is never translated into an invalid range"
            );
        }

        /// The store's own range verdict stays the range verdict: an
        /// interval past the content the metadata names is the client's
        /// 416.
        #[test]
        fn the_store_range_verdict_stays_the_client_range_verdict() {
            let translated =
                the_verified_error(&VerifiedReadError::Store(BlobError::LengthMismatch {
                    expected: 10,
                    found: 4,
                }));
            assert!(
                matches!(
                    translated,
                    super::super::ResolutionError::RangeNotSatisfiable(4)
                ),
                "the range verdict stays the client's 416: {translated:?}"
            );
        }

        #[tokio::test]
        async fn a_small_healthy_object_serves_its_verified_buffer() {
            let content = the_small_content();
            let (store, _directory, digest) = a_store_with(&content).await;
            let (reader, _spool) =
                the_reader(store, the_budget(64 * 1024 * 1024, 4 * 1024 * 1024)).await;

            let content = reader
                .the_whole(&digest, Some(content.len() as u64))
                .await
                .expect("the verified content");
            let body = the_verified_body(content);
            let served = to_bytes(body, usize::MAX).await.expect("the body");
            assert_eq!(&served[..], &the_small_content()[..]);
        }

        /// The lease of the test: one live count, dropped loudly.
        #[derive(Debug)]
        struct TheCountingLease(Arc<std::sync::atomic::AtomicU64>);

        impl hodei_hub::verified_read::VerifiedLease for TheCountingLease {}

        impl Drop for TheCountingLease {
            fn drop(&mut self) {
                self.0.fetch_sub(1, std::sync::atomic::Ordering::SeqCst);
            }
        }

        /// The reservation of the small route dies with the LAST owner
        /// of the bytes: a frame can outlive the stream that emitted it
        /// -- a clone, a connection buffer -- and the reservation lives
        /// exactly as long as the bytes do, never before.
        #[tokio::test]
        async fn the_buffer_lease_dies_with_the_last_owner_of_its_frame() {
            let live = Arc::new(std::sync::atomic::AtomicU64::new(1));
            let content = hodei_hub::verified_read::VerifiedContent::InMemory {
                bytes: the_small_content(),
                lease: Box::new(TheCountingLease(Arc::clone(&live))),
                gate: None,
            };
            let body = the_verified_body(content);
            let served = to_bytes(body, usize::MAX).await.expect("the body");
            assert_eq!(served.len(), the_small_content().len());
            assert_eq!(
                live.load(std::sync::atomic::Ordering::SeqCst),
                1,
                "the stream is gone and the frame is alive: the reservation \
                 lives with its bytes, not with the stream"
            );
            drop(served);
            assert_eq!(
                live.load(std::sync::atomic::Ordering::SeqCst),
                0,
                "the reservation dies when the last owner of the bytes dies"
            );
        }

        /// The gate of the spool witness: it lends one reservation and
        /// counts the moment it is handed back.
        struct TheCountingGate {
            live: Arc<AtomicU64>,
            deaths: Arc<AtomicU64>,
        }

        #[async_trait::async_trait]
        impl hodei_hub::verified_read::VerifiedReadGate for TheCountingGate {
            async fn acquire_buffer(
                &self,
                _bytes: u64,
            ) -> Result<
                Box<dyn hodei_hub::verified_read::VerifiedLease>,
                hodei_hub::verified_read::SpoolRefusal,
            > {
                Ok(Box::new(self.the_lease()))
            }

            async fn acquire_spool(
                &self,
                _bytes: u64,
            ) -> Result<
                Box<dyn hodei_hub::verified_read::VerifiedLease>,
                hodei_hub::verified_read::SpoolRefusal,
            > {
                Ok(Box::new(self.the_lease()))
            }
        }

        impl TheCountingGate {
            /// The lease the gate lends: alive from now, and counted
            /// once when it is returned.
            fn the_lease(&self) -> TheDyingLease {
                self.live.fetch_add(1, Ordering::SeqCst);
                TheDyingLease {
                    live: Arc::clone(&self.live),
                    deaths: Arc::clone(&self.deaths),
                }
            }
        }

        /// The lease of the gate: it counts itself alive while it is
        /// held, and counts its own death exactly once.
        #[derive(Debug)]
        struct TheDyingLease {
            live: Arc<AtomicU64>,
            deaths: Arc<AtomicU64>,
        }

        impl hodei_hub::verified_read::VerifiedLease for TheDyingLease {}

        impl Drop for TheDyingLease {
            fn drop(&mut self) {
                self.live.fetch_sub(1, Ordering::SeqCst);
                self.deaths.fetch_add(1, Ordering::SeqCst);
            }
        }

        /// Each frame of the spool route carries its own reservation:
        /// the spool and its serving -- and the verification transport
        /// lease before them -- die with the stream that read them,
        /// but every retained frame keeps exactly its own reservation
        /// as long as its bytes live, and each is handed back exactly
        /// once when the last owner dies.
        #[tokio::test]
        async fn hsp423_the_spool_reservation_lives_with_the_frames_that_carry_its_bytes() {
            let content = the_large_content();
            let (store, _directory, digest) = a_store_with(&content).await;
            let live = Arc::new(AtomicU64::new(0));
            let deaths = Arc::new(AtomicU64::new(0));
            let gate = Arc::new(TheCountingGate {
                live: Arc::clone(&live),
                deaths: Arc::clone(&deaths),
            });
            let spool = TempDir::new().expect("the spool directory");
            let reader =
                VerifiedReader::strict(store, Some(gate), spool.path(), THE_VERIFIED_SMALL_BYTES);
            let verified = reader
                .the_whole(&digest, Some(content.len() as u64))
                .await
                .expect("the verified spool");
            assert!(
                matches!(
                    verified,
                    hodei_hub::verified_read::VerifiedContent::OnSpool(_)
                ),
                "the content is above the small limit: the spool carries it"
            );

            let body = the_verified_body(verified);
            let mut stream = body.into_data_stream();
            let mut frames: Vec<bytes::Bytes> = Vec::new();
            while let Some(frame) = futures_util::StreamExt::next(&mut stream).await {
                frames.push(frame.expect("the frame of the verified spool"));
            }
            drop(stream);
            let served: Vec<u8> = frames.iter().flat_map(|frame| frame.to_vec()).collect();
            assert_eq!(served, content, "the frames carry the verified bytes");

            assert_eq!(
                live.load(Ordering::SeqCst),
                frames.len() as u64,
                "the stream is gone and the frames are alive: each \
                 retained frame keeps its own reservation, counted one \
                 per frame by this double and in bytes by the real gate"
            );
            assert_eq!(
                deaths.load(Ordering::SeqCst),
                2,
                "the verification transport lease and the spool lease \
                 died with the stream; no frame reservation was handed \
                 back while its bytes are still held"
            );

            let frame_count = frames.len() as u64;
            drop(frames);
            assert_eq!(
                live.load(Ordering::SeqCst),
                0,
                "every frame reservation dies with the last owner of its bytes"
            );
            assert_eq!(
                deaths.load(Ordering::SeqCst),
                2 + frame_count,
                "each reservation is handed back exactly once"
            );
        }
    }
}

/// The write-route witness of HSP-414: what the process spends in
/// SHA-256 starts for ONE ordinary upload, counted on the store's own
/// ledger. Offline and deterministic: a real file store, the very
/// write every handler publishes with, no AppState.
#[cfg(test)]
mod hsp414_write_hash {
    use axum::body::Body;
    use hodei_hub::blob::{BlobStore, FileBlobStore};

    use super::{ContentDigest, ResolutionError, write_the_stream};
    use crate::quota::{QuotaGate, QuotaLimits};

    async fn the_witness_store() -> (tempfile::TempDir, FileBlobStore) {
        let directory = tempfile::TempDir::new().expect("the temporal directory");
        let store = FileBlobStore::new(directory.path()).expect("the store");
        (directory, store)
    }

    /// The exact witness (HSP-414 AC1): one ordinary upload -- no
    /// declared digest -- starts exactly ONE hasher for the identity
    /// SHA-256, the session's own. The write reads the digest back
    /// from the session; it never walks the bytes a second time.
    #[tokio::test]
    async fn an_ordinary_upload_hashes_exactly_once() {
        let (_directory, store) = the_witness_store().await;
        let ledger = store
            .the_write_hash_ledger()
            .expect("the file store keeps the write-route ledger");
        let before = ledger.the_started();

        let bytes = b"the ordinary upload the witness counts".to_vec();
        let quota = QuotaGate::shaping(QuotaLimits::default());
        let written = write_the_stream(
            &store,
            &quota,
            "the-witness-account",
            Body::from(bytes.clone()),
            None,
            None,
            1024 * 1024,
        )
        .await
        .expect("the ordinary upload publishes");
        assert_eq!(
            written.digest,
            ContentDigest::of_bytes(&bytes),
            "the upload publishes the right identity"
        );
        assert_eq!(written.length, bytes.len() as u64);

        let started = ledger.the_started() - before;
        assert_eq!(
            started, 1,
            "one ordinary upload, one hasher: the session is the single owner"
        );
    }

    /// A declared upload is the same single hasher, and a LIE about the
    /// digest is named before any publication: the session dies and no
    /// reference to the content is visible.
    #[tokio::test]
    async fn a_declared_lie_publishes_nothing_and_leaves_no_reference() {
        let (_directory, store) = the_witness_store().await;
        let ledger = store
            .the_write_hash_ledger()
            .expect("the file store keeps the write-route ledger");
        let before = ledger.the_started();

        let bytes = b"content whose declaration will lie about it".to_vec();
        let truth = ContentDigest::of_bytes(&bytes);
        let lie = ContentDigest::of_bytes(b"another content entirely");
        let quota = QuotaGate::shaping(QuotaLimits::default());
        let verdict = write_the_stream(
            &store,
            &quota,
            "the-witness-account",
            Body::from(bytes.clone()),
            Some(lie.clone()),
            None,
            1024 * 1024,
        )
        .await
        .expect_err("the lie is named");
        assert!(
            matches!(verdict, ResolutionError::BadRequest(_)),
            "the declared mismatch is the named refusal: {verdict:?}"
        );
        assert!(
            !store.exists(&truth).await.expect("the store answers"),
            "the refused content has no visible reference"
        );
        assert!(
            !store.exists(&lie).await.expect("the store answers"),
            "the lied digest has no visible reference either"
        );

        let started = ledger.the_started() - before;
        assert_eq!(started, 1, "the declared upload is the same single hasher");
    }

    /// A declared upload that tells the truth publishes once, under the
    /// session's own verdict, and still starts exactly one hasher.
    #[tokio::test]
    async fn a_declared_truth_publishes_under_the_single_hasher() {
        let (_directory, store) = the_witness_store().await;
        let ledger = store
            .the_write_hash_ledger()
            .expect("the file store keeps the write-route ledger");
        let before = ledger.the_started();

        let bytes = b"content whose declaration is the truth".to_vec();
        let declared = ContentDigest::of_bytes(&bytes);
        let quota = QuotaGate::shaping(QuotaLimits::default());
        let written = write_the_stream(
            &store,
            &quota,
            "the-witness-account",
            Body::from(bytes),
            Some(declared.clone()),
            None,
            1024 * 1024,
        )
        .await
        .expect("the declared upload publishes");
        assert_eq!(written.digest, declared, "the identity is the declaration");
        assert!(
            store.exists(&declared).await.expect("the store answers"),
            "the published content is there"
        );

        let started = ledger.the_started() - before;
        assert_eq!(started, 1, "the declared upload starts one hasher");
    }

    /// The replacement guard: a write whose content is not what the path
    /// already holds is refused before any publication.
    #[tokio::test]
    async fn a_refused_replacement_publishes_nothing() {
        let (_directory, store) = the_witness_store().await;
        let bytes = b"what the path already holds".to_vec();
        let current = ContentDigest::of_bytes(&bytes);
        store
            .put(&bytes)
            .await
            .expect("the current content is published");

        let other = b"what the write tries to sneak in".to_vec();
        let quota = QuotaGate::shaping(QuotaLimits::default());
        let verdict = write_the_stream(
            &store,
            &quota,
            "the-witness-account",
            Body::from(other.clone()),
            None,
            Some(&current),
            1024 * 1024,
        )
        .await
        .expect_err("the replacement is refused");
        assert!(
            matches!(verdict, ResolutionError::Conflict(_)),
            "the replacement refusal is the named conflict: {verdict:?}"
        );
        let sneaked = ContentDigest::of_bytes(&other);
        assert!(
            !store.exists(&sneaked).await.expect("the store answers"),
            "the refused replacement has no visible reference"
        );
    }
}
