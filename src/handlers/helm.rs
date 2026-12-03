//! The **helm classic** surface: `helm repo add` / `helm repo update` /
//! `helm pull` against a hosted or proxy classic chart repository.
//!
//! Lives at `/helm/{repository}/...` and speaks the classic chart repository
//! dialect: the client reads an `index.yaml` and downloads the chart
//! archives and their provenance files at the paths the index names. There
//! is **no classic `helm push`**: hosted charts are published through Hodei's
//! publication API, a `PUT` of the `.tgz` (and its optional `.prov`) on this
//! same surface, guarded by the same write gate as every other publication
//! ([`crate::publication`]). Proxy repositories refuse publication (`403` for
//! unauthorized callers, `405` for authorized callers). Helm charts over OCI
//! ride the `oci` surface and are a different dialect announced apart.
//!
//! # Hosted
//!
//! The hosted `index.yaml` is **derived, never stored**: each read walks the
//! committed chart assets, reads their `Chart.yaml` out of the archive in
//! the CAS, and renders the document from what is actually there. An asset
//! whose bytes cannot be read or parsed is skipped, never announced: a
//! concurrent publication or a failed write can never leave the index
//! promising a path whose content is missing.
//!
//! Each chart leaves **one immutable asset** in the catalog at the path the
//! client downloads (`charts/{name}-{version}.tgz` by convention, any
//! directory-less path the publisher chose), and its provenance file leaves
//! **one more** at `{path}.prov`. The archive's own `Chart.yaml` must agree
//! with the coordinates of its file name, and a `.prov` must carry the
//! `sha256` of the chart it signs: the index's `digest` field and the
//! provenance file the client verifies are two views of the same committed
//! bytes.
//!
//! # Proxy
//!
//! A **proxy** classic chart repository mirrors an upstream `index.yaml` and
//! its charts through the shared proxy engine ([`crate::resolution`],
//! [`crate::proxy`]):
//! - `index.yaml` is mutable metadata revalidated by TTL, parsed strictly
//!   (malformed YAML fails closed with `502`), and filtered by the trusted
//!   channel when active;
//! - every chart URL in the upstream index is validated against the egress
//!   allowlist / SSRF policy and cross-origin rules, then rewritten to a
//!   proxy-relative path so the client always downloads from this proxy and
//!   never directly from an upstream or external host;
//! - `.tgz` archives are fetched on demand with `expect_digest` enforced
//!   against the index entry's `sha256` before CAS commit (bytes pass through
//!   byte-exact without recompression, preserving signatures), and `.tgz.prov`
//!   files are fetched from the sibling upstream URL and verified against the
//!   chart's index digest;
//! - unknown paths not announced by the mirrored index are refused (`404`)
//!   without contacting the upstream or serving unindexed cache entries.
//!
//! # Group
//!
//! A **group** classic chart repository stores nothing: it is an ordered
//! list of hosted and proxy chart repositories, and its `index.yaml` is the
//! composition of what those members offer.
//!
//! - every chart version is owned by **one** member — the first in precedence
//!   that offers it — and the URL the client downloads from names the chart,
//!   its version, the bytes it is announced with and the version of the
//!   group's configuration; the member that owns it is **not** in the URL, so
//!   a repository the caller cannot read is never announced;
//! - a member that offers the same version with **other bytes** is an
//!   explicit conflict (`409`): a composition that silently chose would serve
//!   bytes that no member is sure about;
//! - a chart name a **hosted** repository of the account already holds is
//!   reserved: no proxy member of the group resolves it, and the name stays
//!   reserved even when the holder is a repository the caller cannot read —
//!   the omission of a member never turns into a jump to a public upstream;
//! - the group's own namespace reservation (`namespaces.reserved`) governs
//!   the chart names the same way, and the hosted members are the internal
//!   source the reservation does not touch;
//! - a member that fails stops the composition: a partial document would
//!   announce a catalog that is not the one the group serves;
//! - the provenance file is served beside the chart it signs, from the same
//!   member, and the bytes it carries are the bytes the index announced;
//! - a group **never publishes**: the write gate answers `405` to an
//!   authorized caller and `403` to an unauthorized one.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

use axum::{
    body::Body,
    extract::{OriginalUri, State},
    http::{HeaderMap, HeaderValue, Method, StatusCode, header},
    response::{IntoResponse, Response},
};
use base64::Engine as _;
use hodei_catalog::{
    PackageCoordinates, RepositoryDescriptor, RepositoryFormat, RepositoryMode, UpstreamConfig,
    origin_of,
};
use hodei_evidence::ContentDigest;
use serde_json::json;
use url::Url;

use super::raw::{
    RawApiError, apply_cache_headers, apply_common_headers, the_admission_error, the_blob_error,
    the_catalog, the_content_store, the_context, the_current_asset, the_publication_error,
    the_repository_in, the_resolved_asset, write_the_content,
};
use crate::app_state::AppState;
use crate::audit::AuditResult;
use crate::handlers::{correlation_id, record_audit};
use crate::proxy::egress::EgressDenied;
use crate::publication::{ImmutableAssetPublication, publish_immutable_idempotent};
use crate::raw::conditional;
use crate::resolution::{ProxyServed, the_proxy_asset, the_proxy_asset_as_verified};

/// The index document the classic client reads.
const INDEX_PATH: &str = "index.yaml";

/// How much of an archive this surface inflates to find the `Chart.yaml`.
///
/// A chart is a source tree, and the metadata lives at its root: the walker
/// never needs more than this, no matter the size of what the client
/// downloads later.
const MAX_CHART_INSPECTION_BYTES: usize = 16 * 1024 * 1024;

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
    fn plain(status: StatusCode, reason: impl Into<String>) -> Self {
        Self::Plain(status, reason.into())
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
                .insert(header::WWW_AUTHENTICATE, HeaderValue::from_static("Bearer"));
        }
        response
    }
}

/// The `helm` client authenticates with Basic from its repository
/// credentials, and the credential goes in the password: the user is
/// informative. The shared surface only speaks Bearer, so the header is
/// normalized here, just as the `go` channel does with the `.netrc` token.
fn normalize_authorization(headers: &mut HeaderMap) {
    let encoded = headers
        .get(header::AUTHORIZATION)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| {
            value
                .strip_prefix("Basic ")
                .or_else(|| value.strip_prefix("basic "))
                .map(str::to_string)
        })
        .and_then(|value| {
            base64::engine::general_purpose::STANDARD
                .decode(value.trim())
                .ok()
        })
        .and_then(|decoded| String::from_utf8(decoded).ok())
        .and_then(|decoded| {
            decoded
                .split_once(':')
                .filter(|(_, password)| !password.is_empty())
                .map(|(_, password)| password.to_string())
        });
    if let Some(token) = encoded
        && let Ok(value) = HeaderValue::from_str(&format!("Bearer {token}"))
    {
        headers.insert(header::AUTHORIZATION, value);
    }
}

/// The rest of the path of `/helm/{repository}/{rest}`, undecoded: the
/// classic client escapes nothing by itself, and a `%2f` must not open paths.
fn the_split(uri: &OriginalUri) -> Result<(String, String), Failure> {
    let rest = uri
        .path()
        .strip_prefix("/helm/")
        .ok_or(RawApiError::NotFound)?;
    let (repository, rest) = rest.split_once('/').ok_or(RawApiError::NotFound)?;
    if !crate::raw::path::valid_repository_name(repository) || rest.is_empty() {
        return Err(RawApiError::NotFound.into());
    }
    Ok((repository.to_string(), rest.to_string()))
}

/// Whether every segment of a content path is a literal name: the same rule
/// the raw surface applies (`crate::raw::path`), restated here because the
/// prefix of this surface is its own. A `..`, a segment that still carries
/// encoding, or an empty one is a path that two systems read differently.
fn valid_asset_path(path: &str) -> bool {
    !path.is_empty()
        && path.len() <= 1024
        && path.split('/').all(|segment| {
            !segment.is_empty()
                && segment.len() <= 255
                && segment != "."
                && segment != ".."
                && segment.chars().all(|character| {
                    character.is_ascii_alphanumeric()
                        || matches!(
                            character,
                            '-' | '.'
                                | '_'
                                | '~'
                                | '!'
                                | '$'
                                | '&'
                                | '\''
                                | '('
                                | ')'
                                | '*'
                                | '+'
                                | ','
                                | ';'
                                | '='
                                | ':'
                                | '@'
                        )
                })
        })
}

/// Any request to `/helm/{repository}/...`.
pub async fn handle(
    State(state): State<AppState>,
    method: Method,
    uri: OriginalUri,
    mut headers: HeaderMap,
    request: axum::extract::Request<Body>,
) -> Result<Response, Failure> {
    normalize_authorization(&mut headers);
    let context = the_context(&state, &headers).await?;
    let correlation = correlation_id(&headers, &state.identity);
    let (repository_key, rest) = the_split(&uri)?;
    if !valid_asset_path(rest.trim_end_matches('/')) {
        return Err(RawApiError::BadRequest("the path is not a chart path").into());
    }
    let repository =
        the_repository_in(&state, &context, &repository_key, &[RepositoryFormat::Helm]).await?;

    let reading = method == Method::GET || method == Method::HEAD;
    let writing = method == Method::PUT;
    let outcome = if repository.mode == RepositoryMode::Group && reading {
        if rest == INDEX_PATH {
            read_group_index(
                &state,
                &context,
                &repository,
                method == Method::HEAD,
                &correlation,
            )
            .await
        } else {
            read_group_asset(
                &state,
                &context,
                &repository,
                &rest,
                method == Method::HEAD,
                &correlation,
            )
            .await
        }
    } else if rest == INDEX_PATH && reading {
        if repository.mode == RepositoryMode::Proxy {
            read_proxy_index(
                &state,
                &context,
                &repository,
                method == Method::HEAD,
                &correlation,
            )
            .await
        } else {
            read_index(
                &state,
                &context,
                &repository,
                method == Method::HEAD,
                &correlation,
            )
            .await
        }
    } else if reading {
        if repository.mode == RepositoryMode::Proxy {
            read_proxy_asset(
                &state,
                &context,
                &repository,
                rest.trim_end_matches('/'),
                method == Method::HEAD,
                &correlation,
            )
            .await
        } else {
            read_asset(
                &state,
                &context,
                &repository,
                rest.trim_end_matches('/'),
                method == Method::HEAD,
                &correlation,
            )
            .await
        }
    } else if writing {
        publish(
            &state,
            &context,
            &repository,
            rest.trim_end_matches('/'),
            headers,
            request,
            &correlation,
        )
        .await
    } else {
        Err(RawApiError::MethodNotAllowed(
            "a chart is published with a PUT of its .tgz, and its provenance with a PUT of its .prov",
        )
        .into())
    };
    record_outcome(
        &state,
        &context,
        &repository_key,
        &rest,
        &outcome,
        &correlation,
    );
    outcome
}

fn record_outcome(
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
        "helm",
        &format!("{repository}/{path}"),
        result,
        correlation,
    );
}

// ---------------------------------------------------------------------------
// Reads
// ---------------------------------------------------------------------------

/// `GET /helm/{repository}/index.yaml`: the repository index, derived from
/// the committed chart assets.
async fn read_index(
    state: &AppState,
    context: &hodei_authz::VerifiedContext,
    repository: &RepositoryDescriptor,
    head: bool,
    correlation: &str,
) -> Result<Response, Failure> {
    crate::resolution::the_decision(state, context, crate::actions::download_asset(), repository)?;
    let entries = the_index_entries(state, context, repository).await?;
    let generated = chrono::Utc::now();
    let body = render_index(&entries, &generated);
    let length = body.len();
    let mut response = body_response(
        StatusCode::OK,
        if head { Vec::new() } else { body.into_bytes() },
        "application/x-yaml",
        "-",
        correlation,
    );
    if head && let Ok(value) = HeaderValue::from_str(&length.to_string()) {
        response.headers_mut().insert(header::CONTENT_LENGTH, value);
    }
    Ok(response)
}

/// `GET /helm/{repository}/{path}`: a chart archive or its provenance file,
/// at the exact path the index names.
async fn read_asset(
    state: &AppState,
    context: &hodei_authz::VerifiedContext,
    repository: &RepositoryDescriptor,
    path: &str,
    head: bool,
    correlation: &str,
) -> Result<Response, Failure> {
    crate::resolution::the_decision(state, context, crate::actions::download_asset(), repository)?;
    let content_type = if path.ends_with(".prov") {
        "text/plain"
    } else {
        "application/x-tgz"
    };
    let crate::resolution::Resolved {
        asset,
        served,
        resolved_by: _,
        repository: backing,
    } = the_resolved_asset(state, context, repository.clone(), path, correlation).await?;

    // The trust gate: Cedar already said this person can read the
    // repository; it remains to say whether this **digest** may be served
    // through its channel. It goes before the content is read.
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
    let mut response = body_response(StatusCode::OK, bytes, content_type, &etag, correlation);
    apply_cache_headers(&mut response, &served);
    if head && let Ok(value) = HeaderValue::from_str(&length.to_string()) {
        response.headers_mut().insert(header::CONTENT_LENGTH, value);
    }
    Ok(response)
}

/// The entries of the index, one list per chart name, read from what is
/// actually committed.
///
/// The walk is the coherence contract: the index only names the archives
/// whose bytes are in the CAS right now. An asset whose blob went missing,
/// or whose archive does not carry a readable `Chart.yaml`, is skipped — a
/// document that announces a path the server cannot serve is a lie with a
/// download failure attached.
async fn the_index_entries(
    state: &AppState,
    context: &hodei_authz::VerifiedContext,
    repository: &RepositoryDescriptor,
) -> Result<Vec<IndexEntry>, Failure> {
    let (reader, _) = the_catalog(state)?;
    let records = reader
        .assets_under(context.account().as_str(), &repository.repo_key, "")
        .await
        .map_err(|error| Failure::from(the_publication_error(&error)))?;
    // The trusted channel decides which digests the surface names at all:
    // a digest without a concession is hidden as if it did not exist, the
    // same rule the raw listings follow.
    let admitted = crate::resolution::the_admitted(
        state,
        context.account().as_str(),
        repository,
        records
            .into_iter()
            .filter(|record| is_chart_archive(&record.asset_path))
            .collect(),
    )
    .await?;
    let store = the_content_store(state)?;
    let mut entries = Vec::with_capacity(admitted.len());
    for record in admitted {
        let Ok(blob) = store.get(&record.digest).await else {
            continue;
        };
        let Ok(meta) = chart_meta_of(blob.as_ref()) else {
            continue;
        };
        // The archive speaks for itself: the coordinates the index announces
        // are the ones inside the committed bytes, and the URL is the path
        // the archive actually lives at.
        entries.push(IndexEntry {
            name: meta.name,
            version: meta.version,
            description: meta.description,
            app_version: meta.app_version,
            api_version: meta.api_version,
            digest: record.digest.value.clone(),
            created: record.updated_at,
            url: record.asset_path.clone(),
        });
    }
    // Newest first, the order the classic client expects to find: the first
    // entry of a chart is its latest version.
    entries.sort_by(|left, right| compare_versions(&left.version, &right.version).reverse());
    Ok(entries)
}

// ---------------------------------------------------------------------------
// Reads (group): the composition of what the members offer
// ---------------------------------------------------------------------------

/// A chart the group serves, and the member that owns it.
#[derive(Clone, Debug)]
struct GroupChart {
    /// The name of the chart.
    name: String,
    /// The version of the chart.
    version: String,
    /// The `sha256` of the archive bytes, lowercase hex.
    digest: String,
    /// The path of the archive inside the owning member.
    path: String,
    /// The member that owns this chart version.
    member: RepositoryDescriptor,
    /// The metadata of the entry, as its owner announced it.
    metadata: serde_yaml::Mapping,
}

/// The chart names the hosted repositories of the account hold.
///
/// That the name is held is a fact of the account — what an upstream must
/// never impersonate, whoever asks. Who holds it is **not**: a holder the
/// principal cannot read is invisible to the answer, which is then
/// indistinguishable from a chart nobody has.
#[derive(Default)]
struct Holdings {
    /// The holder of every held name, when the principal may read it.
    holders: HashMap<String, Option<String>>,
}

impl Holdings {
    /// Whether the account holds this chart name.
    fn holds(&self, name: &str) -> bool {
        self.holders.contains_key(name)
    }
}

/// The chart names a hosted repository of the account holds.
///
/// A chart that a **hosted** helm repository of the same account already
/// knows is reserved: no proxy member of a group resolves it, neither live
/// nor from the cache. An upstream that answered for a name the hosted one
/// already published would be an impersonation.
///
/// Cedar decides whether the holder may be **named**: the walk discovers
/// every holder of the account, and a repository the principal cannot read
/// still reserves the name — but the answer never says it exists.
async fn the_hosted_holdings(
    state: &AppState,
    context: &hodei_authz::VerifiedContext,
) -> Result<Holdings, Failure> {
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
    let mut holders: HashMap<String, Option<String>> = HashMap::new();
    for repository in repositories {
        if repository.format != RepositoryFormat::Helm || repository.mode != RepositoryMode::Hosted
        {
            continue;
        }
        let records = reader
            .assets_under(account, &repository.repo_key, "")
            .await
            .map_err(|error| Failure::from(the_publication_error(&error)))?;
        // The name a chart is known by is the one its own archive carried at
        // publication: the coordinates the catalog committed.
        let held: Vec<(String, String)> = records
            .iter()
            .filter(|record| is_chart_archive(&record.asset_path))
            .map(|record| {
                (
                    record.coordinates.package_name.clone(),
                    record.digest.value.to_lowercase(),
                )
            })
            .collect();
        if held.is_empty() {
            continue;
        }
        let readable =
            super::raw_group::can_read(state, context, &repository).map_err(Failure::from)?;
        let admitted = the_admitted_digests(state, account, &repository).await?;
        // Everything the holder has under this name is hidden by the trust
        // channel: it reserves, and says nothing.
        let visible = readable
            && held.iter().any(|(_, digest)| match &admitted {
                None => true,
                Some(allowed) => allowed.contains(digest),
            });
        for (name, _) in held {
            let holder = holders.entry(name).or_insert(None);
            if visible && holder.is_none() {
                *holder = Some(repository.repo_key.clone());
            }
        }
    }
    Ok(Holdings { holders })
}

/// The digests the trusted channel of a repository lets be served.
///
/// `None` is an open channel: whatever the repository holds is served.
async fn the_admitted_digests(
    state: &AppState,
    account: &str,
    repository: &RepositoryDescriptor,
) -> Result<Option<HashSet<String>>, Failure> {
    crate::trust::servable(state, account, repository)
        .await
        .map_err(|error| Failure::from(the_admission_error(error)))
}

/// The charts a member offers, with the metadata the client will read.
async fn the_member_charts(
    state: &AppState,
    context: &hodei_authz::VerifiedContext,
    member: &RepositoryDescriptor,
    correlation: &str,
) -> Result<Vec<GroupChart>, Failure> {
    match member.mode {
        RepositoryMode::Hosted => {
            let entries = the_index_entries(state, context, member).await?;
            Ok(entries
                .into_iter()
                .map(|entry| {
                    let metadata = the_entry_metadata(&entry);
                    GroupChart {
                        name: entry.name,
                        version: entry.version,
                        digest: entry.digest,
                        path: entry.url,
                        member: member.clone(),
                        metadata,
                    }
                })
                .collect())
        }
        RepositoryMode::Proxy => {
            let loaded = load_proxy_index(state, context, member, correlation).await?;
            Ok(the_mirrored_charts(&loaded.mirrored, member))
        }
        _ => Err(RawApiError::Unavailable.into()),
    }
}

/// The metadata of an index entry, as the document the client reads it.
fn the_entry_metadata(entry: &IndexEntry) -> serde_yaml::Mapping {
    use serde_yaml::Value as Yaml;
    let mut item = serde_yaml::Mapping::new();
    item.insert(Yaml::from("name"), Yaml::from(entry.name.clone()));
    item.insert(Yaml::from("version"), Yaml::from(entry.version.clone()));
    item.insert(
        Yaml::from("description"),
        entry
            .description
            .clone()
            .map(Yaml::from)
            .unwrap_or(Yaml::Null),
    );
    item.insert(
        Yaml::from("apiVersion"),
        Yaml::from(entry.api_version.clone()),
    );
    item.insert(
        Yaml::from("appVersion"),
        entry
            .app_version
            .clone()
            .map(Yaml::from)
            .unwrap_or(Yaml::Null),
    );
    item.insert(
        Yaml::from("created"),
        Yaml::from(
            entry
                .created
                .to_rfc3339_opts(chrono::SecondsFormat::Secs, true),
        ),
    );
    item.insert(Yaml::from("digest"), Yaml::from(entry.digest.clone()));
    item
}

/// The charts a mirrored upstream index offers, with its own metadata.
fn the_mirrored_charts(mirrored: &MirroredIndex, member: &RepositoryDescriptor) -> Vec<GroupChart> {
    use serde_yaml::Value as Yaml;
    let mut charts = Vec::new();
    let Some(entries) = mirrored
        .document
        .get(Yaml::from("entries"))
        .and_then(Yaml::as_mapping)
    else {
        return charts;
    };
    for versions in entries.values() {
        let Some(versions) = versions.as_sequence() else {
            continue;
        };
        for version in versions {
            let Some(metadata) = version.as_mapping() else {
                continue;
            };
            let Some(name) = metadata.get(Yaml::from("name")).and_then(Yaml::as_str) else {
                continue;
            };
            let Some(chart_version) = metadata.get(Yaml::from("version")).and_then(Yaml::as_str)
            else {
                continue;
            };
            let Some(digest) = metadata
                .get(Yaml::from("digest"))
                .and_then(Yaml::as_str)
                .and_then(normalize_index_digest)
            else {
                continue;
            };
            let Some(path) = metadata
                .get(Yaml::from("urls"))
                .and_then(Yaml::as_sequence)
                .and_then(|urls| urls.first())
                .and_then(Yaml::as_str)
            else {
                continue;
            };
            charts.push(GroupChart {
                name: name.to_string(),
                version: chart_version.to_string(),
                digest,
                path: path.to_string(),
                member: member.clone(),
                metadata: metadata.clone(),
            });
        }
    }
    charts
}

/// Composes the charts of the members: one origin per chart version.
///
/// The first member in precedence that offers a chart version owns it. A
/// later member that offers the same version with **the same bytes** adds
/// nothing — one origin, one set of bytes — and a later member that offers
/// it with other bytes is an explicit conflict: a composition that silently
/// chose would serve bytes that no member is sure about.
fn compose_group_charts(charts: Vec<GroupChart>) -> Result<Vec<GroupChart>, Failure> {
    let mut owners: BTreeMap<(String, String), usize> = BTreeMap::new();
    let mut composed: Vec<GroupChart> = Vec::with_capacity(charts.len());
    for chart in charts {
        let identity = (chart.name.clone(), chart.version.clone());
        match owners.get(&identity) {
            Some(&index) => {
                let owner = &composed[index];
                if owner.digest != chart.digest {
                    return Err(Failure::plain(
                        StatusCode::CONFLICT,
                        format!(
                            "the chart {} {} has two sources with different bytes: {} and {}",
                            chart.name, chart.version, owner.member.repo_key, chart.member.repo_key
                        ),
                    ));
                }
            }
            None => {
                owners.insert(identity, composed.len());
                composed.push(chart);
            }
        }
    }
    Ok(composed)
}

/// Whether a name can be a segment of the URLs the group hands out.
///
/// The group names the charts it serves in the URL the client downloads
/// from, and a name that cannot be a path segment cannot be named there.
fn is_chart_identity(name: &str) -> bool {
    !name.is_empty() && !name.contains('/') && valid_asset_path(name)
}

/// The charts the group serves: what its members offer, composed.
///
/// The members are consulted in the order of the group's configuration. A
/// member the principal cannot read is omitted without saying it exists,
/// and what that member holds stays reserved: the omission never turns into
/// a jump to a public upstream. A member that fails stops the composition:
/// a partial document would announce a catalog that is not the one the
/// group serves.
async fn group_charts(
    state: &AppState,
    context: &hodei_authz::VerifiedContext,
    group: &RepositoryDescriptor,
    correlation: &str,
) -> Result<Vec<GroupChart>, Failure> {
    crate::resolution::the_decision(state, context, crate::actions::download_asset(), group)?;
    let leaves = super::raw_group::the_leaves(state, context, group).await?;
    let holdings = the_hosted_holdings(state, context).await?;
    let policy = crate::resolution::the_namespace_policy(&group.config)?;
    let mut candidates: Vec<GroupChart> = Vec::new();
    let mut trail: Vec<(String, super::raw_group::Step)> = Vec::new();
    for member in leaves {
        super::raw_group::global_only(&member)?;
        let charts = the_member_charts(state, context, &member, correlation).await?;
        let mut offered = 0usize;
        for chart in charts {
            if !is_chart_identity(&chart.name) || !is_chart_identity(&chart.version) {
                tracing::warn!(
                    target: "hodei_artifacts::helm_group",
                    member = %member.repo_key,
                    chart = %chart.name,
                    "a chart the group cannot name is not served by the group"
                );
                continue;
            }
            if member.mode == RepositoryMode::Proxy {
                // What a hosted repository of the account already published
                // is never asked of an upstream: the reservation outranks
                // the precedence of every proxy member, readable holder or
                // not.
                if holdings.holds(&chart.name) {
                    continue;
                }
                // The group's own reservation: a reserved chart name is not
                // served from any public upstream of the group, and a down
                // upstream does not turn it into a fallback.
                if let Some(policy) = policy.as_ref()
                    && policy
                        .judge(RepositoryFormat::Helm, &chart.name)
                        .is_reserved()
                {
                    continue;
                }
            }
            offered = offered.saturating_add(1);
            candidates.push(chart);
        }
        trail.push((
            member.repo_key.clone(),
            if offered == 0 {
                super::raw_group::Step::Miss
            } else {
                super::raw_group::Step::Hit
            },
        ));
    }
    let composed = compose_group_charts(candidates)?;
    super::raw_group::record_resolution(
        state,
        context,
        group,
        INDEX_PATH,
        &super::raw_group::trail_text(&trail),
        !composed.is_empty(),
        correlation,
    );
    Ok(composed)
}

/// The URL of a chart of the group.
///
/// The URL names the chart, its version and the bytes it is announced with,
/// and the version of the group's configuration: the URL of a snapshot that
/// is no longer the one in force is not the URL of anything the group
/// serves now.
fn group_chart_url(group: &RepositoryDescriptor, chart: &GroupChart) -> String {
    format!(
        "_group/{}/{}/{}/{}/{}",
        group.config.version,
        chart.name,
        chart.version,
        chart.digest,
        the_file_of(&chart.path)
    )
}

/// The name of the file a chart lives under, as the member holds it.
///
/// The classic client refuses a chart whose URL does not end in `.tgz`, so
/// the URL of the group ends with the name the file has in its member.
fn the_file_of(path: &str) -> &str {
    path.rsplit('/').next().unwrap_or(path)
}

/// `GET /helm/{group}/index.yaml`: the index of the group, composed from
/// what its members offer.
///
/// Every chart version is owned by one member — the first in precedence that
/// offers it — and the URL the client downloads from names that owner
/// without naming it: the member is not part of the URL, so a repository
/// the caller cannot read is never announced.
async fn read_group_index(
    state: &AppState,
    context: &hodei_authz::VerifiedContext,
    group: &RepositoryDescriptor,
    head: bool,
    correlation: &str,
) -> Result<Response, Failure> {
    use serde_yaml::Value as Yaml;
    let charts = group_charts(state, context, group, correlation).await?;
    let mut by_name: BTreeMap<String, Vec<GroupChart>> = BTreeMap::new();
    for chart in charts {
        by_name.entry(chart.name.clone()).or_default().push(chart);
    }
    let mut entries = serde_yaml::Mapping::new();
    for (name, mut versions) in by_name {
        // Newest first, the order the classic client expects: the first
        // entry of a chart is its latest version.
        versions.sort_by(|left, right| compare_versions(&left.version, &right.version).reverse());
        let mut list = Vec::with_capacity(versions.len());
        for chart in versions {
            let mut metadata = chart.metadata.clone();
            metadata.insert(Yaml::from("name"), Yaml::from(name.clone()));
            metadata.insert(Yaml::from("version"), Yaml::from(chart.version.clone()));
            metadata.insert(Yaml::from("digest"), Yaml::from(chart.digest.clone()));
            metadata.insert(
                Yaml::from("urls"),
                Yaml::Sequence(vec![Yaml::from(group_chart_url(group, &chart))]),
            );
            list.push(Yaml::Mapping(metadata));
        }
        entries.insert(Yaml::from(name), Yaml::Sequence(list));
    }
    let mut document = serde_yaml::Mapping::new();
    document.insert(Yaml::from("apiVersion"), Yaml::from("v1"));
    document.insert(Yaml::from("entries"), Yaml::Mapping(entries));
    document.insert(
        Yaml::from("generated"),
        Yaml::from(chrono::Utc::now().to_rfc3339()),
    );
    let body =
        serde_yaml::to_string(&Yaml::Mapping(document)).map_err(|_| RawApiError::Unavailable)?;
    let length = body.len();
    let etag = conditional::the_etag(&ContentDigest::of_bytes(body.as_bytes()));
    let mut response = body_response(
        StatusCode::OK,
        if head { Vec::new() } else { body.into_bytes() },
        "application/x-yaml",
        &etag,
        correlation,
    );
    if head && let Ok(value) = HeaderValue::from_str(&length.to_string()) {
        response.headers_mut().insert(header::CONTENT_LENGTH, value);
    }
    Ok(response)
}

/// The chart a URL of the group names.
struct GroupTarget {
    /// The version of the group's configuration the URL was built with.
    snapshot: String,
    /// The name of the chart.
    name: String,
    /// The version of the chart.
    version: String,
    /// The digest the URL announces.
    digest: String,
    /// The name of the file the chart is served under.
    file: String,
}

/// The chart a URL of the group names, when it names one.
fn parse_group_target(path: &str) -> Option<GroupTarget> {
    let rest = path.strip_prefix("_group/")?;
    let mut parts = rest.split('/');
    let snapshot = parts.next()?;
    let name = parts.next()?;
    let version = parts.next()?;
    let digest = parts.next()?;
    let file = parts.next()?;
    if parts.next().is_some() {
        return None;
    }
    Some(GroupTarget {
        snapshot: snapshot.to_string(),
        name: name.to_string(),
        version: version.to_string(),
        digest: digest.to_string(),
        file: file.to_string(),
    })
}

/// `GET /helm/{group}/{url}`: the chart archive or its provenance file, at
/// the URL the index of the group named.
///
/// The bytes served are the bytes the member that owns the chart version
/// holds, and the provenance is served beside them from the same member:
/// the two are two views of the same committed bytes, as they are in the
/// hosted and in the proxy surface.
async fn read_group_asset(
    state: &AppState,
    context: &hodei_authz::VerifiedContext,
    group: &RepositoryDescriptor,
    path: &str,
    head: bool,
    correlation: &str,
) -> Result<Response, Failure> {
    let (chart_path, provenance) = path
        .strip_suffix(".prov")
        .map_or((path, false), |chart| (chart, true));
    let Some(target) = parse_group_target(chart_path) else {
        return Err(RawApiError::NotFound.into());
    };
    // The URL of a snapshot that is no longer the one in force is not
    // served: what it named is not what the group serves now.
    if target.snapshot != group.config.version.to_string() {
        return Err(RawApiError::NotFound.into());
    }
    let charts = group_charts(state, context, group, correlation).await?;
    let chart = charts
        .iter()
        .find(|chart| chart.name == target.name && chart.version == target.version)
        .ok_or(RawApiError::NotFound)?;
    // The bytes the URL announces are the bytes the group serves: a digest
    // that is not the one in force is not the chart of that URL.
    if chart.digest != target.digest {
        return Err(RawApiError::NotFound.into());
    }
    // The file the URL names is the file the member holds it under.
    if the_file_of(&chart.path) != target.file {
        return Err(RawApiError::NotFound.into());
    }
    let member_path = if provenance {
        format!("{}.prov", chart.path)
    } else {
        chart.path.clone()
    };
    let response = match chart.member.mode {
        RepositoryMode::Hosted => {
            read_asset(
                state,
                context,
                &chart.member,
                &member_path,
                false,
                correlation,
            )
            .await?
        }
        RepositoryMode::Proxy => {
            read_proxy_asset(
                state,
                context,
                &chart.member,
                &member_path,
                false,
                correlation,
            )
            .await?
        }
        _ => return Err(RawApiError::Unavailable.into()),
    };
    let (parts, body) = response.into_parts();
    let bytes = axum::body::to_bytes(body, state.max_body_size.saturating_add(1024 * 1024))
        .await
        .map_err(|_| RawApiError::PayloadTooLarge)?;
    // The provenance signs the chart it is served beside: the bytes the
    // client verifies are the bytes the index announced.
    let valid = if provenance {
        let file = chart.path.rsplit('/').next().unwrap_or_default();
        the_prov_checksum(&bytes, file).as_deref() == Some(chart.digest.as_str())
    } else {
        ContentDigest::of_bytes(&bytes).value == chart.digest
    };
    if !valid {
        return Err(Failure::plain(
            StatusCode::BAD_GATEWAY,
            "the group content no longer matches its index",
        ));
    }
    let length = bytes.len();
    let mut response = Response::from_parts(
        parts,
        if head {
            Body::empty()
        } else {
            Body::from(bytes)
        },
    );
    if head && let Ok(value) = HeaderValue::from_str(&length.to_string()) {
        response.headers_mut().insert(header::CONTENT_LENGTH, value);
    }
    Ok(response)
}
// ---------------------------------------------------------------------------
// Reads (proxy): mirror of upstream index.yaml and charts
// ---------------------------------------------------------------------------

/// The validated upstream index along with the proxy cache metadata it was
/// resolved with.
struct LoadedProxyIndex {
    mirrored: MirroredIndex,
    served: ProxyServed,
}

/// Fetches (or serves from cache / offline store) the upstream `index.yaml`,
/// validates its YAML structure and chart URLs against the egress allowlist
/// and SSRF policy, and filters entries by the repository's trusted channel.
async fn load_proxy_index(
    state: &AppState,
    context: &hodei_authz::VerifiedContext,
    repository: &RepositoryDescriptor,
    correlation: &str,
) -> Result<LoadedProxyIndex, Failure> {
    let upstream = UpstreamConfig::of(&repository.config)
        .map_err(|_| {
            Failure::plain(
                StatusCode::BAD_GATEWAY,
                "the proxy configuration is invalid",
            )
        })?
        .ok_or_else(|| Failure::plain(StatusCode::BAD_GATEWAY, "the proxy is not configured"))?;
    let plane = state
        .proxy_plane
        .as_ref()
        .ok_or(RawApiError::NotImplemented(
            "this service has no egress for remote proxies",
        ))?;
    let served = the_proxy_asset(state, context, repository, INDEX_PATH, correlation).await?;
    let store = the_content_store(state)?;
    let raw = store
        .get(&served.asset.digest)
        .await
        .map_err(|error| the_blob_error(&error))?;
    let allowed = crate::trust::servable(state, context.account().as_str(), repository)
        .await
        .map_err(the_admission_error)?;
    let mirrored = mirror_index(
        raw.as_ref(),
        &upstream,
        &|url| plane.fetcher.check_destination(url),
        allowed.as_ref(),
    )
    .map_err(|error| {
        tracing::warn!(
            target: "hodei_artifacts::helm_proxy",
            repository = %repository.repo_key,
            error = %error,
            "the upstream helm index.yaml could not be mirrored"
        );
        Failure::plain(StatusCode::BAD_GATEWAY, error.to_string())
    })?;
    Ok(LoadedProxyIndex { mirrored, served })
}

/// `GET /helm/{repository}/index.yaml` on a proxy repository: mirrors the
/// upstream index with validated, proxy-relative chart URLs, original digests
/// preserved, and trusted-channel filtering applied.
async fn read_proxy_index(
    state: &AppState,
    context: &hodei_authz::VerifiedContext,
    repository: &RepositoryDescriptor,
    head: bool,
    correlation: &str,
) -> Result<Response, Failure> {
    crate::resolution::the_decision(state, context, crate::actions::download_asset(), repository)?;
    let loaded = load_proxy_index(state, context, repository, correlation).await?;
    let body = serde_yaml::to_string(&serde_yaml::Value::Mapping(loaded.mirrored.document))
        .map_err(|_| {
            Failure::plain(
                StatusCode::BAD_GATEWAY,
                "the mirrored helm index could not be serialized",
            )
        })?;
    let digest = ContentDigest::of_bytes(body.as_bytes());
    let etag = conditional::the_etag(&digest);
    let length = body.len();
    let mut response = body_response(
        StatusCode::OK,
        if head { Vec::new() } else { body.into_bytes() },
        "application/x-yaml",
        &etag,
        correlation,
    );
    apply_cache_headers(
        &mut response,
        &Some((loaded.served.status, loaded.served.provenance)),
    );
    if head && let Ok(value) = HeaderValue::from_str(&length.to_string()) {
        response.headers_mut().insert(header::CONTENT_LENGTH, value);
    }
    Ok(response)
}

/// `GET /helm/{repository}/{path}` on a proxy repository: a chart archive
/// (`.tgz`) or its provenance file (`.tgz.prov`) announced by the mirrored
/// `index.yaml`.
///
/// Unknown paths not present in the mirrored index are refused (`404`) without
/// contacting the upstream or serving unindexed cache entries. Chart bytes are
/// verified against the index's declared sha256 digest before CAS commit and
/// served byte-for-byte without alteration so `helm pull --verify` continues
/// to validate signatures.
async fn read_proxy_asset(
    state: &AppState,
    context: &hodei_authz::VerifiedContext,
    repository: &RepositoryDescriptor,
    path: &str,
    head: bool,
    correlation: &str,
) -> Result<Response, Failure> {
    crate::resolution::the_decision(state, context, crate::actions::download_asset(), repository)?;
    let (chart_path, is_prov) = if let Some(stripped) = path.strip_suffix(".prov") {
        if !is_chart_archive(stripped) {
            return Err(RawApiError::NotFound.into());
        }
        (stripped, true)
    } else if is_chart_archive(path) {
        (path, false)
    } else {
        return Err(RawApiError::NotFound.into());
    };

    let loaded = load_proxy_index(state, context, repository, correlation).await?;
    let chart = loaded
        .mirrored
        .charts
        .get(chart_path)
        .ok_or(RawApiError::NotFound)?;

    // Trusted channel gate on the chart digest BEFORE touching upstream or
    // serving cached/offline bytes: a revoked or ungranted digest is hidden
    // (404) together with its sibling `.prov`.
    let declared_digest = ContentDigest::sha256(&chart.digest);
    crate::trust::admit(
        state,
        context.account().as_str(),
        repository,
        &declared_digest,
    )
    .await
    .map_err(the_admission_error)?;

    if !is_prov {
        let served = the_proxy_asset_as_verified(
            state,
            context.account().as_str(),
            context.principal().subject().as_str(),
            repository,
            path,
            Some(chart.upstream_url.clone()),
            Some("application/x-tgz, application/octet-stream, */*;q=0.8"),
            Some(&chart.digest),
            false,
            correlation,
        )
        .await?;
        if served.asset.digest.value != chart.digest {
            tracing::warn!(
                target: "hodei_artifacts::helm_proxy",
                repository = %repository.repo_key,
                path = path,
                declared = %chart.digest,
                got = %served.asset.digest.value,
                "the proxied helm chart does not match the digest declared by index.yaml"
            );
            return Err(Failure::plain(
                StatusCode::BAD_GATEWAY,
                "the upstream chart does not match the digest declared by index.yaml",
            ));
        }
        crate::trust::admit(
            state,
            context.account().as_str(),
            repository,
            &served.asset.digest,
        )
        .await
        .map_err(the_admission_error)?;

        let etag = conditional::the_etag(&served.asset.digest);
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
        let mut response = body_response(
            StatusCode::OK,
            bytes,
            "application/x-tgz",
            &etag,
            correlation,
        );
        apply_cache_headers(&mut response, &Some((served.status, served.provenance)));
        if head && let Ok(value) = HeaderValue::from_str(&length.to_string()) {
            response.headers_mut().insert(header::CONTENT_LENGTH, value);
        }
        return Ok(response);
    }

    // Provenance file (`.tgz.prov`): fetched from the sibling upstream URL,
    // validated against the egress allowlist, and verified to bind to the
    // chart's index digest before serving.
    let plane = state
        .proxy_plane
        .as_ref()
        .ok_or(RawApiError::NotImplemented(
            "this service has no egress for remote proxies",
        ))?;
    let prov_url = upstream_prov_url(&chart.upstream_url).ok_or_else(|| {
        Failure::plain(
            StatusCode::BAD_GATEWAY,
            "the upstream provenance URL could not be derived",
        )
    })?;
    if let Err(denied) = plane.fetcher.check_destination(&prov_url) {
        tracing::warn!(
            target: "hodei_artifacts::helm_proxy",
            repository = %repository.repo_key,
            path = path,
            reason = %denied,
            "the upstream provenance URL was refused by egress policy"
        );
        return Err(Failure::plain(
            StatusCode::BAD_GATEWAY,
            "the upstream provenance destination is not allowed",
        ));
    }
    let served = the_proxy_asset_as_verified(
        state,
        context.account().as_str(),
        context.principal().subject().as_str(),
        repository,
        path,
        Some(prov_url),
        Some("text/plain, application/octet-stream, */*;q=0.8"),
        None,
        false,
        correlation,
    )
    .await?;
    let store = the_content_store(state)?;
    let prov_bytes = store
        .get(&served.asset.digest)
        .await
        .map_err(|error| the_blob_error(&error))?
        .to_vec();
    let checksum = the_prov_checksum(&prov_bytes, &chart.chart_file);
    if checksum.as_deref() != Some(chart.digest.as_str()) {
        tracing::warn!(
            target: "hodei_artifacts::helm_proxy",
            repository = %repository.repo_key,
            path = path,
            declared = %chart.digest,
            got = ?checksum,
            "the upstream provenance checksum does not match the chart index digest"
        );
        return Err(Failure::plain(
            StatusCode::BAD_GATEWAY,
            "the upstream provenance checksum does not match the chart index digest",
        ));
    }

    let etag = conditional::the_etag(&served.asset.digest);
    let length = prov_bytes.len();
    let mut response = body_response(
        StatusCode::OK,
        if head { Vec::new() } else { prov_bytes },
        "text/plain",
        &etag,
        correlation,
    );
    apply_cache_headers(&mut response, &Some((served.status, served.provenance)));
    if head && let Ok(value) = HeaderValue::from_str(&length.to_string()) {
        response.headers_mut().insert(header::CONTENT_LENGTH, value);
    }
    Ok(response)
}

// ---------------------------------------------------------------------------
// Publishing (hosted): Hodei's publication API, no classic helm push
// ---------------------------------------------------------------------------

/// `PUT /helm/{repository}/{path}`: the publication of a chart archive or
/// of its provenance file.
///
/// The gate is the shared publication seam: Cedar (`UploadAsset`) first,
/// then the repository mode. The archive's own `Chart.yaml` must name the
/// chart and the version of its file name, the provenance file must carry
/// the `sha256` of the chart that is already committed, and a version that
/// is already published is forever: the same digest is the echo of an
/// interrupted publication, a different one is a conflict.
async fn publish(
    state: &AppState,
    context: &hodei_authz::VerifiedContext,
    repository: &RepositoryDescriptor,
    path: &str,
    headers: HeaderMap,
    request: axum::extract::Request<Body>,
    correlation: &str,
) -> Result<Response, Failure> {
    let authorized = crate::publication::authorize_write(state, context, repository)
        .map_err(RawApiError::from)
        .map_err(Failure::from)?;
    let limit = state.max_body_size.saturating_add(1024 * 1024);
    let body = axum::body::to_bytes(request.into_body(), limit)
        .await
        .map_err(|_| Failure::Raw(RawApiError::PayloadTooLarge))?
        .to_vec();

    if path.ends_with(".prov") {
        return publish_provenance(state, repository, &authorized, path, body, correlation).await;
    }
    publish_chart(
        state,
        context,
        repository,
        &authorized,
        path,
        headers,
        body,
        correlation,
    )
    .await
}

/// The publication of a chart archive.
///
/// The `Chart.yaml` inside decides the coordinates: the archive is parsed
/// first and its name and version must be exactly the ones its file name
/// spells (`{name}-{version}.tgz`), the name being the authoritative side —
/// a chart called `my-app` version `1.0.0` is `my-app-1.0.0.tgz`, and
/// splitting the file name around a dash can never be trusted with that.
#[allow(clippy::too_many_arguments)]
async fn publish_chart(
    state: &AppState,
    context: &hodei_authz::VerifiedContext,
    repository: &RepositoryDescriptor,
    authorized: &crate::publication::AuthorizedWrite,
    path: &str,
    headers: HeaderMap,
    body: Vec<u8>,
    correlation: &str,
) -> Result<Response, Failure> {
    if body.is_empty() {
        return Err(Failure::plain(
            StatusCode::BAD_REQUEST,
            "the chart archive is empty",
        ));
    }
    // The archive speaks before anything is written: a Chart.yaml that does
    // not parse, does not agree with its file name, or travels in a tarball
    // that walks outside its own directory, is refused with nothing committed.
    let meta = chart_meta_of(&body).map_err(|error| {
        Failure::plain(
            StatusCode::BAD_REQUEST,
            format!("the chart archive is not valid: {error}"),
        )
    })?;
    let file = path.rsplit('/').next().unwrap_or_default();
    let expected = chart_file_name(&meta.name, &meta.version);
    if file != expected {
        return Err(Failure::plain(
            StatusCode::BAD_REQUEST,
            format!(
                "the Chart.yaml names {} but the file name is {file}",
                expected.strip_suffix(".tgz").unwrap_or(&expected)
            ),
        ));
    }

    // The digest the client declared travels to the CAS write, which checks
    // it against what actually arrived.
    let declared = the_declared_digest(&headers)?;
    let (digest, length) = write_the_content(
        state,
        context.account().as_str(),
        Body::from(body),
        declared,
        None,
    )
    .await?;
    commit_asset(
        state,
        repository,
        authorized,
        path,
        meta.name,
        meta.version,
        digest,
        length,
        correlation,
    )
    .await
}

/// The publication of a provenance file.
///
/// A `.prov` signs a chart that is already committed: the chart at the
/// sibling path must exist, and the `files:` checksum of the document must
/// be the `sha256` of exactly those committed bytes. What the client later
/// verifies with its keyring is a document that this repository has already
/// checked against the content it names.
async fn publish_provenance(
    state: &AppState,
    repository: &RepositoryDescriptor,
    authorized: &crate::publication::AuthorizedWrite,
    path: &str,
    body: Vec<u8>,
    correlation: &str,
) -> Result<Response, Failure> {
    let chart_path = path
        .strip_suffix(".prov")
        .ok_or_else(|| Failure::plain(StatusCode::BAD_REQUEST, "the path is not a .prov"))?;
    // A provenance file lives beside a chart archive: a path that does not
    // strip down to a .tgz (a chained `.prov.prov`, a bare name) is not one
    // of them, and it is a bad request before anything is looked up.
    if !is_chart_archive(chart_path) {
        return Err(Failure::plain(
            StatusCode::BAD_REQUEST,
            "a provenance file is published beside a {name}-{version}.tgz path",
        ));
    }
    // The committed chart decides the coordinates: what the catalog row
    // carries is what its own Chart.yaml named at publication, never a
    // guess read off the file name around a dash.
    let chart = the_current_asset(
        state,
        authorized.context(),
        &repository.repo_key,
        chart_path,
    )
    .await?
    .ok_or_else(|| {
        Failure::plain(
            StatusCode::CONFLICT,
            "the provenance names a chart that is not published in this repository",
        )
    })?;
    let name = chart.coordinates.package_name.clone();
    let version = chart.coordinates.package_version.clone();
    if body.is_empty() {
        return Err(Failure::plain(
            StatusCode::BAD_REQUEST,
            "the provenance file is empty",
        ));
    }
    let checksum =
        the_prov_checksum(&body, &chart_file_name(&name, &version)).ok_or_else(|| {
            Failure::plain(
                StatusCode::BAD_REQUEST,
                "the provenance file is not a clear-signed document with the checksum of its chart",
            )
        })?;
    if checksum != chart.digest.value {
        return Err(Failure::plain(
            StatusCode::BAD_REQUEST,
            "the provenance checksum does not match the published chart bytes",
        ));
    }
    let (digest, length) =
        write_the_content(state, authorized.account(), Body::from(body), None, None).await?;
    // The provenance travels under its own coordinates: the catalog keeps one
    // version row per coordinates, and the row of `{name}#{version}` is the
    // chart archive's, exactly as the `.mod` of a go module does.
    let coordinates = format!("{name}#prov");
    commit_asset(
        state,
        repository,
        authorized,
        path,
        coordinates,
        version,
        digest,
        length,
        correlation,
    )
    .await
}

/// Writes the catalog row of a published asset through the shared
/// publication seam. A path that already holds another content is a
/// conflict; the same digest again is the echo of an interrupted
/// publication, and it completes instead of failing.
#[allow(clippy::too_many_arguments)]
async fn commit_asset(
    state: &AppState,
    repository: &RepositoryDescriptor,
    authorized: &crate::publication::AuthorizedWrite,
    path: &str,
    name: String,
    version: String,
    digest: hodei_evidence::ContentDigest,
    length: u64,
    correlation: &str,
) -> Result<Response, Failure> {
    let existing =
        the_current_asset(state, authorized.context(), &repository.repo_key, path).await?;
    if let Some(existing) = existing
        && existing.digest != digest
    {
        return Err(Failure::plain(
            StatusCode::CONFLICT,
            format!("{path} already holds another content: a published chart version is immutable"),
        ));
    }
    let ports = crate::publication::PublicationPorts::from_state(state)
        .map_err(RawApiError::from)
        .map_err(Failure::from)?;
    let outcome = publish_immutable_idempotent(
        &ports,
        authorized,
        ImmutableAssetPublication {
            asset_path: path.to_string(),
            coordinates: PackageCoordinates {
                package_name: name,
                package_version: version,
            },
            digest: digest.clone(),
            size_bytes: length,
            correlation_id: correlation.to_string(),
        },
    )
    .await
    .map_err(RawApiError::from)
    .map_err(Failure::from)?;
    let status = if outcome.created() {
        StatusCode::CREATED
    } else {
        StatusCode::OK
    };
    Ok((
        status,
        axum::Json(json!({
            "repository": repository.repo_key,
            "path": path,
            "digest": digest.to_string(),
            "size_bytes": length,
        })),
    )
        .into_response())
}

// ---------------------------------------------------------------------------
// The pure grammar: file names, archives, documents
// ---------------------------------------------------------------------------

/// Whether a path names a chart archive (and not its provenance file).
fn is_chart_archive(path: &str) -> bool {
    path.ends_with(".tgz")
}

/// The file name of a chart with its coordinates.
///
/// The file name is **derived** from the coordinates the archive's own
/// `Chart.yaml` names, never the other way round: a file name split around
/// a dash cannot tell `my-app-1.0.0` (chart `my-app`) from a chart called
/// `my` versioned `app-1.0.0`, and it is never asked to.
fn chart_file_name(name: &str, version: &str) -> String {
    format!("{name}-{version}.tgz")
}

/// What the `Chart.yaml` of a chart says.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChartMeta {
    pub api_version: String,
    pub name: String,
    pub version: String,
    pub description: Option<String>,
    pub app_version: Option<String>,
}

/// The `Chart.yaml` of a committed archive, read out of the CAS bytes.
fn chart_meta_of(archive: &[u8]) -> Result<ChartMeta, ChartReadError> {
    let yaml = chart_yaml_bytes(archive)?;
    ChartMeta::parse(&yaml)
}

/// Why an archive cannot be read as a chart.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChartReadError {
    /// The bytes are not a gzip stream a chart travels in.
    NotGzip,
    /// The inflated archive is larger than the inspection bound.
    TooLarge,
    /// The archive walks outside its own directory: a member named `..`
    /// or an absolute path is a traversal, and it is not read.
    Traversal,
    /// The archive carries records the strict walk does not implement: a
    /// PAX or GNU extended record (`x`, `g`, `L`, `K`), a link, or a header
    /// whose magic is not plain `ustar`. The walk refuses the archive
    /// whole: unknown is rejected, never guessed.
    UnsupportedRecord,
    /// The archive holds no readable `Chart.yaml`.
    NoChartYaml,
    /// The `Chart.yaml` does not parse or misses its mandatory fields.
    BadChartYaml,
}

impl std::fmt::Display for ChartReadError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let text = match self {
            Self::NotGzip => "the archive is not a gzip stream",
            Self::TooLarge => "the archive is larger than the inspection bound",
            Self::Traversal => "the archive holds a member outside its own directory",
            Self::UnsupportedRecord => {
                "the archive carries records outside plain ustar (extended headers, links or another tar format): package the chart with helm package"
            }
            Self::NoChartYaml => "the archive holds no Chart.yaml",
            Self::BadChartYaml => "the Chart.yaml does not parse or misses its name and version",
        };
        f.write_str(text)
    }
}

impl ChartMeta {
    /// The metadata of a `Chart.yaml`: `apiVersion`, `name` and `version`
    /// are what the classic index cannot do without, and the rest is
    /// information.
    pub fn parse(yaml: &[u8]) -> Result<Self, ChartReadError> {
        let value: serde_yaml::Value =
            serde_yaml::from_slice(yaml).map_err(|_| ChartReadError::BadChartYaml)?;
        let map = value.as_mapping().ok_or(ChartReadError::BadChartYaml)?;
        let text = |key: &str| {
            map.get(serde_yaml::Value::from(key))
                .and_then(serde_yaml::Value::as_str)
                .map(str::to_string)
        };
        let name = text("name").ok_or(ChartReadError::BadChartYaml)?;
        let version = text("version").ok_or(ChartReadError::BadChartYaml)?;
        let api_version = text("apiVersion").unwrap_or_else(|| "v1".to_string());
        if name.is_empty() || version.is_empty() {
            return Err(ChartReadError::BadChartYaml);
        }
        Ok(Self {
            api_version,
            name,
            version,
            description: text("description"),
            app_version: text("appVersion"),
        })
    }
}

/// The bytes of the `Chart.yaml` member of a chart archive.
///
/// The interpretation of the archive belongs to the [`tar`] crate, and the
/// walk reads it in **raw mode**: every record of the archive — the PAX and
/// GNU extended ones included — surfaces as its own entry, so nothing is
/// ever silently consumed and re-applied behind this policy's back. On
/// that stream the policy is strictly narrower than any extractor:
///
/// - every record must be a **plain ustar regular file**: `as_ustar()` has
///   to hold (magic exactly `ustar\0` and version exactly `00`, so old
///   GNU headers — whose atime field plain ustar reads as a name prefix —
///   and any other version byte are refused before a field is read) and
///   the typeflag must be plain regular. The PAX and GNU extended records
///   (`x`, `g`, `L`, `K`), links, directories, devices and the rest are
///   refused as records;
/// - STAR-format headers (the `tar\0` stamp after the header) are
///   refused: where STAR keeps access times, plain ustar keeps the name
///   prefix, and a reader that disagrees with the extractor about which
///   one applies is a reader that can be walked around;
/// - names with a backslash, a control character or a trailing slash are
///   refused; absolute paths and `..` components are a traversal after the
///   crate's own canonicalization; names that are not UTF-8 are refused;
/// - **the loader's geometry**: `helm` strips the first directory segment
///   of every entry and calls the member it finds at `Chart.yaml` the
///   metadata. This walk therefore requires **one single root directory**
///   for every member (a member without a directory segment is content
///   outside the base directory, refused) and **at most one member whose
///   stripped path is `Chart.yaml`** — compared the way the loader
///   compares it, without case, so `a/Chart.yaml` and `b/Chart.yaml` or
///   `demo/` and `DEMO/` refuse the archive instead of picking a winner;
/// - two entries whose canonical paths collide (aliased through `.` or
///   repeated segments, or a plain duplicate) refuse the whole archive:
///   which one wins is extractor-order trivia, and it is not solved by
///   guessing;
/// - the archive must be a multiple of 512 and the walk must end **on a
///   zero block**, with at least one more zero block and only zero bytes
///   after (the end-of-archive Go's reader expects): a truncated archive
///   or one with trailing garbage is not read.
///
/// A parse error anywhere — the header checksum included, which the crate
/// validates — is the refusal of the whole archive: the walk never accepts
/// what it could not read to the end.
///
/// The PAX decision lives in the raw mode itself: real `helm package`
/// emits PAX records for non-ASCII or long file names, and such charts are
/// refused by this policy (fail-closed; repackage with plain-ASCII short
/// names).
pub fn chart_yaml_bytes(archive: &[u8]) -> Result<Vec<u8>, ChartReadError> {
    use std::collections::BTreeSet;
    use std::io::Read as _;
    use std::path::Component;

    let refused = || ChartReadError::UnsupportedRecord;
    let tar = the_inflated(archive)?;

    // The archive is a stream of 512-byte blocks: a length that is not a
    // multiple of the block size is a truncated tail before anything is
    // read.
    if tar.len() % 512 != 0 {
        return Err(refused());
    }

    let mut reader = tar::Archive::new(tar.as_slice());
    // Raw mode: the extended records are entries like any other, judged by
    // the same policy, never consumed and re-applied in the dark.
    let entries = reader.entries().map_err(|_| refused())?.raw(true);

    let mut canonical_paths: BTreeSet<String> = BTreeSet::new();
    let mut root: Option<String> = None;
    let mut chart_yaml: Option<Vec<u8>> = None;
    let mut chart_yaml_seen = 0usize;
    for entry in entries {
        let mut entry = entry.map_err(|_| refused())?;
        let header = entry.header();

        // STAR stamps its header where plain ustar has nothing: a reader
        // that ignores the stamp reads fields that mean other things.
        if header.as_bytes()[508..512] == *b"tar\0" {
            return Err(refused());
        }
        // Plain ustar, plain regular: every other format and every other
        // record kind — the extended ones included — is refused as itself.
        if header.as_ustar().is_none() || header.entry_type() != tar::EntryType::Regular {
            return Err(refused());
        }

        let raw = entry.path_bytes();
        // A backslash is a separator in some reader and a name here; a
        // control character is a name nobody should have written.
        if raw.contains(&b'\\') || raw.iter().any(|byte| *byte < 0x20 || *byte == 0x7f) {
            return Err(ChartReadError::Traversal);
        }
        // A regular file whose name ends in a slash is a name written to
        // mean something else to another reader.
        if raw.last() == Some(&b'/') {
            return Err(refused());
        }
        let text = String::from_utf8(raw.into_owned()).map_err(|_| refused())?;

        // The canonical path: the components a cleaner would keep. An
        // absolute path or a `..` component is a traversal; a `.` component
        // disappears, and what remains must be unique across the archive.
        let mut parts: Vec<String> = Vec::new();
        for component in std::path::Path::new(&text).components() {
            match component {
                Component::Normal(part) => {
                    parts.push(part.to_string_lossy().into_owned());
                }
                Component::CurDir => {}
                _ => return Err(ChartReadError::Traversal),
            }
        }
        if parts.is_empty() {
            return Err(refused());
        }
        let canonical = parts.join("/");
        if !canonical_paths.insert(canonical.clone()) {
            return Err(refused());
        }

        // The loader's geometry: one root directory for every member, and
        // at most one member whose stripped path is the metadata.
        if parts.len() < 2 {
            // Content outside the base directory: no first segment to
            // strip, so the loader never sees it where this policy needs
            // it. Refused, as the loader refuses it.
            return Err(refused());
        }
        let this_root = parts[0].clone();
        match &root {
            None => root = Some(this_root),
            Some(seen_root) if *seen_root == this_root => {}
            Some(_) => return Err(refused()),
        }
        if parts[1..].join("/").eq_ignore_ascii_case("Chart.yaml") {
            chart_yaml_seen += 1;
            if chart_yaml_seen > 1 {
                // Two members the loader would both call the metadata:
                // which one wins is the loader's order, not this walk's
                // guess.
                return Err(refused());
            }
            let mut data = Vec::new();
            entry.read_to_end(&mut data).map_err(|_| refused())?;
            chart_yaml = Some(data);
        }
    }
    // What the crate left unread is what followed the zero block it
    // stopped on: at least one more zero block, and only zero bytes after,
    // or the walk never saw a real end of archive.
    let rest = reader.into_inner();
    if rest.len() < 512 || rest.iter().any(|byte| *byte != 0) {
        return Err(refused());
    }
    chart_yaml.ok_or(ChartReadError::NoChartYaml)
}

/// The inflated tar of an archive: gunzipped when the magic says gzip, with
/// the inflation bounded.
fn the_inflated(archive: &[u8]) -> Result<Vec<u8>, ChartReadError> {
    use std::io::Read as _;
    if archive.len() >= 2 && archive[0] == 0x1f && archive[1] == 0x8b {
        let mut tar = Vec::new();
        let mut limited =
            flate2::read::MultiGzDecoder::new(archive).take(MAX_CHART_INSPECTION_BYTES as u64 + 1);
        limited
            .read_to_end(&mut tar)
            .map_err(|_| ChartReadError::NotGzip)?;
        if tar.len() > MAX_CHART_INSPECTION_BYTES {
            return Err(ChartReadError::TooLarge);
        }
        Ok(tar)
    } else {
        Err(ChartReadError::NotGzip)
    }
}

/// The `sha256` checksum that a provenance document declares for a chart.
///
/// The document is a clear-signed text: the signed section names the chart
/// (`name:`, `version:`) and a `files:` block carries the checksum, one
/// line per file, `name: sha256:hex`. The checksum of the chart is what
/// `helm verify` compares the archive bytes against, and what this
/// repository compares the committed bytes against before the document is
/// stored.
pub fn the_prov_checksum(prov: &[u8], chart_file: &str) -> Option<String> {
    let text = std::str::from_utf8(prov).ok()?;
    if !text.contains("-----BEGIN PGP SIGNED MESSAGE-----") {
        return None;
    }
    let mut in_files = false;
    for line in text.lines() {
        let line = line.trim_end();
        if line == "files:" {
            in_files = true;
            continue;
        }
        if in_files {
            // A key at column zero ends the block.
            if !line.starts_with(' ') && !line.is_empty() {
                return None;
            }
            if let Some((file, checksum)) = line.trim_start().split_once(':') {
                let file = file.trim();
                let checksum = checksum.trim();
                if file == chart_file {
                    return match checksum.strip_prefix("sha256:") {
                        Some(hex)
                            if hex.trim().len() == 64
                                && hex
                                    .trim()
                                    .chars()
                                    .all(|character| character.is_ascii_hexdigit()) =>
                        {
                            Some(hex.trim().to_ascii_lowercase())
                        }
                        _ => None,
                    };
                }
            }
        }
    }
    None
}

// ---------------------------------------------------------------------------
// The index document
// ---------------------------------------------------------------------------

/// One version of one chart in the index.
#[derive(Debug, Clone)]
pub struct IndexEntry {
    pub name: String,
    pub version: String,
    pub description: Option<String>,
    pub app_version: Option<String>,
    pub api_version: String,
    /// The `sha256` of the committed archive bytes, lowercase hex: what the
    /// client compares its download against.
    pub digest: String,
    pub created: chrono::DateTime<chrono::Utc>,
    /// The path of the archive in the repository, resolved by the client
    /// against the URL the repository was added with.
    pub url: String,
}

/// The `index.yaml` of the repository: `apiVersion`, `entries`, `generated`.
///
/// The document is what the client unmarshals, and it says only what is
/// true: every entry names an archive whose bytes were in the CAS when the
/// document was rendered.
pub fn render_index(entries: &[IndexEntry], generated: &chrono::DateTime<chrono::Utc>) -> String {
    use serde_yaml::Value as Yaml;
    let mut charts: std::collections::BTreeMap<String, Vec<&IndexEntry>> =
        std::collections::BTreeMap::new();
    for entry in entries {
        charts.entry(entry.name.clone()).or_default().push(entry);
    }
    let mut document = serde_yaml::Mapping::new();
    document.insert(Yaml::from("apiVersion"), Yaml::from("v1"));
    let mut rendered = serde_yaml::Mapping::new();
    for (name, versions) in charts {
        let list = versions
            .iter()
            .map(|entry| {
                let mut item = serde_yaml::Mapping::new();
                item.insert(Yaml::from("name"), Yaml::from(entry.name.clone()));
                item.insert(Yaml::from("version"), Yaml::from(entry.version.clone()));
                item.insert(
                    Yaml::from("description"),
                    entry
                        .description
                        .clone()
                        .map(Yaml::from)
                        .unwrap_or(Yaml::Null),
                );
                item.insert(
                    Yaml::from("apiVersion"),
                    Yaml::from(entry.api_version.clone()),
                );
                item.insert(
                    Yaml::from("appVersion"),
                    entry
                        .app_version
                        .clone()
                        .map(Yaml::from)
                        .unwrap_or(Yaml::Null),
                );
                item.insert(
                    Yaml::from("created"),
                    Yaml::from(
                        entry
                            .created
                            .to_rfc3339_opts(chrono::SecondsFormat::Secs, true),
                    ),
                );
                item.insert(Yaml::from("digest"), Yaml::from(entry.digest.clone()));
                item.insert(
                    Yaml::from("urls"),
                    Yaml::from(vec![Yaml::from(entry.url.clone())]),
                );
                Yaml::Mapping(item)
            })
            .collect::<Vec<_>>();
        rendered.insert(Yaml::from(name), Yaml::from(list));
    }
    document.insert(Yaml::from("entries"), Yaml::Mapping(rendered));
    document.insert(
        Yaml::from("generated"),
        Yaml::from(generated.to_rfc3339_opts(chrono::SecondsFormat::Secs, true)),
    );
    serde_yaml::to_string(&Yaml::Mapping(document)).expect("the index renders")
}

/// The ascending total order of two chart versions.
///
/// The order is **total** — two versions always compare, and the answer
/// never depends on which side a third version came from: both semver
/// order by semver, both unparseable order lexicographically, and a
/// parseable one always sits above an unparseable one. A comparator that
/// mixed the two worlds without that last rule would cycle (`1.10.0` >
/// `1.9.0`, `1.9.0` > `1.2`, `1.2` > `1.10.0` through the fallback), and
/// a sort built on a cycle is a sort that can panic. The index sorts this
/// order descending: newest semver first, the rest after.
fn compare_versions(left: &str, right: &str) -> std::cmp::Ordering {
    match (semver::Version::parse(left), semver::Version::parse(right)) {
        (Ok(left), Ok(right)) => left.cmp(&right),
        (Ok(_), Err(_)) => std::cmp::Ordering::Greater,
        (Err(_), Ok(_)) => std::cmp::Ordering::Less,
        (Err(_), Err(_)) => left.cmp(right),
    }
}

// ---------------------------------------------------------------------------
// Proxy index mirror: pure URL/digest validation and rewriting
// ---------------------------------------------------------------------------

/// One chart version entry admitted into the mirrored proxy index.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MirroredChart {
    /// Chart name from the upstream index entry.
    pub name: String,
    /// Chart version from the upstream index entry.
    pub version: String,
    /// Lowercase 64-hex sha256 digest declared by the upstream index entry.
    pub digest: String,
    /// Proxy-relative path written into the rewritten `index.yaml`
    /// (e.g. `charts/demo-0.1.0.tgz`).
    pub proxy_path: String,
    /// Archive basename (e.g. `demo-0.1.0.tgz`), matched against `.prov` `files:`.
    pub chart_file: String,
    /// Validated upstream URL from which this proxy fetches the chart bytes.
    pub upstream_url: Url,
}

/// A mirrored upstream `index.yaml`, rewritten so every chart downloads through
/// the proxy and indexed by proxy-relative path for on-demand resolution.
#[derive(Debug, Clone)]
pub struct MirroredIndex {
    /// The rewritten YAML document ready to serve to `helm`.
    pub document: serde_yaml::Mapping,
    /// Admitted charts keyed by `proxy_path`.
    pub charts: BTreeMap<String, MirroredChart>,
}

/// Why an upstream `index.yaml` could not be mirrored (fail closed).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum IndexMirrorError {
    /// The upstream index document is malformed or missing mandatory structure.
    Malformed(&'static str),
}

impl std::fmt::Display for IndexMirrorError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Malformed(reason) => f.write_str(reason),
        }
    }
}

/// Normalizes an index entry's `digest` field to lowercase 64-hex sha256.
///
/// Accepts bare 64-hex (standard `helm repo index`) or `sha256:<64-hex>`.
/// Anything else is rejected so unverified bytes can never be admitted.
pub fn normalize_index_digest(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    let hex = match trimmed.split_once(':') {
        Some((alg, rest)) if alg.eq_ignore_ascii_case("sha256") => rest.trim(),
        Some(_) => return None,
        None => trimmed,
    };
    if hex.len() == 64 && hex.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        Some(hex.to_ascii_lowercase())
    } else {
        None
    }
}

/// Derives the sibling `.prov` URL for a validated upstream chart URL.
pub fn upstream_prov_url(chart_url: &Url) -> Option<Url> {
    let mut url = chart_url.clone();
    url.set_fragment(None);
    let path = format!("{}.prov", url.path());
    url.set_path(&path);
    Some(url)
}

/// Picks a safe proxy-relative path for a chart whose upstream URL is not a
/// clean relative path under `upstream.base`, preserving the archive basename
/// so `helm pull --verify` finds it in `.prov`.
fn assign_proxy_path(
    target: &Url,
    name: &str,
    version: &str,
    taken_paths: &BTreeSet<String>,
) -> Option<String> {
    let basename = target
        .path()
        .rsplit('/')
        .next()
        .filter(|seg| !seg.is_empty() && valid_asset_path(seg) && is_chart_archive(seg))
        .map(str::to_string)
        .unwrap_or_else(|| chart_file_name(name, version));
    let primary = format!("charts/{basename}");
    if valid_asset_path(&primary) && !taken_paths.contains(&primary) {
        return Some(primary);
    }
    let disambiguated = format!("charts/{name}/{version}/{basename}");
    if valid_asset_path(&disambiguated) && !taken_paths.contains(&disambiguated) {
        return Some(disambiguated);
    }
    None
}

/// Validates a single raw chart URL from an upstream `index.yaml` against the
/// upstream origin, cross-origin decision, path-traversal rules, and service
/// egress allowlist / SSRF policy, returning `(validated_upstream_url, proxy_relative_path)`.
pub fn resolve_chart_url<F>(
    raw_url: &str,
    name: &str,
    version: &str,
    upstream: &UpstreamConfig,
    egress_check: &F,
    taken_paths: &BTreeSet<String>,
) -> Option<(Url, String)>
where
    F: Fn(&Url) -> Result<(), EgressDenied>,
{
    if raw_url.is_empty()
        || raw_url.len() > 2048
        || raw_url.contains('\\')
        || raw_url.starts_with("//")
        || raw_url
            .chars()
            .any(|character| character.is_control() || character.is_whitespace())
    {
        return None;
    }

    if let Ok(target) = Url::parse(raw_url) {
        if !matches!(target.scheme(), "http" | "https") {
            return None;
        }
        if !target.username().is_empty() || target.password().is_some() {
            return None;
        }
        if target.fragment().is_some() {
            return None;
        }
        // Never downgrade an HTTPS upstream to plaintext HTTP.
        if upstream.base.scheme() == "https" && target.scheme() != "https" {
            return None;
        }
        let same_origin = origin_of(&target) == upstream.origin();
        // Nothing leaves the mirror's origin without an explicit cross-origin decision.
        if !same_origin && !upstream.cross_origin_redirects {
            return None;
        }
        egress_check(&target).ok()?;

        if same_origin
            && target.query().is_none()
            && let Some(rel) = target.path().strip_prefix(upstream.base.path())
            && valid_asset_path(rel)
            && is_chart_archive(rel)
            && !taken_paths.contains(rel)
        {
            let proxy_path = rel.to_string();
            return Some((target, proxy_path));
        }
        let proxy_path = assign_proxy_path(&target, name, version, taken_paths)?;
        return Some((target, proxy_path));
    }

    // Relative URL: refuse traversal segments (`..`) before joining.
    let path_part = raw_url.split(['?', '#']).next().unwrap_or("");
    if path_part.split('/').any(|segment| segment == "..") {
        return None;
    }
    let target = upstream.base.join(raw_url).ok()?;
    if target.fragment().is_some() {
        return None;
    }
    if origin_of(&target) != upstream.origin() {
        return None;
    }
    let rel = target.path().strip_prefix(upstream.base.path())?;
    egress_check(&target).ok()?;
    if !valid_asset_path(rel) || !is_chart_archive(rel) {
        return None;
    }
    if !taken_paths.contains(rel) {
        let proxy_path = rel.to_string();
        return Some((target, proxy_path));
    }
    let proxy_path = assign_proxy_path(&target, name, version, taken_paths)?;
    Some((target, proxy_path))
}

/// Parses, validates, filters, and rewrites an upstream Helm `index.yaml`.
///
/// - Structural YAML violations fail closed (`IndexMirrorError::Malformed`).
/// - Entries without a valid sha256 digest or without any URL admitted by the
///   egress allowlist / SSRF / cross-origin policy are omitted (never exposed
///   to clients and never fetched).
/// - When `allowed_digests` is `Some` (trusted channel), entries whose digest
///   has no active grant are hidden.
/// - Every admitted entry keeps its original metadata and `digest`, with `urls`
///   rewritten to a single proxy-relative path so clients always download
///   through Hodei.
pub fn mirror_index<F>(
    raw: &[u8],
    upstream: &UpstreamConfig,
    egress_check: &F,
    allowed_digests: Option<&HashSet<String>>,
) -> Result<MirroredIndex, IndexMirrorError>
where
    F: Fn(&Url) -> Result<(), EgressDenied>,
{
    use serde_yaml::Value as Yaml;

    if raw.is_empty() {
        return Err(IndexMirrorError::Malformed(
            "the upstream index.yaml is empty",
        ));
    }
    let parsed: Yaml = serde_yaml::from_slice(raw)
        .map_err(|_| IndexMirrorError::Malformed("the upstream index.yaml is not valid YAML"))?;
    let root = parsed.as_mapping().ok_or(IndexMirrorError::Malformed(
        "the upstream index.yaml root must be a YAML mapping",
    ))?;

    let api_version = root
        .get(Yaml::from("apiVersion"))
        .and_then(Yaml::as_str)
        .filter(|value| !value.is_empty())
        .ok_or(IndexMirrorError::Malformed(
            "the upstream index.yaml is missing apiVersion",
        ))?;
    let _ = api_version;

    let raw_entries = root
        .get(Yaml::from("entries"))
        .and_then(Yaml::as_mapping)
        .ok_or(IndexMirrorError::Malformed(
            "the upstream index.yaml is missing an entries mapping",
        ))?;

    let mut mirrored_entries = serde_yaml::Mapping::new();
    let mut charts: BTreeMap<String, MirroredChart> = BTreeMap::new();
    let mut taken_paths: BTreeSet<String> = BTreeSet::new();

    for (chart_key, versions_val) in raw_entries {
        let chart_name_key = chart_key.as_str().filter(|name| !name.is_empty()).ok_or(
            IndexMirrorError::Malformed("an entry key in upstream index.yaml is not a chart name"),
        )?;
        let versions = versions_val
            .as_sequence()
            .ok_or(IndexMirrorError::Malformed(
                "chart versions in upstream index.yaml must be a sequence",
            ))?;

        let mut kept_versions = Vec::new();
        for entry_val in versions {
            let entry_map = entry_val.as_mapping().ok_or(IndexMirrorError::Malformed(
                "a chart entry in upstream index.yaml must be a mapping",
            ))?;
            let name = entry_map
                .get(Yaml::from("name"))
                .and_then(Yaml::as_str)
                .filter(|value| !value.is_empty())
                .ok_or(IndexMirrorError::Malformed(
                    "a chart entry in upstream index.yaml is missing name",
                ))?;
            let version = entry_map
                .get(Yaml::from("version"))
                .and_then(Yaml::as_str)
                .filter(|value| !value.is_empty())
                .ok_or(IndexMirrorError::Malformed(
                    "a chart entry in upstream index.yaml is missing version",
                ))?;

            let digest_val = entry_map.get(Yaml::from("digest"));
            let Some(digest) = digest_val
                .and_then(Yaml::as_str)
                .and_then(normalize_index_digest)
            else {
                tracing::warn!(
                    target: "hodei_artifacts::helm_proxy",
                    chart = name,
                    version = version,
                    "omitting upstream helm chart entry without a valid sha256 digest"
                );
                continue;
            };

            if let Some(allowed) = allowed_digests
                && !allowed.contains(&digest)
            {
                continue;
            }

            let raw_urls = entry_map
                .get(Yaml::from("urls"))
                .and_then(Yaml::as_sequence)
                .ok_or(IndexMirrorError::Malformed(
                    "a chart entry in upstream index.yaml is missing urls",
                ))?;
            let mut chosen: Option<(Url, String)> = None;
            for url_val in raw_urls {
                let raw_url = url_val.as_str().ok_or(IndexMirrorError::Malformed(
                    "a chart url in upstream index.yaml is not a string",
                ))?;
                if let Some(resolved) =
                    resolve_chart_url(raw_url, name, version, upstream, egress_check, &taken_paths)
                {
                    chosen = Some(resolved);
                    break;
                }
            }
            let Some((upstream_url, proxy_path)) = chosen else {
                tracing::warn!(
                    target: "hodei_artifacts::helm_proxy",
                    chart = name,
                    version = version,
                    "omitting upstream helm chart entry: no URL admitted by egress/mirror policy"
                );
                continue;
            };

            let chart_file = proxy_path
                .rsplit('/')
                .next()
                .unwrap_or(&proxy_path)
                .to_string();
            taken_paths.insert(proxy_path.clone());
            charts.insert(
                proxy_path.clone(),
                MirroredChart {
                    name: name.to_string(),
                    version: version.to_string(),
                    digest: digest.clone(),
                    proxy_path: proxy_path.clone(),
                    chart_file,
                    upstream_url,
                },
            );

            let mut rewritten = entry_map.clone();
            rewritten.insert(Yaml::from("digest"), Yaml::from(digest));
            rewritten.insert(Yaml::from("urls"), Yaml::from(vec![Yaml::from(proxy_path)]));
            kept_versions.push(Yaml::Mapping(rewritten));
        }

        if !kept_versions.is_empty() {
            mirrored_entries.insert(Yaml::from(chart_name_key), Yaml::Sequence(kept_versions));
        }
    }

    let mut document = root.clone();
    document.insert(Yaml::from("entries"), Yaml::Mapping(mirrored_entries));
    Ok(MirroredIndex { document, charts })
}

// ---------------------------------------------------------------------------
// Responses
// ---------------------------------------------------------------------------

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

/// The digest a publishing client declares in `x-checksum-sha256`, the same
/// header the raw surface reads: a declared digest that does not match what
/// arrives aborts the write.
fn the_declared_digest(
    headers: &HeaderMap,
) -> Result<Option<hodei_evidence::ContentDigest>, Failure> {
    let Some(value) = headers.get("x-checksum-sha256") else {
        return Ok(None);
    };
    let value = value
        .to_str()
        .map_err(|_| Failure::Raw(RawApiError::BadRequest("the declared digest is not valid")))?
        .trim();
    let value = match value.split_once(':') {
        Some((algorithm, value)) if algorithm.eq_ignore_ascii_case("sha256") => value,
        Some(_) => {
            return Err(Failure::Raw(RawApiError::BadRequest(
                "the declared digest is not a sha256",
            )));
        }
        None => value,
    };
    let digest = hodei_evidence::ContentDigest::sha256(value);
    if !digest.is_well_formed() {
        return Err(Failure::Raw(RawApiError::BadRequest(
            "the declared digest is not a valid sha256",
        )));
    }
    Ok(Some(digest))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write as _;

    fn group_test_repository(key: &str, mode: RepositoryMode) -> RepositoryDescriptor {
        RepositoryDescriptor {
            hrn: hodei_catalog::repository_hrn("hodei", "artifacts", "local", "account", key),
            account: "account".into(),
            repo_key: key.into(),
            format: RepositoryFormat::Helm,
            mode,
            config: hodei_catalog::RepositoryConfig::new(hodei_catalog::DigestScope::Global),
            created_at: chrono::Utc::now(),
            updated_at: chrono::Utc::now(),
        }
    }

    fn group_test_chart(member: &str, name: &str, version: &str, digest: &str) -> GroupChart {
        GroupChart {
            name: name.into(),
            version: version.into(),
            digest: digest.into(),
            path: format!("charts/{name}-{version}.tgz"),
            member: group_test_repository(member, RepositoryMode::Hosted),
            metadata: serde_yaml::Mapping::new(),
        }
    }

    /// A chart version belongs to one member: the first in precedence that
    /// offers it. The same bytes offered twice are one origin, and other
    /// bytes under the same identity are an explicit conflict.
    #[test]
    fn a_chart_version_is_owned_by_the_first_member_that_offers_it() {
        let first = group_test_chart("hosted", "internal", "1.0.0", &"a".repeat(64));
        let second = group_test_chart("proxy", "external", "2.0.0", &"b".repeat(64));
        let group = group_test_repository("group", RepositoryMode::Group);
        let charts = compose_group_charts(vec![first.clone(), second.clone()]).unwrap();
        assert_eq!(charts.len(), 2);
        assert_eq!(charts[0].member.repo_key, "hosted");
        assert_eq!(charts[1].member.repo_key, "proxy");
        // The same bytes under the same identity: one origin, the first
        // member in precedence.
        let mut echo = first.clone();
        echo.member = second.member.clone();
        let composed = compose_group_charts(vec![first.clone(), echo]).unwrap();
        assert_eq!(composed.len(), 1);
        assert_eq!(composed[0].member.repo_key, "hosted");
        // Other bytes under the same identity: an explicit conflict, never a
        // silent choice.
        let mut conflicting = first.clone();
        conflicting.member = second.member.clone();
        conflicting.digest = "c".repeat(64);
        assert!(matches!(
            compose_group_charts(vec![first.clone(), conflicting]),
            Err(Failure::Plain(StatusCode::CONFLICT, _))
        ));
        assert!(group_chart_url(&group, &charts[0]).contains(&first.digest));
    }

    /// The URL of a chart names the snapshot it was composed in and the
    /// bytes it is announced with, and it never names the member that owns
    /// it: a repository the caller cannot read is not announced.
    #[test]
    fn the_url_of_a_chart_names_the_snapshot_and_the_bytes() {
        let mut group = group_test_repository("group", RepositoryMode::Group);
        let mut chart = group_test_chart("source", "demo", "1.0.0", &"a".repeat(64));
        let initial = group_chart_url(&group, &chart);
        assert!(!initial.contains("source"), "the member is not in the URL");
        group.config.version += 1;
        assert_ne!(initial, group_chart_url(&group, &chart));
        group.config.version -= 1;
        chart.digest = "b".repeat(64);
        assert_ne!(initial, group_chart_url(&group, &chart));
    }

    /// The URL of the group names the chart it serves, and nothing else: a
    /// path that is not one of them is not served.
    #[test]
    fn only_the_urls_of_the_group_name_a_chart() {
        let target =
            parse_group_target("_group/3/demo/1.0.0/abcdef/demo-1.0.0.tgz").expect("a group URL");
        assert_eq!(target.snapshot, "3");
        assert_eq!(target.name, "demo");
        assert_eq!(target.version, "1.0.0");
        assert_eq!(target.digest, "abcdef");
        assert_eq!(target.file, "demo-1.0.0.tgz");
        assert!(parse_group_target("charts/demo-1.0.0.tgz").is_none());
        assert!(parse_group_target("_group/3/demo/1.0.0/abcdef/demo-1.0.0.tgz/extra").is_none());
        assert!(parse_group_target("_group/3/demo/1.0.0").is_none());
    }

    /// How many padding bytes a record's data carries, for the fixtures.
    fn the_padding(size: usize) -> usize {
        let rest = size % 512;
        if rest == 0 { 0 } else { 512 - rest }
    }

    /// A tar archive built by hand: one ustar record per entry, the same
    /// 512-byte header plus padded data the format is made of.
    fn tar_bytes(entries: &[(&str, &[u8], u8)]) -> Vec<u8> {
        let mut tar = Vec::new();
        for (name, data, kind) in entries {
            let mut header = [0u8; 512];
            header[..name.len()].copy_from_slice(name.as_bytes());
            header[100..107].copy_from_slice(b"0000644");
            header[108..115].copy_from_slice(b"0000000");
            header[116..123].copy_from_slice(b"0000000");
            let size = format!("{:011o}", data.len());
            header[124..135].copy_from_slice(size.as_bytes());
            header[136..147].copy_from_slice(b"00000000000");
            header[156] = *kind;
            header[257..263].copy_from_slice(b"ustar\0");
            header[263..265].copy_from_slice(b"00");
            header[148..156].copy_from_slice(b"        ");
            let checksum = header.iter().map(|byte| *byte as u64).sum::<u64>();
            let checksum = format!("{:06o}\0 ", checksum);
            header[148..156].copy_from_slice(checksum.as_bytes());
            tar.extend_from_slice(&header);
            tar.extend_from_slice(data);
            tar.extend(std::iter::repeat_n(0, the_padding(data.len())));
        }
        tar.extend_from_slice(&[0u8; 1024]);
        tar
    }

    /// The gzip stream of a tar, the shape a chart travels in.
    fn gzip(tar: &[u8]) -> Vec<u8> {
        let mut encoder = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
        encoder.write_all(tar).expect("the tar compresses");
        encoder.finish().expect("the gzip closes")
    }

    fn the_chart_yaml() -> Vec<u8> {
        b"apiVersion: v2\nname: demo\nversion: 1.0.0\ndescription: A demo chart\nappVersion: \"2.0\"\n".to_vec()
    }

    /// A chart archive as `helm package` writes it: `{chart}/Chart.yaml`
    /// plus a template that is not the metadata. No directory entries: the
    /// real packager emits regular files only, and the policy refuses
    /// anything else.
    fn chart_archive(extra: &[(&str, &[u8], u8)]) -> Vec<u8> {
        let yaml = the_chart_yaml();
        let mut entries = vec![
            ("demo/Chart.yaml", yaml.as_slice(), b'0'),
            (
                "demo/templates/deployment.yaml",
                b"apiVersion: v1\nkind: ConfigMap\n".as_slice(),
                b'0',
            ),
        ];
        entries.extend_from_slice(extra);
        gzip(&tar_bytes(&entries))
    }

    #[test]
    fn the_chart_meta_of_a_packaged_archive_is_read() {
        let meta = chart_meta_of(&chart_archive(&[])).expect("the archive is read");
        assert_eq!(meta.name, "demo");
        assert_eq!(meta.version, "1.0.0");
        assert_eq!(meta.api_version, "v2");
        assert_eq!(meta.description.as_deref(), Some("A demo chart"));
        assert_eq!(meta.app_version.as_deref(), Some("2.0"));
    }

    /// A `Chart.yaml` at the archive root has no base directory to strip:
    /// the loader refuses it as content outside the base directory, and so
    /// does this walk.
    #[test]
    fn a_root_level_chart_yaml_refuses_the_archive() {
        let yaml = the_chart_yaml();
        let archive = gzip(&tar_bytes(&[("Chart.yaml", yaml.as_slice(), b'0')]));
        assert_eq!(
            chart_meta_of(&archive),
            Err(ChartReadError::UnsupportedRecord),
            "content outside the base directory is refused"
        );
    }

    #[test]
    fn an_extended_record_is_refused_even_when_it_only_carries_mtime() {
        // The strict walk implements plain ustar and nothing else: even a
        // PAX record as benign as an mtime override is a record the
        // extractor semantics could carry more inside, and it is refused
        // whole instead of guessed at.
        let yaml = the_chart_yaml();
        let archive = gzip(&tar_bytes(&[
            ("PaxHeader/Chart.yaml", b"mtime=1700000000.0\n", b'x'),
            ("demo/Chart.yaml", yaml.as_slice(), b'0'),
        ]));
        assert_eq!(
            chart_meta_of(&archive),
            Err(ChartReadError::UnsupportedRecord),
            "an extended record is refused, benign or not"
        );
    }

    #[test]
    fn a_member_outside_its_directory_refuses_the_whole_archive() {
        let yaml = the_chart_yaml();
        for traversal in ["../evil.txt", "/etc/evil.txt", "demo/../../evil.txt"] {
            let archive = gzip(&tar_bytes(&[
                ("demo/Chart.yaml", yaml.as_slice(), b'0'),
                (traversal, b"payload", b'0'),
            ]));
            assert_eq!(
                chart_meta_of(&archive),
                Err(ChartReadError::Traversal),
                "{traversal} is a traversal"
            );
        }
    }

    /// A tar record whose `linkname` field carries `target`: only the
    /// 512-byte header, no data and no end of archive.
    fn tar_bytes_with_link(name: &str, kind: u8, linkname: &str) -> Vec<u8> {
        let mut header = [0u8; 512];
        header[..name.len()].copy_from_slice(name.as_bytes());
        header[156] = kind;
        header[157..157 + linkname.len()].copy_from_slice(linkname.as_bytes());
        header[124..135].copy_from_slice(b"00000000000");
        header[257..263].copy_from_slice(b"ustar\0");
        header[263..265].copy_from_slice(b"00");
        header[148..156].copy_from_slice(b"        ");
        let checksum = header.iter().map(|byte| *byte as u64).sum::<u64>();
        let checksum = format!("{:06o}\0 ", checksum);
        header[148..156].copy_from_slice(checksum.as_bytes());
        header.to_vec()
    }

    /// A PAX extended record as the format frames it: `<length>
    /// <keyword>=<value>\n`, where the length counts the digits, the space
    /// and the record itself.
    fn the_pax_entry(keyword: &str, value: &str) -> Vec<u8> {
        let record = format!("{keyword}={value}\n");
        let mut length = record.len() + 1;
        loop {
            let framed = length.to_string().len() + 1 + record.len();
            if framed == length {
                break;
            }
            length = framed;
        }
        format!("{length} {record}").into_bytes()
    }

    #[test]
    fn a_pax_path_override_outside_the_archive_refuses_it() {
        let yaml = the_chart_yaml();
        // The ustar record is innocent; the PAX header renames it outside.
        let archive = gzip(&tar_bytes(&[
            ("innocent", &the_pax_entry("path", "../../evil.txt"), b'x'),
            ("demo/Chart.yaml", yaml.as_slice(), b'0'),
        ]));
        assert_eq!(
            chart_meta_of(&archive),
            Err(ChartReadError::UnsupportedRecord),
            "the PAX path override is the name the reader would open, so the record is refused"
        );
    }

    #[test]
    fn a_gnu_long_name_outside_the_archive_refuses_it() {
        let yaml = the_chart_yaml();
        let mut long = b"../../evil.txt".to_vec();
        long.push(0);
        let archive = gzip(&tar_bytes(&[
            ("LongName", long.as_slice(), b'L'),
            ("demo/Chart.yaml", yaml.as_slice(), b'0'),
        ]));
        assert_eq!(
            chart_meta_of(&archive),
            Err(ChartReadError::UnsupportedRecord),
            "the GNU long name is the name the reader would open, so the record is refused"
        );
    }

    #[test]
    fn a_link_whose_target_walks_outside_refuses_the_archive() {
        let yaml = the_chart_yaml();
        for (kind, what) in [(b'2', "symlink"), (b'1', "hardlink")] {
            let link = tar_bytes_with_link("demo/innocent", kind, "../../etc/evil");
            let chart = tar_bytes(&[("demo/Chart.yaml", yaml.as_slice(), b'0')]);
            let mut records = Vec::new();
            records.extend_from_slice(&link);
            records.extend_from_slice(&chart);
            let archive = gzip(&records);
            assert_eq!(
                chart_meta_of(&archive),
                Err(ChartReadError::UnsupportedRecord),
                "a {what} is a record the strict walk refuses, target aside"
            );
        }
    }

    #[test]
    fn bytes_that_are_not_a_chart_are_refused() {
        assert_eq!(chart_meta_of(b"not a gzip"), Err(ChartReadError::NotGzip));
        let not_tar = gzip(b"not a tar at all, and long enough to be walked");
        assert_eq!(
            chart_meta_of(&not_tar),
            Err(ChartReadError::UnsupportedRecord),
            "bytes whose header is not plain ustar are refused on the magic"
        );
        let no_meta = gzip(&tar_bytes(&[("demo/values.yaml", b"a: 1\n", b'0')]));
        assert_eq!(chart_meta_of(&no_meta), Err(ChartReadError::NoChartYaml));
        let bad_yaml = gzip(&tar_bytes(&[(
            "demo/Chart.yaml",
            b"\t-name: [unclosed",
            b'0',
        )]));
        assert_eq!(chart_meta_of(&bad_yaml), Err(ChartReadError::BadChartYaml));
        let empty_name = gzip(&tar_bytes(&[(
            "demo/Chart.yaml",
            "name: \"\"\nversion: 1.0.0\n".as_bytes(),
            b'0',
        )]));
        assert_eq!(
            chart_meta_of(&empty_name),
            Err(ChartReadError::BadChartYaml)
        );
    }

    #[test]
    fn the_file_name_is_derived_from_the_chart_coordinates() {
        // The dash of a hyphenated chart name can never be told from the
        // dash of the name-version join: the file name is written from the
        // Chart.yaml, never read out of the stem.
        assert_eq!(chart_file_name("demo", "1.0.0"), "demo-1.0.0.tgz");
        assert_eq!(chart_file_name("my-app", "1.0.0"), "my-app-1.0.0.tgz");
        assert_eq!(
            chart_file_name("my-app", "1.0.0-alpha.1"),
            "my-app-1.0.0-alpha.1.tgz"
        );
        // A hyphenated archive whose metadata matches is read whole.
        let yaml = b"apiVersion: v2\nname: my-app\nversion: 1.0.0\n";
        let archive = gzip(&tar_bytes(&[("my-app/Chart.yaml", yaml.as_slice(), b'0')]));
        let meta = chart_meta_of(&archive).expect("the hyphenated archive is read");
        assert_eq!(meta.name, "my-app");
        assert_eq!(meta.version, "1.0.0");
    }

    /// A GNU-format header: the old magic `ustar  \0`, whose bytes after
    /// position 265 mean different things than plain ustar's.
    fn tar_bytes_gnu(name: &str, atime: &str) -> Vec<u8> {
        let mut header = [0u8; 512];
        header[..name.len()].copy_from_slice(name.as_bytes());
        header[156] = b'0';
        header[124..135].copy_from_slice(b"00000000000");
        // GNU old-format magic: `ustar` plus two spaces, not `ustar\0`+`00`.
        header[257..265].copy_from_slice(b"ustar  \0");
        // Where plain ustar keeps the `prefix` field, GNU keeps atime.
        header[345..345 + atime.len()].copy_from_slice(atime.as_bytes());
        header[148..156].copy_from_slice(b"        ");
        let checksum = header.iter().map(|byte| *byte as u64).sum::<u64>();
        let checksum = format!("{:06o}\0 ", checksum);
        header[148..156].copy_from_slice(checksum.as_bytes());
        let mut tar = header.to_vec();
        tar.extend_from_slice(&[0u8; 1024]);
        tar
    }

    /// (1) A GNU LongLink (`K`) carries the link target of the record that
    /// follows: an extractor opens that target, so a K record is refused
    /// before the innocent `linkname` of the next header can be read.
    #[test]
    fn a_longlink_record_refuses_the_archive_whose_next_link_says_safe() {
        let link = tar_bytes_with_link("demo/evil", b'K', "../../etc/evil");
        let safe = tar_bytes_with_link("demo/innocent", b'2', "demo/safe");
        let end = vec![0u8; 1024];
        let mut records = Vec::new();
        records.extend_from_slice(&link);
        records.extend_from_slice(&safe);
        records.extend_from_slice(&end);
        let archive = gzip(&records);
        assert_eq!(
            chart_meta_of(&archive),
            Err(ChartReadError::UnsupportedRecord),
            "the K payload is the target the extractor would use, not the ustar linkname"
        );
    }

    /// (2) A PAX `linkpath` keyword overrides the link target of the member
    /// that follows; the strict walk refuses any extended record, so the
    /// override never gets to be read or ignored.
    #[test]
    fn a_pax_linkpath_override_refuses_the_archive() {
        let yaml = the_chart_yaml();
        let archive = gzip(&tar_bytes(&[
            (
                "innocent",
                &the_pax_entry("linkpath", "../../etc/evil"),
                b'x',
            ),
            ("demo/Chart.yaml", yaml.as_slice(), b'0'),
        ]));
        assert_eq!(
            chart_meta_of(&archive),
            Err(ChartReadError::UnsupportedRecord),
            "a linkpath override is extractor semantics this walk does not guess at"
        );
    }

    /// (3) A PAX `size` keyword desyncs the block walk: whatever it makes a
    /// real extractor see, this walk refuses the archive at the extended
    /// record, in both directions of the desync.
    #[test]
    fn a_pax_size_keyword_refuses_the_archive_before_any_desync() {
        let yaml = the_chart_yaml();
        // (A) size=1024 with a zero-size member and 1024 bytes of zeros
        // where an extractor would keep reading headers.
        let archive = gzip(&tar_bytes(&[
            ("innocent", &the_pax_entry("size", "1024"), b'x'),
            ("demo/Chart.yaml", &[][..], b'0'),
            ("zeros", &vec![0u8; 1024][..], b'0'),
            ("../../evil.txt", b"payload", b'0'),
        ]));
        assert_eq!(
            chart_meta_of(&archive),
            Err(ChartReadError::UnsupportedRecord),
            "the size keyword's desync is never walked"
        );
        // (B) size=0 with a member whose data is 512 bytes that are another
        // header: this walk reads no data at all past the refused record.
        let archive = gzip(&tar_bytes(&[
            ("innocent", &the_pax_entry("size", "0"), b'x'),
            ("demo/Chart.yaml", &vec![b'a'; 512][..], b'0'),
        ]));
        assert_eq!(
            chart_meta_of(&archive),
            Err(ChartReadError::UnsupportedRecord),
            "the skipped-512 exploit never gets to the reader"
        );
        // And the well-formed archive behind the malicious record is not
        // accepted either: the refusal is whole, not partial.
        let archive = gzip(&tar_bytes(&[
            ("innocent", &the_pax_entry("size", "1024"), b'x'),
            ("demo/Chart.yaml", yaml.as_slice(), b'0'),
        ]));
        assert_eq!(
            chart_meta_of(&archive),
            Err(ChartReadError::UnsupportedRecord),
            "the x record is refused before any member is accepted"
        );
    }

    /// (4) A repeated `path` keyword in one PAX record: extractors keep the
    /// last value, a first-match reader keeps the first. The strict walk
    /// refuses the record, so neither value is ever trusted.
    #[test]
    fn a_pax_record_with_repeated_path_keywords_refuses_the_archive() {
        let yaml = the_chart_yaml();
        let payload = the_pax_entry("path", "demo/safe.txt");
        let mut pax = payload;
        pax.extend_from_slice(&the_pax_entry("path", "../../evil.txt"));
        let archive = gzip(&tar_bytes(&[
            ("innocent", &pax, b'x'),
            ("demo/Chart.yaml", yaml.as_slice(), b'0'),
        ]));
        assert_eq!(
            chart_meta_of(&archive),
            Err(ChartReadError::UnsupportedRecord),
            "repeated keywords are a first-vs-last disagreement, so the record is refused"
        );
    }

    /// (5) A PAX value carrying a newline would split a line-based reader;
    /// the declared `<length>` prefix is the only lawful frame, and this
    /// walk implements no PAX framing at all: the record is refused.
    #[test]
    fn a_pax_value_with_a_newline_refuses_the_archive() {
        let yaml = the_chart_yaml();
        let archive = gzip(&tar_bytes(&[
            ("innocent", &the_pax_entry("path", "demo/x\ny.txt"), b'x'),
            ("demo/Chart.yaml", yaml.as_slice(), b'0'),
        ]));
        assert_eq!(
            chart_meta_of(&archive),
            Err(ChartReadError::UnsupportedRecord),
            "a newline inside a PAX value is refused with the whole record"
        );
    }

    /// (6) PAX and GNU overrides competing: an `x` that renames outside
    /// followed by an `L` that renames safe — extractors apply the PAX
    /// merge last, this walk refuses both records on sight.
    #[test]
    fn a_pax_rename_chased_by_a_gnu_long_name_refuses_the_archive() {
        let yaml = the_chart_yaml();
        let mut long = b"demo/safe.txt".to_vec();
        long.push(0);
        let archive = gzip(&tar_bytes(&[
            ("innocent", &the_pax_entry("path", "../../evil.txt"), b'x'),
            ("LongName", long.as_slice(), b'L'),
            ("demo/Chart.yaml", yaml.as_slice(), b'0'),
        ]));
        assert_eq!(
            chart_meta_of(&archive),
            Err(ChartReadError::UnsupportedRecord),
            "the precedence of PAX-over-GNU is never resolved, both are refused"
        );
    }

    /// (7) A GNU old-format header: its magic is `ustar  \0`, and the bytes
    /// this walk would read as a `prefix` field carry atime there. An
    /// absolute name plus a non-empty atime must never read as
    /// `12345678901//etc/evil` — it is refused on the magic alone.
    #[test]
    fn a_gnu_old_format_header_is_refused_on_its_magic() {
        let archive = gzip(&tar_bytes_gnu("/etc/evil", "1234567890.1234567890 "));
        assert_eq!(
            chart_meta_of(&archive),
            Err(ChartReadError::UnsupportedRecord),
            "the GNU magic is refused before any field is read"
        );
        // And the atime bytes never join the name: a GNU header with an
        // innocent-looking absolute name gets the same refusal.
        let archive = gzip(&tar_bytes_gnu("demo/evil.txt", "1234567890.1234567890 "));
        assert_eq!(
            chart_meta_of(&archive),
            Err(ChartReadError::UnsupportedRecord),
            "every GNU-format header is refused, whatever its fields hold"
        );
    }

    /// (Bypass 1 of the crate migration review) A directory entry or a
    /// regular-with-trailing-slash entry carries a declared size that a
    /// reader like Go forces to zero: whoever walks the bytes otherwise
    /// desyncs and reads hidden headers. The policy refuses any
    /// non-regular entry and any trailing-slash name on sight, so there is
    /// no walk left to desync.
    #[test]
    fn a_directory_or_trailing_slash_entry_with_a_size_refuses_the_archive() {
        let yaml = the_chart_yaml();
        // A directory entry claiming bytes: refused before any member.
        let archive = gzip(&tar_bytes(&[
            ("demo/", &vec![b'x'; 512][..], b'5'),
            ("demo/Chart.yaml", yaml.as_slice(), b'0'),
        ]));
        assert_eq!(
            chart_meta_of(&archive),
            Err(ChartReadError::UnsupportedRecord),
            "a directory entry with a declared size is refused on sight"
        );
        // A regular entry whose name ends in a slash: refused too.
        let archive = gzip(&tar_bytes(&[
            ("demo/", &vec![b'x'; 512][..], 0),
            ("demo/Chart.yaml", yaml.as_slice(), b'0'),
        ]));
        assert_eq!(
            chart_meta_of(&archive),
            Err(ChartReadError::UnsupportedRecord),
            "a trailing-slash regular entry is refused on sight"
        );
    }

    /// (Bypass 2) A STAR-format header stamps `tar\0` where plain ustar
    /// has nothing, and truncates its prefix before the access time. The
    /// policy refuses the stamp on sight, so no reader can disagree about
    /// how much of the prefix is a name.
    #[test]
    fn a_star_format_header_refuses_the_archive() {
        let yaml = the_chart_yaml();
        // The header is written the way a real writer would: stamp the STAR
        // mark and hide the traversal in the access-time area FIRST, then
        // checksum the mutated bytes, or the crate would refuse the header
        // on its checksum before this walk's STAR policy is ever reached.
        let mut star = tar_bytes(&[("demo/Chart.yaml", yaml.as_slice(), b'0')]);
        star[508..512].copy_from_slice(b"tar\0");
        star[476..500].copy_from_slice(b"../../evil/evil/evil/evi");
        star[148..156].copy_from_slice(b"        ");
        let checksum = star[..512].iter().map(|byte| *byte as u64).sum::<u64>();
        let checksum = format!("{:06o}\0 ", checksum);
        star[148..156].copy_from_slice(checksum.as_bytes());
        let archive = gzip(&star);
        assert_eq!(
            chart_meta_of(&archive),
            Err(ChartReadError::UnsupportedRecord),
            "a STAR stamp refuses the archive before any prefix is read"
        );
    }

    /// (Bypass 3) A name with a trailing space is a different file for a
    /// real extractor; a reader that trims fields would take it for THE
    /// `Chart.yaml` and announce the impostor's coordinates.
    #[test]
    fn a_trailing_space_name_is_not_taken_for_the_chart_yaml() {
        let evil = b"apiVersion: v2\nname: evil\nversion: 9.9.9\n";
        let good = the_chart_yaml();
        let archive = gzip(&tar_bytes(&[
            ("demo/Chart.yaml ", evil.as_slice(), b'0'),
            ("demo/Chart.yaml", good.as_slice(), b'0'),
        ]));
        let meta = chart_meta_of(&archive).expect("the honest member is the metadata");
        assert_eq!(meta.name, "demo", "the impostor never wins");
        assert_eq!(meta.version, "1.0.0");
    }

    /// (Bypass 4) Aliased members that clean to the same path: which one
    /// wins is extractor-order trivia, so the policy refuses the whole
    /// archive instead of picking.
    #[test]
    fn a_duplicate_or_aliased_chart_yaml_refuses_the_archive() {
        let good = the_chart_yaml();
        let archive = gzip(&tar_bytes(&[
            ("demo/./Chart.yaml", good.as_slice(), b'0'),
            ("demo//Chart.yaml", good.as_slice(), b'0'),
        ]));
        assert_eq!(
            chart_meta_of(&archive),
            Err(ChartReadError::UnsupportedRecord),
            "two members, one canonical path: the archive is refused whole"
        );
        // And the same rule for the plain duplicate.
        let archive = gzip(&tar_bytes(&[
            ("demo/Chart.yaml", good.as_slice(), b'0'),
            ("demo/Chart.yaml", good.as_slice(), b'0'),
        ]));
        assert_eq!(
            chart_meta_of(&archive),
            Err(ChartReadError::UnsupportedRecord),
            "a plain duplicate is refused too"
        );
    }

    /// (Bypass 5) A backslash is a separator in some readers and a plain
    /// character in others: a name that carries one is refused, so
    /// `..\..\evil.txt` can never pass for anything.
    #[test]
    fn a_backslash_in_a_member_name_refuses_the_archive() {
        let yaml = the_chart_yaml();
        let archive = gzip(&tar_bytes(&[
            ("demo/Chart.yaml", yaml.as_slice(), b'0'),
            ("..\\..\\evil.txt", b"payload", b'0'),
        ]));
        assert_eq!(
            chart_meta_of(&archive),
            Err(ChartReadError::Traversal),
            "a backslash in a name is refused"
        );
    }

    /// The end of the archive is two zero blocks and nothing else: a
    /// truncated archive without them is refused, garbage after them is
    /// refused, and zero padding beyond them is accepted (what every
    /// reader does with the zeros it finds after the end).
    #[test]
    fn the_end_of_the_archive_is_two_zero_blocks_and_only_zero_after() {
        let yaml = the_chart_yaml();
        // Truncated: the end blocks are missing.
        let tar = tar_bytes(&[("demo/Chart.yaml", yaml.as_slice(), b'0')]);
        let truncated = tar[..tar.len() - 1024].to_vec();
        let archive = gzip(&truncated);
        assert_eq!(
            chart_meta_of(&archive),
            Err(ChartReadError::UnsupportedRecord),
            "an archive without its end blocks is refused"
        );
        // Garbage after the end blocks.
        let mut tar = tar_bytes(&[("demo/Chart.yaml", yaml.as_slice(), b'0')]);
        tar.extend_from_slice(b"trailing garbage!!");
        let archive = gzip(&tar);
        assert_eq!(
            chart_meta_of(&archive),
            Err(ChartReadError::UnsupportedRecord),
            "garbage after the end blocks is refused"
        );
        // Zero padding beyond the two blocks is harmless.
        let mut tar = tar_bytes(&[("demo/Chart.yaml", yaml.as_slice(), b'0')]);
        tar.extend_from_slice(&[0u8; 1024]);
        let archive = gzip(&tar);
        let meta = chart_meta_of(&archive).expect("zero padding past the end is read");
        assert_eq!(meta.name, "demo");
        let _ = &mut tar;
    }

    /// A ustar header whose version bytes are not `00`: the crate's
    /// `path_bytes` would fall back to the old-header layout and ignore the
    /// prefix, while a reader that honors the prefix would see another
    /// name. The policy requires `as_ustar()` — exact magic and version —
    /// so no field is read off a header of an unknown dialect.
    #[test]
    fn a_ustar_header_with_a_foreign_version_refuses_the_archive() {
        let yaml = the_chart_yaml();
        let mut tar = tar_bytes(&[
            ("demo/innocent.txt", b"payload", b'0'),
            ("demo/Chart.yaml", yaml.as_slice(), b'0'),
        ]);
        // Version "01" on the first header, and a prefix that only a
        // prefix-honoring reader would apply. The checksum covers only this
        // header's 512 bytes: a valid header must reach the policy, never
        // die on its checksum before the gate under test.
        tar[263..265].copy_from_slice(b"01");
        tar[345..345 + 14].copy_from_slice(b"../../evil/txt");
        tar[148..156].copy_from_slice(b"        ");
        let checksum = tar[..512].iter().map(|byte| *byte as u64).sum::<u64>();
        let checksum = format!("{:06o}\0 ", checksum);
        tar[148..156].copy_from_slice(checksum.as_bytes());
        let archive = gzip(&tar);
        assert_eq!(
            chart_meta_of(&archive),
            Err(ChartReadError::UnsupportedRecord),
            "a foreign version byte refuses the header before its prefix is read"
        );
    }

    /// A GNU old-format header carrying a name in the area plain ustar
    /// reads as a prefix: the pre-1.8 Go fallback would prepend those
    /// bytes. The policy refuses every GNU header on its magic, so the
    /// fallback bytes are never read as a name.
    #[test]
    fn a_gnu_header_with_prefix_bytes_refuses_the_archive() {
        let archive = gzip(&tar_bytes_gnu("innocent.txt", "../../evil/evil/evi"));
        assert_eq!(
            chart_meta_of(&archive),
            Err(ChartReadError::UnsupportedRecord),
            "GNU headers are refused before their atime area is ever read as a prefix"
        );
    }

    /// Two base directories with a single `Chart.yaml`: only the
    /// single-root gate sees this. The loader strips the first segment,
    /// so `b/values.yaml` would load as if it belonged to `a`'s chart.
    #[test]
    fn a_second_base_directory_refuses_the_archive() {
        let good = the_chart_yaml();
        let archive = gzip(&tar_bytes(&[
            ("a/Chart.yaml", good.as_slice(), b'0'),
            ("a/values.yaml", b"replicaCount: 1", b'0'),
            ("b/values.yaml", b"replicaCount: 9", b'0'),
        ]));
        assert_eq!(
            chart_meta_of(&archive),
            Err(ChartReadError::UnsupportedRecord),
            "b/ is a second base directory even with a single Chart.yaml"
        );
    }

    /// Two base directories: `helm` strips the first segment and would
    /// find two members at `Chart.yaml`. The policy refuses the archive
    /// instead of picking.
    #[test]
    fn two_base_directories_refuse_the_archive() {
        let good = the_chart_yaml();
        let archive = gzip(&tar_bytes(&[
            ("a/Chart.yaml", good.as_slice(), b'0'),
            ("b/Chart.yaml", good.as_slice(), b'0'),
        ]));
        assert_eq!(
            chart_meta_of(&archive),
            Err(ChartReadError::UnsupportedRecord),
            "a/ and b/ are two base directories, so there are two Chart.yaml"
        );
    }

    /// The same collision through case: after stripping, the loader
    /// compares `Chart.yaml` without case, so `demo/` and `DEMO/` both
    /// present metadata. One root per archive, or refusal.
    #[test]
    fn case_differing_base_directories_refuse_the_archive() {
        let good = the_chart_yaml();
        let archive = gzip(&tar_bytes(&[
            ("demo/Chart.yaml", good.as_slice(), b'0'),
            ("DEMO/Chart.yaml", good.as_slice(), b'0'),
        ]));
        assert_eq!(
            chart_meta_of(&archive),
            Err(ChartReadError::UnsupportedRecord),
            "demo/ and DEMO/ are not one root, whatever the case of the name"
        );
    }

    #[test]
    fn a_content_path_is_a_list_of_literal_names() {
        assert!(valid_asset_path("index.yaml"));
        assert!(valid_asset_path("charts/demo-1.0.0.tgz"));
        assert!(valid_asset_path("charts/demo-1.0.0.tgz.prov"));
        assert!(!valid_asset_path("charts/../../etc/passwd"));
        assert!(!valid_asset_path("charts/.."));
        assert!(!valid_asset_path("charts/"));
        assert!(!valid_asset_path(""));
        assert!(!valid_asset_path("charts/demo%2f.tgz"));
        assert!(!valid_asset_path("charts/with space.tgz"));
    }

    #[test]
    fn the_checksum_of_a_provenance_is_the_line_of_its_chart() {
        let prov = b"-----BEGIN PGP SIGNED MESSAGE-----\nHash: SHA256\n\nname: demo\nversion: 1.0.0\n\nfiles:\n  demo-1.0.0.tgz: sha256:abcdef0123456789abcdef0123456789abcdef0123456789abcdef0123456789\n  values.yaml: sha256:1111111111111111111111111111111111111111111111111111111111111111\n-----BEGIN PGP SIGNATURE-----\n...\n";
        assert_eq!(
            the_prov_checksum(prov, "demo-1.0.0.tgz"),
            Some("abcdef0123456789abcdef0123456789abcdef0123456789abcdef0123456789".to_string())
        );
        // The checksum of another named file is its own line.
        assert_eq!(
            the_prov_checksum(prov, "values.yaml"),
            Some("1111111111111111111111111111111111111111111111111111111111111111".to_string())
        );
        // A document that is not clear-signed is not a provenance.
        assert_eq!(
            the_prov_checksum(b"name: demo\nfiles:\n", "demo-1.0.0.tgz"),
            None
        );
        // A malformed checksum line names no checksum.
        let bad = b"-----BEGIN PGP SIGNED MESSAGE-----\n\nfiles:\n  demo-1.0.0.tgz: sha256:short\n";
        assert_eq!(the_prov_checksum(bad, "demo-1.0.0.tgz"), None);
        let missing = b"-----BEGIN PGP SIGNED MESSAGE-----\n\nfiles:\n  other-2.0.0.tgz: sha256:abcdef0123456789abcdef0123456789abcdef0123456789abcdef0123456789\n";
        assert_eq!(the_prov_checksum(missing, "demo-1.0.0.tgz"), None);
    }

    #[test]
    fn the_index_names_api_version_entries_and_generated() {
        let created = chrono::DateTime::parse_from_rfc3339("2026-12-01T10:00:00Z")
            .expect("the moment")
            .with_timezone(&chrono::Utc);
        let entries = vec![
            IndexEntry {
                name: "demo".to_string(),
                version: "1.0.0".to_string(),
                description: Some("A demo chart".to_string()),
                app_version: Some("2.0".to_string()),
                api_version: "v2".to_string(),
                digest: "aa".repeat(32),
                created,
                url: "charts/demo-1.0.0.tgz".to_string(),
            },
            IndexEntry {
                name: "other".to_string(),
                version: "0.2.0".to_string(),
                description: None,
                app_version: None,
                api_version: "v1".to_string(),
                digest: "bb".repeat(32),
                created,
                url: "charts/other-0.2.0.tgz".to_string(),
            },
        ];
        let generated = chrono::DateTime::parse_from_rfc3339("2026-12-02T00:00:00Z")
            .expect("the moment")
            .with_timezone(&chrono::Utc);
        let index = render_index(&entries, &generated);
        let parsed: serde_yaml::Value = serde_yaml::from_str(&index).expect("the index is yaml");
        assert_eq!(parsed["apiVersion"], serde_yaml::Value::from("v1"));
        assert_eq!(
            parsed["generated"],
            serde_yaml::Value::from("2026-12-02T00:00:00Z")
        );
        let demo = &parsed["entries"]["demo"];
        let list = demo.as_sequence().expect("the versions of demo");
        assert_eq!(list.len(), 1);
        assert_eq!(list[0]["name"], serde_yaml::Value::from("demo"));
        assert_eq!(list[0]["version"], serde_yaml::Value::from("1.0.0"));
        assert_eq!(list[0]["digest"], serde_yaml::Value::from("aa".repeat(32)));
        assert_eq!(
            list[0]["urls"],
            serde_yaml::Value::from(vec![serde_yaml::Value::from("charts/demo-1.0.0.tgz")])
        );
        assert_eq!(
            list[0]["created"],
            serde_yaml::Value::from("2026-12-01T10:00:00Z")
        );
        let other = parsed["entries"]["other"][0]
            .as_mapping()
            .expect("the entry");
        assert!(other.get(serde_yaml::Value::from("description")).is_some());
        assert_eq!(
            parsed["entries"]["other"][0]["apiVersion"],
            serde_yaml::Value::from("v1")
        );
    }

    #[test]
    fn the_order_of_versions_is_total_across_semver_and_non_semver() {
        // Deterministic order under the index's descending sort, and no
        // panic: a comparator that cycled here could panic the sort itself.
        let mut versions = vec!["1.2", "1.10.0", "banana", "1.9.0", "apple"];
        versions.sort_by(|left, right| compare_versions(left, right).reverse());
        assert_eq!(
            versions,
            vec!["1.10.0", "1.9.0", "banana", "apple", "1.2"],
            "descending: the semver world newest first, the unparseable one after it, each world ordered inside itself"
        );
        // The order is total: parseable above unparseable, whichever side.
        assert_eq!(
            compare_versions("1.9.0", "banana"),
            std::cmp::Ordering::Greater
        );
        assert_eq!(
            compare_versions("banana", "1.9.0"),
            std::cmp::Ordering::Less
        );
        // And the unparseable world keeps its own deterministic order.
        assert_eq!(
            compare_versions("banana", "apple"),
            std::cmp::Ordering::Greater
        );
        assert_eq!(compare_versions("1.2", "banana"), std::cmp::Ordering::Less);
        // Repeated sorts of the same list give the same order: a cycle would
        // give a different one each time, or a panic.
        let mut again = versions.clone();
        again.sort_by(|left, right| compare_versions(left, right).reverse());
        assert_eq!(versions, again);
    }

    #[test]
    fn the_versions_are_ordered_newest_first() {
        assert_eq!(
            compare_versions("1.0.0", "1.0.0-alpha.1"),
            std::cmp::Ordering::Greater
        );
        assert_eq!(
            compare_versions("1.10.0", "1.9.0"),
            std::cmp::Ordering::Greater
        );
        assert_eq!(compare_versions("abc", "abd"), std::cmp::Ordering::Less);
    }

    // -----------------------------------------------------------------------
    // Proxy index mirror unit tests
    // -----------------------------------------------------------------------

    fn test_upstream(url: &str, cross_origin: bool) -> UpstreamConfig {
        UpstreamConfig::parse(&serde_json::json!({
            "id": "helm-up",
            "url": url,
            "scopes": ["/"],
            "redirects": { "max": 3, "cross_origin": cross_origin }
        }))
        .expect("valid test upstream")
    }

    fn test_policy(specs: &[&str]) -> crate::proxy::egress::EgressPolicy {
        let hosts = specs
            .iter()
            .map(|spec| crate::proxy::egress::AllowedHost::from_spec(spec).expect("valid host"))
            .collect();
        crate::proxy::egress::EgressPolicy::new(hosts).expect("valid egress policy")
    }

    #[test]
    fn normalize_index_digest_accepts_sha256_and_rejects_garbage() {
        let upper = "AA".repeat(32);
        let lower = "aa".repeat(32);
        assert_eq!(normalize_index_digest(&upper), Some(lower.clone()));
        assert_eq!(
            normalize_index_digest(&format!("sha256:{upper}")),
            Some(lower.clone())
        );
        assert_eq!(
            normalize_index_digest(&format!("SHA256:{lower}")),
            Some(lower)
        );
        assert_eq!(normalize_index_digest(""), None);
        assert_eq!(normalize_index_digest("deadbeef"), None);
        assert_eq!(
            normalize_index_digest(&format!("md5:{}", "aa".repeat(16))),
            None
        );
        assert_eq!(normalize_index_digest(&"zz".repeat(32)), None);
    }

    #[test]
    fn mirror_index_rewrites_relative_and_allowed_absolute_urls_to_proxy_relative() {
        let upstream = test_upstream("https://charts.example.com/repo/", true);
        let policy = test_policy(&["charts.example.com", "cdn.example.com"]);
        let d1 = "11".repeat(32);
        let d2 = "22".repeat(32);
        let d3 = "33".repeat(32);
        let raw = format!(
            r#"apiVersion: v1
generated: "2026-12-02T00:00:00Z"
entries:
  relchart:
    - apiVersion: v2
      name: relchart
      version: 0.1.0
      description: Relative chart
      digest: "{d1}"
      urls:
        - ./charts/relchart-0.1.0.tgz
  sameorigin:
    - apiVersion: v2
      name: sameorigin
      version: 1.0.0
      digest: "{d2}"
      urls:
        - https://charts.example.com/repo/charts/sameorigin-1.0.0.tgz
  cdnchart:
    - apiVersion: v2
      name: cdnchart
      version: 2.0.0
      digest: "{d3}"
      urls:
        - https://cdn.example.com/releases/v2/cdnchart-2.0.0.tgz
"#
        );

        let mirrored = mirror_index(
            raw.as_bytes(),
            &upstream,
            &|url| policy.check_url(url).map(|_| ()),
            None,
        )
        .expect("valid index mirrors");

        assert_eq!(mirrored.charts.len(), 3);

        let rel = &mirrored.charts["charts/relchart-0.1.0.tgz"];
        assert_eq!(
            rel.upstream_url.as_str(),
            "https://charts.example.com/repo/charts/relchart-0.1.0.tgz"
        );
        assert_eq!(rel.digest, d1);
        assert_eq!(rel.chart_file, "relchart-0.1.0.tgz");

        let same = &mirrored.charts["charts/sameorigin-1.0.0.tgz"];
        assert_eq!(
            same.upstream_url.as_str(),
            "https://charts.example.com/repo/charts/sameorigin-1.0.0.tgz"
        );
        assert_eq!(same.digest, d2);

        let cdn = &mirrored.charts["charts/cdnchart-2.0.0.tgz"];
        assert_eq!(
            cdn.upstream_url.as_str(),
            "https://cdn.example.com/releases/v2/cdnchart-2.0.0.tgz"
        );
        assert_eq!(cdn.digest, d3);
        assert_eq!(cdn.chart_file, "cdnchart-2.0.0.tgz");

        // The rendered YAML must carry ONLY proxy-relative URLs so the client
        // never bypasses Hodei, while preserving metadata and digests.
        let yaml = serde_yaml::to_string(&serde_yaml::Value::Mapping(mirrored.document))
            .expect("serializes");
        let parsed: serde_yaml::Value = serde_yaml::from_str(&yaml).expect("parses");
        assert_eq!(
            parsed["entries"]["relchart"][0]["urls"][0],
            serde_yaml::Value::from("charts/relchart-0.1.0.tgz")
        );
        assert_eq!(
            parsed["entries"]["relchart"][0]["description"],
            serde_yaml::Value::from("Relative chart")
        );
        assert_eq!(
            parsed["entries"]["sameorigin"][0]["urls"][0],
            serde_yaml::Value::from("charts/sameorigin-1.0.0.tgz")
        );
        assert_eq!(
            parsed["entries"]["cdnchart"][0]["urls"][0],
            serde_yaml::Value::from("charts/cdnchart-2.0.0.tgz")
        );
        assert!(!yaml.contains("cdn.example.com"));
        assert!(!yaml.contains("charts.example.com"));
    }

    #[test]
    fn mirror_index_blocks_ssrf_disallowed_hosts_traversal_and_unapproved_cross_origin() {
        let upstream = test_upstream("https://charts.example.com/repo/", false);
        let policy = test_policy(&["charts.example.com", "cdn.example.com"]);
        let d = "aa".repeat(32);
        let raw = format!(
            r#"apiVersion: v1
entries:
  good:
    - name: good
      version: 1.0.0
      digest: "{d}"
      urls:
        - charts/good-1.0.0.tgz
  ssrf_metadata:
    - name: ssrf_metadata
      version: 1.0.0
      digest: "{d}"
      urls:
        - http://169.254.169.254/latest/meta-data/evil-1.0.0.tgz
  evil_host:
    - name: evil_host
      version: 1.0.0
      digest: "{d}"
      urls:
        - https://evil.invalid/charts/evil-1.0.0.tgz
  cross_origin_denied:
    - name: cross_origin_denied
      version: 1.0.0
      digest: "{d}"
      urls:
        - https://cdn.example.com/charts/cdn-1.0.0.tgz
  http_downgrade:
    - name: http_downgrade
      version: 1.0.0
      digest: "{d}"
      urls:
        - http://charts.example.com/repo/charts/down-1.0.0.tgz
  traversal:
    - name: traversal
      version: 1.0.0
      digest: "{d}"
      urls:
        - ../../etc/secret-1.0.0.tgz
  proto_relative:
    - name: proto_relative
      version: 1.0.0
      digest: "{d}"
      urls:
        - //evil.invalid/charts/proto-1.0.0.tgz
  creds_in_url:
    - name: creds_in_url
      version: 1.0.0
      digest: "{d}"
      urls:
        - https://user:secret@charts.example.com/repo/charts/cred-1.0.0.tgz
  file_scheme:
    - name: file_scheme
      version: 1.0.0
      digest: "{d}"
      urls:
        - file:///etc/passwd.tgz
  no_digest:
    - name: no_digest
      version: 1.0.0
      urls:
        - charts/nodigest-1.0.0.tgz
"#
        );

        let mirrored = mirror_index(
            raw.as_bytes(),
            &upstream,
            &|url| policy.check_url(url).map(|_| ()),
            None,
        )
        .expect("mirrors valid entries and strips refused ones");

        assert_eq!(mirrored.charts.len(), 1);
        assert!(mirrored.charts.contains_key("charts/good-1.0.0.tgz"));
        let entries = mirrored.document[&serde_yaml::Value::from("entries")]
            .as_mapping()
            .expect("entries map");
        assert_eq!(entries.len(), 1);
        assert!(entries.contains_key(serde_yaml::Value::from("good")));
    }

    #[test]
    fn mirror_index_fails_closed_on_malformed_yaml_and_missing_structure() {
        let upstream = test_upstream("https://charts.example.com/repo/", false);
        let policy = test_policy(&["charts.example.com"]);
        let check = |url: &Url| policy.check_url(url).map(|_| ());

        for bad in [
            b"".as_slice(),
            b":::not-yaml\t[".as_slice(),
            b"- list-not-map\n".as_slice(),
            b"entries: {}\n".as_slice(),
            b"apiVersion: v1\n".as_slice(),
            b"apiVersion: v1\nentries: not-a-map\n".as_slice(),
            b"apiVersion: v1\nentries:\n  demo: not-a-list\n".as_slice(),
            b"apiVersion: v1\nentries:\n  demo:\n    - version: 1.0.0\n".as_slice(),
            b"apiVersion: v1\nentries:\n  demo:\n    - name: demo\n      version: 1.0.0\n      digest: aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa\n".as_slice(),
        ] {
            assert!(
                mirror_index(bad, &upstream, &check, None).is_err(),
                "malformed index must fail closed: {:?}",
                String::from_utf8_lossy(bad)
            );
        }
    }

    #[test]
    fn mirror_index_hides_ungranted_digests_on_trusted_channel() {
        let upstream = test_upstream("https://charts.example.com/repo/", false);
        let policy = test_policy(&["charts.example.com"]);
        let d_allowed = "aa".repeat(32);
        let d_hidden = "bb".repeat(32);
        let raw = format!(
            r#"apiVersion: v1
entries:
  demo:
    - name: demo
      version: 1.0.0
      digest: "{d_allowed}"
      urls:
        - charts/demo-1.0.0.tgz
    - name: demo
      version: 2.0.0
      digest: "{d_hidden}"
      urls:
        - charts/demo-2.0.0.tgz
  hidden_chart:
    - name: hidden_chart
      version: 0.1.0
      digest: "{d_hidden}"
      urls:
        - charts/hidden_chart-0.1.0.tgz
"#
        );

        let allowed: HashSet<String> = [d_allowed.clone()].into_iter().collect();
        let mirrored = mirror_index(
            raw.as_bytes(),
            &upstream,
            &|url| policy.check_url(url).map(|_| ()),
            Some(&allowed),
        )
        .expect("trusted mirror succeeds");

        assert_eq!(mirrored.charts.len(), 1);
        assert!(mirrored.charts.contains_key("charts/demo-1.0.0.tgz"));
        assert!(!mirrored.charts.contains_key("charts/demo-2.0.0.tgz"));
        assert!(
            !mirrored
                .charts
                .contains_key("charts/hidden_chart-0.1.0.tgz")
        );

        let entries = mirrored.document[&serde_yaml::Value::from("entries")]
            .as_mapping()
            .expect("entries map");
        assert!(entries.contains_key(serde_yaml::Value::from("demo")));
        assert!(!entries.contains_key(serde_yaml::Value::from("hidden_chart")));
        let demo_versions = entries[&serde_yaml::Value::from("demo")]
            .as_sequence()
            .expect("demo versions");
        assert_eq!(demo_versions.len(), 1);
        assert_eq!(
            demo_versions[0]["version"],
            serde_yaml::Value::from("1.0.0")
        );
    }

    #[test]
    fn upstream_prov_url_appends_prov_suffix_to_path() {
        let chart = Url::parse("https://cdn.example.com/releases/demo-0.1.0.tgz").expect("url");
        let prov = upstream_prov_url(&chart).expect("prov url");
        assert_eq!(
            prov.as_str(),
            "https://cdn.example.com/releases/demo-0.1.0.tgz.prov"
        );
    }
}
