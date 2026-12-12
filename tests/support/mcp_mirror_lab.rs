//! The laboratory of the mirror of the upstream MCP registry (HSP-380).
//!
//! It has four pieces, and they live here and not in the file of one case
//! because two suites use them:
//!
//! - a **catalog in memory**: the rows of the account, without a graph;
//! - an **upstream in process** that speaks the dialect of the reading of
//!   the contract (`GET /v0.1/servers`), with cursor pagination, with
//!   `updated_since` and with the three states (`active`, `deprecated` and
//!   `deleted`);
//! - the **applications** that connect the mirror with one or the other:
//!   with the mirror, without the mirror, without the catalog, without the
//!   authenticator;
//! - the **provocation** of the cases of the failure catalogue of the
//!   mirror, which is the part that the HSP-372 check reads.
//!
//! The upstream of the laboratory is **a real upstream**: it listens on a
//! loopback port and speaks HTTP, so that the path of the mirror is
//! exercised end to end (the egress allow-list, the scope of the paths, the
//! opaque cursor and the watermark).

#![allow(dead_code)]

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use tokio::sync::Notify;

use async_trait::async_trait;
use axum::Router;
use axum::extract::{Query, State};
use axum::routing::get;
use hodei_artifacts_api::app_state::AppState;
use hodei_artifacts_api::audit::InMemoryAuditSink;
use hodei_artifacts_api::authorization::AuthorizerPort;
use hodei_artifacts_api::composition_root::CompositionRoot;
use hodei_artifacts_api::proxy::egress::{AllowedHost, EgressPolicy};
use hodei_artifacts_api::proxy::fetch::{FetchLimits, ProxyFetcher};
use hodei_artifacts_api::{AppConfig, router::build_router};
use hodei_authz::cedar::CedarAuthorizer;
use hodei_authz::hrn_mapper::HrnCedarMapper;
use hodei_authz::{
    AccountId, AuthenticationError, Credentials, PrincipalAuthenticator, PrincipalClaims,
    PrincipalId,
};
use hodei_catalog::search::{SearchHit, SearchPage, SearchQuery};
use hodei_catalog::{
    AssetDeletion, AssetDisposition, AssetRecord, BlobReference, CatalogError, CatalogPage,
    CatalogReader, CatalogSearch, CatalogWriter, DigestScope, MutableTag, PackageCoordinates,
    PackageVersion, Precondition, Publication, PublishOutcome, ReferrerRecord, RepositoryConfig,
    RepositoryDescriptor, RepositoryFormat, RepositoryMode, TrustState,
};
use hodei_evidence::domain::content::ContentDigest;
use hodei_hub::blob::FileBlobStore;
use hodei_policies::build_schema::error::BuildSchemaError;
use hodei_policies::build_schema::ports::SchemaStoragePort;
use serde_json::{Value, json};

/// The account of the principal of the laboratory.
pub const ACCOUNT: &str = "acme";

/// The address the deployment is published at.
pub const PUBLIC_BASE_URL: &str = "https://artifacts.example.com";

// ---------------------------------------------------------------------------
// The catalog of the laboratory
// ---------------------------------------------------------------------------

/// What the catalog of the laboratory keeps.
#[derive(Default)]
pub struct CatalogState {
    /// The repositories, by account and by key.
    pub repositories: BTreeMap<(String, String), RepositoryDescriptor>,
    /// The assets, by account, by repository and by path.
    pub assets: BTreeMap<(String, String, String), AssetRecord>,
    /// The versions, by account, by repository and by coordinates.
    pub versions: BTreeMap<(String, String, String, String), PackageVersion>,
    /// The references to the blobs.
    pub references: BTreeMap<(String, String, String), BlobReference>,
    /// The tags.
    pub tags: BTreeMap<(String, String, String), MutableTag>,
}

/// A write that the laboratory holds until the test releases it: the
/// barrier that turns an interleaving into a fact instead of a race of
/// luck. The hold fires **before** the state is touched, so the writer
/// stands at the door of the publication having already read what it
/// read — exactly where a concurrent writer has to land for the
/// interleaving to say something.
#[derive(Clone)]
struct WriteHold {
    /// The path whose first publication is held.
    path: String,
    /// Signalled when the held write arrives.
    arrived: Arc<Notify>,
    /// The test notifies it to let the write continue.
    release: Arc<Notify>,
}

/// A catalog in memory.
#[derive(Default)]
pub struct MemoryCatalog {
    /// What it keeps.
    pub state: Mutex<CatalogState>,
    /// The hold of one path, when the laboratory armed it. It is
    /// **one shot**: it disarms when it fires.
    hold: Mutex<Option<WriteHold>>,
    /// The resistance of one path, when the laboratory armed it: every
    /// write of that path meets the typed refusal of the real store
    /// while it lasts.
    resistance: Mutex<Option<String>>,
}

impl MemoryCatalog {
    /// Arms the hold of the publication of one path: the first write that
    /// arrives at that path says so on the `arrived` handle and waits
    /// until the `release` handle is notified. The hold is **one shot**:
    /// it disarms when it fires, so the write that lands in between (the
    /// concurrent one the test performs while the first one stands at the
    /// door) goes through.
    pub fn hold_the_write_of(&self, asset_path: &str) -> (Arc<Notify>, Arc<Notify>) {
        let arrived = Arc::new(Notify::new());
        let release = Arc::new(Notify::new());
        *self.hold.lock().expect("the hold") = Some(WriteHold {
            path: asset_path.to_string(),
            arrived: arrived.clone(),
            release: release.clone(),
        });
        (arrived, release)
    }

    /// Arms the resistance of one path: while it lasts, **every** write
    /// of that path meets `PreconditionFailed` — the very error the real
    /// store decides when the pointer is no longer where the writer read
    /// it. It is how the laboratory exhausts the attempts of a writer
    /// that keeps losing its race, attempt after attempt, without
    /// pretending the refusal is anything else. It lasts until
    /// [`Self::allow_the_write_of`] disarms it.
    pub fn resist_the_write_of(&self, asset_path: &str) {
        *self.resistance.lock().expect("the resistance") = Some(asset_path.to_string());
    }

    /// Disarms the resistance of the laboratory.
    pub fn allow_the_write_of(&self) {
        *self.resistance.lock().expect("the resistance") = None;
    }

    /// A repository of the account.
    pub fn add_repository(&self, account: &str, repo_key: &str, format: RepositoryFormat) {
        let now = chrono::Utc::now();
        let descriptor = RepositoryDescriptor {
            hrn: hodei_catalog::repository_hrn("hodei", "artifacts", "eu", account, repo_key),
            account: account.to_string(),
            repo_key: repo_key.to_string(),
            format,
            mode: RepositoryMode::Hosted,
            config: RepositoryConfig::new(DigestScope::Global),
            created_at: now,
            updated_at: now,
        };
        self.state
            .lock()
            .expect("the catalog")
            .repositories
            .insert((account.to_string(), repo_key.to_string()), descriptor);
    }

    /// How many assets the catalog holds of a repository.
    pub fn the_assets(&self, account: &str, repository: &str) -> Vec<AssetRecord> {
        let guard = self.state.lock().expect("the catalog");
        guard
            .assets
            .values()
            .filter(|asset| asset.account == account && asset.repository == repository)
            .cloned()
            .collect()
    }
}

#[async_trait]
impl CatalogReader for MemoryCatalog {
    async fn repository(
        &self,
        principal_account: &str,
        repo_key: &str,
    ) -> Result<RepositoryDescriptor, CatalogError> {
        self.state
            .lock()
            .expect("the catalog")
            .repositories
            .get(&(principal_account.to_string(), repo_key.to_string()))
            .cloned()
            .ok_or_else(|| CatalogError::missing("repository", repo_key))
    }

    async fn assets_under(
        &self,
        principal_account: &str,
        repository: &str,
        prefix: &str,
    ) -> Result<Vec<AssetRecord>, CatalogError> {
        let guard = self.state.lock().expect("the catalog");
        let mut found: Vec<AssetRecord> = guard
            .assets
            .values()
            .filter(|asset| {
                asset.account == principal_account
                    && asset.repository == repository
                    && asset.asset_path.starts_with(prefix)
            })
            .cloned()
            .collect();
        found.sort_by(|one, other| one.asset_path.cmp(&other.asset_path));
        Ok(found)
    }

    async fn assets_page(
        &self,
        principal_account: &str,
        repository: &str,
        prefix: &str,
        after: Option<(&str, &str)>,
        limit: usize,
    ) -> Result<CatalogPage, CatalogError> {
        let guard = self.state.lock().expect("the catalog");
        // The rows of the prefix, in the order of the identity: the name,
        // then the version as text. The cursor keeps what follows it, and
        // the page is what the limit bounds. The laboratory expresses any
        // corpus and the cursor's order: nothing here is simulated.
        let mut found: Vec<AssetRecord> = guard
            .assets
            .values()
            .filter(|asset| {
                asset.account == principal_account
                    && asset.repository == repository
                    && asset.asset_path.starts_with(prefix)
            })
            .filter(|asset| match after {
                None => true,
                Some((name, version)) => {
                    (
                        asset.coordinates.package_name.as_str(),
                        asset.coordinates.package_version.as_str(),
                    ) > (name, version)
                }
            })
            .cloned()
            .collect();
        found.sort_by(|one, other| {
            one.coordinates
                .package_name
                .cmp(&other.coordinates.package_name)
                .then_with(|| {
                    one.coordinates
                        .package_version
                        .cmp(&other.coordinates.package_version)
                })
        });
        let more = found.len() > limit;
        found.truncate(limit);
        Ok(CatalogPage { items: found, more })
    }

    async fn assets_of_package(
        &self,
        principal_account: &str,
        repository: &str,
        prefix: &str,
        package_name: &str,
    ) -> Result<Vec<AssetRecord>, CatalogError> {
        let guard = self.state.lock().expect("the catalog");
        // The exact read of one identity: the rows whose name is the one
        // asked, without walking the prefix.
        let mut found: Vec<AssetRecord> = guard
            .assets
            .values()
            .filter(|asset| {
                asset.account == principal_account
                    && asset.repository == repository
                    && asset.asset_path.starts_with(prefix)
                    && asset.coordinates.package_name == package_name
            })
            .cloned()
            .collect();
        found.sort_by(|one, other| {
            one.coordinates
                .package_version
                .cmp(&other.coordinates.package_version)
        });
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
            .expect("the catalog")
            .assets
            .get(&(
                principal_account.to_string(),
                repository.to_string(),
                asset_path.to_string(),
            ))
            .cloned()
            .ok_or_else(|| CatalogError::missing("asset", asset_path))
    }

    async fn version(
        &self,
        principal_account: &str,
        repository: &str,
        coordinates: &PackageCoordinates,
    ) -> Result<PackageVersion, CatalogError> {
        self.state
            .lock()
            .expect("the catalog")
            .versions
            .get(&(
                principal_account.to_string(),
                repository.to_string(),
                coordinates.package_name.clone(),
                coordinates.package_version.clone(),
            ))
            .cloned()
            .ok_or_else(|| CatalogError::missing("version", &coordinates.package_version))
    }

    async fn tag(
        &self,
        principal_account: &str,
        repository: &str,
        tag_name: &str,
    ) -> Result<MutableTag, CatalogError> {
        self.state
            .lock()
            .expect("the catalog")
            .tags
            .get(&(
                principal_account.to_string(),
                repository.to_string(),
                tag_name.to_string(),
            ))
            .cloned()
            .ok_or_else(|| CatalogError::missing("tag", tag_name))
    }

    async fn reference(
        &self,
        principal_account: &str,
        repository: &str,
        asset_path: &str,
    ) -> Result<BlobReference, CatalogError> {
        self.state
            .lock()
            .expect("the catalog")
            .references
            .get(&(
                principal_account.to_string(),
                repository.to_string(),
                asset_path.to_string(),
            ))
            .cloned()
            .ok_or_else(|| CatalogError::missing("reference", asset_path))
    }

    async fn tags(
        &self,
        principal_account: &str,
        repository: &str,
    ) -> Result<Vec<MutableTag>, CatalogError> {
        Ok(self
            .state
            .lock()
            .expect("the catalog")
            .tags
            .values()
            .filter(|tag| tag.account == principal_account && tag.repository == repository)
            .cloned()
            .collect())
    }

    async fn referrers(
        &self,
        principal_account: &str,
        repository: &str,
        _subject: &ContentDigest,
    ) -> Result<Vec<ReferrerRecord>, CatalogError> {
        let guard = self.state.lock().expect("the catalog");
        Ok(guard
            .assets
            .values()
            .filter(|asset| {
                asset.account == principal_account
                    && asset.repository == repository
                    && asset.subject.is_some()
            })
            .map(|asset| ReferrerRecord {
                account: asset.account.clone(),
                repository: asset.repository.clone(),
                asset_path: asset.asset_path.clone(),
                digest: asset.digest.clone(),
                size_bytes: asset.size_bytes,
                subject: asset.subject.clone().expect("a referrer has a subject"),
            })
            .collect())
    }
}

#[async_trait]
impl CatalogWriter for MemoryCatalog {
    async fn create_repository(
        &self,
        principal_account: &str,
        descriptor: RepositoryDescriptor,
    ) -> Result<RepositoryDescriptor, CatalogError> {
        self.state.lock().expect("the catalog").repositories.insert(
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
        let mut guard = self.state.lock().expect("the catalog");
        let descriptor = guard
            .repositories
            .get_mut(&(principal_account.to_string(), repo_key.to_string()))
            .ok_or_else(|| CatalogError::missing("repository", repo_key))?;
        descriptor.config = config;
        Ok(descriptor.clone())
    }

    async fn publish(
        &self,
        principal_account: &str,
        publication: Publication,
    ) -> Result<PublishOutcome, CatalogError> {
        // The hold of the laboratory fires **before** the state is touched,
        // and while it waits it holds no lock: the write that lands in
        // between (the concurrent one the test performs on purpose) goes
        // through, which is what makes the interleaving a fact.
        let hold = self.hold.lock().expect("the hold").clone();
        if let Some(hold) = hold.filter(|hold| hold.path == publication.asset_path) {
            self.hold.lock().expect("the hold").take();
            hold.arrived.notify_one();
            hold.release.notified().await;
        }
        // The resistance of the laboratory: the typed refusal of the real
        // store for a write whose pointer is no longer where the writer
        // read it, decided **before** anything is touched.
        let resistance = self.resistance.lock().expect("the resistance").clone();
        if resistance.as_deref() == Some(publication.asset_path.as_str()) {
            return Err(CatalogError::PreconditionFailed {
                kind: "asset",
                key: publication.asset_path.clone(),
                detail: "the pointer moved under the writer".to_string(),
            });
        }
        let mut guard = self.state.lock().expect("the catalog");
        // The version is **immutable**, exactly as the real store decides it
        // (`decide()` of the graph writer, checked before anything else): one
        // row of version per coordinates, and coordinates that are already
        // there with other content are a conflict, whatever the publication
        // asks for. A laboratory that inserts versions inconditionally would
        // accept what the graph refuses, and its green would prove nothing
        // about the real write.
        let version_key = (
            principal_account.to_string(),
            publication.repository.clone(),
            publication.coordinates.package_name.clone(),
            publication.coordinates.package_version.clone(),
        );
        if let Some(version) = guard.versions.get(&version_key) {
            let same = version.digest == publication.digest
                && version.size_bytes == publication.size_bytes;
            if !same {
                return Err(CatalogError::conflict(
                    "version",
                    format!(
                        "{}/{}@{}",
                        publication.repository,
                        publication.coordinates.package_name,
                        publication.coordinates.package_version
                    ),
                    "a published version does not change: publish another version",
                ));
            }
        }
        let key = (
            principal_account.to_string(),
            publication.repository.clone(),
            publication.asset_path.clone(),
        );
        let existing = guard.assets.get(&key).cloned();
        if let Some(precondition) = &publication.precondition {
            match precondition {
                Precondition::Absent if existing.is_some() => {
                    return Err(CatalogError::PreconditionFailed {
                        kind: "asset",
                        key: publication.asset_path.clone(),
                        detail: "the asset is already there".to_string(),
                    });
                }
                Precondition::Present(expected) => match &existing {
                    Some(current) if expected.contains(&current.digest) => {}
                    _ => {
                        return Err(CatalogError::PreconditionFailed {
                            kind: "asset",
                            key: publication.asset_path.clone(),
                            detail: "the digest is not the one that was there".to_string(),
                        });
                    }
                },
                _ => {}
            }
        }
        if !publication.overwrite && existing.is_some() {
            return Err(CatalogError::conflict(
                "asset",
                &publication.asset_path,
                "the asset is already there",
            ));
        }
        let now = chrono::Utc::now();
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
        let created = existing.is_none();
        guard.assets.insert(key.clone(), asset.clone());
        guard.references.insert(key, reference.clone());
        guard.versions.insert(
            (
                principal_account.to_string(),
                publication.repository.clone(),
                publication.coordinates.package_name.clone(),
                publication.coordinates.package_version.clone(),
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
        principal_account: &str,
        repository: &str,
        tag_name: &str,
        coordinates: PackageCoordinates,
    ) -> Result<MutableTag, CatalogError> {
        let now = chrono::Utc::now();
        let tag = MutableTag {
            account: principal_account.to_string(),
            repository: repository.to_string(),
            tag_name: tag_name.to_string(),
            coordinates,
            updated_at: now,
        };
        self.state.lock().expect("the catalog").tags.insert(
            (
                principal_account.to_string(),
                repository.to_string(),
                tag_name.to_string(),
            ),
            tag.clone(),
        );
        Ok(tag)
    }

    async fn move_asset(
        &self,
        _principal_account: &str,
        _repository: &str,
        asset_path: &str,
        _coordinates: PackageCoordinates,
    ) -> Result<AssetRecord, CatalogError> {
        Err(CatalogError::missing("asset", asset_path))
    }

    async fn delete_asset(
        &self,
        principal_account: &str,
        repository: &str,
        asset_path: &str,
        _actor: &str,
        _correlation_id: &str,
    ) -> Result<AssetDeletion, CatalogError> {
        let mut guard = self.state.lock().expect("the catalog");
        let key = (
            principal_account.to_string(),
            repository.to_string(),
            asset_path.to_string(),
        );
        let removed = guard.assets.remove(&key).is_some();
        guard.references.remove(&key);
        Ok(AssetDeletion {
            removed,
            released: vec![],
            versions_removed: usize::from(removed),
            settled: true,
            partial: false,
        })
    }
}

#[async_trait]
impl CatalogSearch for MemoryCatalog {
    async fn repositories(
        &self,
        principal_account: &str,
    ) -> Result<Vec<RepositoryDescriptor>, CatalogError> {
        Ok(self
            .state
            .lock()
            .expect("the catalog")
            .repositories
            .values()
            .filter(|repository| repository.account == principal_account)
            .cloned()
            .collect())
    }

    async fn search(
        &self,
        principal_account: &str,
        repositories: &[RepositoryDescriptor],
        query: &SearchQuery,
    ) -> Result<SearchPage, CatalogError> {
        let guard = self.state.lock().expect("the catalog");
        let mut results: Vec<SearchHit> = guard
            .assets
            .values()
            .filter(|asset| asset.account == principal_account)
            .filter(|asset| {
                repositories
                    .iter()
                    .any(|repository| repository.repo_key == asset.repository)
            })
            .filter(|asset| {
                query
                    .package_name
                    .as_ref()
                    .is_none_or(|name| &asset.coordinates.package_name == name)
            })
            .filter(|asset| {
                query
                    .package_version
                    .as_ref()
                    .is_none_or(|version| &asset.coordinates.package_version == version)
            })
            .map(|asset| SearchHit {
                repository: asset.repository.clone(),
                format: RepositoryFormat::Raw,
                asset_path: asset.asset_path.clone(),
                package_name: asset.coordinates.package_name.clone(),
                package_version: asset.coordinates.package_version.clone(),
                digest: asset.digest.clone(),
                size_bytes: asset.size_bytes,
                trust_state: TrustState::Quarantined,
                updated_at: asset.updated_at,
            })
            .collect();
        results.sort_by(|one, other| {
            one.repository
                .cmp(&other.repository)
                .then_with(|| one.package_name.cmp(&other.package_name))
                .then_with(|| one.package_version.cmp(&other.package_version))
        });
        let total = results.len();
        let limit = query.limit.max(1);
        let page: Vec<SearchHit> = results.into_iter().skip(query.offset).take(limit).collect();
        Ok(SearchPage {
            total: Some(total),
            more: false,
            limit,
            offset: query.offset,
            results: page,
        })
    }
}

// ---------------------------------------------------------------------------
// The upstream of the laboratory
// ---------------------------------------------------------------------------

/// A record of the upstream of the laboratory.
#[derive(Clone, Debug)]
pub struct UpstreamRecord {
    /// The name of the server.
    pub name: String,
    /// The version of the server.
    pub version: String,
    /// The state the upstream declares.
    pub status: String,
    /// Whether the upstream marks it as the latest of its server.
    pub is_latest: bool,
    /// When the upstream last moved it.
    pub updated_at: String,
    /// The packages the descriptor declares.
    pub packages: Value,
}

impl UpstreamRecord {
    /// A record that is active and carries no package.
    pub fn of(name: &str, version: &str, is_latest: bool) -> Self {
        Self {
            name: name.to_string(),
            version: version.to_string(),
            status: "active".to_string(),
            is_latest,
            updated_at: "2026-11-01T00:00:00Z".to_string(),
            packages: json!([]),
        }
    }

    /// The record with a state that is not `active`.
    pub fn with_status(mut self, status: &str) -> Self {
        self.status = status.to_string();
        self
    }

    /// The record with the moment of its last movement: the moment the
    /// watermark of the synchronization follows. Two runs that see
    /// listings with different moments are the ingredient of the race of
    /// the watermark: the run that commits last with the **older**
    /// listing must not drag it backwards.
    pub fn with_updated_at(mut self, updated_at: &str) -> Self {
        self.updated_at = updated_at.to_string();
        self
    }

    /// The record with packages.
    pub fn with_packages(mut self, packages: Value) -> Self {
        self.packages = packages;
        self
    }
}

/// The script the upstream of the laboratory answers with.
#[derive(Clone)]
enum FixtureScript {
    /// One listing of records, paginated and filtered as the contract
    /// says: the upstream that the mirror reads page by page.
    Paged(Vec<UpstreamRecord>),
    /// One **whole page per request**: the script of a test that has to
    /// show a different listing to every run that asks. When the script
    /// runs out, the last page is the one that keeps being served.
    Scripted(Vec<Vec<UpstreamRecord>>),
}

/// The state of the upstream of the laboratory.
#[derive(Clone)]
struct FixtureState {
    script: FixtureScript,
    asked: Arc<Mutex<Vec<String>>>,
    /// How many listing requests it has answered.
    requests: Arc<AtomicUsize>,
    /// The number of the request that is held until the test releases it.
    hold: Option<usize>,
    hold_arrived: Arc<Notify>,
    hold_release: Arc<Notify>,
}

/// The upstream of the laboratory: a server that speaks the dialect.
///
/// It listens on a loopback port and counts the requests it receives, so
/// that the laboratory can affirm that the mirror does not ask the upstream
/// for what it does not have to ask it for.
pub struct TheUpstream {
    /// The base of the upstream.
    pub base: String,
    /// The port it listens on.
    pub port: u16,
    /// The requests it has received.
    pub asked: Arc<Mutex<Vec<String>>>,
    /// Signalled when the held request arrives at the upstream.
    pub hold_arrived: Arc<Notify>,
    /// The test notifies it to let the held request be answered.
    pub hold_release: Arc<Notify>,
    handle: tokio::task::JoinHandle<()>,
}

impl Drop for TheUpstream {
    fn drop(&mut self) {
        self.handle.abort();
    }
}

/// The parameters of the listing of the upstream.
#[derive(Debug, Default, serde::Deserialize)]
struct ListingQuery {
    limit: Option<String>,
    cursor: Option<String>,
    updated_since: Option<String>,
}

/// Starts the upstream of the laboratory.
pub async fn the_upstream(records: Vec<UpstreamRecord>) -> TheUpstream {
    the_upstream_of_script(FixtureScript::Paged(records), None).await
}

/// Starts the **scripted** upstream of the laboratory: one whole page per
/// request, and an optional hold — the request of the number that is
/// given waits at the upstream until the release handle is notified, and
/// says so on the arrived handle when it lands there. It is the barrier
/// that makes the interleaving of two runs of the mirror a fact the test
/// arranged, and not a race of luck: the run held at the upstream has
/// already read the state of the synchronization when it stops there,
/// and the run that the test performs in between commits **before** the
/// held one continues.
pub async fn the_scripted_upstream(
    pages: Vec<Vec<UpstreamRecord>>,
    hold_the_request: Option<usize>,
) -> TheUpstream {
    the_upstream_of_script(FixtureScript::Scripted(pages), hold_the_request).await
}

/// Starts the upstream with the script and the hold that are given.
async fn the_upstream_of_script(script: FixtureScript, hold: Option<usize>) -> TheUpstream {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("the port of the upstream");
    let port = listener.local_addr().expect("the address").port();
    let asked = Arc::new(Mutex::new(Vec::new()));
    let state = FixtureState {
        script,
        asked: asked.clone(),
        requests: Arc::new(AtomicUsize::new(0)),
        hold,
        hold_arrived: Arc::new(Notify::new()),
        hold_release: Arc::new(Notify::new()),
    };
    let hold_arrived = state.hold_arrived.clone();
    let hold_release = state.hold_release.clone();
    let app = Router::new()
        .route("/v0.1/servers", get(the_listing))
        .with_state(state);
    let handle = tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    TheUpstream {
        base: format!("http://127.0.0.1:{port}"),
        port,
        asked,
        hold_arrived,
        hold_release,
        handle,
    }
}

/// The listing of the upstream of the laboratory.
///
/// It speaks the dialect of the contract: the cursor is opaque
/// (`name:version`), the page carries `metadata.nextCursor`, and the
/// `updated_since` filters by the moment of the last movement. The held
/// request stops **before** its answer is composed: a run held there is a
/// run that asked and waits, with everything it read before asking
/// already read.
async fn the_listing(
    State(state): State<FixtureState>,
    Query(query): Query<ListingQuery>,
) -> axum::Json<Value> {
    state
        .asked
        .lock()
        .expect("the asked")
        .push(query.cursor.clone().unwrap_or_default());
    let number = state.requests.fetch_add(1, Ordering::SeqCst) + 1;
    if state.hold == Some(number) {
        state.hold_arrived.notify_one();
        state.hold_release.notified().await;
    }
    let limit = query
        .limit
        .as_deref()
        .and_then(|text| text.trim().parse::<usize>().ok())
        .unwrap_or(30)
        .clamp(1, 100);

    let records: Vec<UpstreamRecord> = match &state.script {
        FixtureScript::Scripted(pages) => {
            let index = (number - 1).min(pages.len().saturating_sub(1));
            pages[index].clone()
        }
        FixtureScript::Paged(records) => {
            let since = query
                .updated_since
                .as_deref()
                .and_then(|text| chrono::DateTime::parse_from_rfc3339(text.trim()).ok())
                .map(|moment| moment.with_timezone(&chrono::Utc));

            let mut selected: Vec<&UpstreamRecord> = records.iter().collect();
            // The order of the upstream: by name and then by version **as
            // text**.
            selected.sort_by(|one, other| {
                one.name
                    .cmp(&other.name)
                    .then_with(|| one.version.cmp(&other.version))
            });
            if let Some(cursor) = query.cursor.as_deref() {
                let after = cursor.split_once(':');
                selected.retain(|record| {
                    let key = (record.name.as_str(), record.version.as_str());
                    match after {
                        Some((name, version)) => key > (name, version),
                        None => true,
                    }
                });
            }
            if let Some(since) = since {
                selected.retain(|record| {
                    chrono::DateTime::parse_from_rfc3339(&record.updated_at)
                        .map(|moment| moment.with_timezone(&chrono::Utc) >= since)
                        .unwrap_or(false)
                });
            }
            let more = selected.len() > limit;
            let page: Vec<UpstreamRecord> = selected.into_iter().take(limit).cloned().collect();
            let servers: Vec<Value> = page.iter().map(the_answer_of).collect();
            let mut metadata = json!({ "count": servers.len() });
            if more && let Some(last) = page.last() {
                metadata["nextCursor"] = json!(format!("{}:{}", last.name, last.version));
            }
            return axum::Json(json!({ "servers": servers, "metadata": metadata }));
        }
    };

    let servers: Vec<Value> = records.iter().map(the_answer_of).collect();
    axum::Json(json!({ "servers": servers, "metadata": { "count": servers.len() } }))
}

/// The entry of the listing, as the upstream answers a record.
fn the_answer_of(record: &UpstreamRecord) -> Value {
    let mut server = json!({
        "$schema": "https://static.modelcontextprotocol.io/schemas/2025-12-11/server.schema.json",
        "name": record.name,
        "description": format!("the server {} of the manufacturer", record.name),
        "version": record.version,
    });
    if let Some(packages) = record.packages.as_array()
        && !packages.is_empty()
    {
        server["packages"] = Value::Array(packages.clone());
    }
    json!({
        "server": server,
        "_meta": {
            "io.modelcontextprotocol.registry/official": {
                "status": record.status,
                "statusChangedAt": record.updated_at,
                "publishedAt": record.updated_at,
                "updatedAt": record.updated_at,
                "isLatest": record.is_latest,
            }
        }
    })
}

// ---------------------------------------------------------------------------
// The applications of the laboratory
// ---------------------------------------------------------------------------

/// The schema storage of the laboratory.
#[derive(Clone)]
struct StubSchemaStorage;

#[async_trait]
impl SchemaStoragePort for StubSchemaStorage {
    async fn save_schema(
        &self,
        _schema_json: String,
        _version: Option<String>,
    ) -> Result<String, BuildSchemaError> {
        Ok("stub".to_string())
    }

    async fn get_latest_schema(&self) -> Result<Option<String>, BuildSchemaError> {
        Ok(None)
    }

    async fn get_schema_by_version(
        &self,
        _version: &str,
    ) -> Result<Option<String>, BuildSchemaError> {
        Ok(None)
    }

    async fn delete_schema(&self, _schema_id: &str) -> Result<bool, BuildSchemaError> {
        Ok(false)
    }

    async fn list_schema_versions(&self) -> Result<Vec<String>, BuildSchemaError> {
        Ok(vec![])
    }
}

/// The policy adapter of the laboratory.
#[derive(Clone)]
struct StubPolicyAdapter;

#[async_trait]
impl hodei_iam::features::create_policy::ports::CreatePolicyPort for StubPolicyAdapter {
    async fn create(
        &self,
        _command: hodei_iam::features::create_policy::dto::CreatePolicyCommand,
    ) -> Result<
        hodei_iam::features::create_policy::dto::CreatedPolicy,
        hodei_iam::features::create_policy::error::CreatePolicyError,
    > {
        Err(
            hodei_iam::features::create_policy::error::CreatePolicyError::StorageError(
                "stub".into(),
            ),
        )
    }
}

#[async_trait]
impl hodei_iam::features::get_policy::ports::PolicyReader for StubPolicyAdapter {
    async fn get_by_hrn(
        &self,
        _hrn: &kernel::Hrn,
    ) -> Result<
        hodei_iam::features::get_policy::dto::PolicyView,
        hodei_iam::features::get_policy::error::GetPolicyError,
    > {
        Err(hodei_iam::features::get_policy::error::GetPolicyError::PolicyNotFound("stub".into()))
    }
}

#[async_trait]
impl hodei_iam::features::list_policies::ports::PolicyLister for StubPolicyAdapter {
    async fn list(
        &self,
        _query: hodei_iam::features::list_policies::dto::ListPoliciesQuery,
    ) -> Result<
        hodei_iam::features::list_policies::dto::ListPoliciesResponse,
        hodei_iam::features::list_policies::error::ListPoliciesError,
    > {
        Ok(
            hodei_iam::features::list_policies::dto::ListPoliciesResponse {
                policies: vec![],
                total_count: 0,
                has_next_page: false,
                has_previous_page: false,
            },
        )
    }
}

#[async_trait]
impl hodei_iam::features::update_policy::ports::UpdatePolicyPort for StubPolicyAdapter {
    async fn update(
        &self,
        _command: hodei_iam::features::update_policy::dto::UpdatePolicyCommand,
    ) -> Result<
        hodei_iam::features::update_policy::dto::PolicyView,
        hodei_iam::features::update_policy::error::UpdatePolicyError,
    > {
        Err(
            hodei_iam::features::update_policy::error::UpdatePolicyError::PolicyNotFound(
                "stub".into(),
            ),
        )
    }
}

#[async_trait]
impl hodei_iam::features::delete_policy::ports::DeletePolicyPort for StubPolicyAdapter {
    async fn delete(
        &self,
        _policy_id: &str,
    ) -> Result<(), hodei_iam::features::delete_policy::error::DeletePolicyError> {
        Ok(())
    }
}

#[async_trait]
impl hodei_iam::features::evaluate_iam_policies::ports::PolicyFinderPort for StubPolicyAdapter {
    async fn get_effective_policies(
        &self,
        _principal_hrn: &kernel::Hrn,
    ) -> Result<
        kernel::domain::policy::HodeiPolicySet,
        hodei_iam::features::evaluate_iam_policies::ports::PolicyFinderError,
    > {
        Ok(kernel::domain::policy::HodeiPolicySet::new(Vec::new()))
    }
}

/// The credential verifier of the laboratory.
///
/// The token is the name of the person: there is no secret here, and the
/// account comes from the token and not from a header.
struct TestAuthenticator;

#[async_trait]
impl PrincipalAuthenticator for TestAuthenticator {
    async fn authenticate(
        &self,
        credentials: &Credentials,
    ) -> Result<PrincipalClaims, AuthenticationError> {
        let token = match credentials {
            Credentials::Bearer(token) => token.as_str(),
            _ => return Err(AuthenticationError::InvalidCredentials),
        };
        let (account, name) = match token {
            "alice" => (ACCOUNT, "alice"),
            "bob" => (ACCOUNT, "bob"),
            "carol" => ("other", "carol"),
            _ => return Err(AuthenticationError::InvalidCredentials),
        };
        Ok(PrincipalClaims::new(
            PrincipalId::new(format!("hrn:hodei:iam::{account}:User/{name}")).unwrap(),
            AccountId::new(account).unwrap(),
        ))
    }
}

/// An authenticator that cannot answer.
struct UnavailableAuthenticator;

#[async_trait]
impl PrincipalAuthenticator for UnavailableAuthenticator {
    async fn authenticate(
        &self,
        _credentials: &Credentials,
    ) -> Result<PrincipalClaims, AuthenticationError> {
        Err(AuthenticationError::ProviderUnavailable(
            "the verifier of the laboratory is down".to_string(),
        ))
    }
}

/// The policy of the laboratory.
///
/// Alice reaches the administrative surface and reads what her account
/// publishes; Bob is an ordinary user of the account and cannot read the
/// mirror.
pub fn cedar() -> Arc<dyn AuthorizerPort> {
    cedar_of(
        r#"permit(
        principal == Iam::User::"hrn:hodei:iam::acme:User/alice",
        action in [Admin::Action::"AccessAdminApi", Artifacts::Action::"CreateRepository", Artifacts::Action::"DownloadAsset"],
        resource
    );
    permit(
        principal == Iam::User::"hrn:hodei:iam::acme:User/bob",
        action == Artifacts::Action::"DownloadAsset",
        resource == Artifacts::Repository::"hrn:hodei:artifacts:eu:acme:repository/mcp-registry"
    );"#,
    )
}

/// The authorizer of a policy.
pub fn cedar_of(policy: &str) -> Arc<dyn AuthorizerPort> {
    Arc::new(hodei_artifacts_api::authorization::SharedAuthorizer::new(
        Arc::new(
            CedarAuthorizer::from_policies_unchecked(
                policy,
                cedar_policy::Entities::empty(),
                Arc::new(HrnCedarMapper),
            )
            .expect("the authorizer of the laboratory"),
        ),
    ))
}

/// The application of the laboratory, with its catalog and its store.
///
/// The mirror is **wired** to the upstream that is given, and the egress
/// policy allows that upstream and only that one.
pub fn the_app(
    upstream: &TheUpstream,
    catalog: Arc<MemoryCatalog>,
    dir: &tempfile::TempDir,
) -> axum::Router {
    the_app_with(upstream, catalog, dir, cedar(), true)
}

/// The application of the laboratory, with the pieces that are given.
pub fn the_app_with(
    upstream: &TheUpstream,
    catalog: Arc<MemoryCatalog>,
    dir: &tempfile::TempDir,
    authorizer: Arc<dyn AuthorizerPort>,
    with_mirror: bool,
) -> axum::Router {
    the_app_with_option(
        with_mirror.then(|| the_plane(upstream)),
        catalog,
        dir,
        authorizer,
    )
}

/// The application of the laboratory with the plane it is given.
///
/// The plane carries the **configured** upstream and the egress client, and
/// the allowance is the one of the deployment.
pub fn the_app_with_plane(
    plane: hodei_artifacts_api::mirror::MirrorPlane,
    catalog: Arc<MemoryCatalog>,
    dir: &tempfile::TempDir,
) -> axum::Router {
    the_app_with_option(Some(plane), catalog, dir, cedar())
}

/// The application of the laboratory with the plane it is given (or without
/// the mirror), and with the authorizer it is given.
pub fn the_app_with_option(
    plane: Option<hodei_artifacts_api::mirror::MirrorPlane>,
    catalog: Arc<MemoryCatalog>,
    dir: &tempfile::TempDir,
    authorizer: Arc<dyn AuthorizerPort>,
) -> axum::Router {
    the_app_with_option_and_sink(plane, catalog, dir, authorizer, None)
}

/// The application of the laboratory **with the audit trail of the
/// laboratory**: the sink is the one the test hands over, so that what
/// the surface recorded can be read back — an administrative act that
/// did not land is exactly the kind of trace the trail is for.
pub fn the_app_with_audit_sink(
    plane: hodei_artifacts_api::mirror::MirrorPlane,
    catalog: Arc<MemoryCatalog>,
    dir: &tempfile::TempDir,
    sink: Arc<InMemoryAuditSink>,
) -> axum::Router {
    the_app_with_option_and_sink(
        Some(plane),
        catalog,
        dir,
        cedar(),
        Some(sink as Arc<dyn hodei_artifacts_api::audit::AuditSink>),
    )
}

/// The application of the laboratory, with every piece that is given.
pub fn the_app_with_option_and_sink(
    plane: Option<hodei_artifacts_api::mirror::MirrorPlane>,
    catalog: Arc<MemoryCatalog>,
    dir: &tempfile::TempDir,
    authorizer: Arc<dyn AuthorizerPort>,
    audit_sink: Option<Arc<dyn hodei_artifacts_api::audit::AuditSink>>,
) -> axum::Router {
    the_app_with_search_and_sink(
        plane,
        catalog.clone(),
        dir,
        authorizer,
        Some(catalog),
        audit_sink,
    )
}

/// Builds the in-process application with an explicitly selected search port.
///
/// The caller can share the catalog writer's rows with a format-specific search
/// double, or omit search to exercise compositions without that optional port.
/// No listener or upstream service is started by this constructor.
pub fn the_app_with_search_option(
    plane: Option<hodei_artifacts_api::mirror::MirrorPlane>,
    catalog: Arc<MemoryCatalog>,
    dir: &tempfile::TempDir,
    authorizer: Arc<dyn AuthorizerPort>,
    search: Option<Arc<dyn CatalogSearch>>,
) -> axum::Router {
    the_app_with_search_and_sink(plane, catalog, dir, authorizer, search, None)
}

fn the_app_with_search_and_sink(
    plane: Option<hodei_artifacts_api::mirror::MirrorPlane>,
    catalog: Arc<MemoryCatalog>,
    dir: &tempfile::TempDir,
    authorizer: Arc<dyn AuthorizerPort>,
    search: Option<Arc<dyn CatalogSearch>>,
    audit_sink: Option<Arc<dyn hodei_artifacts_api::audit::AuditSink>>,
) -> axum::Router {
    let store = Arc::new(FileBlobStore::new(dir.path().join("cas")).expect("the store"));
    let root =
        CompositionRoot::production(Arc::new(StubSchemaStorage), Arc::new(StubPolicyAdapter));
    let mut state = AppState::from_composition_root("test".to_string(), root)
        .with_authorization(authorizer)
        .with_authenticator(Arc::new(TestAuthenticator))
        .with_catalog(catalog.clone(), catalog)
        .with_content_store(store)
        .with_public_url(
            hodei_artifacts_api::public_url::PublicUrl::of(Some(PUBLIC_BASE_URL), &[])
                .expect("the public address of the laboratory"),
        );
    if let Some(search) = search {
        state = state.with_catalog_search(search);
    }
    if let Some(plane) = plane {
        state = state.with_mirror(Arc::new(plane));
    }
    if let Some(audit_sink) = audit_sink {
        state = state.with_audit_sink(audit_sink);
    }
    let mut config = AppConfig::default();
    config.security.admin_api_enabled = true;
    config.security.raw_api_enabled = true;
    config.public_url.public_base_url = Some(PUBLIC_BASE_URL.to_string());
    build_router(state, &config)
}

/// The application of the laboratory **without a catalog**: the surface
/// cannot read it, and it says so with a `503`.
pub fn the_app_without_a_catalog(upstream: &TheUpstream, dir: &tempfile::TempDir) -> axum::Router {
    let store = Arc::new(FileBlobStore::new(dir.path().join("cas")).expect("the store"));
    let root =
        CompositionRoot::production(Arc::new(StubSchemaStorage), Arc::new(StubPolicyAdapter));
    let state = AppState::from_composition_root("test".to_string(), root)
        .with_authorization(cedar())
        .with_authenticator(Arc::new(TestAuthenticator))
        .with_content_store(store)
        .with_public_url(
            hodei_artifacts_api::public_url::PublicUrl::of(Some(PUBLIC_BASE_URL), &[])
                .expect("the public address of the laboratory"),
        )
        .with_mirror(Arc::new(the_plane(upstream)));
    let mut config = AppConfig::default();
    config.security.admin_api_enabled = true;
    config.security.raw_api_enabled = true;
    config.public_url.public_base_url = Some(PUBLIC_BASE_URL.to_string());
    build_router(state, &config)
}

/// The application of the laboratory with an authenticator that cannot
/// answer.
pub fn the_app_with_an_unavailable_authenticator(
    upstream: &TheUpstream,
    catalog: Arc<MemoryCatalog>,
    dir: &tempfile::TempDir,
) -> axum::Router {
    let store = Arc::new(FileBlobStore::new(dir.path().join("cas")).expect("the store"));
    let root =
        CompositionRoot::production(Arc::new(StubSchemaStorage), Arc::new(StubPolicyAdapter));
    let state = AppState::from_composition_root("test".to_string(), root)
        .with_authorization(cedar())
        .with_authenticator(Arc::new(UnavailableAuthenticator))
        .with_catalog(catalog.clone(), catalog.clone())
        .with_catalog_search(catalog)
        .with_content_store(store)
        .with_public_url(
            hodei_artifacts_api::public_url::PublicUrl::of(Some(PUBLIC_BASE_URL), &[])
                .expect("the public address of the laboratory"),
        )
        .with_mirror(Arc::new(the_plane(upstream)));
    let mut config = AppConfig::default();
    config.security.admin_api_enabled = true;
    config.security.raw_api_enabled = true;
    config.public_url.public_base_url = Some(PUBLIC_BASE_URL.to_string());
    build_router(state, &config)
}

/// The plane of the mirror of the laboratory.
///
/// The upstream is **configured**: a base, a scope (`v0.1/`) and nothing
/// else. The egress policy allows the host of the upstream and only that
/// one.
pub fn the_plane(upstream: &TheUpstream) -> hodei_artifacts_api::mirror::MirrorPlane {
    the_plane_with_limits(upstream, std::time::Duration::from_secs(3600), 30)
}

/// The plane of the mirror with the validity that is given.
///
/// The validity is the TTL of the copy: once that time has passed the copy
/// is expired and the deployment does not promise it.
pub fn the_plane_with(
    upstream: &TheUpstream,
    ttl: std::time::Duration,
) -> hodei_artifacts_api::mirror::MirrorPlane {
    the_plane_with_limits(upstream, ttl, 30)
}

/// The plane of the mirror with the number of records a page brings: the
/// pagination of the upstream, as the run of the mirror sees it. A page
/// of one record is the one that puts a cursor on the table.
pub fn the_plane_with_page_limit(
    upstream: &TheUpstream,
    limit: usize,
) -> hodei_artifacts_api::mirror::MirrorPlane {
    the_plane_with_limits(upstream, std::time::Duration::from_secs(3600), limit)
}

/// The plane of the laboratory, with the limits that are given.
fn the_plane_with_limits(
    upstream: &TheUpstream,
    ttl: std::time::Duration,
    page_limit: usize,
) -> hodei_artifacts_api::mirror::MirrorPlane {
    let policy = EgressPolicy::new(vec![AllowedHost {
        host: "127.0.0.1".to_string(),
        port: Some(upstream.port),
        allow_private: true,
        allow_http: true,
    }])
    .expect("the egress policy of the laboratory");
    let fetcher = ProxyFetcher::new(
        policy,
        FetchLimits {
            connect_timeout: std::time::Duration::from_secs(5),
            total_timeout: std::time::Duration::from_secs(30),
            max_bytes: 1 << 20,
        },
        4,
    );
    let configured = hodei_catalog::UpstreamConfig::parse(&json!({
        "id": "official",
        "url": format!("{}/", upstream.base),
        "scopes": ["v0.1/"],
    }))
    .expect("the upstream of the laboratory");
    let mut plane =
        hodei_artifacts_api::mirror::MirrorPlane::new(configured, ttl, 10, page_limit, fetcher);
    plane.ttl = ttl;
    plane
}

/// A plane whose upstream **is not in the allow-list** of the deployment.
///
/// The destination of the mirror is the configured upstream, and that
/// destination is judged by the allow-list of the deployment: an upstream
/// that is not in the list is not visited, whatever the descriptor says.
pub fn the_plane_of_a_forbidden_upstream() -> hodei_artifacts_api::mirror::MirrorPlane {
    let policy = EgressPolicy::new(vec![AllowedHost {
        host: "127.0.0.1".to_string(),
        port: Some(1),
        allow_private: true,
        allow_http: true,
    }])
    .expect("the egress policy of the laboratory");
    let fetcher = ProxyFetcher::new(
        policy,
        FetchLimits {
            connect_timeout: std::time::Duration::from_secs(1),
            total_timeout: std::time::Duration::from_secs(5),
            max_bytes: 1 << 20,
        },
        4,
    );
    let configured = hodei_catalog::UpstreamConfig::parse(&json!({
        "id": "official",
        "url": "https://registry.modelcontextprotocol.io/",
        "scopes": ["v0.1/"],
    }))
    .expect("the upstream of the laboratory");
    hodei_artifacts_api::mirror::MirrorPlane::new(
        configured,
        std::time::Duration::from_secs(3600),
        10,
        30,
        fetcher,
    )
}

/// A plane whose upstream **does not answer**: the port is closed.
pub fn the_plane_of_a_dead_upstream(port: u16) -> hodei_artifacts_api::mirror::MirrorPlane {
    let policy = EgressPolicy::new(vec![AllowedHost {
        host: "127.0.0.1".to_string(),
        port: Some(port),
        allow_private: true,
        allow_http: true,
    }])
    .expect("the egress policy of the laboratory");
    let fetcher = ProxyFetcher::new(
        policy,
        FetchLimits {
            connect_timeout: std::time::Duration::from_secs(1),
            total_timeout: std::time::Duration::from_secs(5),
            max_bytes: 1 << 20,
        },
        4,
    );
    let configured = hodei_catalog::UpstreamConfig::parse(&json!({
        "id": "official",
        "url": format!("http://127.0.0.1:{port}/"),
        "scopes": ["v0.1/"],
    }))
    .expect("the upstream of the laboratory");
    hodei_artifacts_api::mirror::MirrorPlane::new(
        configured,
        std::time::Duration::from_secs(3600),
        10,
        30,
        fetcher,
    )
}

// ---------------------------------------------------------------------------
// The provocation of the failure cases
// ---------------------------------------------------------------------------

/// The status and the type of content of an answer.
pub async fn the_answer(
    app: axum::Router,
    request: axum::http::Request<axum::body::Body>,
) -> (axum::http::StatusCode, String) {
    use tower::ServiceExt;
    let response = app.oneshot(request).await.expect("the response");
    let status = response.status();
    let content_type = response
        .headers()
        .get(axum::http::header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .unwrap_or_default()
        .to_string();
    (status, content_type)
}

/// A request with a credential.
pub fn request(
    method: &str,
    path: &str,
    token: Option<&str>,
    body: Option<&str>,
) -> axum::http::Request<axum::body::Body> {
    use axum::body::Body;
    let mut builder = axum::http::Request::builder().method(method).uri(path);
    if let Some(token) = token {
        builder = builder.header("authorization", format!("Bearer {token}"));
    }
    match body {
        Some(body) => builder
            .header("content-type", "application/json")
            .body(Body::from(body.to_string()))
            .expect("a request"),
        None => builder.body(Body::empty()).expect("a request"),
    }
}

/// The answer that the code really serves for a case of the catalogue of
/// the failure modes of the mirror.
///
/// Every case is **provoked**: the request that provokes it goes to the
/// real service, and what is looked at is the status and the type of
/// content.
pub async fn the_mirror_answer(key: &str) -> (axum::http::StatusCode, String) {
    use axum::http::StatusCode;
    let upstream = the_upstream(Vec::new()).await;
    let dir = tempfile::tempdir().expect("the directory of the laboratory");
    let catalog = Arc::new(MemoryCatalog::default());
    catalog.add_repository(ACCOUNT, "mcp-mirror", RepositoryFormat::Raw);

    match key {
        // -- the synchronization ------------------------------------------------
        "mirror_sync_no_credential" => {
            let app = the_app(&upstream, catalog, &dir);
            the_answer(
                app,
                request("POST", "/api/v1/mcp/mirror/sync", None, Some("{}")),
            )
            .await
        }
        "mirror_sync_permission_denied" => {
            let app = the_app(&upstream, catalog, &dir);
            the_answer(
                app,
                request("POST", "/api/v1/mcp/mirror/sync", Some("bob"), Some("{}")),
            )
            .await
        }
        "mirror_sync_bad_request" => {
            let app = the_app(&upstream, catalog, &dir);
            the_answer(
                app,
                request(
                    "POST",
                    "/api/v1/mcp/mirror/sync",
                    Some("alice"),
                    Some("this is not a document"),
                ),
            )
            .await
        }
        "mirror_sync_unavailable" => {
            let app = the_app_with(&upstream, catalog, &dir, cedar(), false);
            the_answer(
                app,
                request("POST", "/api/v1/mcp/mirror/sync", Some("alice"), Some("{}")),
            )
            .await
        }
        "mirror_sync_upstream_failed" => {
            // A port that nothing listens on: the upstream cannot be read.
            let dead = {
                let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
                    .await
                    .expect("the port");
                let port = listener.local_addr().expect("the address").port();
                drop(listener);
                port
            };
            let store = Arc::new(FileBlobStore::new(dir.path().join("cas")).expect("the store"));
            let root = CompositionRoot::production(
                Arc::new(StubSchemaStorage),
                Arc::new(StubPolicyAdapter),
            );
            let state = AppState::from_composition_root("test".to_string(), root)
                .with_authorization(cedar())
                .with_authenticator(Arc::new(TestAuthenticator))
                .with_catalog(catalog.clone(), catalog.clone())
                .with_catalog_search(catalog)
                .with_content_store(store)
                .with_public_url(
                    hodei_artifacts_api::public_url::PublicUrl::of(Some(PUBLIC_BASE_URL), &[])
                        .expect("the public address of the laboratory"),
                )
                .with_mirror(Arc::new(the_plane_of_a_dead_upstream(dead)));
            let mut config = AppConfig::default();
            config.security.admin_api_enabled = true;
            config.public_url.public_base_url = Some(PUBLIC_BASE_URL.to_string());
            let app = build_router(state, &config);
            the_answer(
                app,
                request("POST", "/api/v1/mcp/mirror/sync", Some("alice"), Some("{}")),
            )
            .await
        }
        // -- the synchronization ---
        // -- the revision ------------------------------------------------------
        "mirror_review_no_credential" => {
            let app = the_app(&upstream, catalog, &dir);
            the_answer(
                app,
                request(
                    "PUT",
                    "/api/v1/mcp/mirror/descriptors/acme%2Fweather/versions/1.0.0",
                    None,
                    Some(r#"{"decision":"approve"}"#),
                ),
            )
            .await
        }
        "mirror_review_permission_denied" => {
            let app = the_app(&upstream, catalog, &dir);
            the_answer(
                app,
                request(
                    "PUT",
                    "/api/v1/mcp/mirror/descriptors/acme%2Fweather/versions/1.0.0",
                    Some("bob"),
                    Some(r#"{"decision":"approve"}"#),
                ),
            )
            .await
        }
        "mirror_review_bad_request" => {
            let app = the_app(&upstream, catalog, &dir);
            the_answer(
                app,
                request(
                    "PUT",
                    "/api/v1/mcp/mirror/descriptors/not%20a%20name/versions/1.0.0",
                    Some("alice"),
                    Some(r#"{"decision":"approve"}"#),
                ),
            )
            .await
        }
        "mirror_review_not_found" => {
            let app = the_app(&upstream, catalog, &dir);
            the_answer(
                app,
                request(
                    "PUT",
                    "/api/v1/mcp/mirror/descriptors/acme%2Fweather/versions/1.0.0",
                    Some("alice"),
                    Some(r#"{"decision":"approve"}"#),
                ),
            )
            .await
        }
        "mirror_review_unavailable" => {
            let app = the_app_without_a_catalog(&upstream, &dir);
            the_answer(
                app,
                request(
                    "PUT",
                    "/api/v1/mcp/mirror/descriptors/acme%2Fweather/versions/1.0.0",
                    Some("alice"),
                    Some(r#"{"decision":"approve"}"#),
                ),
            )
            .await
        }
        // -- the revision ---
        // -- the listing -------------------------------------------------------
        "mirror_list_no_credential" => {
            let app = the_app(&upstream, catalog, &dir);
            the_answer(
                app,
                request("GET", "/api/v1/mcp/mirror/servers", None, None),
            )
            .await
        }
        "mirror_list_permission_denied" => {
            let app = the_app(&upstream, catalog, &dir);
            the_answer(
                app,
                request("GET", "/api/v1/mcp/mirror/servers", Some("bob"), None),
            )
            .await
        }
        "mirror_list_bad_query" => {
            let app = the_app(&upstream, catalog, &dir);
            the_answer(
                app,
                request(
                    "GET",
                    "/api/v1/mcp/mirror/servers?limit=0",
                    Some("alice"),
                    None,
                ),
            )
            .await
        }
        "mirror_list_unavailable" => {
            let app = the_app_without_a_catalog(&upstream, &dir);
            the_answer(
                app,
                request("GET", "/api/v1/mcp/mirror/servers", Some("alice"), None),
            )
            .await
        }
        // -- the listing ---
        // -- the detail --------------------------------------------------------
        "mirror_version_no_credential" => {
            let app = the_app(&upstream, catalog, &dir);
            the_answer(
                app,
                request(
                    "GET",
                    "/api/v1/mcp/mirror/servers/acme%2Fweather/versions/1.0.0",
                    None,
                    None,
                ),
            )
            .await
        }
        "mirror_version_permission_denied" => {
            let app = the_app(&upstream, catalog, &dir);
            the_answer(
                app,
                request(
                    "GET",
                    "/api/v1/mcp/mirror/servers/acme%2Fweather/versions/1.0.0",
                    Some("bob"),
                    None,
                ),
            )
            .await
        }
        "mirror_version_bad_name" => {
            let app = the_app(&upstream, catalog, &dir);
            the_answer(
                app,
                request(
                    "GET",
                    "/api/v1/mcp/mirror/servers/not%20a%20name/versions/1.0.0",
                    Some("alice"),
                    None,
                ),
            )
            .await
        }
        "mirror_version_not_found" => {
            let app = the_app(&upstream, catalog, &dir);
            the_answer(
                app,
                request(
                    "GET",
                    "/api/v1/mcp/mirror/servers/acme%2Fweather/versions/1.0.0",
                    Some("alice"),
                    None,
                ),
            )
            .await
        }
        "mirror_version_unavailable" => {
            let app = the_app_without_a_catalog(&upstream, &dir);
            the_answer(
                app,
                request(
                    "GET",
                    "/api/v1/mcp/mirror/servers/acme%2Fweather/versions/1.0.0",
                    Some("alice"),
                    None,
                ),
            )
            .await
        }
        // -- the detail ---
        other => {
            let _ = StatusCode::OK;
            panic!("the failure mode {other} is not provoked by this laboratory")
        }
    }
}
