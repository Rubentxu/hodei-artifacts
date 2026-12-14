//! The administrative migration surface: `POST /migrations/inventory`
//! and `POST /migrations/import` (HSP-123 / HAR-29).
//!
//! Two phases, deliberately: **every** byte of the plan is downloaded,
//! hashed and checked against what the origin declared **before** a
//! single catalog row is written. A run that finds corruption stops
//! there and publishes nothing, which is also what makes the import
//! resumable: the next run re-plans, skips by digest what is already
//! present without moving bytes, and picks up where this one stopped.
//!
//! The answer of an import says what happened to every asset of the
//! plan: what was imported, what was already there, what was skipped
//! and what conflicts with another content. A conflict is never
//! reported as something that is present, and the digest the origin
//! asked for is never presented as the one that is stored.
//!
//! The origin only ever sees `GET`s — there is no code path here that
//! could write to it — so "rollback does not modify the source" is a
//! structural property, not a promise.

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use axum::{
    Json,
    extract::State,
    http::HeaderMap,
    response::{IntoResponse, Response},
};
use hodei_authz::VerifiedContext;
use hodei_catalog::{
    AssetDisposition, CatalogError, PackageCoordinates, Publication, RepositoryDescriptor,
    origin_of,
};
use hodei_evidence::domain::content::ContentDigest;
use hodei_hub::blob::CommitExpectation;
use sha1::{Digest as _, Sha1};
use sha2::Sha256;
use url::Url;

use crate::app_state::AppState;
use crate::handlers::{
    correlation_id,
    raw::{
        RawApiError, hex_of, the_blob_error, the_catalog, the_content_store, the_context,
        the_current_asset, the_decision, the_repository_in,
    },
};
use crate::migration::{
    self, AssetPlan, DestinationBinding, DestinationInfo, SourceAsset, SourceConfig, SourceKind,
    SourceRepository, plan_assets,
};
use crate::proxy::fetch::{FetchError, OriginGetOptions, ProxyFetcher, Secret};

/// The destination repositories a migration may touch are the ones the
/// raw surface serves: content addressed by path. The planner's format
/// rule is what additionally keeps maven content out of a raw
/// repository and the other way round.
const SERVED: &[hodei_catalog::RepositoryFormat] = &[
    hodei_catalog::RepositoryFormat::Raw,
    hodei_catalog::RepositoryFormat::Maven2,
];

/// Maximum number of search pages or directory listings read in one request.
const MAX_SEARCH_PAGES: usize = 1_000;

/// Maximum number of inventory items collected in one migration request.
const MAX_INVENTORY_ITEMS: usize = 50_000;

/// Maximum cumulative bytes read across all inventory responses in one request.
const MAX_INVENTORY_BYTES: u64 = 64 * 1024 * 1024;

/// Maximum cumulative artifact bytes downloaded in one import request.
const MAX_IMPORT_BYTES: u64 = 1024 * 1024 * 1024;

/// Overall wall-clock timeout spanning inventory pagination, walks, and downloads.
const DEFAULT_OVERALL_TIMEOUT: Duration = Duration::from_secs(300);

/// Maximum number of redirect hops followed per origin request.
const MAX_REDIRECTS: u8 = 5;

/// Resource and deadline budgets enforced across an entire migration request.
#[derive(Debug, Clone, Copy)]
pub struct MigrationBudget {
    /// Maximum cumulative bytes accepted across all inventory responses.
    pub max_inventory_bytes: u64,
    /// Maximum number of inventory items collected.
    pub max_items: usize,
    /// Maximum number of pagination pages or directory listings visited.
    pub max_search_pages: usize,
    /// Maximum cumulative artifact bytes downloaded in one import request.
    pub max_import_bytes: u64,
    /// Overall wall-clock timeout covering pagination, walks, and downloads.
    pub overall_timeout: Duration,
    /// Maximum redirect hops followed for a single origin request.
    pub max_redirects: u8,
}

impl Default for MigrationBudget {
    fn default() -> Self {
        Self {
            max_inventory_bytes: MAX_INVENTORY_BYTES,
            max_items: MAX_INVENTORY_ITEMS,
            max_search_pages: MAX_SEARCH_PAGES,
            max_import_bytes: MAX_IMPORT_BYTES,
            overall_timeout: DEFAULT_OVERALL_TIMEOUT,
            max_redirects: MAX_REDIRECTS,
        }
    }
}

#[derive(serde::Deserialize, utoipa::ToSchema)]
pub struct MigrationRequest {
    pub source: SourceConfig,
    /// Optional destination mapping: `[{"source_repository":
    /// "releases", "repository": "maven-hosted"}]`. Without an entry,
    /// the origin repository maps onto the destination of the same key.
    #[serde(default)]
    pub destinations: Option<Vec<serde_json::Value>>,
    #[serde(default)]
    pub dry_run: bool,
}

/// The origin, with its HTTP identity, egress-enforced fetcher, origin-bound
/// credentials, and request-wide resource budgets.
pub struct TheOrigin {
    kind: SourceKind,
    base: String,
    base_url: Url,
    origin: String,
    fetcher: ProxyFetcher,
    credentials: Option<(String, Secret)>,
    budget: MigrationBudget,
    deadline: tokio::time::Instant,
    inventory_bytes: AtomicU64,
    downloaded_bytes: AtomicU64,
}

impl std::fmt::Debug for TheOrigin {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TheOrigin")
            .field("kind", &self.kind)
            .field("origin", &self.origin)
            .field("has_credentials", &self.credentials.is_some())
            .field("budget", &self.budget)
            .finish_non_exhaustive()
    }
}

impl TheOrigin {
    fn open(state: &AppState, source: &SourceConfig) -> Result<Self, RawApiError> {
        let plane = state
            .proxy_plane
            .as_ref()
            .ok_or(RawApiError::NotImplemented(
                "this service has no egress configured for migrations",
            ))?;
        state
            .migration_import
            .validate()
            .map_err(|_| RawApiError::Unavailable)?;
        let budget = state.migration_import.the_budget();
        Self::open_with_fetcher(plane.fetcher.clone(), source, budget)
    }

    pub(crate) fn open_with_fetcher(
        fetcher: ProxyFetcher,
        source: &SourceConfig,
        budget: MigrationBudget,
    ) -> Result<Self, RawApiError> {
        if fetcher.is_offline() {
            return Err(RawApiError::Offline(
                "the service is offline and cannot contact migration origins",
            ));
        }
        let base = source.base_url.trim().trim_end_matches('/').to_string();
        let base_url = Url::parse(&base).map_err(|_| {
            RawApiError::BadRequest("the source base url must be an http or https url")
        })?;
        if !matches!(base_url.scheme(), "http" | "https") {
            return Err(RawApiError::BadRequest(
                "the source base url must be an http or https url",
            ));
        }
        if base_url.host().is_none() {
            return Err(RawApiError::BadRequest(
                "the source base url must include a host",
            ));
        }
        if !base_url.username().is_empty() || base_url.password().is_some() {
            return Err(RawApiError::BadRequest(
                "the source base url must not embed credentials",
            ));
        }
        if base_url.query().is_some() || base_url.fragment().is_some() {
            return Err(RawApiError::BadRequest(
                "the source base url must not include a query or fragment",
            ));
        }
        fetcher.check_destination(&base_url).map_err(|_| {
            RawApiError::Untrustworthy("the egress policy does not allow that destination")
        })?;
        let origin = origin_of(&base_url);
        let credentials = source.username.clone().map(|username| {
            (
                username,
                Secret::new(source.password.clone().unwrap_or_default()),
            )
        });
        let deadline = tokio::time::Instant::now() + budget.overall_timeout;
        Ok(Self {
            kind: source.kind,
            base,
            base_url,
            origin,
            fetcher,
            credentials,
            budget,
            deadline,
            inventory_bytes: AtomicU64::new(0),
            downloaded_bytes: AtomicU64::new(0),
        })
    }

    fn check_deadline(&self) -> Result<(), RawApiError> {
        if self
            .deadline
            .saturating_duration_since(tokio::time::Instant::now())
            .is_zero()
        {
            return Err(RawApiError::GatewayTimeout);
        }
        Ok(())
    }

    fn basic_credentials(&self) -> Option<(&str, &Secret)> {
        self.credentials
            .as_ref()
            .map(|(username, password)| (username.as_str(), password))
    }

    fn nexus_search_url(&self, token: Option<&str>) -> Result<Url, RawApiError> {
        let mut url = Url::parse(&format!("{}/service/rest/v1/search", self.base))
            .map_err(|_| RawApiError::BadRequest("the source base url is not valid"))?;
        {
            let mut query = url.query_pairs_mut();
            query.append_pair("pageSize", "1000");
            if let Some(token) = token {
                query.append_pair("continuationToken", token);
            }
        }
        Ok(url)
    }

    fn origin_path_url(&self, suffix: &str) -> Result<Url, RawApiError> {
        let url = Url::parse(&format!("{}{suffix}", self.base))
            .map_err(|_| RawApiError::BadRequest("the source base url is not valid"))?;
        if origin_of(&url) != self.origin {
            return Err(RawApiError::Untrustworthy(
                "the origin path left the authorized origin",
            ));
        }
        Ok(url)
    }

    fn artifactory_storage_url(
        &self,
        repository: &str,
        relative_path: &str,
        list: bool,
    ) -> Result<Url, RawApiError> {
        if !is_safe_repository_segment(repository)
            || (!relative_path.is_empty() && !is_safe_storage_subpath(relative_path))
        {
            return Err(RawApiError::Untrustworthy(
                "the origin returned an invalid storage path",
            ));
        }
        let raw = if list {
            format!("{}/api/storage/{repository}{relative_path}?list", self.base)
        } else {
            format!("{}/api/storage/{repository}{relative_path}", self.base)
        };
        let url = Url::parse(&raw).map_err(|_| {
            RawApiError::Untrustworthy("the origin returned an invalid storage path")
        })?;
        if origin_of(&url) != self.origin {
            return Err(RawApiError::Untrustworthy(
                "the origin returned an invalid storage path",
            ));
        }
        Ok(url)
    }

    async fn json(&self, url: Url) -> Result<serde_json::Value, RawApiError> {
        self.json_optional(url, false)
            .await?
            .ok_or(RawApiError::BadGateway(
                "the origin answered the inventory with an error",
            ))
    }

    async fn json_optional(
        &self,
        url: Url,
        optional: bool,
    ) -> Result<Option<serde_json::Value>, RawApiError> {
        self.check_deadline()?;
        let used = self.inventory_bytes.load(Ordering::Relaxed);
        if used >= self.budget.max_inventory_bytes {
            return Err(RawApiError::PayloadTooLarge);
        }
        let remaining_bytes = self.budget.max_inventory_bytes - used;
        let opened = self
            .fetcher
            .open_origin_get(
                url,
                OriginGetOptions {
                    credential_origin: &self.origin,
                    basic_credentials: self.basic_credentials(),
                    accept: Some("application/json"),
                    max_redirects: self.budget.max_redirects,
                    allow_cross_origin_redirects: true,
                    deadline: self.deadline,
                    max_bytes: remaining_bytes,
                },
            )
            .await;
        let mut opened = match opened {
            Ok(opened) => opened,
            Err(FetchError::NotFound | FetchError::Status(405 | 501)) if optional => {
                return Ok(None);
            }
            Err(error) => {
                return Err(map_fetch_error(
                    error,
                    "the origin could not be reached",
                    "the origin answered the inventory with an error",
                ));
            }
        };
        let mut guard = opened.guard(false);
        let mut body = Vec::new();
        let mut sha256 = Sha256::new();
        loop {
            let chunk = tokio::time::timeout_at(self.deadline, opened.chunk())
                .await
                .map_err(|_| RawApiError::GatewayTimeout)?
                .map_err(|error| {
                    map_fetch_error(
                        error,
                        "the origin inventory was interrupted",
                        "the origin answered the inventory with an error",
                    )
                })?;
            let Some(chunk) = chunk else { break };
            guard.push(chunk.len()).map_err(|error| {
                map_fetch_error(
                    error,
                    "the origin inventory was interrupted",
                    "the origin answered the inventory with an error",
                )
            })?;
            let next_total = self
                .inventory_bytes
                .fetch_add(chunk.len() as u64, Ordering::Relaxed)
                .saturating_add(chunk.len() as u64);
            if next_total > self.budget.max_inventory_bytes {
                return Err(RawApiError::PayloadTooLarge);
            }
            sha256.update(&chunk);
            body.extend_from_slice(&chunk);
        }
        let digest_hex = hex_of(&sha256.finalize());
        guard.finish(&digest_hex).map_err(|error| {
            map_fetch_error(
                error,
                "the origin inventory was interrupted",
                "the origin answered the inventory with an error",
            )
        })?;
        serde_json::from_slice::<serde_json::Value>(&body)
            .map(Some)
            .map_err(|_| RawApiError::BadGateway("the origin answered with something unreadable"))
    }

    /// Every artifact the origin stores, across the pagination.
    pub async fn assets(&self) -> Result<Vec<SourceAsset>, RawApiError> {
        match self.kind {
            SourceKind::Nexus => self.nexus_assets().await,
            SourceKind::Artifactory => Ok(self.artifactory_inventory().await?.0),
        }
    }

    async fn inventory_snapshot(
        &self,
    ) -> Result<(Vec<SourceAsset>, Vec<SourceRepository>), RawApiError> {
        match self.kind {
            SourceKind::Nexus => {
                let assets = self.nexus_assets().await?;
                let modalities = self.modalities().await?;
                Ok((assets, modalities))
            }
            SourceKind::Artifactory => self.artifactory_inventory().await,
        }
    }

    async fn nexus_assets(&self) -> Result<Vec<SourceAsset>, RawApiError> {
        let mut found = Vec::new();
        let mut raw_items = 0usize;
        let mut token: Option<String> = None;
        let mut seen_tokens: HashSet<String> = HashSet::new();
        for _ in 0..self.budget.max_search_pages {
            self.check_deadline()?;
            let url = self.nexus_search_url(token.as_deref())?;
            let body = self.json(url).await?;
            let items = body
                .get("items")
                .and_then(serde_json::Value::as_array)
                .ok_or(RawApiError::BadGateway(
                    "the origin answered with something unreadable",
                ))?;
            raw_items = raw_items.saturating_add(items.len());
            if raw_items > self.budget.max_items {
                return Err(RawApiError::BadGateway(
                    "the origin inventory exceeded the item budget",
                ));
            }
            let page_assets = migration::nexus_items_to_assets(items);
            if found.len().saturating_add(page_assets.len()) > self.budget.max_items {
                return Err(RawApiError::BadGateway(
                    "the origin inventory exceeded the item budget",
                ));
            }
            found.extend(page_assets);
            let next = body
                .get("continuationToken")
                .and_then(serde_json::Value::as_str)
                .map(str::to_string);
            match next {
                None => return Ok(found),
                Some(next) if !seen_tokens.insert(next.clone()) => {
                    return Err(RawApiError::BadGateway(
                        "the origin search pagination does not advance",
                    ));
                }
                Some(next) => token = Some(next),
            }
        }
        Err(RawApiError::BadGateway(
            "the origin search did not finish within the page budget",
        ))
    }

    async fn artifactory_inventory(
        &self,
    ) -> Result<(Vec<SourceAsset>, Vec<SourceRepository>), RawApiError> {
        let repositories = self.artifactory_repositories().await?;
        let mut found = Vec::new();
        let mut pages_visited = 0usize;
        let mut visited_dirs: HashSet<(String, String)> = HashSet::new();
        for repository in &repositories {
            if !migration::mode_accepts_migration(&repository.mode)
                || !matches!(repository.mode.as_str(), "local")
            {
                continue;
            }
            let mut queue: Vec<String> = vec![String::new()];
            visited_dirs.insert((repository.name.clone(), String::new()));
            while let Some(directory) = queue.pop() {
                self.check_deadline()?;
                if pages_visited >= self.budget.max_search_pages {
                    return Err(RawApiError::BadGateway(
                        "the origin search did not finish within the page budget",
                    ));
                }
                pages_visited += 1;
                // `directory` is "" at the repository root and `/a/b`
                // below it; child uris arrive with their own leading
                // slash, so the full path is a plain concatenation.
                let url = self.artifactory_storage_url(&repository.name, &directory, true)?;
                let body = self.json(url).await?;
                let children = body
                    .get("children")
                    .and_then(serde_json::Value::as_array)
                    .ok_or(RawApiError::BadGateway(
                        "the origin answered with something unreadable",
                    ))?;
                for child in children {
                    let Some(uri) = child.get("uri").and_then(serde_json::Value::as_str) else {
                        continue;
                    };
                    if !is_safe_storage_subpath(uri) {
                        return Err(RawApiError::Untrustworthy(
                            "the origin returned an invalid storage path",
                        ));
                    }
                    let full = format!("{directory}{uri}");
                    let is_folder = child
                        .get("folder")
                        .and_then(serde_json::Value::as_bool)
                        .unwrap_or(false);
                    if is_folder {
                        if visited_dirs.insert((repository.name.clone(), full.clone())) {
                            if pages_visited.saturating_add(queue.len())
                                >= self.budget.max_search_pages
                            {
                                return Err(RawApiError::BadGateway(
                                    "the origin search did not finish within the page budget",
                                ));
                            }
                            queue.push(full);
                        }
                        continue;
                    }
                    if found.len() >= self.budget.max_items {
                        return Err(RawApiError::BadGateway(
                            "the origin inventory exceeded the item budget",
                        ));
                    }
                    let info_url = self.artifactory_storage_url(&repository.name, &full, false)?;
                    let info = self.json(info_url).await?;
                    let mut asset = migration::artifactory_info_to_asset(
                        &repository.name,
                        full.trim_matches('/'),
                        &info,
                    );
                    asset.format = repository.format.clone();
                    found.push(asset);
                }
            }
        }
        Ok((found, repositories))
    }

    /// Reads the repositories the origin declares for the modality report.
    pub async fn modalities(&self) -> Result<Vec<SourceRepository>, RawApiError> {
        self.check_deadline()?;
        match self.kind {
            SourceKind::Nexus => {
                let url = self.origin_path_url("/service/rest/v1/repositories")?;
                let Some(body) = self.json_optional(url, true).await? else {
                    return Ok(Vec::new());
                };
                let entries = body.as_array().ok_or(RawApiError::BadGateway(
                    "the origin answered with something unreadable",
                ))?;
                Ok(migration::nexus_repositories_to_modalities(entries))
            }
            SourceKind::Artifactory => self.artifactory_repositories().await,
        }
    }

    async fn artifactory_repositories(&self) -> Result<Vec<SourceRepository>, RawApiError> {
        let url = self.origin_path_url("/api/repositories")?;
        let body = self.json(url).await?;
        let entries = body.as_array().ok_or(RawApiError::BadGateway(
            "the origin answered with something unreadable",
        ))?;
        Ok(migration::artifactory_repositories_to_modalities(entries))
    }

    /// Downloads one artifact into the content store, hashing while the
    /// bytes stream, and commits only if every checksum the origin declared
    /// holds. Cleanup is best effort; a timed-out remote commit has an
    /// uncertain outcome and may have stored an unreferenced blob.
    pub async fn fetch_and_verify(
        &self,
        state: &AppState,
        asset: &SourceAsset,
    ) -> Result<(ContentDigest, u64), RawApiError> {
        self.check_deadline()?;
        let url = Url::parse(&asset.download_url).map_err(|_| {
            RawApiError::Untrustworthy("the origin returned an invalid download url")
        })?;
        if self.base_url.scheme() == "https" && url.scheme() != "https" {
            return Err(RawApiError::Untrustworthy(
                "an https origin cannot direct downloads to plain http",
            ));
        }
        let downloaded = self.downloaded_bytes.load(Ordering::Relaxed);
        if downloaded > self.budget.max_import_bytes {
            return Err(RawApiError::PayloadTooLarge);
        }
        let remaining_import = self.budget.max_import_bytes.saturating_sub(downloaded);
        let artifact_budget = (state.max_body_size as u64).min(remaining_import);
        let mut opened = self
            .fetcher
            .open_origin_get(
                url,
                OriginGetOptions {
                    credential_origin: &self.origin,
                    basic_credentials: self.basic_credentials(),
                    accept: None,
                    max_redirects: self.budget.max_redirects,
                    allow_cross_origin_redirects: true,
                    deadline: self.deadline,
                    max_bytes: artifact_budget,
                },
            )
            .await
            .map_err(|error| {
                map_fetch_error(
                    error,
                    "the origin could not be reached",
                    "the origin did not serve the artifact",
                )
            })?;
        let mut guard = opened.guard(false);
        let store = the_content_store(state)?;
        let mut session = tokio::time::timeout_at(self.deadline, store.begin())
            .await
            .map_err(|_| RawApiError::GatewayTimeout)?
            .map_err(|error| the_blob_error(&error))?;
        let mut sha256 = Sha256::new();
        let mut sha1 = Sha1::new();
        let mut length: u64 = 0;
        loop {
            let chunk = match tokio::time::timeout_at(self.deadline, opened.chunk()).await {
                Ok(Ok(chunk)) => chunk,
                Ok(Err(error)) => {
                    let _ = tokio::time::timeout_at(self.deadline, session.abort()).await;
                    return Err(map_fetch_error(
                        error,
                        "the download was interrupted",
                        "the origin did not serve the artifact",
                    ));
                }
                Err(_) => {
                    let _ = tokio::time::timeout_at(self.deadline, session.abort()).await;
                    return Err(RawApiError::GatewayTimeout);
                }
            };
            let Some(chunk) = chunk else { break };
            if let Err(error) = guard.push(chunk.len()) {
                let _ = tokio::time::timeout_at(self.deadline, session.abort()).await;
                return Err(map_fetch_error(
                    error,
                    "the download was interrupted",
                    "the origin did not serve the artifact",
                ));
            }
            length = length.saturating_add(chunk.len() as u64);
            let next_total = self
                .downloaded_bytes
                .fetch_add(chunk.len() as u64, Ordering::Relaxed)
                .saturating_add(chunk.len() as u64);
            if length > state.max_body_size as u64 || next_total > self.budget.max_import_bytes {
                let _ = tokio::time::timeout_at(self.deadline, session.abort()).await;
                return Err(RawApiError::PayloadTooLarge);
            }
            sha256.update(&chunk);
            sha1.update(&chunk);
            match tokio::time::timeout_at(self.deadline, session.append(&chunk)).await {
                Ok(Ok(())) => {}
                Ok(Err(error)) => {
                    let _ = tokio::time::timeout_at(self.deadline, session.abort()).await;
                    return Err(the_blob_error(&error));
                }
                Err(_) => {
                    let _ = tokio::time::timeout_at(self.deadline, session.abort()).await;
                    return Err(RawApiError::GatewayTimeout);
                }
            }
        }
        let found_sha256 = hex_of(&sha256.finalize());
        let found_sha1 = hex_of(&sha1.finalize());
        if let Err(error) = guard.finish(&found_sha256) {
            let _ = tokio::time::timeout_at(self.deadline, session.abort()).await;
            return Err(map_fetch_error(
                error,
                "the download was interrupted",
                "the origin did not serve the artifact",
            ));
        }
        if asset.sha256.as_deref().is_some_and(|declared| {
            !migration::the_declared_checksum(declared, &found_sha256, "sha256")
        }) || asset.sha1.as_deref().is_some_and(|declared| {
            !migration::the_declared_checksum(declared, &found_sha1, "sha1")
        }) {
            let _ = tokio::time::timeout_at(self.deadline, session.abort()).await;
            return Err(RawApiError::BadGateway(
                "the content does not match the checksum the origin declared",
            ));
        }
        let digest = ContentDigest::sha256(found_sha256);
        let digest = tokio::time::timeout_at(
            self.deadline,
            session.commit(CommitExpectation { digest, length }),
        )
        .await
        .map_err(|_| RawApiError::GatewayTimeout)?
        .map_err(|error| the_blob_error(&error))?;
        Ok((digest, length))
    }
}

fn is_safe_repository_segment(name: &str) -> bool {
    !name.is_empty() && name != "." && name != ".." && !name.contains(['/', '\\', '?', '#', '@'])
}

fn is_safe_storage_subpath(path: &str) -> bool {
    let Some(rest) = path.strip_prefix('/') else {
        return false;
    };
    if rest.is_empty() || path.contains(['?', '#', '\\', '@']) {
        return false;
    }
    rest.split('/')
        .all(|segment| !segment.is_empty() && segment != "." && segment != "..")
}

fn map_fetch_error(
    error: FetchError,
    unreachable_message: &'static str,
    status_message: &'static str,
) -> RawApiError {
    match error {
        FetchError::Egress(_) => {
            RawApiError::Untrustworthy("the egress policy does not allow that destination")
        }
        FetchError::Redirect(reason) | FetchError::BadResponse(reason) => {
            RawApiError::Untrustworthy(reason)
        }
        FetchError::Timeout => RawApiError::GatewayTimeout,
        FetchError::TooLarge => RawApiError::PayloadTooLarge,
        FetchError::Offline => {
            RawApiError::Offline("the service is offline and cannot contact migration origins")
        }
        FetchError::Busy => RawApiError::Unavailable,
        FetchError::ChecksumMismatch | FetchError::ChecksumMissing => {
            RawApiError::BadGateway("the content does not match the checksum the origin declared")
        }
        FetchError::NotFound | FetchError::Status(_) | FetchError::Unauthorized(_) => {
            RawApiError::BadGateway(status_message)
        }
        FetchError::Unreachable | FetchError::Truncated | FetchError::OutOfScope => {
            RawApiError::BadGateway(unreachable_message)
        }
        FetchError::Credential => {
            RawApiError::BadRequest("the origin credentials could not be encoded")
        }
    }
}

/// `POST /migrations/inventory`
///
/// The pre-flight report: bytes, formats, paths, permissions and
/// modality support, with every difference spelled out. Reads the
/// origin and the catalog; writes nothing anywhere.
#[utoipa::path(
    post,
    path = "/api/v1/migrations/inventory",
    operation_id = "migrations_inventory",
    tag = "migrations",
    summary = "Informe previo de una migración desde Nexus o Artifactory",
    description = "Requiere Bearer verificado con el permiso de la superficie administrativa y egreso configurado en el deployment. Lee el origen solo por sus APIs públicas de lectura (búsqueda paginada de Nexus o árbol de storage de Artifactory) bajo presupuestos de bytes, items, páginas y un plazo global, y resuelve cada repositorio destino en la cuenta verificada: que exista, que se sirva en esta entrega y que admita escritura; el permiso de subida viaja en el informe aunque falte, como diferencia y no como fallo. No escribe nada en ningún lado: es el plan pre-vuelo, con totales, entrada por repositorio de origen, destino elegido, soporte de modalidades y la razón por la que se salta cada asset.",
    security(("bearer_auth" = [])),
    request_body(content = MigrationRequest, content_type = "application/json"),
    responses(
        (status = 200, description = "El informe pre-vuelo: totales de assets y bytes, entrada por repositorio de origen (formato, modo, destino elegido, assets, bytes, planeados, bytes planeados y saltados) e incompatibilidades explícitas con su razón.", body = Value, content_type = "application/json"),
        (status = 400, description = "El cuerpo no es un pedido interpretable (rechazo del extractor) o la configuración del origen no es válida: la URL base no es una URL http/https con host, embede credenciales o lleva query o fragmento; texto plano.", body = String, content_type = "text/plain; charset=utf-8"),
        (status = 401, description = "Credencial ausente o inválida; texto plano.", body = String, content_type = "text/plain; charset=utf-8", headers(("WWW-Authenticate" = String, description = "Desafío Bearer"))),
        (status = 413, description = "El inventario del origen supera el presupuesto de bytes por respuesta; texto plano.", body = String, content_type = "text/plain; charset=utf-8"),
        (status = 422, description = "El cuerpo es JSON pero no encaja en el pedido de migración (rechazo del extractor); texto plano.", body = String, content_type = "text/plain; charset=utf-8"),
        (status = 501, description = "El deployment no tiene egreso configurado para migraciones; texto plano.", body = String, content_type = "text/plain; charset=utf-8"),
        (status = 502, description = "El origen no es legible: respuesta inútil, inventario fuera del presupuesto de items o páginas, ruta de storage inválida o destino prohibido por la política de egreso; texto plano.", body = String, content_type = "text/plain; charset=utf-8"),
        (status = 503, description = "El servicio está offline, el egreso está saturado o el proveedor de autenticación no está disponible; texto plano.", body = String, content_type = "text/plain; charset=utf-8"),
        (status = 504, description = "El plazo global de la petición se agotó leyendo el origen o resolviendo los destinos; texto plano.", body = String, content_type = "text/plain; charset=utf-8")
    )
)]
pub async fn inventory(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(request): Json<MigrationRequest>,
) -> Result<Response, RawApiError> {
    let context = the_context(&state, &headers).await?;
    let client = TheOrigin::open(&state, &request.source)?;
    let (assets, modalities) = client.inventory_snapshot().await?;
    let (bindings, _descriptors) = tokio::time::timeout_at(
        client.deadline,
        the_destinations(&state, &context, &assets, &request.destinations),
    )
    .await
    .map_err(|_| RawApiError::GatewayTimeout)??;
    let plans = plan_assets(&assets, &bindings);
    let report = migration::build_inventory(&assets, &plans, &modalities, &bindings);
    Ok(Json(report).into_response())
}

/// `POST /migrations/import`
///
/// Executes the plan. Idempotent: an asset whose destination already
/// holds the declared sha256 is counted as present without a single
/// byte moved.
#[utoipa::path(
    post,
    path = "/api/v1/migrations/import",
    operation_id = "migrations_import",
    tag = "migrations",
    summary = "Ejecutar el plan de migración",
    description = "Requiere Bearer verificado con el permiso de la superficie administrativa y egreso configurado. Ejecuta el plan en dos fases deliberadas: cada byte se descarga, se hashea en vuelo y se verifica contra todo checksum que el origen declaró antes de que una sola fila del catálogo se escriba, lo que hace la ejecución reanudable. Es idempotente: un asset cuyo destino ya guarda exactamente el sha256 declarado cuenta como presente sin mover bytes. Nunca reemplaza contenido publicado: un path que ya guarda otro contenido se reporta en `conflicts`, y el digest que el informe lleva es el que el destino almacena, nunca el que el origen ofreció. No pasa la puerta de admisión ni la de freeze: un destino que las declara se rechaza antes de leer nada. Con `dry_run` a true responde solo el plan, sin descargar ni publicar.",
    security(("bearer_auth" = [])),
    request_body(content = MigrationRequest, content_type = "application/json"),
    responses(
        (status = 200, description = "El informe de la ejecución: `imported`, `already_present`, `conflicts` y `skipped` con su entrada por asset, y `totals` con planned, imported, already_present, conflicts y skipped. Con `dry_run`, `dry_run` a true, `planned`, `skipped` y el recuento de `already_present`.", body = Value, content_type = "application/json"),
        (status = 400, description = "El cuerpo no es un pedido interpretable (rechazo del extractor), la configuración del origen no es válida o las credenciales del origen no se pueden codificar; texto plano.", body = String, content_type = "text/plain; charset=utf-8"),
        (status = 401, description = "Credencial ausente o inválida; texto plano.", body = String, content_type = "text/plain; charset=utf-8", headers(("WWW-Authenticate" = String, description = "Desafío Bearer"))),
        (status = 413, description = "La descarga acumulada supera el presupuesto de bytes por importación; texto plano.", body = String, content_type = "text/plain; charset=utf-8"),
        (status = 422, description = "El cuerpo es JSON pero no encaja en el pedido de migración (rechazo del extractor); texto plano.", body = String, content_type = "text/plain; charset=utf-8"),
        (status = 500, description = "El descriptor de un destino desapareció a mitad de ejecución o el catálogo guarda datos que no puede leer; texto plano.", body = String, content_type = "text/plain; charset=utf-8"),
        (status = 501, description = "El deployment no tiene egreso configurado, o un destino declara admisión o freeze y la migración no escribe por la puerta trasera; texto plano.", body = String, content_type = "text/plain; charset=utf-8"),
        (status = 502, description = "El origen entregó contenido que no cuadra con los checksums que declaró, o no es legible (respuesta inútil, ruta inválida, destino prohibido por el egreso); texto plano.", body = String, content_type = "text/plain; charset=utf-8"),
        (status = 503, description = "El servicio está offline, el egreso está saturado, el proveedor de autenticación o el catálogo no están disponibles; texto plano.", body = String, content_type = "text/plain; charset=utf-8"),
        (status = 504, description = "El plazo global de la petición se agotó durante la descarga o la publicación; texto plano.", body = String, content_type = "text/plain; charset=utf-8")
    )
)]
pub async fn import(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(request): Json<MigrationRequest>,
) -> Result<Response, RawApiError> {
    let context = the_context(&state, &headers).await?;
    let client = TheOrigin::open(&state, &request.source)?;
    let assets = client.assets().await?;
    let (bindings, descriptors) = tokio::time::timeout_at(
        client.deadline,
        the_destinations(&state, &context, &assets, &request.destinations),
    )
    .await
    .map_err(|_| RawApiError::GatewayTimeout)??;
    let plans = plan_assets(&assets, &bindings);
    // Migration publishes straight to the catalog and does not run the
    // admission gate (HSP-153). A destination that declares admission would
    // look gated and not be, so the run is refused before anything is read or
    // published, dry run included.
    for plan in &plans {
        if let AssetPlan::Import { destination } = plan
            && descriptors
                .get(destination)
                .is_some_and(crate::admission::is_declared)
        {
            return Err(RawApiError::NotImplemented(
                "migration into a repository that declares admission is not supported",
            ));
        }
    }
    // Migration does not run the freeze gate either (HSP-322): a frozen
    // destination must not be written through the back door.
    for plan in &plans {
        if let AssetPlan::Import { destination } = plan
            && descriptors
                .get(destination)
                .is_some_and(crate::publish_freeze::is_declared)
        {
            return Err(RawApiError::NotImplemented(
                "migration into a repository that declares a freeze is not supported",
            ));
        }
    }
    let correlation = correlation_id(&headers, &state.identity);

    let mut skipped: Vec<serde_json::Value> = Vec::new();
    let mut already_present: Vec<serde_json::Value> = Vec::new();
    let mut conflicts: Vec<serde_json::Value> = Vec::new();
    let mut staged: Vec<(String, SourceAsset, ContentDigest, u64)> = Vec::new();
    let mut planned = 0usize;

    for (asset, plan) in assets.iter().zip(&plans) {
        let (destination, reason) = match plan {
            AssetPlan::Import { destination } => (Some(destination.clone()), None),
            AssetPlan::Skip { reason } => (None, Some(reason.clone())),
        };
        let Some(destination) = destination else {
            skipped.push(serde_json::json!({
                "repository": asset.repository,
                "path": asset.path,
                "reason": reason.expect("a skip carries its reason"),
            }));
            continue;
        };
        planned += 1;
        if request.dry_run {
            continue;
        }
        client.check_deadline()?;
        let current = tokio::time::timeout_at(
            client.deadline,
            the_current_asset(&state, &context, &destination, &asset.path),
        )
        .await
        .map_err(|_| RawApiError::GatewayTimeout)??;
        // The incremental fast path: the origin declared a digest, the
        // destination already holds exactly that content, and nothing
        // needs to move. The equality is on the value of the digest:
        // a declaration that is not a well formed digest accredits
        // nothing, and nothing is called present without proof.
        if let (Some(current), Some(declared)) = (current.as_ref(), asset.sha256.as_ref())
            && migration::the_same_content(declared, &current.digest)
        {
            already_present.push(serde_json::json!({
                "repository": destination,
                "path": asset.path,
                "digest": current.digest.to_string(),
            }));
            continue;
        }

        // Phase one: download, hash while streaming, verify against
        // every checksum the origin declared, and commit the blob.
        let (digest, length) = client.fetch_and_verify(&state, asset).await?;
        if let Some(current) = current.as_ref()
            && current.digest != digest
        {
            // The destination holds other bytes under this path. The
            // migration never replaces published content, so the path
            // is left alone and the conflict is reported as a
            // conflict: the digest the report carries is the one the
            // destination stores, never the one the origin offered.
            conflicts.push(serde_json::json!({
                "repository": destination,
                "path": asset.path,
                "digest": current.digest.to_string(),
                "reason": "the destination holds another content under this path",
            }));
            continue;
        }
        staged.push((destination, asset.clone(), digest, length));
    }

    if request.dry_run {
        return Ok(Json(serde_json::json!({
            "dry_run": true,
            "planned": planned,
            "skipped": skipped,
            "already_present": already_present.len(),
        }))
        .into_response());
    }

    client.check_deadline()?;

    // Phase two: everything verified, now publish. Each publication is
    // its own atomic catalog commit with its audit event (the machinery
    // of HSP-97), coordinated through the same writer the content
    // surface uses, so blob references and holds behave identically.
    let (_, writer) = the_catalog(&state)?;
    let mut imported: Vec<serde_json::Value> = Vec::new();
    for (destination, asset, digest, length) in &staged {
        client.check_deadline()?;
        descriptors.get(destination).ok_or(RawApiError::Internal)?;
        let publication = Publication {
            repository: destination.clone(),
            asset_path: asset.path.clone(),
            coordinates: PackageCoordinates {
                package_name: asset.path.clone(),
                package_version: digest.value.clone(),
            },
            digest: digest.clone(),
            size_bytes: *length,
            tags: Vec::new(),
            actor: context.principal().subject().as_str().to_string(),
            correlation_id: correlation.clone(),
            overwrite: false,
            precondition: None,
            subject: None,
        };
        match tokio::time::timeout_at(
            client.deadline,
            writer.publish(context.account().as_str(), publication),
        )
        .await
        .map_err(|_| RawApiError::GatewayTimeout)?
        {
            // The catalog says the row was already there with this
            // content: the equality is accredited by the catalog
            // itself, so the asset is present and not imported.
            Ok(outcome) if outcome.disposition == AssetDisposition::Unchanged => {
                already_present.push(serde_json::json!({
                    "repository": destination,
                    "path": asset.path,
                    "digest": outcome.reference.digest.to_string(),
                }));
            }
            Ok(outcome) => imported.push(serde_json::json!({
                "repository": destination,
                "path": asset.path,
                "digest": outcome.reference.digest.to_string(),
                "size_bytes": outcome.reference.size_bytes,
                "created": matches!(outcome.disposition, AssetDisposition::Created),
            })),
            // The catalog refused the publication because the path
            // holds another content. It is a conflict and it is
            // reported as one: the digest the origin asked for is
            // never presented as the one that is stored.
            Err(CatalogError::Conflict { .. }) => {
                let stored = tokio::time::timeout_at(
                    client.deadline,
                    the_current_asset(&state, &context, destination, &asset.path),
                )
                .await
                .map_err(|_| RawApiError::GatewayTimeout)
                .ok()
                .and_then(Result::ok)
                .flatten();
                let mut entry = serde_json::json!({
                    "repository": destination,
                    "path": asset.path,
                    "reason": "the destination holds another content under this path",
                });
                if let Some(stored) = stored {
                    entry["digest"] = serde_json::Value::String(stored.digest.to_string());
                }
                conflicts.push(entry);
            }
            Err(error) => return Err(crate::handlers::raw::the_publication_error(&error)),
        }
    }

    let imported_count = imported.len();
    let already_present_count = already_present.len();
    let conflicts_count = conflicts.len();
    let skipped_count = skipped.len();
    Ok(Json(serde_json::json!({
        "imported": imported,
        "already_present": already_present,
        "conflicts": conflicts,
        "skipped": skipped,
        "totals": {
            "planned": planned,
            "imported": imported_count,
            "already_present": already_present_count,
            "conflicts": conflicts_count,
            "skipped": skipped_count,
        },
    }))
    .into_response())
}

/// Every destination repository the plan touches, resolved once: it
/// must exist in the verified account, be served by this release and
/// be a repository this surface knows how to address by path. The
/// permission answer (`upload_allowed`) is **not** a failure here: it
/// belongs to the report, because the inventory has to show a missing
/// permission without throwing.
///
/// The answer is a binding per origin repository: the destination the
/// request chose for an origin travels with that origin, so a
/// destination with a different name is not lost and is not looked up
/// again by name further down.
async fn the_destinations(
    state: &AppState,
    context: &VerifiedContext,
    assets: &[SourceAsset],
    requested: &Option<Vec<serde_json::Value>>,
) -> Result<
    (
        Vec<DestinationBinding>,
        HashMap<String, RepositoryDescriptor>,
    ),
    RawApiError,
> {
    let mut sources: Vec<String> = Vec::new();
    for asset in assets {
        if !sources.contains(&asset.repository) {
            sources.push(asset.repository.clone());
        }
    }
    let mut resolved: HashMap<String, Option<(RepositoryDescriptor, bool)>> = HashMap::new();
    let mut bindings = Vec::new();
    let mut descriptors = HashMap::new();
    for source in sources {
        let name = migration::destination_of(requested, &source);
        let entry = match resolved.get(&name) {
            Some(entry) => entry.clone(),
            None => {
                let looked_up = match the_repository_in(state, context, &name, SERVED).await {
                    Ok(descriptor) => {
                        let upload_allowed = the_decision(
                            state,
                            context,
                            crate::actions::upload_asset(),
                            &descriptor,
                        )
                        .is_ok();
                        Some((descriptor, upload_allowed))
                    }
                    Err(_) => None,
                };
                resolved.insert(name.clone(), looked_up.clone());
                looked_up
            }
        };
        let Some((descriptor, upload_allowed)) = entry else {
            continue;
        };
        bindings.push(DestinationBinding::new(
            source,
            DestinationInfo {
                repository: name.clone(),
                format: descriptor.format.as_str().to_string(),
                mode: descriptor.mode.as_str().to_string(),
                accepts_writes: descriptor.mode.accepts_client_writes(),
                upload_allowed,
            },
        ));
        descriptors.insert(name, descriptor);
    }
    Ok((bindings, descriptors))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::IpAddr;
    use std::sync::{Arc, Mutex};

    use axum::body::{Body, to_bytes};
    use axum::http::{Method, Request, StatusCode};
    use base64::Engine as _;
    use hodei_catalog::{
        CatalogError, CatalogReader as _, CatalogWriter as _, ProvenanceLedger, ProvenanceReceipt,
        RepositoryConfig, RepositoryFormat,
    };
    use serde_json::json;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tower::ServiceExt as _;

    use crate::config::AppConfig;
    use crate::proxy::ProxyPlane;
    use crate::proxy::egress::{AllowedHost, EgressPolicy, HostResolver};
    use crate::proxy::fetch::FetchLimits;
    use crate::quota::QuotaLimits;
    use crate::router::build_router;
    use crate::upload_budget::UploadBudgetLimits;
    use crate::upload_budget::test_support::UploadTestHarness;

    const SENTINEL_USER: &str = "sentinel-user-74291";
    const SENTINEL_PASS: &str = "SENTINEL-MIGRATION-PASSWORD-74291";

    #[derive(Clone, Debug)]
    struct RecordedRequest {
        method: String,
        path: String,
        raw: String,
    }

    struct StubLedger;

    #[async_trait::async_trait]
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

        async fn latest_receipts(
            &self,
            _account: &str,
            _repository: &str,
            _asset_path: &str,
            _limit: usize,
        ) -> Result<Vec<ProvenanceReceipt>, CatalogError> {
            Ok(Vec::new())
        }
    }

    struct ScriptedResolver(HashMap<&'static str, Vec<IpAddr>>);

    #[async_trait::async_trait]
    impl HostResolver for ScriptedResolver {
        async fn resolve(&self, host: &str, _port: u16) -> std::io::Result<Vec<IpAddr>> {
            self.0
                .get(host)
                .cloned()
                .ok_or_else(|| std::io::Error::other("unknown host"))
        }
    }

    async fn spawn_http_double(
        reply: impl Fn(&str, &str) -> Vec<u8> + Send + Sync + 'static,
    ) -> (u16, Arc<Mutex<Vec<RecordedRequest>>>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind test double");
        let port = listener.local_addr().expect("local addr").port();
        let seen = Arc::new(Mutex::new(Vec::new()));
        let seen_bg = Arc::clone(&seen);
        let reply = Arc::new(reply);
        tokio::spawn(async move {
            while let Ok((mut stream, _)) = listener.accept().await {
                let seen_conn = Arc::clone(&seen_bg);
                let reply_conn = Arc::clone(&reply);
                tokio::spawn(async move {
                    let mut buffer = Vec::new();
                    let mut chunk = [0u8; 2048];
                    while !buffer.windows(4).any(|window| window == b"\r\n\r\n") {
                        match stream.read(&mut chunk).await {
                            Ok(0) | Err(_) => break,
                            Ok(n) => buffer.extend_from_slice(&chunk[..n]),
                        }
                    }
                    let raw = String::from_utf8_lossy(&buffer).into_owned();
                    let first_line = raw.lines().next().unwrap_or_default();
                    let mut parts = first_line.split_whitespace();
                    let method = parts.next().unwrap_or_default().to_string();
                    let path = parts.next().unwrap_or_default().to_string();
                    seen_conn.lock().expect("lock log").push(RecordedRequest {
                        method: method.clone(),
                        path: path.clone(),
                        raw: raw.clone(),
                    });
                    let response = reply_conn(&path, &raw);
                    let _ = stream.write_all(&response).await;
                    let _ = stream.shutdown().await;
                });
            }
        });
        (port, seen)
    }

    fn http_200(content_type: &str, body: &[u8]) -> Vec<u8> {
        let mut out = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            body.len()
        )
        .into_bytes();
        out.extend_from_slice(body);
        out
    }

    fn http_chunked_200(content_type: &str, body: &[u8]) -> Vec<u8> {
        let mut out = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: {content_type}\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n{:x}\r\n",
            body.len()
        )
        .into_bytes();
        out.extend_from_slice(body);
        out.extend_from_slice(b"\r\n0\r\n\r\n");
        out
    }

    fn http_redirect(location: &str) -> Vec<u8> {
        format!(
            "HTTP/1.1 302 Found\r\nLocation: {location}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
        )
        .into_bytes()
    }

    fn fetcher_allowing_ports(ports: &[u16]) -> ProxyFetcher {
        let hosts = ports
            .iter()
            .map(|port| AllowedHost {
                host: "127.0.0.1".to_string(),
                port: Some(*port),
                allow_private: true,
                allow_http: true,
            })
            .collect();
        ProxyFetcher::new(
            EgressPolicy::new(hosts).expect("valid egress policy"),
            FetchLimits::default(),
            4,
        )
    }

    fn basic_auth_value(user: &str, pass: &str) -> String {
        format!(
            "Basic {}",
            base64::engine::general_purpose::STANDARD.encode(format!("{user}:{pass}"))
        )
    }

    fn harness_with_fetcher(fetcher: Option<ProxyFetcher>) -> UploadTestHarness {
        UploadTestHarness::new_wired(
            RepositoryFormat::Raw,
            "raw-hosted",
            json!({}),
            UploadBudgetLimits::for_body_limit(1024 * 1024),
            QuotaLimits::default(),
            move |state| match fetcher {
                Some(fetcher) => {
                    state.with_proxy_plane(Arc::new(ProxyPlane::new(fetcher, Arc::new(StubLedger))))
                }
                None => state.without_proxy_plane(),
            },
        )
    }

    fn source_with_creds(kind: SourceKind, base_url: String) -> SourceConfig {
        SourceConfig {
            kind,
            base_url,
            username: Some(SENTINEL_USER.to_string()),
            password: Some(SENTINEL_PASS.to_string()),
        }
    }

    async fn response_parts(error: RawApiError) -> (StatusCode, String, String) {
        let response = error.into_response();
        let status = response.status();
        let headers = format!("{:?}", response.headers());
        let body = to_bytes(response.into_body(), usize::MAX)
            .await
            .expect("collect error body");
        let body_text = String::from_utf8_lossy(&body).into_owned();
        (status, headers, body_text)
    }

    #[derive(Clone, Copy, PartialEq, Eq)]
    enum Stall {
        Begin,
        Append,
        Commit,
    }

    struct StalledStore(Stall, Arc<std::sync::atomic::AtomicBool>);
    struct StalledSession(Stall, Arc<std::sync::atomic::AtomicBool>);

    #[async_trait::async_trait]
    impl hodei_hub::blob::BlobWriteSession for StalledSession {
        async fn append(&mut self, _: &[u8]) -> Result<(), hodei_hub::blob::BlobError> {
            if self.0 == Stall::Append {
                std::future::pending().await
            } else {
                Ok(())
            }
        }
        async fn commit(
            &mut self,
            expectation: CommitExpectation,
        ) -> Result<ContentDigest, hodei_hub::blob::BlobError> {
            if self.0 == Stall::Commit {
                self.1.store(true, Ordering::SeqCst);
                std::future::pending().await
            } else {
                Ok(expectation.digest)
            }
        }
        async fn abort(&mut self) -> Result<(), hodei_hub::blob::BlobError> {
            Ok(())
        }
        fn bytes_written(&self) -> u64 {
            0
        }
        fn the_digest(&self) -> ContentDigest {
            ContentDigest::of_bytes(b"")
        }
        fn the_staging_path(&self) -> Option<&std::path::Path> {
            None
        }
    }

    #[async_trait::async_trait]
    impl hodei_hub::blob::BlobStore for StalledStore {
        async fn put(&self, _: &[u8]) -> Result<ContentDigest, hodei_hub::blob::BlobError> {
            unreachable!()
        }
        async fn get(&self, _: &ContentDigest) -> Result<Vec<u8>, hodei_hub::blob::BlobError> {
            unreachable!()
        }
        async fn exists(&self, _: &ContentDigest) -> Result<bool, hodei_hub::blob::BlobError> {
            unreachable!()
        }
        async fn begin(
            &self,
        ) -> Result<Box<dyn hodei_hub::blob::BlobWriteSession>, hodei_hub::blob::BlobError>
        {
            if self.0 == Stall::Begin {
                std::future::pending().await
            } else {
                Ok(Box::new(StalledSession(self.0, self.1.clone())))
            }
        }
        async fn get_with(
            &self,
            _: &ContentDigest,
            _: hodei_hub::blob::ReadPolicy,
        ) -> Result<Vec<u8>, hodei_hub::blob::BlobError> {
            unreachable!()
        }
        async fn length(&self, _: &ContentDigest) -> Result<u64, hodei_hub::blob::BlobError> {
            unreachable!()
        }
        async fn read_range(
            &self,
            _: &ContentDigest,
            _: u64,
            _: u64,
        ) -> Result<Vec<u8>, hodei_hub::blob::BlobError> {
            unreachable!()
        }
        async fn verify(&self, _: &ContentDigest) -> Result<(), hodei_hub::blob::BlobError> {
            unreachable!()
        }
    }

    #[tokio::test]
    async fn storage_operations_obey_deadline_without_claiming_commit_rollback() {
        let (port, _) =
            spawn_http_double(|_, _| http_200("application/octet-stream", b"abc")).await;
        let fetcher = fetcher_allowing_ports(&[port]);
        let harness = harness_with_fetcher(Some(fetcher.clone()));
        let source = source_with_creds(SourceKind::Nexus, format!("http://127.0.0.1:{port}"));
        let asset = SourceAsset {
            repository: "raw-hosted".into(),
            format: "raw".into(),
            path: "test".into(),
            download_url: format!("http://127.0.0.1:{port}/blob"),
            sha1: None,
            sha256: None,
            size_bytes: 3,
        };
        for phase in [Stall::Begin, Stall::Append, Stall::Commit] {
            let effect = Arc::new(std::sync::atomic::AtomicBool::new(false));
            let state = harness
                .state
                .clone()
                .with_content_store(Arc::new(StalledStore(phase, effect.clone())));
            let origin = TheOrigin::open_with_fetcher(
                fetcher.clone(),
                &source,
                MigrationBudget {
                    overall_timeout: Duration::from_millis(100),
                    ..Default::default()
                },
            )
            .unwrap();
            assert!(matches!(
                origin.fetch_and_verify(&state, &asset).await,
                Err(RawApiError::GatewayTimeout)
            ));
            assert_eq!(effect.load(Ordering::SeqCst), phase == Stall::Commit);
        }
    }

    #[tokio::test]
    async fn configured_budget_accepts_cumulative_bytes_above_default_and_rejects_low_limit() {
        let (port, _) =
            spawn_http_double(|_, _| http_200("application/octet-stream", b"abcdefgh")).await;
        let source = source_with_creds(SourceKind::Nexus, format!("http://127.0.0.1:{port}"));
        let harness = harness_with_fetcher(Some(fetcher_allowing_ports(&[port])));
        let asset = SourceAsset {
            repository: "raw-hosted".into(),
            format: "raw".into(),
            path: "test".into(),
            download_url: format!("http://127.0.0.1:{port}/blob"),
            sha1: None,
            sha256: None,
            size_bytes: 8,
        };
        let high = crate::config::MigrationImportConfig {
            max_import_bytes: MAX_IMPORT_BYTES + 8,
            ..Default::default()
        };
        let state = harness.state.clone().with_migration_import(high);
        let origin = TheOrigin::open(&state, &source).unwrap();
        origin
            .downloaded_bytes
            .store(MAX_IMPORT_BYTES, Ordering::Relaxed);
        assert_eq!(origin.fetch_and_verify(&state, &asset).await.unwrap().1, 8);
        assert_eq!(
            origin.downloaded_bytes.load(Ordering::Relaxed),
            MAX_IMPORT_BYTES + 8
        );
        let low = crate::config::MigrationImportConfig {
            max_import_bytes: 7,
            ..Default::default()
        };
        let state = harness.state.clone().with_migration_import(low);
        let origin = TheOrigin::open(&state, &source).unwrap();
        assert!(matches!(
            origin.fetch_and_verify(&state, &asset).await,
            Err(RawApiError::PayloadTooLarge)
        ));
    }

    #[test]
    fn migration_import_configuration_fails_closed() {
        let default = crate::config::MigrationImportConfig::default();
        assert!(default.validate().is_ok());
        let zero = crate::config::MigrationImportConfig {
            max_import_bytes: 0,
            ..default.clone()
        };
        assert!(zero.validate().is_err());
        assert!(
            serde_json::from_value::<crate::config::MigrationImportConfig>(
                json!({"max_import_bytess": 8})
            )
            .is_err()
        );
        let parsed: crate::config::MigrationImportConfig =
            serde_json::from_value(json!({"max_import_bytes": MAX_IMPORT_BYTES + 8})).unwrap();
        assert_eq!(parsed.the_budget().max_import_bytes, MAX_IMPORT_BYTES + 8);
    }

    #[tokio::test]
    async fn disallowed_egress_host_and_private_ip_are_rejected_before_connecting() {
        let (port, seen) = spawn_http_double(|_, _| http_200("application/json", b"{}")).await;
        let source = source_with_creds(SourceKind::Nexus, format!("http://127.0.0.1:{port}"));

        // Empty allowlist: fail closed before connecting.
        let empty = ProxyFetcher::new(
            EgressPolicy::new(Vec::new()).expect("empty policy"),
            FetchLimits::default(),
            2,
        );
        let err = TheOrigin::open_with_fetcher(empty, &source, MigrationBudget::default())
            .expect_err("empty egress policy must reject origin");
        assert!(matches!(err, RawApiError::Untrustworthy(_)), "{err:?}");
        assert!(seen.lock().expect("log").is_empty());

        // Loopback host without explicit allow_private: rejected before connecting.
        let no_private = ProxyFetcher::new(
            EgressPolicy::new(vec![AllowedHost {
                host: "127.0.0.1".to_string(),
                port: Some(port),
                allow_private: false,
                allow_http: true,
            }])
            .expect("policy"),
            FetchLimits::default(),
            2,
        );
        let err = TheOrigin::open_with_fetcher(no_private, &source, MigrationBudget::default())
            .expect_err("loopback without allow_private must be rejected");
        assert!(matches!(err, RawApiError::Untrustworthy(_)), "{err:?}");
        assert!(seen.lock().expect("log").is_empty());

        // Cloud metadata address is never permitted even with allow_private=true.
        let metadata_fetcher = ProxyFetcher::new(
            EgressPolicy::new(vec![AllowedHost {
                host: "169.254.169.254".to_string(),
                port: Some(80),
                allow_private: true,
                allow_http: true,
            }])
            .expect("policy"),
            FetchLimits::default(),
            2,
        );
        let metadata_source =
            source_with_creds(SourceKind::Nexus, "http://169.254.169.254:80".to_string());
        let err = TheOrigin::open_with_fetcher(
            metadata_fetcher,
            &metadata_source,
            MigrationBudget::default(),
        )
        .expect_err("link-local metadata must always be rejected");
        assert!(matches!(err, RawApiError::Untrustworthy(_)), "{err:?}");

        // DNS rebind to a private IP without allow_private is rejected before connecting.
        let rebind_fetcher = ProxyFetcher::new(
            EgressPolicy::new(vec![AllowedHost {
                host: "rebind.test".to_string(),
                port: Some(port),
                allow_private: false,
                allow_http: true,
            }])
            .expect("policy"),
            FetchLimits::default(),
            2,
        )
        .with_resolver(Arc::new(ScriptedResolver(HashMap::from([(
            "rebind.test",
            vec!["10.0.0.5".parse().unwrap()],
        )]))));
        let rebind_source =
            source_with_creds(SourceKind::Nexus, format!("http://rebind.test:{port}"));
        let origin = TheOrigin::open_with_fetcher(
            rebind_fetcher,
            &rebind_source,
            MigrationBudget::default(),
        )
        .expect("static domain check passes before DNS resolution");
        let err = origin
            .assets()
            .await
            .expect_err("private resolved IP must be rejected");
        assert!(matches!(err, RawApiError::Untrustworthy(_)), "{err:?}");

        // Offline mode refuses before connecting.
        let offline = fetcher_allowing_ports(&[port]).with_offline(true);
        let err = TheOrigin::open_with_fetcher(offline, &source, MigrationBudget::default())
            .expect_err("offline fetcher must fail closed");
        assert!(matches!(err, RawApiError::Offline(_)), "{err:?}");
        assert!(seen.lock().expect("log").is_empty());

        // Unwired proxy plane fails closed with 501.
        let unwired = harness_with_fetcher(None);
        let err = TheOrigin::open(&unwired.state, &source)
            .expect_err("unwired proxy plane must fail closed");
        assert!(matches!(err, RawApiError::NotImplemented(_)), "{err:?}");
        assert!(seen.lock().expect("log").is_empty());
    }

    #[tokio::test]
    async fn cross_origin_download_url_never_receives_credentials_and_enforces_egress() {
        let payload = b"verified cross-origin artifact bytes";
        let expected_sha256 = hex_of(&Sha256::digest(payload));

        let (foreign_port, foreign_seen) =
            spawn_http_double(move |_, _| http_200("application/octet-stream", payload)).await;
        let foreign_url = format!("http://127.0.0.1:{foreign_port}/blobs/demo.bin");
        let inventory_doc = json!({
            "items": [{
                "repository": "raw-hosted",
                "format": "raw",
                "assets": [{
                    "path": "tools/demo.bin",
                    "downloadUrl": foreign_url,
                    "checksum": { "sha256": expected_sha256 },
                    "size": payload.len(),
                }]
            }]
        })
        .to_string()
        .into_bytes();

        let (origin_port, origin_seen) = spawn_http_double(move |path, _| {
            if path.starts_with("/service/rest/v1/search") {
                http_200("application/json", &inventory_doc)
            } else {
                b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".to_vec()
            }
        })
        .await;

        let source =
            source_with_creds(SourceKind::Nexus, format!("http://127.0.0.1:{origin_port}"));

        // Case 1: foreign download host is NOT in egress allowlist -> rejected before connecting.
        let only_origin = fetcher_allowing_ports(&[origin_port]);
        let harness = harness_with_fetcher(Some(only_origin.clone()));
        let origin = TheOrigin::open_with_fetcher(only_origin, &source, MigrationBudget::default())
            .expect("origin allowed");
        let assets = origin.assets().await.expect("inventory succeeds");
        assert_eq!(assets.len(), 1);
        let err = origin
            .fetch_and_verify(&harness.state, &assets[0])
            .await
            .expect_err("disallowed cross-origin download_url must be rejected");
        assert!(matches!(err, RawApiError::Untrustworthy(_)), "{err:?}");
        assert!(
            foreign_seen.lock().expect("foreign log").is_empty(),
            "disallowed foreign download host must never be contacted"
        );

        // Authorized origin DID receive the configured Basic credential.
        let expected_auth = basic_auth_value(SENTINEL_USER, SENTINEL_PASS).to_ascii_lowercase();
        let origin_reqs = origin_seen.lock().expect("origin log").clone();
        assert_eq!(origin_reqs.len(), 1);
        assert!(
            origin_reqs[0]
                .raw
                .to_ascii_lowercase()
                .contains(&format!("authorization: {expected_auth}")),
            "authorized origin must receive basic auth: {}",
            origin_reqs[0].raw
        );

        // Case 2: foreign download host IS explicitly allowed -> download succeeds WITHOUT credentials.
        let both_allowed = fetcher_allowing_ports(&[origin_port, foreign_port]);
        let harness = harness_with_fetcher(Some(both_allowed.clone()));
        let origin =
            TheOrigin::open_with_fetcher(both_allowed, &source, MigrationBudget::default())
                .expect("origin allowed");
        let (digest, size) = origin
            .fetch_and_verify(&harness.state, &assets[0])
            .await
            .expect("explicitly allowed cross-origin download succeeds without credentials");
        assert_eq!(size, payload.len() as u64);
        assert_eq!(digest.value, expected_sha256);

        let foreign_reqs = foreign_seen.lock().expect("foreign log").clone();
        assert_eq!(foreign_reqs.len(), 1);
        let lower = foreign_reqs[0].raw.to_ascii_lowercase();
        assert!(
            !lower.contains("authorization:"),
            "cross-origin download_url must never receive Authorization header: {}",
            foreign_reqs[0].raw
        );
        assert!(
            !foreign_reqs[0].raw.contains(SENTINEL_PASS),
            "sentinel password must never reach foreign host"
        );
    }

    #[tokio::test]
    async fn cross_origin_redirect_strips_credentials_permanently_and_checks_egress_per_hop() {
        let payload = b"redirected artifact payload";
        let expected_sha256 = hex_of(&Sha256::digest(payload));

        let (target_port, target_seen) =
            spawn_http_double(move |_, _| http_200("application/octet-stream", payload)).await;
        let (origin_port, origin_seen) = spawn_http_double(move |path, _| match path {
            "/redirect-cross" => http_redirect(&format!("http://127.0.0.1:{target_port}/blob.bin")),
            "/redirect-same" => http_redirect("/final-same"),
            "/final-same" | "/bounce-target" => http_200("application/octet-stream", payload),
            _ => {
                b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".to_vec()
            }
        })
        .await;

        let bounce_origin_listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind bounce origin");
        let origin_bounce_port = bounce_origin_listener.local_addr().expect("addr").port();
        let (bounce_port, bounce_seen) = spawn_http_double(move |_, _| {
            http_redirect(&format!(
                "http://127.0.0.1:{origin_bounce_port}/bounce-target"
            ))
        })
        .await;
        let origin_bounce_seen = Arc::new(Mutex::new(Vec::new()));
        let origin_bounce_seen_bg = Arc::clone(&origin_bounce_seen);
        tokio::spawn(async move {
            while let Ok((mut stream, _)) = bounce_origin_listener.accept().await {
                let seen_conn = Arc::clone(&origin_bounce_seen_bg);
                tokio::spawn(async move {
                    let mut buffer = Vec::new();
                    let mut chunk = [0u8; 2048];
                    while !buffer.windows(4).any(|window| window == b"\r\n\r\n") {
                        match stream.read(&mut chunk).await {
                            Ok(0) | Err(_) => break,
                            Ok(n) => buffer.extend_from_slice(&chunk[..n]),
                        }
                    }
                    let raw = String::from_utf8_lossy(&buffer).into_owned();
                    let first_line = raw.lines().next().unwrap_or_default();
                    let mut parts = first_line.split_whitespace();
                    let method = parts.next().unwrap_or_default().to_string();
                    let path = parts.next().unwrap_or_default().to_string();
                    seen_conn.lock().expect("lock log").push(RecordedRequest {
                        method,
                        path: path.clone(),
                        raw,
                    });
                    let response = match path.as_str() {
                        "/start-bounce" => {
                            http_redirect(&format!("http://127.0.0.1:{bounce_port}/hop"))
                        }
                        "/bounce-target" => http_200("application/octet-stream", payload),
                        _ => b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                            .to_vec(),
                    };
                    let _ = stream.write_all(&response).await;
                    let _ = stream.shutdown().await;
                });
            }
        });

        let asset = |download_url: String| SourceAsset {
            repository: "raw-hosted".to_string(),
            format: "raw".to_string(),
            path: "tools/redirect.bin".to_string(),
            download_url,
            sha1: None,
            sha256: Some(expected_sha256.clone()),
            size_bytes: payload.len() as u64,
        };

        let source =
            source_with_creds(SourceKind::Nexus, format!("http://127.0.0.1:{origin_port}"));

        // Case A: redirect target NOT in allowlist -> rejected before connecting.
        let only_origin = fetcher_allowing_ports(&[origin_port]);
        let harness = harness_with_fetcher(Some(only_origin.clone()));
        let origin = TheOrigin::open_with_fetcher(only_origin, &source, MigrationBudget::default())
            .expect("origin");
        let err = origin
            .fetch_and_verify(
                &harness.state,
                &asset(format!("http://127.0.0.1:{origin_port}/redirect-cross")),
            )
            .await
            .expect_err("redirect to disallowed host must fail");
        assert!(matches!(err, RawApiError::Untrustworthy(_)), "{err:?}");
        assert!(
            target_seen.lock().expect("target log").is_empty(),
            "disallowed redirect target must never be contacted"
        );

        // Case B: redirect target IS allowed -> succeeds WITHOUT Authorization header.
        let both = fetcher_allowing_ports(&[origin_port, target_port]);
        let harness = harness_with_fetcher(Some(both.clone()));
        let origin = TheOrigin::open_with_fetcher(both, &source, MigrationBudget::default())
            .expect("origin");
        origin
            .fetch_and_verify(
                &harness.state,
                &asset(format!("http://127.0.0.1:{origin_port}/redirect-cross")),
            )
            .await
            .expect("allowed cross-origin redirect succeeds");
        let target_reqs = target_seen.lock().expect("target log").clone();
        assert_eq!(target_reqs.len(), 1);
        assert!(
            !target_reqs[0]
                .raw
                .to_ascii_lowercase()
                .contains("authorization:"),
            "cross-origin redirect must strip Authorization header: {}",
            target_reqs[0].raw
        );

        // Case C: same-origin redirect retains Basic auth.
        origin
            .fetch_and_verify(
                &harness.state,
                &asset(format!("http://127.0.0.1:{origin_port}/redirect-same")),
            )
            .await
            .expect("same-origin redirect succeeds");
        let expected_auth = basic_auth_value(SENTINEL_USER, SENTINEL_PASS).to_ascii_lowercase();
        let origin_reqs = origin_seen.lock().expect("origin log").clone();
        let final_same = origin_reqs
            .iter()
            .find(|req| req.path == "/final-same")
            .expect("same-origin redirect reached /final-same");
        assert!(
            final_same
                .raw
                .to_ascii_lowercase()
                .contains(&format!("authorization: {expected_auth}")),
            "same-origin redirect should still send origin credentials"
        );

        // Case D: cross-origin bounce back to original origin MUST NOT re-attach credentials.
        let bounce_fetcher = fetcher_allowing_ports(&[origin_bounce_port, bounce_port]);
        let bounce_harness = harness_with_fetcher(Some(bounce_fetcher.clone()));
        let bounce_source = source_with_creds(
            SourceKind::Nexus,
            format!("http://127.0.0.1:{origin_bounce_port}"),
        );
        let bounce_origin = TheOrigin::open_with_fetcher(
            bounce_fetcher,
            &bounce_source,
            MigrationBudget::default(),
        )
        .expect("bounce origin");
        bounce_origin
            .fetch_and_verify(
                &bounce_harness.state,
                &asset(format!(
                    "http://127.0.0.1:{origin_bounce_port}/start-bounce"
                )),
            )
            .await
            .expect("bounce redirect completes");
        assert_eq!(bounce_seen.lock().expect("bounce log").len(), 1);
        assert!(
            !bounce_seen.lock().expect("bounce log")[0]
                .raw
                .to_ascii_lowercase()
                .contains("authorization:")
        );
        let bounce_reqs = origin_bounce_seen
            .lock()
            .expect("origin bounce log")
            .clone();
        let bounced_back = bounce_reqs
            .iter()
            .find(|req| req.path == "/bounce-target")
            .expect("bounce returned to /bounce-target");
        assert!(
            !bounced_back
                .raw
                .to_ascii_lowercase()
                .contains("authorization:"),
            "credentials must remain stripped even if a foreign hop redirects back: {}",
            bounced_back.raw
        );
    }

    #[tokio::test]
    async fn inventory_bytes_budget_rejects_single_chunked_and_cumulative_responses() {
        let page1 = json!({
            "items": [{
                "repository": "raw-hosted",
                "format": "raw",
                "assets": [{
                    "path": "a.bin",
                    "downloadUrl": "http://127.0.0.1/a.bin",
                    "checksum": {},
                    "size": 1
                }]
            }],
            "continuationToken": "p2"
        })
        .to_string()
        .into_bytes();
        let page2 = json!({
            "items": [{
                "repository": "raw-hosted",
                "format": "raw",
                "assets": [{
                    "path": "b.bin",
                    "downloadUrl": "http://127.0.0.1/b.bin",
                    "checksum": {},
                    "size": 1
                }]
            }]
        })
        .to_string()
        .into_bytes();
        let p1_len = page1.len() as u64;
        let p2_len = page2.len() as u64;

        let p1_clone = page1.clone();
        let p2_clone = page2.clone();
        let (port, _) = spawn_http_double(move |path, _| {
            if path.contains("continuationToken=p2") {
                http_chunked_200("application/json", &p2_clone)
            } else {
                http_200("application/json", &p1_clone)
            }
        })
        .await;

        let source = SourceConfig {
            kind: SourceKind::Nexus,
            base_url: format!("http://127.0.0.1:{port}"),
            username: None,
            password: None,
        };

        // Single response exceeds budget (Content-Length check before streaming).
        let tight_single = MigrationBudget {
            max_inventory_bytes: p1_len - 1,
            ..MigrationBudget::default()
        };
        let origin =
            TheOrigin::open_with_fetcher(fetcher_allowing_ports(&[port]), &source, tight_single)
                .expect("origin");
        let err = origin
            .assets()
            .await
            .expect_err("single page over budget must fail");
        assert!(matches!(err, RawApiError::PayloadTooLarge), "{err:?}");

        // Cumulative multi-page response exceeds budget while streaming chunked page 2.
        let tight_cumulative = MigrationBudget {
            max_inventory_bytes: p1_len + p2_len - 1,
            ..MigrationBudget::default()
        };
        let origin = TheOrigin::open_with_fetcher(
            fetcher_allowing_ports(&[port]),
            &source,
            tight_cumulative,
        )
        .expect("origin");
        let err = origin
            .assets()
            .await
            .expect_err("cumulative inventory over budget must fail");
        assert!(matches!(err, RawApiError::PayloadTooLarge), "{err:?}");
    }

    #[tokio::test]
    async fn inventory_item_count_page_cycle_artifactory_and_import_byte_budgets_reject() {
        // Nexus: 3 items across pages, plus pagination cycle.
        let (nexus_port, _) = spawn_http_double(|path, _| {
            if path.contains("continuationToken=loop1") {
                let body = json!({
                    "items": [],
                    "continuationToken": "loop2"
                })
                .to_string()
                .into_bytes();
                http_200("application/json", &body)
            } else if path.contains("continuationToken=loop2") {
                let body = json!({
                    "items": [],
                    "continuationToken": "loop1"
                })
                .to_string()
                .into_bytes();
                http_200("application/json", &body)
            } else if path.contains("continuationToken=p2") {
                let body = json!({
                    "items": [{
                        "repository": "raw-hosted",
                        "format": "raw",
                        "assets": [
                            {"path": "b.bin", "downloadUrl": "http://127.0.0.1/b", "checksum": {}, "size": 1},
                            {"path": "c.bin", "downloadUrl": "http://127.0.0.1/c", "checksum": {}, "size": 1}
                        ]
                    }],
                    "continuationToken": "loop1"
                })
                .to_string()
                .into_bytes();
                http_200("application/json", &body)
            } else {
                let body = json!({
                    "items": [{
                        "repository": "raw-hosted",
                        "format": "raw",
                        "assets": [
                            {"path": "a.bin", "downloadUrl": "http://127.0.0.1/a", "checksum": {}, "size": 1}
                        ]
                    }],
                    "continuationToken": "p2"
                })
                .to_string()
                .into_bytes();
                http_200("application/json", &body)
            }
        })
        .await;

        let nexus_source = SourceConfig {
            kind: SourceKind::Nexus,
            base_url: format!("http://127.0.0.1:{nexus_port}"),
            username: None,
            password: None,
        };

        // Item count budget (max_items = 2, server returns 3 assets).
        let origin = TheOrigin::open_with_fetcher(
            fetcher_allowing_ports(&[nexus_port]),
            &nexus_source,
            MigrationBudget {
                max_items: 2,
                ..MigrationBudget::default()
            },
        )
        .expect("origin");
        let err = origin.assets().await.expect_err("item budget exceeded");
        assert!(
            matches!(err, RawApiError::BadGateway(msg) if msg.contains("item budget")),
            "{err:?}"
        );

        // Page count budget (max_search_pages = 1, server returns continuationToken).
        let origin = TheOrigin::open_with_fetcher(
            fetcher_allowing_ports(&[nexus_port]),
            &nexus_source,
            MigrationBudget {
                max_search_pages: 1,
                ..MigrationBudget::default()
            },
        )
        .expect("origin");
        let err = origin.assets().await.expect_err("page budget exceeded");
        assert!(
            matches!(err, RawApiError::BadGateway(msg) if msg.contains("page budget")),
            "{err:?}"
        );

        // Multi-step pagination cycle (loop1 -> loop2 -> loop1).
        let origin = TheOrigin::open_with_fetcher(
            fetcher_allowing_ports(&[nexus_port]),
            &nexus_source,
            MigrationBudget {
                max_search_pages: 10,
                max_items: 10,
                ..MigrationBudget::default()
            },
        )
        .expect("origin");
        let err = origin.assets().await.expect_err("cycle must be rejected");
        assert!(
            matches!(err, RawApiError::BadGateway(msg) if msg.contains("does not advance")),
            "{err:?}"
        );

        // Artifactory: directory walk page limit + unsafe path traversal rejection.
        let (art_port, _) = spawn_http_double(|path, _| {
            match path {
            "/api/repositories" => http_200(
                "application/json",
                &json!([{"key": "libs", "packageType": "generic", "type": "local"}])
                    .to_string()
                    .into_bytes(),
            ),
            "/api/storage/libs?list" => http_200(
                "application/json",
                &json!({"children": [{"uri": "/a", "folder": true}, {"uri": "/b", "folder": true}]})
                    .to_string()
                    .into_bytes(),
            ),
            _ => http_200("application/json", &json!({"children": []}).to_string().into_bytes()),
        }
        })
        .await;
        let art_source = SourceConfig {
            kind: SourceKind::Artifactory,
            base_url: format!("http://127.0.0.1:{art_port}"),
            username: None,
            password: None,
        };
        let origin = TheOrigin::open_with_fetcher(
            fetcher_allowing_ports(&[art_port]),
            &art_source,
            MigrationBudget {
                max_search_pages: 2,
                ..MigrationBudget::default()
            },
        )
        .expect("artifactory origin");
        let err = origin
            .assets()
            .await
            .expect_err("artifactory directory walk over page budget must fail");
        assert!(
            matches!(err, RawApiError::BadGateway(msg) if msg.contains("page budget")),
            "{err:?}"
        );

        // Artifactory traversal URI rejected cleanly.
        let (bad_art_port, _) = spawn_http_double(|path, _| match path {
            "/api/repositories" => http_200(
                "application/json",
                &json!([{"key": "libs", "packageType": "generic", "type": "local"}])
                    .to_string()
                    .into_bytes(),
            ),
            "/api/storage/libs?list" => http_200(
                "application/json",
                &json!({"children": [{"uri": "/../escape", "folder": false}]})
                    .to_string()
                    .into_bytes(),
            ),
            _ => {
                b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".to_vec()
            }
        })
        .await;
        let bad_art_source = SourceConfig {
            kind: SourceKind::Artifactory,
            base_url: format!("http://127.0.0.1:{bad_art_port}"),
            username: None,
            password: None,
        };
        let origin = TheOrigin::open_with_fetcher(
            fetcher_allowing_ports(&[bad_art_port]),
            &bad_art_source,
            MigrationBudget::default(),
        )
        .expect("origin");
        let err = origin
            .assets()
            .await
            .expect_err("storage path traversal must be rejected");
        assert!(matches!(err, RawApiError::Untrustworthy(_)), "{err:?}");

        // Global import bytes budget across multiple artifact downloads.
        let blob = vec![b'x'; 64];
        let blob_sha = hex_of(&Sha256::digest(&blob));
        let (dl_port, _) =
            spawn_http_double(move |_, _| http_200("application/octet-stream", &blob)).await;
        let fetcher = fetcher_allowing_ports(&[dl_port]);
        let harness = harness_with_fetcher(Some(fetcher.clone()));
        let dl_source = SourceConfig {
            kind: SourceKind::Nexus,
            base_url: format!("http://127.0.0.1:{dl_port}"),
            username: None,
            password: None,
        };
        let origin = TheOrigin::open_with_fetcher(
            fetcher,
            &dl_source,
            MigrationBudget {
                max_import_bytes: 100,
                ..MigrationBudget::default()
            },
        )
        .expect("origin");
        let asset = SourceAsset {
            repository: "raw-hosted".to_string(),
            format: "raw".to_string(),
            path: "a.bin".to_string(),
            download_url: format!("http://127.0.0.1:{dl_port}/a.bin"),
            sha1: None,
            sha256: Some(blob_sha),
            size_bytes: 64,
        };
        origin
            .fetch_and_verify(&harness.state, &asset)
            .await
            .expect("first 64-byte artifact fits inside 100-byte import budget");
        let err = origin
            .fetch_and_verify(&harness.state, &asset)
            .await
            .expect_err("second 64-byte artifact exceeds 100-byte cumulative import budget");
        assert!(matches!(err, RawApiError::PayloadTooLarge), "{err:?}");
    }

    #[tokio::test]
    async fn overall_deadline_rejects_slow_inventory_and_slow_downloads() {
        // Slow TCP server that stalls before responding.
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind slow server");
        let slow_port = listener.local_addr().expect("addr").port();
        tokio::spawn(async move {
            while let Ok((mut stream, _)) = listener.accept().await {
                tokio::spawn(async move {
                    let mut buf = [0u8; 1024];
                    let _ = stream.read(&mut buf).await;
                    tokio::time::sleep(Duration::from_secs(5)).await;
                });
            }
        });

        let source = SourceConfig {
            kind: SourceKind::Nexus,
            base_url: format!("http://127.0.0.1:{slow_port}"),
            username: None,
            password: None,
        };
        let started = std::time::Instant::now();
        let origin = TheOrigin::open_with_fetcher(
            fetcher_allowing_ports(&[slow_port]),
            &source,
            MigrationBudget {
                overall_timeout: Duration::from_millis(150),
                ..MigrationBudget::default()
            },
        )
        .expect("origin");
        let err = origin
            .assets()
            .await
            .expect_err("slow inventory must trip overall deadline");
        assert!(matches!(err, RawApiError::GatewayTimeout), "{err:?}");
        assert!(started.elapsed() < Duration::from_secs(2));

        // Server that sends HTTP 200 headers immediately, then stalls mid-body.
        let trickle_listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind trickle server");
        let trickle_port = trickle_listener.local_addr().expect("addr").port();
        tokio::spawn(async move {
            while let Ok((mut stream, _)) = trickle_listener.accept().await {
                tokio::spawn(async move {
                    let mut buf = [0u8; 1024];
                    let _ = stream.read(&mut buf).await;
                    let _ = stream
                        .write_all(
                            b"HTTP/1.1 200 OK\r\nContent-Length: 100\r\nConnection: close\r\n\r\npart",
                        )
                        .await;
                    tokio::time::sleep(Duration::from_secs(5)).await;
                });
            }
        });

        let fetcher = fetcher_allowing_ports(&[trickle_port]);
        let harness = harness_with_fetcher(Some(fetcher.clone()));
        let trickle_source = SourceConfig {
            kind: SourceKind::Nexus,
            base_url: format!("http://127.0.0.1:{trickle_port}"),
            username: None,
            password: None,
        };
        let started = std::time::Instant::now();
        let origin = TheOrigin::open_with_fetcher(
            fetcher,
            &trickle_source,
            MigrationBudget {
                overall_timeout: Duration::from_millis(200),
                ..MigrationBudget::default()
            },
        )
        .expect("origin");
        let asset = SourceAsset {
            repository: "raw-hosted".to_string(),
            format: "raw".to_string(),
            path: "slow.bin".to_string(),
            download_url: format!("http://127.0.0.1:{trickle_port}/slow.bin"),
            sha1: None,
            sha256: None,
            size_bytes: 100,
        };
        let err = origin
            .fetch_and_verify(&harness.state, &asset)
            .await
            .expect_err("stalled download stream must trip overall deadline");
        assert!(matches!(err, RawApiError::GatewayTimeout), "{err:?}");
        assert!(started.elapsed() < Duration::from_secs(2));
    }

    #[tokio::test]
    async fn error_responses_and_debug_output_contain_zero_credential_material() {
        let encoded_pair = base64::engine::general_purpose::STANDARD
            .encode(format!("{SENTINEL_USER}:{SENTINEL_PASS}"));

        let (port, _) = spawn_http_double(|path, _| match path {
            "/service/rest/v1/search?pageSize=1000" => format!(
                "HTTP/1.1 401 Unauthorized\r\nWWW-Authenticate: Basic realm=\"{SENTINEL_PASS}\"\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{SENTINEL_PASS}",
                SENTINEL_PASS.len()
            )
            .into_bytes(),
            "/bad-json" => http_200("application/json", format!("not-json-{SENTINEL_PASS}").as_bytes()),
            "/corrupt" => http_200("application/octet-stream", b"tampered"),
            _ => format!(
                "HTTP/1.1 500 Internal Server Error\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{SENTINEL_PASS}",
                SENTINEL_PASS.len()
            )
            .into_bytes(),
        })
        .await;

        let mut errors: Vec<RawApiError> = Vec::new();

        // Embedded URL credentials rejected cleanly.
        let embedded = SourceConfig {
            kind: SourceKind::Nexus,
            base_url: format!("http://{SENTINEL_USER}:{SENTINEL_PASS}@127.0.0.1:{port}"),
            username: Some(SENTINEL_USER.to_string()),
            password: Some(SENTINEL_PASS.to_string()),
        };
        assert!(!format!("{embedded:?}").contains(SENTINEL_PASS));
        errors.push(
            TheOrigin::open_with_fetcher(
                fetcher_allowing_ports(&[port]),
                &embedded,
                MigrationBudget::default(),
            )
            .expect_err("embedded creds rejected"),
        );

        // Disallowed egress host.
        let source = source_with_creds(SourceKind::Nexus, format!("http://127.0.0.1:{port}"));
        assert!(!format!("{source:?}").contains(SENTINEL_PASS));
        errors.push(
            TheOrigin::open_with_fetcher(
                ProxyFetcher::new(
                    EgressPolicy::new(Vec::new()).expect("empty"),
                    FetchLimits::default(),
                    2,
                ),
                &source,
                MigrationBudget::default(),
            )
            .expect_err("egress denied"),
        );

        // Allowed host returning 401 echoing sentinel in WWW-Authenticate and body.
        let fetcher = fetcher_allowing_ports(&[port]);
        let harness = harness_with_fetcher(Some(fetcher.clone()));
        let origin = TheOrigin::open_with_fetcher(fetcher, &source, MigrationBudget::default())
            .expect("origin");
        assert!(!format!("{origin:?}").contains(SENTINEL_PASS));
        errors.push(origin.assets().await.expect_err("401 fails"));

        // Malformed JSON containing sentinel.
        errors.push(
            origin
                .json(Url::parse(&format!("http://127.0.0.1:{port}/bad-json")).expect("url"))
                .await
                .expect_err("invalid json fails"),
        );

        // Checksum mismatch on download.
        let corrupt = SourceAsset {
            repository: "raw-hosted".to_string(),
            format: "raw".to_string(),
            path: "c.bin".to_string(),
            download_url: format!("http://127.0.0.1:{port}/corrupt"),
            sha1: None,
            sha256: Some("0".repeat(64)),
            size_bytes: 8,
        };
        errors.push(
            origin
                .fetch_and_verify(&harness.state, &corrupt)
                .await
                .expect_err("corrupt artifact fails"),
        );

        for error in errors {
            let debug = format!("{error:?}");
            let (_status, headers, body) = response_parts(error).await;
            for surface in [&debug, &headers, &body] {
                assert!(
                    !surface.contains(SENTINEL_PASS),
                    "credential password leaked into error surface: {surface}"
                );
                assert!(
                    !surface.contains(SENTINEL_USER),
                    "credential username leaked into error surface: {surface}"
                );
                assert!(
                    !surface.contains(&encoded_pair),
                    "base64 credential leaked into error surface: {surface}"
                );
            }
        }
    }

    struct SlowResolver;

    #[async_trait::async_trait]
    impl HostResolver for SlowResolver {
        async fn resolve(&self, _host: &str, _port: u16) -> std::io::Result<Vec<IpAddr>> {
            tokio::time::sleep(Duration::from_millis(150)).await;
            Ok(vec!["127.0.0.1".parse().unwrap()])
        }
    }

    #[tokio::test]
    async fn deadline_includes_dns_and_the_following_request() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut buffer = [0; 1024];
            let _ = stream.read(&mut buffer).await;
            tokio::time::sleep(Duration::from_secs(2)).await;
        });
        let policy = EgressPolicy::new(vec![AllowedHost {
            host: "slow.test".into(),
            port: Some(port),
            allow_private: true,
            allow_http: true,
        }])
        .unwrap();
        let fetcher = ProxyFetcher::new(policy, FetchLimits::default(), 1)
            .with_resolver(Arc::new(SlowResolver));
        let source = source_with_creds(SourceKind::Nexus, format!("http://slow.test:{port}"));
        let origin = TheOrigin::open_with_fetcher(
            fetcher,
            &source,
            MigrationBudget {
                overall_timeout: Duration::from_millis(250),
                ..MigrationBudget::default()
            },
        )
        .unwrap();
        let started = std::time::Instant::now();
        assert!(matches!(
            origin.assets().await,
            Err(RawApiError::GatewayTimeout)
        ));
        assert!(started.elapsed() < Duration::from_millis(370));
    }

    #[derive(Clone, Copy, PartialEq, Eq, Debug)]
    enum CatalogStall {
        Repository,
        Asset,
        Publish,
    }

    struct CancelFlag(Arc<std::sync::atomic::AtomicBool>);
    impl Drop for CancelFlag {
        fn drop(&mut self) {
            self.0.store(true, Ordering::SeqCst);
        }
    }

    struct StalledCatalog {
        inner: Arc<crate::upload_budget::test_support::InMemoryCatalog>,
        phase: CatalogStall,
        entered: Arc<std::sync::atomic::AtomicBool>,
        cancelled: Arc<std::sync::atomic::AtomicBool>,
    }
    impl StalledCatalog {
        async fn stall(&self) {
            self.entered.store(true, Ordering::SeqCst);
            let _guard = CancelFlag(self.cancelled.clone());
            std::future::pending::<()>().await;
        }
    }

    #[async_trait::async_trait]
    impl hodei_catalog::CatalogReader for StalledCatalog {
        async fn repository(
            &self,
            a: &str,
            r: &str,
        ) -> Result<hodei_catalog::RepositoryDescriptor, CatalogError> {
            if self.phase == CatalogStall::Repository {
                self.stall().await;
            }
            self.inner.repository(a, r).await
        }
        async fn asset(
            &self,
            a: &str,
            r: &str,
            p: &str,
        ) -> Result<hodei_catalog::AssetRecord, CatalogError> {
            if self.phase == CatalogStall::Asset {
                self.stall().await;
            }
            self.inner.asset(a, r, p).await
        }
        async fn assets_under(
            &self,
            _: &str,
            _: &str,
            _: &str,
        ) -> Result<Vec<hodei_catalog::AssetRecord>, CatalogError> {
            unreachable!()
        }
        async fn version(
            &self,
            _: &str,
            _: &str,
            _: &hodei_catalog::PackageCoordinates,
        ) -> Result<hodei_catalog::PackageVersion, CatalogError> {
            unreachable!()
        }
        async fn tag(
            &self,
            _: &str,
            _: &str,
            _: &str,
        ) -> Result<hodei_catalog::MutableTag, CatalogError> {
            unreachable!()
        }
        async fn reference(
            &self,
            _: &str,
            _: &str,
            _: &str,
        ) -> Result<hodei_catalog::BlobReference, CatalogError> {
            unreachable!()
        }
        async fn tags(
            &self,
            _: &str,
            _: &str,
        ) -> Result<Vec<hodei_catalog::MutableTag>, CatalogError> {
            unreachable!()
        }
        async fn referrers(
            &self,
            _: &str,
            _: &str,
            _: &ContentDigest,
        ) -> Result<Vec<hodei_catalog::ReferrerRecord>, CatalogError> {
            unreachable!()
        }
    }
    #[async_trait::async_trait]
    impl hodei_catalog::CatalogWriter for StalledCatalog {
        async fn publish(
            &self,
            a: &str,
            p: hodei_catalog::Publication,
        ) -> Result<hodei_catalog::PublishOutcome, CatalogError> {
            let outcome = self.inner.publish(a, p).await?;
            if self.phase == CatalogStall::Publish {
                self.stall().await;
            }
            Ok(outcome)
        }
        async fn create_repository(
            &self,
            _: &str,
            _: hodei_catalog::RepositoryDescriptor,
        ) -> Result<hodei_catalog::RepositoryDescriptor, CatalogError> {
            unreachable!()
        }
        async fn update_config(
            &self,
            _: &str,
            _: &str,
            _: hodei_catalog::RepositoryConfig,
        ) -> Result<hodei_catalog::RepositoryDescriptor, CatalogError> {
            unreachable!()
        }
        async fn move_tag(
            &self,
            _: &str,
            _: &str,
            _: &str,
            _: hodei_catalog::PackageCoordinates,
        ) -> Result<hodei_catalog::MutableTag, CatalogError> {
            unreachable!()
        }
        async fn move_asset(
            &self,
            _: &str,
            _: &str,
            _: &str,
            _: hodei_catalog::PackageCoordinates,
        ) -> Result<hodei_catalog::AssetRecord, CatalogError> {
            unreachable!()
        }
        async fn delete_asset(
            &self,
            _: &str,
            _: &str,
            _: &str,
            _: &str,
            _: &str,
        ) -> Result<hodei_catalog::AssetDeletion, CatalogError> {
            unreachable!()
        }
    }

    #[tokio::test]
    async fn catalog_deadline_cancels_pending_operations_without_implying_rollback() {
        use hodei_catalog::CatalogReader as _;
        let port_cell = Arc::new(std::sync::atomic::AtomicU16::new(0));
        let port_server = port_cell.clone();
        let (port, _) = spawn_http_double(move |path, _| {
            if path.starts_with("/service/rest/v1/search") {
                let port = port_server.load(Ordering::Relaxed);
                http_200("application/json", json!({"items":[{"repository":"raw-hosted","format":"raw","assets":[{"path":"one","downloadUrl":format!("http://127.0.0.1:{port}/blob"),"size":8}]}]}).to_string().as_bytes())
            } else { http_200("application/octet-stream", b"abcdefgh") }
        }).await;
        port_cell.store(port, Ordering::Relaxed);
        for phase in [
            CatalogStall::Repository,
            CatalogStall::Asset,
            CatalogStall::Publish,
        ] {
            let harness = harness_with_fetcher(Some(fetcher_allowing_ports(&[port])));
            let entered = Arc::new(std::sync::atomic::AtomicBool::new(false));
            let cancelled = Arc::new(std::sync::atomic::AtomicBool::new(false));
            let catalog = Arc::new(StalledCatalog {
                inner: harness.catalog.clone(),
                phase,
                entered: entered.clone(),
                cancelled: cancelled.clone(),
            });
            let state = harness
                .state
                .clone()
                .with_catalog(catalog.clone(), catalog)
                .with_migration_import(crate::config::MigrationImportConfig {
                    overall_timeout_secs: 1,
                    ..Default::default()
                });
            let mut config = AppConfig::default();
            config.security.admin_api_enabled = true;
            let app = build_router(state, &config);
            let request = Request::builder().method(Method::POST).uri("/api/v1/migrations/import")
                .header("authorization", "Bearer alice").header("content-type", "application/json")
                .body(Body::from(json!({"source":{"kind":"nexus","base_url":format!("http://127.0.0.1:{port}")}}).to_string())).unwrap();
            let response = tokio::time::timeout(Duration::from_secs(5), app.oneshot(request))
                .await
                .expect("migration deadline must terminate the request")
                .unwrap();
            assert_eq!(response.status(), StatusCode::GATEWAY_TIMEOUT, "{phase:?}");
            assert!(entered.load(Ordering::SeqCst), "{phase:?} was not reached");
            assert!(
                cancelled.load(Ordering::SeqCst),
                "{phase:?} was not cancelled"
            );
            if phase == CatalogStall::Publish {
                assert!(
                    harness
                        .catalog
                        .asset("acme", "raw-hosted", "one")
                        .await
                        .is_ok()
                );
            }
        }
    }

    #[tokio::test]
    async fn configured_small_limit_controls_complete_router_import() {
        let port_cell = Arc::new(std::sync::atomic::AtomicU16::new(0));
        let port_for_server = port_cell.clone();
        let (port, _) = spawn_http_double(move |path, _| {
            if path.starts_with("/service/rest/v1/search") {
                let port = port_for_server.load(Ordering::Relaxed);
                http_200("application/json", json!({"items": [{"repository":"raw-hosted","format":"raw","assets":[
                    {"path":"one","downloadUrl":format!("http://127.0.0.1:{port}/blob"),"size":8},
                    {"path":"two","downloadUrl":format!("http://127.0.0.1:{port}/blob"),"size":8}
                ]}]}).to_string().as_bytes())
            } else { http_200("application/octet-stream", b"abcdefgh") }
        }).await;
        port_cell.store(port, Ordering::Relaxed);
        for (limit, expected) in [(16, StatusCode::OK), (15, StatusCode::PAYLOAD_TOO_LARGE)] {
            let harness = harness_with_fetcher(Some(fetcher_allowing_ports(&[port])));
            let state =
                harness
                    .state
                    .clone()
                    .with_migration_import(crate::config::MigrationImportConfig {
                        max_import_bytes: limit,
                        ..Default::default()
                    });
            let mut config = AppConfig::default();
            config.security.admin_api_enabled = true;
            let app = build_router(state, &config);
            let request = Request::builder().method(Method::POST).uri("/api/v1/migrations/import")
                .header("authorization", "Bearer alice").header("content-type", "application/json")
                .body(Body::from(json!({"source":{"kind":"nexus","base_url":format!("http://127.0.0.1:{port}")}}).to_string())).unwrap();
            let response = app.oneshot(request).await.unwrap();
            let status = response.status();
            let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
            assert_eq!(status, expected, "{}", String::from_utf8_lossy(&body));
            if status == StatusCode::OK {
                let report: serde_json::Value = serde_json::from_slice(&body).unwrap();
                assert_eq!(report["totals"]["imported"], 2);
            }
        }
    }

    #[tokio::test]
    async fn explicitly_unsupported_nexus_modalities_do_not_hide_other_failures() {
        for status in [404, 405, 501] {
            let (port, _) = spawn_http_double(move |path, _| {
                if path.starts_with("/service/rest/v1/search") {
                    http_200("application/json", b"{\"items\":[]}")
                } else {
                    format!(
                        "HTTP/1.1 {status} Error\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                    )
                    .into_bytes()
                }
            })
            .await;
            let source = source_with_creds(SourceKind::Nexus, format!("http://127.0.0.1:{port}"));
            let origin = TheOrigin::open_with_fetcher(
                fetcher_allowing_ports(&[port]),
                &source,
                MigrationBudget::default(),
            )
            .unwrap();
            let (assets, modalities) = origin.inventory_snapshot().await.unwrap();
            assert!(assets.is_empty() && modalities.is_empty());
        }
        let (port, _) = spawn_http_double(|path, _| {
            if path.starts_with("/service/rest/v1/search") {
                http_200("application/json", b"{\"items\":[]}")
            } else {
                b"HTTP/1.1 500 Error\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".to_vec()
            }
        })
        .await;
        let source = source_with_creds(SourceKind::Nexus, format!("http://127.0.0.1:{port}"));
        let origin = TheOrigin::open_with_fetcher(
            fetcher_allowing_ports(&[port]),
            &source,
            MigrationBudget::default(),
        )
        .unwrap();
        assert!(matches!(
            origin.inventory_snapshot().await,
            Err(RawApiError::BadGateway(_))
        ));
    }

    #[tokio::test]
    async fn malformed_and_truncated_modalities_fail_inventory() {
        for response in [
            http_200("application/json", b"not json"),
            b"HTTP/1.1 200 OK\r\nContent-Length: 100\r\nConnection: close\r\n\r\n[".to_vec(),
            http_200("application/json", b"{}"),
        ] {
            let (port, _) = spawn_http_double(move |path, _| {
                if path.starts_with("/service/rest/v1/search") {
                    http_200("application/json", b"{\"items\":[]}")
                } else {
                    response.clone()
                }
            })
            .await;
            let source = source_with_creds(SourceKind::Nexus, format!("http://127.0.0.1:{port}"));
            let origin = TheOrigin::open_with_fetcher(
                fetcher_allowing_ports(&[port]),
                &source,
                MigrationBudget::default(),
            )
            .unwrap();
            assert!(matches!(
                origin.inventory_snapshot().await,
                Err(RawApiError::BadGateway(_))
            ));
        }
    }

    #[tokio::test]
    async fn router_preserves_admin_gate_read_only_gets_and_egress_isolation() {
        let payload = b"hello through admin route";
        let sha256 = hex_of(&Sha256::digest(payload));
        let (allowed_port, allowed_seen) = spawn_http_double(move |path, _| match path {
            "/service/rest/v1/search?pageSize=1000" => http_200(
                "application/json",
                &json!({
                    "items": [{
                        "repository": "raw-hosted",
                        "format": "raw",
                        "assets": [{
                            "path": "tools/hello.bin",
                            "downloadUrl": format!("http://127.0.0.1:{}/repository/raw-hosted/tools/hello.bin", 0),
                            "checksum": {"sha256": sha256},
                            "size": payload.len()
                        }]
                    }]
                })
                .to_string()
                .into_bytes(),
            ),
            "/service/rest/v1/repositories" => http_200(
                "application/json",
                &json!([{"name": "raw-hosted", "format": "raw", "type": "hosted"}])
                    .to_string()
                    .into_bytes(),
            ),
            _ => b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                .to_vec(),
        })
        .await;
        let (blocked_port, blocked_seen) =
            spawn_http_double(|_, _| http_200("application/json", b"{}")).await;

        let harness = harness_with_fetcher(Some(fetcher_allowing_ports(&[allowed_port])));
        let mut config = AppConfig::default();
        config.security.raw_api_enabled = true;
        config.security.admin_api_enabled = true;
        let app = build_router(harness.state.clone(), &config);

        // Without Authorization header: admin_gate rejects with 401 before hitting origin.
        let unauth_body = json!({
            "source": {
                "kind": "nexus",
                "base_url": format!("http://127.0.0.1:{allowed_port}"),
            }
        });
        let unauth = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri("/api/v1/migrations/inventory")
                    .header("content-type", "application/json")
                    .body(Body::from(unauth_body.to_string()))
                    .expect("request"),
            )
            .await
            .expect("response");
        assert_eq!(unauth.status(), StatusCode::UNAUTHORIZED);
        assert!(allowed_seen.lock().expect("log").is_empty());

        let denied_state = harness
            .state
            .clone()
            .with_authorization(Arc::new(crate::authorization::DenyAllAuthorizer));
        let denied_app = build_router(denied_state, &config);
        for path in ["/api/v1/migrations/inventory", "/api/v1/migrations/import"] {
            let response = denied_app
                .clone()
                .oneshot(
                    Request::builder()
                        .method(Method::POST)
                        .uri(path)
                        .header("authorization", "Bearer alice")
                        .header("content-type", "application/json")
                        .body(Body::from(unauth_body.to_string()))
                        .expect("request"),
                )
                .await
                .expect("response");
            assert_eq!(response.status(), StatusCode::FORBIDDEN);
            assert!(allowed_seen.lock().expect("log").is_empty());
        }

        // Authenticated admin targeting disallowed origin: refused with 502, zero connections.
        let blocked_body = json!({
            "source": {
                "kind": "nexus",
                "base_url": format!("http://127.0.0.1:{blocked_port}"),
                "username": SENTINEL_USER,
                "password": SENTINEL_PASS,
            }
        });
        let blocked = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri("/api/v1/migrations/inventory")
                    .header("authorization", "Bearer alice")
                    .header("content-type", "application/json")
                    .body(Body::from(blocked_body.to_string()))
                    .expect("request"),
            )
            .await
            .expect("response");
        assert_eq!(blocked.status(), StatusCode::BAD_GATEWAY);
        let blocked_bytes = to_bytes(blocked.into_body(), usize::MAX)
            .await
            .expect("body");
        let blocked_text = String::from_utf8_lossy(&blocked_bytes);
        assert!(!blocked_text.contains(SENTINEL_PASS));
        assert!(blocked_seen.lock().expect("log").is_empty());

        // Authenticated admin targeting allowed origin: succeeds with GET-only requests.
        let ok = app
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri("/api/v1/migrations/inventory")
                    .header("authorization", "Bearer alice")
                    .header("content-type", "application/json")
                    .body(Body::from(unauth_body.to_string()))
                    .expect("request"),
            )
            .await
            .expect("response");
        assert_eq!(ok.status(), StatusCode::OK);
        let reqs = allowed_seen.lock().expect("log").clone();
        assert!(!reqs.is_empty());
        assert!(
            reqs.iter().all(|req| req.method == "GET"),
            "origin must only receive GET requests"
        );
    }

    // -------------------------------------------------------------------
    // The destination the request chose, the equality that is accredited
    // and the conflict that is reported as a conflict.
    // -------------------------------------------------------------------

    /// What the destination writer answers to a publication.
    #[derive(Clone, Copy, PartialEq, Eq, Debug)]
    enum PublicationAnswer {
        /// The catalog says the row was already there with this content.
        Unchanged,
        /// The catalog refuses: the path holds another content.
        Conflict,
    }

    /// A writer that answers what the test says, so the outcome of a
    /// publication can be told apart from one another.
    struct ScriptedWriter {
        inner: Arc<crate::upload_budget::test_support::InMemoryCatalog>,
        answer: Arc<Mutex<PublicationAnswer>>,
    }

    #[async_trait::async_trait]
    impl hodei_catalog::CatalogWriter for ScriptedWriter {
        async fn publish(
            &self,
            account: &str,
            publication: Publication,
        ) -> Result<hodei_catalog::PublishOutcome, CatalogError> {
            let answer = *self.answer.lock().expect("the answer");
            match answer {
                PublicationAnswer::Unchanged => {
                    let mut outcome = self.inner.publish(account, publication).await?;
                    outcome.disposition = AssetDisposition::Unchanged;
                    outcome.created = false;
                    Ok(outcome)
                }
                PublicationAnswer::Conflict => Err(CatalogError::Conflict {
                    kind: "asset",
                    key: publication.asset_path.clone(),
                    detail: "the path holds another content".to_string(),
                }),
            }
        }
        async fn create_repository(
            &self,
            account: &str,
            descriptor: RepositoryDescriptor,
        ) -> Result<RepositoryDescriptor, CatalogError> {
            self.inner.create_repository(account, descriptor).await
        }
        async fn update_config(
            &self,
            account: &str,
            repo_key: &str,
            config: RepositoryConfig,
        ) -> Result<RepositoryDescriptor, CatalogError> {
            self.inner.update_config(account, repo_key, config).await
        }
        async fn move_tag(
            &self,
            account: &str,
            repo_key: &str,
            tag_name: &str,
            coordinates: PackageCoordinates,
        ) -> Result<hodei_catalog::MutableTag, CatalogError> {
            self.inner
                .move_tag(account, repo_key, tag_name, coordinates)
                .await
        }
        async fn move_asset(
            &self,
            account: &str,
            repo_key: &str,
            asset_path: &str,
            coordinates: PackageCoordinates,
        ) -> Result<hodei_catalog::AssetRecord, CatalogError> {
            self.inner
                .move_asset(account, repo_key, asset_path, coordinates)
                .await
        }
        async fn delete_asset(
            &self,
            account: &str,
            repo_key: &str,
            asset_path: &str,
            actor: &str,
            correlation_id: &str,
        ) -> Result<hodei_catalog::AssetDeletion, CatalogError> {
            self.inner
                .delete_asset(account, repo_key, asset_path, actor, correlation_id)
                .await
        }
    }

    /// The application the migration surface answers through.
    fn the_migration_app(state: AppState) -> axum::Router {
        let mut config = AppConfig::default();
        config.security.raw_api_enabled = true;
        config.security.admin_api_enabled = true;
        build_router(state, &config)
    }

    /// The body of an answer, read as JSON.
    async fn the_json_body(response: axum::response::Response) -> serde_json::Value {
        let bytes = to_bytes(response.into_body(), usize::MAX)
            .await
            .expect("the body of the answer");
        serde_json::from_slice(&bytes).expect("a JSON body")
    }

    /// The request that migrates an origin into the destinations it names.
    fn the_import_request(port: u16, destinations: Option<serde_json::Value>) -> serde_json::Value {
        json!({
            "source": {
                "kind": "nexus",
                "base_url": format!("http://127.0.0.1:{port}"),
            },
            "destinations": destinations,
        })
    }

    /// The mapping that sends the origin repository into the destination.
    fn the_mapping(source: &str, destination: &str) -> serde_json::Value {
        json!([{"source_repository": source, "repository": destination}])
    }

    /// A Nexus-like origin that serves one asset of one repository.
    async fn spawn_nexus_origin(
        repository: &'static str,
        path: &'static str,
        payload: Vec<u8>,
        declared_sha256: Option<String>,
    ) -> (u16, Arc<Mutex<Vec<RecordedRequest>>>) {
        let port_cell = Arc::new(std::sync::atomic::AtomicU16::new(0));
        let port_server = port_cell.clone();
        let (port, seen) = spawn_http_double(move |request_path, _| {
            let port = port_server.load(Ordering::Relaxed);
            match request_path {
                "/service/rest/v1/search?pageSize=1000" => http_200(
                    "application/json",
                    &json!({
                        "items": [{
                            "repository": repository,
                            "format": "raw",
                            "assets": [{
                                "path": path,
                                "downloadUrl": format!("http://127.0.0.1:{port}/repository/{repository}/{path}"),
                                "checksum": {"sha256": declared_sha256},
                                "size": payload.len(),
                            }]
                        }]
                    })
                    .to_string()
                    .into_bytes(),
                ),
                "/service/rest/v1/repositories" => http_200(
                    "application/json",
                    &json!([{"name": repository, "format": "raw", "type": "hosted"}])
                        .to_string()
                        .into_bytes(),
                ),
                _ => http_200("application/octet-stream", &payload),
            }
        })
        .await;
        port_cell.store(port, Ordering::Relaxed);
        (port, seen)
    }

    /// The publication of one content in one repository.
    fn the_publication(
        repository: &str,
        path: &str,
        digest: &ContentDigest,
        size_bytes: u64,
    ) -> Publication {
        Publication {
            repository: repository.to_string(),
            asset_path: path.to_string(),
            coordinates: PackageCoordinates {
                package_name: path.to_string(),
                package_version: digest.value.clone(),
            },
            digest: digest.clone(),
            size_bytes,
            tags: Vec::new(),
            actor: "alice".to_string(),
            correlation_id: "hsp434".to_string(),
            overwrite: false,
            precondition: None,
            subject: None,
        }
    }

    /// The migration imports into the destination the request chose, even
    /// when the origin and the destination do not share a name.
    #[tokio::test]
    async fn hsp434_the_import_writes_into_the_destination_the_request_chose() {
        let payload = b"the bytes the origin serves".to_vec();
        let sha256 = hex_of(&Sha256::digest(&payload));
        let (port, _seen) = spawn_nexus_origin(
            "upstream",
            "tools/hello.bin",
            payload.clone(),
            Some(sha256.clone()),
        )
        .await;
        let harness = harness_with_fetcher(Some(fetcher_allowing_ports(&[port])));
        harness
            .catalog
            .add_repository("acme", "mirror", RepositoryFormat::Raw, json!({}));
        let app = the_migration_app(harness.state.clone());

        let response = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri("/api/v1/migrations/import")
                    .header("authorization", "Bearer alice")
                    .header("content-type", "application/json")
                    .body(Body::from(
                        the_import_request(port, Some(the_mapping("upstream", "mirror")))
                            .to_string(),
                    ))
                    .expect("request"),
            )
            .await
            .expect("response");
        assert_eq!(response.status(), StatusCode::OK);
        let report = the_json_body(response).await;
        assert_eq!(report["totals"]["imported"], 1, "{report}");
        assert_eq!(report["totals"]["skipped"], 0, "{report}");
        assert_eq!(report["imported"][0]["repository"], "mirror", "{report}");
        assert_eq!(report["imported"][0]["path"], "tools/hello.bin", "{report}");

        // The content landed in the destination the request chose, and
        // nowhere else.
        let record = harness
            .catalog
            .asset("acme", "mirror", "tools/hello.bin")
            .await
            .expect("the content is in the destination");
        assert_eq!(record.digest.value, sha256);
        assert!(
            harness
                .catalog
                .asset("acme", "upstream", "tools/hello.bin")
                .await
                .is_err(),
            "the origin repository is not a destination"
        );
    }

    /// The content the destination already holds is reported as present
    /// without moving a byte, and the equality is accredited on the value
    /// of the digest and not on its text.
    #[tokio::test]
    async fn hsp434_the_content_the_destination_already_holds_is_reported_as_present() {
        let payload = b"the bytes the origin serves".to_vec();
        let sha256 = hex_of(&Sha256::digest(&payload));
        // The origin declares the digest the way a registry writes it:
        // with the algorithm in front of the value.
        let (port, seen) = spawn_nexus_origin(
            "upstream",
            "tools/hello.bin",
            payload.clone(),
            Some(format!("sha256:{sha256}")),
        )
        .await;
        let harness = harness_with_fetcher(Some(fetcher_allowing_ports(&[port])));
        harness
            .catalog
            .add_repository("acme", "mirror", RepositoryFormat::Raw, json!({}));
        let stored = ContentDigest::sha256(&sha256);
        harness
            .catalog
            .publish(
                "acme",
                the_publication("mirror", "tools/hello.bin", &stored, payload.len() as u64),
            )
            .await
            .expect("the destination holds the content");
        let app = the_migration_app(harness.state.clone());

        let response = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri("/api/v1/migrations/import")
                    .header("authorization", "Bearer alice")
                    .header("content-type", "application/json")
                    .body(Body::from(
                        the_import_request(port, Some(the_mapping("upstream", "mirror")))
                            .to_string(),
                    ))
                    .expect("request"),
            )
            .await
            .expect("response");
        assert_eq!(response.status(), StatusCode::OK);
        let report = the_json_body(response).await;
        assert_eq!(report["totals"]["already_present"], 1, "{report}");
        assert_eq!(report["totals"]["imported"], 0, "{report}");
        assert_eq!(
            report["already_present"][0]["digest"],
            stored.to_string(),
            "the report names the digest that is stored: {report}"
        );

        let requests = seen.lock().expect("log").clone();
        assert!(
            !requests
                .iter()
                .any(|request| request.path.contains("/repository/upstream/")),
            "the content did not move again: {requests:?}"
        );
    }

    /// A destination that holds another content is a conflict, and it is
    /// reported as one: never as present, and never with the digest the
    /// origin asked for.
    #[tokio::test]
    async fn hsp434_the_conflict_is_reported_as_a_conflict() {
        let stored_bytes = b"the bytes the destination holds".to_vec();
        let offered_bytes = b"the bytes the origin offers".to_vec();
        let stored_digest = hex_of(&Sha256::digest(&stored_bytes));
        let offered_digest = hex_of(&Sha256::digest(&offered_bytes));
        let (port, _seen) = spawn_nexus_origin(
            "upstream",
            "tools/hello.bin",
            offered_bytes.clone(),
            Some(offered_digest.clone()),
        )
        .await;
        let harness = harness_with_fetcher(Some(fetcher_allowing_ports(&[port])));
        harness
            .catalog
            .add_repository("acme", "mirror", RepositoryFormat::Raw, json!({}));
        harness
            .catalog
            .publish(
                "acme",
                the_publication(
                    "mirror",
                    "tools/hello.bin",
                    &ContentDigest::sha256(&stored_digest),
                    stored_bytes.len() as u64,
                ),
            )
            .await
            .expect("the destination holds another content");
        let app = the_migration_app(harness.state.clone());

        let response = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri("/api/v1/migrations/import")
                    .header("authorization", "Bearer alice")
                    .header("content-type", "application/json")
                    .body(Body::from(
                        the_import_request(port, Some(the_mapping("upstream", "mirror")))
                            .to_string(),
                    ))
                    .expect("request"),
            )
            .await
            .expect("response");
        assert_eq!(response.status(), StatusCode::OK);
        let report = the_json_body(response).await;
        assert_eq!(report["totals"]["conflicts"], 1, "{report}");
        assert_eq!(report["totals"]["already_present"], 0, "{report}");
        assert_eq!(report["totals"]["imported"], 0, "{report}");
        assert_eq!(
            report["conflicts"][0]["path"], "tools/hello.bin",
            "{report}"
        );
        assert_eq!(
            report["conflicts"][0]["digest"],
            ContentDigest::sha256(&stored_digest).to_string(),
            "the conflict names the digest that is stored: {report}"
        );
        let body = report.to_string();
        assert!(
            !body.contains(&offered_digest),
            "the digest the origin asked for is never presented as stored: {report}"
        );
    }

    /// A publication the catalog reports as unchanged is present, not
    /// imported: the catalog itself accredited the equality.
    #[tokio::test]
    async fn hsp434_the_publication_that_changed_nothing_is_reported_as_present() {
        let payload = b"the bytes the origin serves".to_vec();
        let sha256 = hex_of(&Sha256::digest(&payload));
        let (port, _seen) =
            spawn_nexus_origin("upstream", "tools/hello.bin", payload.clone(), None).await;
        let harness = harness_with_fetcher(Some(fetcher_allowing_ports(&[port])));
        harness
            .catalog
            .add_repository("acme", "mirror", RepositoryFormat::Raw, json!({}));
        let answer = Arc::new(Mutex::new(PublicationAnswer::Unchanged));
        let writer = Arc::new(ScriptedWriter {
            inner: harness.catalog.clone(),
            answer: Arc::clone(&answer),
        });
        let state = harness
            .state
            .clone()
            .with_catalog(harness.catalog.clone(), writer);
        let app = the_migration_app(state);

        let response = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri("/api/v1/migrations/import")
                    .header("authorization", "Bearer alice")
                    .header("content-type", "application/json")
                    .body(Body::from(
                        the_import_request(port, Some(the_mapping("upstream", "mirror")))
                            .to_string(),
                    ))
                    .expect("request"),
            )
            .await
            .expect("response");
        assert_eq!(response.status(), StatusCode::OK);
        let report = the_json_body(response).await;
        assert_eq!(report["totals"]["already_present"], 1, "{report}");
        assert_eq!(report["totals"]["imported"], 0, "{report}");
        assert_eq!(
            report["already_present"][0]["digest"],
            ContentDigest::sha256(&sha256).to_string(),
            "the report names the digest that is stored: {report}"
        );
    }

    /// A publication the catalog refuses is a conflict, and it is
    /// reported as one: the digest the origin asked for is never
    /// presented as the one that is stored.
    #[tokio::test]
    async fn hsp434_the_publication_the_catalog_refuses_is_reported_as_a_conflict() {
        let payload = b"the bytes the origin serves".to_vec();
        let sha256 = hex_of(&Sha256::digest(&payload));
        let (port, _seen) =
            spawn_nexus_origin("upstream", "tools/hello.bin", payload.clone(), None).await;
        let harness = harness_with_fetcher(Some(fetcher_allowing_ports(&[port])));
        harness
            .catalog
            .add_repository("acme", "mirror", RepositoryFormat::Raw, json!({}));
        let answer = Arc::new(Mutex::new(PublicationAnswer::Conflict));
        let writer = Arc::new(ScriptedWriter {
            inner: harness.catalog.clone(),
            answer: Arc::clone(&answer),
        });
        let state = harness
            .state
            .clone()
            .with_catalog(harness.catalog.clone(), writer);
        let app = the_migration_app(state);

        let response = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri("/api/v1/migrations/import")
                    .header("authorization", "Bearer alice")
                    .header("content-type", "application/json")
                    .body(Body::from(
                        the_import_request(port, Some(the_mapping("upstream", "mirror")))
                            .to_string(),
                    ))
                    .expect("request"),
            )
            .await
            .expect("response");
        assert_eq!(response.status(), StatusCode::OK);
        let report = the_json_body(response).await;
        assert_eq!(report["totals"]["conflicts"], 1, "{report}");
        assert_eq!(report["totals"]["already_present"], 0, "{report}");
        assert_eq!(report["totals"]["imported"], 0, "{report}");
        assert_eq!(
            report["conflicts"][0]["path"], "tools/hello.bin",
            "{report}"
        );
        let body = report.to_string();
        assert!(
            !body.contains(&sha256),
            "the digest the origin asked for is never presented as stored: {report}"
        );
    }
}
