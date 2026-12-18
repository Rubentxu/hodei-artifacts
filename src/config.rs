//! Configuration module for Hodei Artifacts API
//!
//! This module handles loading and managing application configuration
//! from multiple sources with hierarchical precedence and validation.

use ::config::{Config, ConfigError, Environment, File};
use axum::http::HeaderValue;
use serde::{Deserialize, Serialize};
use std::env;

/// Operator-set resource limits for one external artifact migration request.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct MigrationImportConfig {
    /// Total inventory response bytes across the request.
    pub max_inventory_bytes: u64,
    /// Maximum inventory items.
    pub max_items: usize,
    /// Maximum search pages or directory listings.
    pub max_search_pages: usize,
    /// Total artifact download bytes across the import.
    pub max_import_bytes: u64,
    /// Deadline in seconds for inventory and artifact downloads.
    pub overall_timeout_secs: u64,
    /// Maximum redirects for each source request.
    pub max_redirects: u8,
}

impl Default for MigrationImportConfig {
    fn default() -> Self {
        let budget = crate::handlers::migration::MigrationBudget::default();
        Self {
            max_inventory_bytes: budget.max_inventory_bytes,
            max_items: budget.max_items,
            max_search_pages: budget.max_search_pages,
            max_import_bytes: budget.max_import_bytes,
            overall_timeout_secs: budget.overall_timeout.as_secs(),
            max_redirects: budget.max_redirects,
        }
    }
}

impl MigrationImportConfig {
    /// Rejects zero or unrepresentable budgets before serving requests.
    pub fn validate(&self) -> Result<(), ConfigError> {
        if self.max_inventory_bytes == 0
            || self.max_items == 0
            || self.max_search_pages == 0
            || self.max_import_bytes == 0
            || self.overall_timeout_secs == 0
            || self.max_redirects == u8::MAX
            || std::time::Instant::now()
                .checked_add(std::time::Duration::from_secs(self.overall_timeout_secs))
                .is_none()
        {
            return Err(ConfigError::Message("Invalid migration_import configuration: budgets and deadline must be positive and representable".to_string()));
        }
        Ok(())
    }

    /// Converts the operator limits into the runtime budget.
    pub fn the_budget(&self) -> crate::handlers::migration::MigrationBudget {
        crate::handlers::migration::MigrationBudget {
            max_inventory_bytes: self.max_inventory_bytes,
            max_items: self.max_items,
            max_search_pages: self.max_search_pages,
            max_import_bytes: self.max_import_bytes,
            overall_timeout: std::time::Duration::from_secs(self.overall_timeout_secs),
            max_redirects: self.max_redirects,
        }
    }
}

/// The limits of the investigation surface.
///
/// An investigation is a read with a cost: it reads the evidence and the
/// graph of the subject. The limits are the **deployment's**, and a
/// request can only **narrow** them: a client that asks for less gets
/// less, and a client that asks for more gets the limit. What does not fit
/// is **omitted and declared**, never truncated in silence.
///
/// The limits are the same ones the domain uses for a retrieval, so the
/// budget of the surface and the budget of the investigator cannot
/// disagree.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct InvestigationConfig {
    /// How many evidence pieces one investigation may read.
    ///
    /// Default: 100.
    #[serde(default = "the_default_investigation_max_evidence")]
    pub max_evidence: usize,
    /// How many relations one investigation may read.
    ///
    /// Default: 400.
    #[serde(default = "the_default_investigation_max_relations")]
    pub max_relations: usize,
    /// How many bytes of evidence content one investigation may read.
    ///
    /// Default: 262144 (256 KiB).
    #[serde(default = "the_default_investigation_max_bytes")]
    pub max_bytes: u64,
    /// How long the question may be, in characters.
    ///
    /// The question is not answered by the tools: it is kept in the trace
    /// and declared as unanswered. It still has a size, because a size
    /// that does not exist is a size nobody bounds.
    ///
    /// Default: 2000.
    #[serde(default = "the_default_investigation_max_question_length")]
    pub max_question_length: usize,
    /// How the tenant of the graph is named.
    ///
    /// The graph keeps its rows under the tenant that owns them, and the
    /// name of that tenant is a convention of **whoever writes the
    /// evidence**, not of this service: the producer that delivers the
    /// evidence declares the tenant, and the rows are stored under it.
    ///
    /// The template says how to build that name from the account of the
    /// subject, and `{account}` and `{region}` are the two things that
    /// change from one account to another. A deployment whose producer
    /// names the tenant differently says so here; a deployment that does
    /// not say anything gets the default, and a graph written under
    /// another name simply has no relations to show.
    ///
    /// Default: `hrn:hodei:artifacts:{region}:{account}:artifact/{account}`.
    #[serde(default = "the_default_investigation_graph_tenant")]
    pub graph_tenant_template: String,
}

impl Default for InvestigationConfig {
    fn default() -> Self {
        Self {
            max_evidence: the_default_investigation_max_evidence(),
            max_relations: the_default_investigation_max_relations(),
            max_bytes: the_default_investigation_max_bytes(),
            max_question_length: the_default_investigation_max_question_length(),
            graph_tenant_template: the_default_investigation_graph_tenant(),
        }
    }
}

impl InvestigationConfig {
    /// Check that the template of the tenant names an HRN.
    ///
    /// The check is done with a placeholder account and a placeholder
    /// region, because those are the two things the template has to be
    /// able to carry: a template that does not name an HRN with them
    /// would fail on the first request instead of at the start.
    pub fn validate(&self) -> Result<(), ConfigError> {
        let probe = self
            .graph_tenant_template
            .replace("{account}", "probe-account")
            .replace("{region}", "probe-region");
        if kernel::Hrn::from_string(&probe).is_none() {
            return Err(ConfigError::Message(format!(
                "Invalid investigation configuration: the graph tenant template {} does not name an HRN",
                self.graph_tenant_template
            )));
        }
        Ok(())
    }

    /// The tenant of the graph for a subject.
    ///
    /// The account of the subject is the account of the tenant, and the
    /// region of the subject is the region of the tenant: the tenant is
    /// where the account lives, not a thing that lives next to it.
    pub fn the_graph_tenant(&self, subject: &kernel::Hrn) -> Option<kernel::Hrn> {
        let name = self
            .graph_tenant_template
            .replace("{account}", subject.account_id())
            .replace("{region}", subject.region());
        kernel::Hrn::from_string(&name)
    }
}

/// How many evidence pieces one investigation may read.
fn the_default_investigation_max_evidence() -> usize {
    100
}

/// How many relations one investigation may read.
fn the_default_investigation_max_relations() -> usize {
    400
}

/// How many bytes of evidence content one investigation may read.
fn the_default_investigation_max_bytes() -> u64 {
    256 * 1024
}

/// How long the question may be.
fn the_default_investigation_max_question_length() -> usize {
    2000
}

/// How the tenant of the graph is named.
fn the_default_investigation_graph_tenant() -> String {
    "hrn:hodei:artifacts:{region}:{account}:artifact/{account}".to_string()
}

/// Where the content of the artifacts lives.
///
/// The content is stored **by digest**, not by path: the same content is
/// the same file, wherever it is. That is why the directory is not a
/// decision of the account, but of the deployment.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ContentConfig {
    /// The directory of the store of content.
    ///
    /// Default: `./data/hodei.cas`.
    #[serde(default = "the_default_cas_path")]
    pub cas_path: String,
    /// How old an interrupted write may be before the store cleans it up.
    ///
    /// A process that dies in the middle of an upload leaves its staging
    /// file on disk. That file is never published -- the catalog write
    /// never happened -- but it is a file, and files pile up.
    ///
    /// The age is a margin of prudence, **not** the criterion. While a
    /// write is in progress its file is locked by the process that is
    /// writing it, and a locked file is not removed: a write that stops
    /// writing for longer than the age is still a live write, and
    /// taking its file away from under it breaks it.
    ///
    /// Minimum: 60 seconds. Below that the age stops being a margin.
    ///
    /// The boot never applies a margin shorter than `oci_upload_ttl_secs`
    /// plus a minute: a resumable OCI session (HSP-201) keeps its staging
    /// for its whole TTL, and cleaning it earlier would break a session
    /// the journal still serves.
    ///
    /// Default: 3600 seconds.
    #[serde(default = "the_default_staging_max_age_secs")]
    pub staging_max_age_secs: u64,
    /// How long an unreferenced blob is left alone before the garbage
    /// collection may reclaim it.
    ///
    /// The grace must outlast the time between the moment the bytes reach
    /// the store and the moment the catalog row that references them is
    /// written: a blob uploaded a moment ago has no row yet and is not
    /// garbage. The collection also refuses to delete anything while it
    /// cannot tell what is alive.
    ///
    /// Minimum: 1 second (tests); a production value is hours.
    ///
    /// Default: 86400 seconds (one day).
    #[serde(default = "the_default_gc_grace_secs")]
    pub gc_grace_secs: u64,
    /// Where the content actually lives: the local directory named by
    /// `cas_path`, or an S3-compatible object store.
    ///
    /// There is **no fallback** between them. A deployment that chooses
    /// S3 never writes a byte to `cas_path`: if the object store is not
    /// reachable, the service refuses to boot rather than quietly keep
    /// its content somewhere else. Choosing one backend and silently
    /// using the other would split the content in two places, and a blob
    /// that lives in the wrong one is a blob the GC will delete as
    /// garbage and the catalog will report as healthy.
    ///
    /// Default: `filesystem`.
    #[serde(default)]
    pub backend: ContentBackend,
    /// How to reach the object store when the backend is `s3`.
    ///
    /// Ignored -- and it should be absent -- when the backend is
    /// `filesystem`. Credentials are **never** here: they come from the
    /// SDK's own provider chain (environment, shared config, IAM role),
    /// so no key can end up in a TOML file, a log line or an audit
    /// record.
    #[serde(default)]
    pub s3: Option<S3ContentConfig>,
    /// A directory holding a verified copy of the blobs (a replica, or the
    /// blob directory of a backup) the self-healing may repair from
    /// (HSP-164). It uses the same `<ab>/<cd>/<digest>` layout as `cas_path`.
    ///
    /// The source is a decision of the deployment, never of a request. When it
    /// is absent `POST /api/v1/repair` answers 501 and writes nothing. It is
    /// only read: no byte is ever written to it.
    ///
    /// Default: absent.
    #[serde(default)]
    pub repair_source_path: Option<String>,
    /// The most bytes one repair may move (HSP-164).
    ///
    /// It also bounds how much of the store's own blob a repair will read or
    /// verify: a blob above it is refused (413). Must be greater than zero.
    ///
    /// Default: 268435456 (256 MiB).
    #[serde(default = "the_default_repair_max_bytes")]
    pub repair_max_bytes: u64,
    /// A directory that receives verified copies of the blobs when a migration
    /// is asked for (HSP-163). It uses the same `<ab>/<cd>/<digest>` layout as
    /// `cas_path` and must already exist.
    ///
    /// The destination is a decision of the deployment, never of a request.
    /// When it is absent `POST /api/v1/storage/migrate` answers 501. A
    /// migration only reads the content store: it never writes or deletes it.
    ///
    /// Default: absent.
    #[serde(default)]
    pub migration_destination_path: Option<String>,
    /// The largest blob one migration will move, in bytes. Must be greater
    /// than zero.
    ///
    /// Default: 268435456 (256 MiB).
    #[serde(default = "the_default_repair_max_bytes")]
    pub migration_max_blob_bytes: u64,
    /// The most bytes one migration request will copy; what does not fit is
    /// reported `deferred` so it can be asked for again. Must be at least
    /// `migration_max_blob_bytes`.
    ///
    /// Default: 1073741824 (1 GiB).
    #[serde(default = "the_default_migration_max_request_bytes")]
    pub migration_max_request_bytes: u64,
    // HSP-416 (LST-13): the local hot cache of verified content. It is
    // its own section, appended at the end of the content table: the
    // fields above belong to other lanes and are not reordered.
    /// The local hot cache of verified content (HSP-416, LST-13): an
    /// OPT-IN ephemeral copy of the content the serving path has
    /// already verified, kept on a fast local disk under a byte quota,
    /// so the second read of one digest does not reach the content
    /// authority.
    ///
    /// It is OFF by default, and turning it on never moves an
    /// authority: the cache is not a second source of truth — losing
    /// it is turning cold, never losing content — and it sits BEHIND
    /// the verified reader and the authorization/trust verdicts of the
    /// request, which are resolved per request with or without it.
    ///
    /// Default: off.
    #[serde(default)]
    pub hot_cache: ContentHotCacheConfig,
    // HSP-418 (LST-15): the second migration destination, by reference,
    // appended after the hot cache section: nothing above is reordered.
    /// The second destination of a migration, BY REFERENCE (HSP-418, opt-in):
    /// a directory or an S3-compatible store the deployment named, that the
    /// migration copies to and -- only after verification, through the
    /// location journal -- the reads may switch to.
    ///
    /// It is the by-reference form of `migration_destination_path`, and it
    /// accepts what that key cannot express: another S3-compatible store.
    /// Declaring both keys is refused: one deployment, one migration
    /// destination, and an ambiguous one is a decision nobody made.
    ///
    /// When it is absent `POST /api/v1/storage/migrate` answers 501, exactly
    /// as without `migration_destination_path`. A migration only reads the
    /// content store: it never writes or deletes it.
    ///
    /// Default: absent.
    #[serde(default)]
    pub migration_destination: Option<MigrationDestination>,
    // The verified spool, appended after the migration destination
    // section: nothing above is reordered.
    /// Where the verified read stages content above 1 MiB: the private
    /// spool the strict reader writes to while it verifies, and serves
    /// from once the digest matches.
    ///
    /// The spool is EPHEMERAL scratch: it is never a second content
    /// authority, the garbage collector and the scrub never look at it,
    /// and its disk budget is declared separately
    /// (`upload_budget.max_spool_bytes`, finite by default). The path is
    /// DECOUPLED from the durable CAS on purpose — deriving it under
    /// `cas_path` used to couple a write-anywhere surface to the one
    /// durable authority, and under the S3 backends it named a directory
    /// no volume ever mounted. A declared path that is the CAS (or lives
    /// inside it, or contains it) is refused at boot.
    ///
    /// The deployment must give this directory real, writable disk (a
    /// Kubernetes `emptyDir` with a size limit, a tmpfs mount); the boot
    /// refuses to start when the place cannot be written, because every
    /// download above 1 MiB would.
    ///
    /// Default: `./data/hodei.verified-spool` (a sibling of the default
    /// CAS, never inside it).
    #[serde(default = "the_default_verified_spool_path")]
    pub verified_spool_path: String,
    // The ceiling of a located read, appended after the verified spool
    // section: nothing above is reordered.
    /// The most bytes one located read may serve, in bytes.
    ///
    /// A located read is a read of a content that may live in the origin
    /// or in the migration destination: the read authenticates it before
    /// a byte is served, and that authentication reads the whole content.
    /// This ceiling bounds that read, and a content above it is refused
    /// as a CAPACITY limit — the explicit negative of a read that does
    /// not fit — never as a corruption and never as an absence.
    ///
    /// It is INDEPENDENT of the migration ceilings
    /// (`migration_max_blob_bytes`, `migration_max_request_bytes`): a
    /// read is not a migration, and a healthy copy that a migration
    /// would refuse to move is still content this deployment can serve.
    /// The two ceilings answer two different questions, and a
    /// deployment that serves bigger content declares its own here.
    ///
    /// Must be greater than zero. A zero ceiling is refused at boot,
    /// never clamped silently.
    ///
    /// Default: 1073741824 (1 GiB), the size of the biggest request the
    /// data plane admits.
    #[serde(default = "the_default_located_read_max_bytes")]
    pub located_read_max_bytes: u64,
    // The per-fragment route, appended after the located read ceiling:
    // nothing above is reordered.
    /// The per-fragment integrity route: the reads of a content whose
    /// evidence is registered are served block by block, each block
    /// verified before it is served, with NO spool proportional to the
    /// object.
    ///
    /// It is OPT-IN and OFF by default: without this section the
    /// serving path is exactly what it was -- the strict reader, which
    /// verifies the whole artifact and stages it in the private spool.
    /// The route exists for artifacts that do not fit that spool, and a
    /// deployment that does not have them pays nothing for declaring it
    /// off.
    ///
    /// Turning it on changes WHAT IS SERVED, never the identity: the
    /// content the client receives is the content the digest names, and
    /// the evidence is anchored to that digest by a registration in the
    /// deployment's authority. A content without evidence keeps the
    /// strict route, and evidence that does not check is a refusal.
    ///
    /// The lane it covers is the CONTENT store: the evidence is sealed
    /// at publication, into the store that holds the bytes, and read
    /// back from it. A deployment whose content store keeps no
    /// sidecars has no evidence to seal and no evidence to read, and
    /// every read of it keeps the strict route -- which is the
    /// conservative answer, never a degraded one, but it is also not
    /// the fragment route. The migration destination is such a lane
    /// unless it keeps sidecars of its own.
    ///
    /// Default: absent (the strict route only).
    #[serde(default)]
    pub manifest: ManifestRouteConfig,
}

/// The opt-in of the per-fragment integrity route.
///
/// The route serves a content from its verified blocks instead of from
/// a spool that holds the whole object. It needs an AUTHORITY for the
/// evidence -- a registration that is not the byte store -- and a
/// deployment without one keeps the strict route whatever this section
/// says.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ManifestRouteConfig {
    /// Whether the route is in force. OFF by default.
    ///
    /// Default: false.
    #[serde(default)]
    pub enabled: bool,
    /// The size of one block of the sealed evidence, in bytes.
    ///
    /// It bounds the memory one serving holds: the route keeps ONE
    /// block at a time, and the source's bytes for a range are bounded
    /// by the range plus twice this size.
    ///
    /// It ALSO bounds how far the route reaches: a manifest names at
    /// most [`THE_MANIFEST_TABLE_BLOCKS`] blocks, so a block of this
    /// size covers at most `block_bytes × THE_MANIFEST_TABLE_BLOCKS`
    /// bytes of content. A content past that ceiling has no manifest
    /// that fits, is not sealed at all, and its reads keep the strict
    /// route -- which refuses it when it does not fit the spool
    /// ceiling. The ceiling is why the block size has a floor.
    ///
    /// Must be at least [`THE_MINIMUM_MANIFEST_BLOCK_BYTES`] and at
    /// most 64 MiB. A value outside the bounds is refused at boot,
    /// never clamped silently.
    ///
    /// Default: 4194304 (4 MiB).
    #[serde(default = "the_default_manifest_block_bytes")]
    pub block_bytes: u64,
    /// The smallest content the route takes, in bytes.
    ///
    /// Below it, the reserved buffer of the strict route is cheaper
    /// than a block of evidence, and the route stays out of the way.
    ///
    /// Default: 1048576 (1 MiB), the size of the small route's buffer.
    #[serde(default = "the_default_manifest_min_bytes")]
    pub min_bytes: u64,
}

/// The most blocks a manifest may name: the table of a manifest is
/// bounded, and the bound is what decides how far the route reaches.
const THE_MANIFEST_TABLE_BLOCKS: u64 = hodei_hub::integrity_manifest::MAX_MANIFEST_BLOCKS as u64;

/// The smallest block the route accepts.
///
/// The floor is the REACH of the route, not the size of a buffer: a
/// manifest names at most [`THE_MANIFEST_TABLE_BLOCKS`] blocks, so a
/// block of this size covers about four gibibytes of content -- past
/// the two gibibytes the route exists for, with margin. A smaller
/// block would leave the large artifacts -- the ONLY ones the route is
/// for -- without evidence, and their reads would keep the strict route
/// that cannot hold them.
const THE_MINIMUM_MANIFEST_BLOCK_BYTES: u64 = 2 * 1024 * 1024;

impl Default for ManifestRouteConfig {
    /// The route is off, and its sizes are the declared ones: a
    /// deployment that says nothing pays nothing.
    fn default() -> Self {
        Self {
            enabled: false,
            block_bytes: the_default_manifest_block_bytes(),
            min_bytes: the_default_manifest_min_bytes(),
        }
    }
}

/// The default size of one block of the sealed evidence.
fn the_default_manifest_block_bytes() -> u64 {
    4 * 1024 * 1024
}

/// The default smallest content the per-fragment route takes.
fn the_default_manifest_min_bytes() -> u64 {
    1024 * 1024
}

fn the_default_verified_spool_path() -> String {
    "./data/hodei.verified-spool".to_string()
}

/// The default ceiling of the bytes one located read may serve.
fn the_default_located_read_max_bytes() -> u64 {
    crate::recovery::located::DEFAULT_LOCATED_READ_MAX_BYTES
}

/// The local hot cache of verified content (HSP-416, LST-13).
///
/// No credential field, no network: it is a directory this deployment
/// owns. It is NOT part of the durable CAS — the garbage collector and
/// the scrub keep reading the content authority directly — and the
/// deployment should point it at a disk whose loss is acceptable (an
/// NVMe mount, a Kubernetes `emptyDir`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ContentHotCacheConfig {
    /// Whether the hot cache is mounted. Off by default: without this
    /// flag the serving path reads the content authority exactly as
    /// before, and nothing on any disk is written for the cache.
    ///
    /// Default: false.
    #[serde(default)]
    pub enabled: bool,
    /// The directory of the cache. When it is absent the cache lives
    /// under the CAS directory, at `<cas_path>/hot-cache` — the same
    /// convention as the store's own auxiliary directories, invisible
    /// to the collector's census. A path that contains the CAS (or is
    /// contained by it) is refused at boot: an eviction that could
    /// reach the durable blobs would be a cache deleting content.
    ///
    /// Default: absent (`<cas_path>/hot-cache`).
    #[serde(default)]
    pub path: Option<String>,
    /// The byte quota of the reserve: the cache never holds more than
    /// this. Must be greater than zero when the cache is enabled.
    ///
    /// Default: 4294967296 (4 GiB).
    #[serde(default = "the_default_hot_cache_max_bytes")]
    pub max_bytes: u64,
    /// The entry bound of the cache. It bounds the index memory and
    /// the inodes of the cache directory. Must be greater than zero
    /// when the cache is enabled.
    ///
    /// Default: 65536.
    #[serde(default = "the_default_hot_cache_max_entries")]
    pub max_entries: usize,
    /// The revalidation lease, in seconds: how long a cache hit may be
    /// served without asking the content authority whether the content
    /// is still there. The lease is the declared bound of how long a
    /// deletion at the source can stay invisible to a hot digest — the
    /// same shape as `trust.revocation_verify_secs`. `0` is the strict
    /// profile: every hit revalidates (one metadata ask per hit), and
    /// no hit can outlive a deletion.
    ///
    /// Default: 5.
    #[serde(default = "the_default_hot_cache_entry_lease_secs")]
    pub entry_lease_secs: u64,
}

impl ContentHotCacheConfig {
    /// The shape the cache is built with: the directory resolved
    /// (under the CAS when it is not named), the lease as a duration.
    pub fn the_shape_of(&self, cas_path: &str) -> hodei_hub::hot_cache::HotCacheConfig {
        let root = self
            .path
            .as_deref()
            .map(std::path::PathBuf::from)
            .unwrap_or_else(|| std::path::PathBuf::from(cas_path).join("hot-cache"));
        hodei_hub::hot_cache::HotCacheConfig {
            root,
            max_bytes: self.max_bytes,
            max_entries: self.max_entries,
            entry_lease: std::time::Duration::from_secs(self.entry_lease_secs),
        }
    }
}

impl Default for ContentHotCacheConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            path: None,
            max_bytes: the_default_hot_cache_max_bytes(),
            max_entries: the_default_hot_cache_max_entries(),
            entry_lease_secs: the_default_hot_cache_entry_lease_secs(),
        }
    }
}

fn the_default_hot_cache_max_bytes() -> u64 {
    4 * 1024 * 1024 * 1024
}

fn the_default_hot_cache_max_entries() -> usize {
    65_536
}

fn the_default_hot_cache_entry_lease_secs() -> u64 {
    5
}

#[cfg(test)]
mod manifest_route_config_tests {
    use super::*;

    /// The shipped shape: the per-fragment route is OFF, and an off
    /// route imposes nothing. A deployment that never heard of it boots
    /// exactly as before, with the strict reader and its spool.
    #[test]
    fn the_per_fragment_route_is_off_by_default_and_imposes_nothing() {
        let content = ContentConfig::default();
        assert!(!content.manifest.enabled);
        assert!(content.validate().is_ok());
        let config = AppConfig::default();
        assert!(!config.content.manifest.enabled);
        assert!(config.content.validate().is_ok());
    }

    /// The block size is the REACH of the route as well as the memory
    /// one serving holds: a manifest names at most so many blocks, so a
    /// block that is too small leaves the large artifacts -- the only
    /// ones the route is for -- without evidence. A value below the
    /// floor is refused at boot, never clamped silently.
    #[test]
    fn a_block_size_that_cannot_reach_the_large_artifacts_is_refused() {
        let mut content = ContentConfig::default();
        content.manifest.enabled = true;
        content.manifest.block_bytes = 1024;
        let error = content.validate().expect_err("the block is too small");
        assert!(
            error.to_string().contains("manifest.block_bytes"),
            "{error}"
        );

        // The floor itself is fine, and so is the ceiling.
        content.manifest.block_bytes = THE_MINIMUM_MANIFEST_BLOCK_BYTES;
        assert!(content.validate().is_ok());
        content.manifest.block_bytes = 64 * 1024 * 1024;
        assert!(content.validate().is_ok());
        content.manifest.block_bytes = 64 * 1024 * 1024 + 1;
        let error = content.validate().expect_err("the block is too big");
        assert!(
            error.to_string().contains("manifest.block_bytes"),
            "{error}"
        );
    }

    /// The reach of the route is the block size times the blocks a
    /// manifest may name: with the floor, it covers more than the two
    /// gibibytes the route exists for, with margin.
    #[test]
    fn the_reach_of_the_route_covers_the_large_artifacts() {
        let reach = THE_MINIMUM_MANIFEST_BLOCK_BYTES * THE_MANIFEST_TABLE_BLOCKS;
        assert!(
            reach > 3 * 1024 * 1024 * 1024,
            "the floor covers {reach} bytes, and the route exists for the artifacts past 2 GiB"
        );
    }
}

#[cfg(test)]
mod hot_cache_config_tests {
    use super::*;
    /// The shipped shape: the cache is OFF, and an off cache imposes
    /// nothing. This is the opt-in guarantee of LST-13 — a deployment
    /// that never heard of the cache boots exactly as before.
    #[test]
    fn the_hot_cache_is_off_by_default_and_imposes_nothing() {
        let content = ContentConfig::default();
        assert!(!content.hot_cache.enabled);
        assert!(content.hot_cache.path.is_none());
        assert!(content.validate().is_ok());
        let config = AppConfig::default();
        assert!(!config.content.hot_cache.enabled);
        assert!(config.content.validate().is_ok());
    }

    /// An enabled cache without a quota (bytes or entries) stops the
    /// boot with the corrective action named: the reserve must be
    /// bounded, that is the whole point of the cache.
    #[test]
    fn an_enabled_cache_without_a_quota_stops_the_boot() {
        let mut content = ContentConfig::default();
        content.hot_cache.enabled = true;
        content.hot_cache.max_bytes = 0;
        let error = content.validate().expect_err("no quota, no cache");
        assert!(error.to_string().contains("hot_cache.max_bytes"), "{error}");

        let mut content = ContentConfig::default();
        content.hot_cache.enabled = true;
        content.hot_cache.max_entries = 0;
        let error = content.validate().expect_err("no entry bound, no cache");
        assert!(
            error.to_string().contains("hot_cache.max_entries"),
            "{error}"
        );
    }

    /// A cache directory that is the CAS, lives inside it, or contains
    /// it is refused: an eviction that could reach the durable blobs
    /// would be a cache deleting content. The derived default location
    /// (under the CAS, when no path is named) is the only permitted
    /// overlap, and it is safe by construction.
    #[test]
    fn a_cache_directory_inside_the_cas_is_refused() {
        let directory = tempfile::tempdir().expect("a directory");
        let mut content = ContentConfig {
            cas_path: directory.path().join("cas").display().to_string(),
            ..ContentConfig::default()
        };
        content.hot_cache.enabled = true;
        content.hot_cache.path = Some(directory.path().join("elsewhere").display().to_string());
        assert!(content.validate().is_ok(), "a separate directory is fine");

        // The cache inside the CAS: refused.
        content.hot_cache.path = Some(directory.path().join("cas/hot-cache").display().to_string());
        let error = content.validate().expect_err("inside the CAS");
        assert!(error.to_string().contains("hot_cache.path"), "{error}");

        // The CAS inside the cache: refused all the same — an eviction
        // that could reach the durable blobs would be a cache
        // destroying content.
        content.hot_cache.path = Some(directory.path().display().to_string());
        let error = content.validate().expect_err("the CAS inside the cache");
        assert!(error.to_string().contains("hot_cache.path"), "{error}");

        // The degenerate case: the same directory for both.
        content.hot_cache.path = Some(content.cas_path.clone());
        let error = content.validate().expect_err("the same directory");
        assert!(error.to_string().contains("hot_cache.path"), "{error}");
    }

    /// The derived location and the shape: with no path named, the
    /// cache lives at `<cas_path>/hot-cache`, and the shape the store
    /// is built with carries the quota, the entry bound and the lease.
    #[test]
    fn the_derived_location_lives_under_the_cas_and_carries_the_shape() {
        let mut content = ContentConfig::default();
        content.hot_cache.enabled = true;
        assert!(content.validate().is_ok());
        let shape = content.hot_cache.the_shape_of(&content.cas_path);
        assert_eq!(
            shape.root,
            std::path::PathBuf::from(&content.cas_path).join("hot-cache")
        );
        assert_eq!(shape.max_bytes, 4 * 1024 * 1024 * 1024);
        assert_eq!(shape.max_entries, 65_536);
        assert_eq!(shape.entry_lease, std::time::Duration::from_secs(5));

        content.hot_cache.entry_lease_secs = 0;
        let shape = content.hot_cache.the_shape_of(&content.cas_path);
        assert_eq!(shape.entry_lease, std::time::Duration::ZERO);
    }
}

/// Which store of content the deployment uses.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ContentBackend {
    /// A directory on the local filesystem, named by `cas_path`.
    #[default]
    Filesystem,
    /// An S3-compatible object store, named by the `s3` table.
    S3,
}

/// The object store the content lives in when the backend is `s3`.
///
/// No credential field, on purpose (see [`ContentConfig::s3`]).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct S3ContentConfig {
    /// The bucket that holds the blobs. Required.
    pub bucket: String,
    /// A custom endpoint, for S3-compatible stores that are not AWS S3.
    ///
    /// Default: the AWS endpoint for the region.
    #[serde(default)]
    pub endpoint: Option<String>,
    /// The region of the bucket.
    ///
    /// Default: the SDK resolves it from the environment or the shared
    /// config.
    #[serde(default)]
    pub region: Option<String>,
    /// Whether to talk to the endpoint over TLS.
    ///
    /// Default: true. Turning it off is for a local store behind no
    /// proxy; against a real object store it would send the credentials
    /// the SDK chain provides in the clear.
    #[serde(default = "the_default_s3_tls")]
    pub tls: bool,
    /// The backend family the endpoint belongs to: the key that selects
    /// the declared capability matrix of the store (`aws`, `garage`,
    /// `rustfs`, `seaweedfs`, `ceph`, `localstack`, `unknown`).
    ///
    /// `head_bucket` only proves access; what the store may SEND and
    /// BELIEVE (conditional writes, `If-Match` deletes, ranges,
    /// checksums, the digest stamp) comes from the declaration of this
    /// family. Absent or `unknown` means the conservative path for
    /// everything: nothing unaccredited is sent, and the boot reports
    /// the limits. A name outside the set is refused: an incompatible
    /// profile is explicit, never guessed.
    ///
    /// Default: absent (conservative).
    #[serde(default)]
    pub profile: Option<String>,
    /// The version the deployment declares the endpoint runs, so the
    /// capability declaration answers for what actually serves the
    /// bytes: the declaration is anchored to the version its states
    /// were fixed against, and an accreditation only travels to a
    /// deployment whose declared version the anchor covers. A version
    /// outside the anchor runs the conservative path -- the declaration
    /// speaks for its version and for no other -- and the boot says
    /// so. Absent, the anchor's assumption is inherited and the boot
    /// names it. Declared, never probed: no write is ever spent to
    /// learn the version.
    ///
    /// Default: absent (the anchor's assumption is inherited).
    #[serde(default)]
    pub backend_version: Option<String>,
    /// The part size of the multipart upload, in bytes (HSP-403): the
    /// in-flight memory of one write session is bounded by
    /// `part_size * max_inflight_parts`, and the parts pending plus the
    /// one being built draw the budget's multipart class. Must respect
    /// the minimum S3 accepts for every part that is not the last: five
    /// megabytes.
    ///
    /// Default: absent (the store's own 8 MiB).
    #[serde(default)]
    pub part_size: Option<u64>,
    /// How many parts one write session allows in flight before waiting
    /// (HSP-403). Must be at least 1.
    ///
    /// Default: absent (the store's own 4).
    #[serde(default)]
    pub max_inflight_parts: Option<u32>,
    /// The small-object threshold, in bytes (HSP-412): content of up to
    /// this size is published with ONE conditional PUT to the CAS key,
    /// and no multipart upload is ever created for it -- an empty content
    /// included. It lives UNDER the write budget: the small session
    /// buffers inside the same reservation every session holds
    /// (`part_size`), so a threshold above `part_size` is refused.
    ///
    /// Default: absent (the store's own 1 MiB).
    #[serde(default)]
    pub small_object_threshold: Option<u64>,
}

/// The second destination a migration consumes, BY REFERENCE (HSP-418): the
/// deployment names it in its configuration, and a request can only use the
/// one the deployment named. There is no request-chosen destination and no
/// fallback between destinations.
///
/// The same rules as the origin apply, on purpose: credentials are never here
/// (the SDK's own provider chain is the only source), the destination's
/// directory is never created by the service, and a destination that IS the
/// origin is refused -- migrating a blob onto itself is not a migration.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "lowercase")]
pub enum MigrationDestination {
    /// A directory on the local filesystem. It must already exist and be a
    /// different directory from the origin's (neither may contain the other).
    Filesystem {
        /// The directory that receives the verified copies.
        path: String,
    },
    /// An S3-compatible object store: the same declaration as
    /// `[content.s3]`, for a DIFFERENT bucket. The capability profile of the
    /// destination is declared like the origin's: absent or `unknown` is the
    /// conservative path, a foreign name is refused.
    S3(S3ContentConfig),
}

fn bad_destination(message: impl std::fmt::Display) -> ConfigError {
    ConfigError::Message(format!("Invalid content configuration: {message}"))
}

/// Checks one S3 destination table: what a migration's second store must
/// declare to be usable at all. The origin's table has its own checks in
/// `ContentConfig::validate`; the destination re-states the ones that make a
/// store unusable (an empty bucket, a part size no S3 accepts, a small-object
/// threshold outside the budget) because a destination that cannot be written
/// is a migration that can never finish.
fn validate_s3_destination(table: &S3ContentConfig) -> Result<(), ConfigError> {
    if table.bucket.trim().is_empty() {
        return Err(bad_destination(
            "[content.migration_destination] (kind = \"s3\").bucket cannot be empty",
        ));
    }
    if let Some(part_size) = table.part_size {
        const S3_MINIMUM_PART: u64 = 5 * 1024 * 1024;
        if part_size < S3_MINIMUM_PART {
            return Err(bad_destination(format_args!(
                "[content.migration_destination].part_size ({part_size}) is below the minimum S3 accepts for every part that is not the last ({S3_MINIMUM_PART})"
            )));
        }
    }
    if table.max_inflight_parts == Some(0) {
        return Err(bad_destination(
            "[content.migration_destination].max_inflight_parts cannot be zero: a session that may hold no part cannot ever write",
        ));
    }
    if let Some(threshold) = table.small_object_threshold {
        let part_size = table.part_size.unwrap_or(8 * 1024 * 1024);
        if threshold > part_size {
            return Err(bad_destination(format_args!(
                "[content.migration_destination].small_object_threshold ({threshold}) is above part_size ({part_size}): the small path buffers inside the same reservation every write session holds"
            )));
        }
    }
    if let Some(name) = table
        .profile
        .as_deref()
        .filter(|name| !name.trim().is_empty())
        .filter(|name| hodei_hub_s3::S3BackendProfile::from_name(name).is_none())
    {
        return Err(bad_destination(format_args!(
            "[content.migration_destination].profile = \"{name}\" is not a declared backend family; use one of aws, garage, rustfs, seaweedfs, ceph, localstack, unknown (or leave it absent for the conservative path)"
        )));
    }
    Ok(())
}

fn the_default_s3_tls() -> bool {
    true
}

impl MigrationDestination {
    /// The stable, secret-free identity of the place this declaration names:
    /// the reference the location journal binds its placed rows to, so a boot
    /// can prove that the destination it is about to serve is the destination
    /// those rows were written for.
    ///
    /// Stable means the same place spelled twice answers the same identity:
    /// an endpoint with or without its scheme, with or without its default
    /// port, in either case, and a tuning of the transfer (part sizes, flight
    /// windows, thresholds, capability profiles) never moves it. It is the
    /// PLACE that is identified, never the way one talk to it. Secret-free by
    /// construction: this configuration carries no credential fields, and the
    /// identity reads none.
    pub fn the_stable_identity(&self) -> String {
        match self {
            Self::Filesystem { path } => the_stable_identity_of_path(path),
            Self::S3(table) => the_stable_identity_of_s3(table),
        }
    }
}

/// The identity of a destination declared by plain path
/// (`content.migration_destination_path`): the same reference the
/// by-reference declaration carries for a directory, so the two spellings of
/// one directory bind the journal to one identity.
pub fn the_stable_identity_of_path(path: &str) -> String {
    let canonical = std::fs::canonicalize(path).ok().unwrap_or_else(|| {
        // A path that cannot be resolved today still needs a stable answer:
        // make it absolute and walk it lexically. The validation of the
        // configuration requires the directory to exist, so this is the
        // fallback, never the usual road.
        let walked = std::path::Path::new(path);
        let mut absolute = if walked.is_absolute() {
            std::path::PathBuf::from("/")
        } else {
            std::env::current_dir().unwrap_or_else(|_| std::path::PathBuf::from("/"))
        };
        for part in walked.components() {
            match part {
                std::path::Component::CurDir => {}
                std::path::Component::ParentDir => {
                    absolute.pop();
                }
                other => absolute.push(other.as_os_str()),
            }
        }
        absolute
    });
    format!("fs://{}", canonical.to_string_lossy())
}

/// The identity of an S3-compatible destination: the bucket, on the host the
/// endpoint names. The host is lowercased and freed of any path or query an
/// endpoint may carry, and the port is always explicit (the channel's default
/// when the endpoint names none, from the TLS flag). Without a declared
/// endpoint the store is AWS S3 itself: one host, because a bucket of AWS S3
/// is reachable over the regional endpoints and the region is a routing
/// decision, not a different place.
fn the_stable_identity_of_s3(table: &S3ContentConfig) -> String {
    let default_port = if table.tls { "443" } else { "80" };
    let authority = match table.endpoint.as_deref() {
        Some(endpoint) => {
            // The scheme is spelled in any case; the authority of an endpoint
            // is case-insensitive by its own rules, so everything goes down
            // before the parts are picked.
            let lowered = endpoint.to_ascii_lowercase();
            let stripped = lowered
                .strip_prefix("https://")
                .or_else(|| lowered.strip_prefix("http://"))
                .unwrap_or(&lowered);
            // Only the authority survives: a path or a query an endpoint
            // carries says nothing about the place.
            let authority = stripped
                .split(['/', '?', '#'])
                .next()
                .unwrap_or(stripped)
                .trim_end_matches('.');
            if authority.contains(':') {
                authority.to_string()
            } else {
                format!("{authority}:{default_port}")
            }
        }
        None => format!("s3.amazonaws.com:{default_port}"),
    };
    format!("s3://{authority}/{}", table.bucket)
}

impl ContentConfig {
    /// Check that the values of the content configuration make sense.
    ///
    /// # Returns
    ///
    /// Ok(()) if the configuration is valid, ConfigError with clear message if invalid
    pub fn validate(&self) -> Result<(), ConfigError> {
        if self.staging_max_age_secs < the_minimum_staging_max_age_secs() {
            return Err(ConfigError::Message(format!(
                "Invalid content configuration: staging_max_age_secs must be at least {} seconds, and {} was given",
                the_minimum_staging_max_age_secs(),
                self.staging_max_age_secs
            )));
        }
        if self.gc_grace_secs < the_minimum_gc_grace_secs() {
            return Err(ConfigError::Message(format!(
                "Invalid content configuration: gc_grace_secs must be at least {} second, and {} was given",
                the_minimum_gc_grace_secs(),
                self.gc_grace_secs
            )));
        }
        // The repair ceiling also bounds how much of the store's own blobs a
        // repair reads, so zero would refuse every repair: say so at boot.
        if self.repair_max_bytes == 0 {
            return Err(ConfigError::Message(
                "Invalid content configuration: repair_max_bytes must be greater than zero"
                    .to_string(),
            ));
        }
        if let Some(source) = self.repair_source_path.as_deref() {
            if source.trim().is_empty() {
                return Err(ConfigError::Message(
                    "Invalid content configuration: repair_source_path is set but empty"
                        .to_string(),
                ));
            }
            // A source that is the store itself (or lives inside it) would
            // "repair" a blob from its own damaged copy.
            if self.backend == ContentBackend::Filesystem {
                let canonical = |path: &str| {
                    std::fs::canonicalize(path)
                        .unwrap_or_else(|_| std::path::PathBuf::from(path.trim_end_matches('/')))
                };
                let (source, store) = (canonical(source), canonical(&self.cas_path));
                if source.starts_with(&store) || store.starts_with(&source) {
                    return Err(ConfigError::Message(format!(
                        "Invalid content configuration: repair_source_path '{}' must be a different directory from cas_path '{}' (neither may contain the other)",
                        source.display(),
                        store.display()
                    )));
                }
            }
        }
        if self.migration_max_blob_bytes == 0
            || self.migration_max_request_bytes < self.migration_max_blob_bytes
        {
            return Err(ConfigError::Message(
                "Invalid content configuration: migration_max_blob_bytes must be greater than zero and not above migration_max_request_bytes"
                    .to_string(),
            ));
        }
        if self.located_read_max_bytes == 0 {
            return Err(ConfigError::Message(
                "Invalid content configuration: located_read_max_bytes must be greater than zero"
                    .to_string(),
            ));
        }
        if let Some(destination) = self.migration_destination_path.as_deref() {
            if destination.trim().is_empty() {
                return Err(ConfigError::Message(
                    "Invalid content configuration: migration_destination_path is set but empty"
                        .to_string(),
                ));
            }
            // A destination that is the origin (or the repair source, or lives
            // inside either) would "migrate" a blob onto itself.
            let canonical = |path: &str| {
                std::fs::canonicalize(path)
                    .unwrap_or_else(|_| std::path::PathBuf::from(path.trim_end_matches('/')))
            };
            // The destination must exist and resolve: a path that cannot be
            // canonicalised cannot be compared with the origin, so it is refused
            // rather than compared raw.
            let destination = match std::fs::canonicalize(destination) {
                Ok(path) if path.is_dir() => path,
                _ => {
                    return Err(ConfigError::Message(format!(
                        "Invalid content configuration: migration_destination_path '{destination}' must be an existing directory"
                    )));
                }
            };
            let mut others: Vec<&str> = self.repair_source_path.as_deref().into_iter().collect();
            if self.backend == ContentBackend::Filesystem {
                others.push(&self.cas_path);
            }
            for other in others {
                let other = canonical(other);
                if destination.starts_with(&other) || other.starts_with(&destination) {
                    return Err(ConfigError::Message(format!(
                        "Invalid content configuration: migration_destination_path '{}' must be a different directory from '{}' (neither may contain the other)",
                        destination.display(),
                        other.display()
                    )));
                }
            }
        }
        // The hot cache (HSP-416): an opt-in reserve with its own
        // bounds. A cache that is off imposes nothing; a cache that is
        // on must have a quota, and its directory must never be able
        // to reach the durable CAS — an eviction that could delete a
        // blob would be a cache destroying content.
        if self.hot_cache.enabled {
            if self.hot_cache.max_bytes == 0 {
                return Err(ConfigError::Message(
                    "Invalid content configuration: hot_cache.max_bytes must be greater than zero when the hot cache is enabled. Set HODEI_CONTENT__HOT_CACHE__MAX_BYTES or turn the hot cache off (HODEI_CONTENT__HOT_CACHE__ENABLED=false)".to_string(),
                ));
            }
            if self.hot_cache.max_entries == 0 {
                return Err(ConfigError::Message(
                    "Invalid content configuration: hot_cache.max_entries must be greater than zero when the hot cache is enabled. Set HODEI_CONTENT__HOT_CACHE__MAX_ENTRIES or turn the hot cache off (HODEI_CONTENT__HOT_CACHE__ENABLED=false)".to_string(),
                ));
            }
            if let Some(path) = self.hot_cache.path.as_deref() {
                // Paths that cannot be canonicalized yet are resolved lexically
                // against the working directory so relative and traversal forms
                // cannot bypass containment checks against the durable CAS.
                let cache_root = std::path::PathBuf::from(path);
                let cache_root = match std::fs::canonicalize(&cache_root) {
                    Ok(path) => path,
                    Err(_) => the_lexically_resolved(&cache_root)?,
                };
                let cas_root = std::path::PathBuf::from(&self.cas_path);
                let cas_root = match std::fs::canonicalize(&cas_root) {
                    Ok(path) => path,
                    Err(_) => the_lexically_resolved(&cas_root)?,
                };
                if cache_root == cas_root
                    || cache_root.starts_with(&cas_root)
                    || cas_root.starts_with(&cache_root)
                {
                    return Err(ConfigError::Message(format!(
                        "Invalid content configuration: hot_cache.path '{}' must be a different directory from cas_path '{}' (neither may contain the other)",
                        cache_root.display(),
                        cas_root.display()
                    )));
                }
            }
        }
        // The verified spool: an explicit path must name
        // a directory, and it must stay DECOUPLED from the durable CAS.
        // The default resolution is a sibling of the CAS, never inside it;
        // a declaration that would couple the scratch disk to the one
        // durable authority (or swallow the CAS into the scratch disk) is
        // refused at boot, because the spool's budget is its own and the
        // CAS is the single content authority.
        if self.verified_spool_path.trim().is_empty() {
            return Err(ConfigError::Message(
                "Invalid content configuration: verified_spool_path is set but empty. Set HODEI_CONTENT__VERIFIED_SPOOL_PATH to an absolute directory with its own writable disk (for example an emptyDir mount), or omit it for the decoupled default".to_string(),
            ));
        }
        {
            // A final component that does not exist yet (the normal shape
            // of a bare-metal deployment: the volume is created later)
            // cannot be canonicalized, so the raw form is resolved
            // LEXICALLY instead: `..` and `.` are resolved before the
            // comparison, because `Path::starts_with` compares components
            // verbatim, and a traversal spelling would otherwise slip
            // past the guard only for the OS to resolve it later and land
            // the spool inside the CAS.
            let spool_root = std::path::PathBuf::from(self.verified_spool_path.trim());
            let spool_root = match std::fs::canonicalize(&spool_root) {
                Ok(path) => path,
                Err(_) => the_lexically_resolved(&spool_root)?,
            };
            let cas_root = std::path::PathBuf::from(&self.cas_path);
            let cas_root = match std::fs::canonicalize(&cas_root) {
                Ok(path) => path,
                Err(_) => the_lexically_resolved(&cas_root)?,
            };
            if spool_root == cas_root
                || spool_root.starts_with(&cas_root)
                || cas_root.starts_with(&spool_root)
            {
                return Err(ConfigError::Message(format!(
                    "Invalid content configuration: verified_spool_path '{}' must be a different directory from cas_path '{}' (neither may contain the other): the spool is ephemeral scratch with its own disk budget, never the durable authority and never inside it. Set HODEI_CONTENT__VERIFIED_SPOOL_PATH to a separate writable volume",
                    spool_root.display(),
                    cas_root.display()
                )));
            }
        }
        // The per-fragment route: the block size is the memory ONE
        // serving holds AND the reach of the route -- a manifest names
        // at most so many blocks, so a block of this size covers at
        // most this many bytes of content. A value outside the bounds
        // is refused at boot instead of being clamped silently.
        if !(THE_MINIMUM_MANIFEST_BLOCK_BYTES..=64 * 1024 * 1024)
            .contains(&self.manifest.block_bytes)
        {
            return Err(ConfigError::Message(format!(
                "Invalid content configuration: manifest.block_bytes is {} and the bounds are [{}, 67108864]: the block size is the memory one serving of the per-fragment route holds, and the reach of the route is the block size times the {} blocks a manifest may name",
                self.manifest.block_bytes,
                THE_MINIMUM_MANIFEST_BLOCK_BYTES,
                THE_MANIFEST_TABLE_BLOCKS
            )));
        }
        // The second destination by reference (HSP-418): the same rules as the
        // path form, plus the S3 checks, plus the one rule the reference adds:
        // a deployment declares ONE migration destination, and an ambiguous
        // one is a decision nobody made.
        if self.migration_destination_path.is_some() && self.migration_destination.is_some() {
            return Err(bad_destination(
                "migration_destination_path and migration_destination are both set: one deployment names ONE migration destination, by path or by reference, never both",
            ));
        }
        match self.migration_destination.as_ref() {
            None => {}
            Some(MigrationDestination::Filesystem { path }) => {
                if path.trim().is_empty() {
                    return Err(bad_destination(
                        "[content.migration_destination] (kind = \"filesystem\").path is set but empty",
                    ));
                }
                let canonical = |path: &str| {
                    std::fs::canonicalize(path)
                        .unwrap_or_else(|_| std::path::PathBuf::from(path.trim_end_matches('/')))
                };
                // The destination must exist and resolve: a directory the
                // service would have to create is a directory the operator
                // never chose to look at.
                let destination = match std::fs::canonicalize(path) {
                    Ok(path) if path.is_dir() => path,
                    _ => {
                        return Err(bad_destination(format_args!(
                            "[content.migration_destination] (kind = \"filesystem\") '{path}' must be an existing directory: the migration destination is never created by the service"
                        )));
                    }
                };
                let mut others: Vec<&str> =
                    self.repair_source_path.as_deref().into_iter().collect();
                if self.backend == ContentBackend::Filesystem {
                    others.push(&self.cas_path);
                }
                for other in others {
                    let other = canonical(other);
                    if destination.starts_with(&other) || other.starts_with(&destination) {
                        return Err(bad_destination(format_args!(
                            "[content.migration_destination] '{}' must be a different directory from '{}' (neither may contain the other): migrating a blob onto itself is not a migration",
                            destination.display(),
                            other.display()
                        )));
                    }
                }
            }
            Some(MigrationDestination::S3(table)) => {
                validate_s3_destination(table)?;
                // A destination that IS the origin store would "migrate" a
                // blob onto itself. What names the origin store is the pair
                // (bucket, endpoint): the same pair is the same store, whoever
                // the SDK resolves the credentials for.
                if self.backend == ContentBackend::S3
                    && let Some(origin) = self.s3.as_ref()
                {
                    let same_endpoint = match (&origin.endpoint, &table.endpoint) {
                        (None, None) => true,
                        (Some(a), Some(b)) => a.trim().eq_ignore_ascii_case(b.trim()),
                        _ => false,
                    };
                    if origin.bucket == table.bucket && same_endpoint {
                        return Err(bad_destination(format_args!(
                            "[content.migration_destination] (kind = \"s3\") bucket '{}' is the bucket the deployment already serves: the second destination is a DIFFERENT store, never the origin",
                            table.bucket
                        )));
                    }
                }
            }
        }
        // A backend chosen is a backend that has to be configured. The
        // service does not fall back to the directory when the table is
        // missing: content split across two stores is content lost, and
        // the choice must be made on purpose, in the configuration.
        match (self.backend, self.s3.as_ref()) {
            (ContentBackend::S3, None) => Err(ConfigError::Message(
                "Invalid content configuration: backend = \"s3\" requires the [content.s3] table with a bucket; there is no fallback to the filesystem. Set HODEI_CONTENT__S3__BUCKET (and HODEI_CONTENT__S3__ENDPOINT for a non-AWS store) or set HODEI_CONTENT__BACKEND=filesystem".to_string(),
            )),
            (ContentBackend::S3, Some(table)) if table.bucket.trim().is_empty() => {
                Err(ConfigError::Message(
                    "Invalid content configuration: [content.s3].bucket cannot be empty. Set HODEI_CONTENT__S3__BUCKET".to_string(),
                ))
            }
            // The capability profile is explicit or absent: a name
            // outside the declared families is refused, because a
            // guessed family is exactly the silent degradation the
            // declared matrix exists to prevent. Absent is the
            // conservative path, and it is a legitimate choice.
            (ContentBackend::S3, Some(table)) => {
                // The multipart shape (HSP-403): the part size keeps the
                // S3 minimum of five megabytes — every part that is not
                // the last one — and there cannot be zero in-flight
                // parts. Absent keeps the store's own defaults.
                if let Some(part_size) = table.part_size {
                    const S3_MINIMUM_PART: u64 = 5 * 1024 * 1024;
                    if part_size < S3_MINIMUM_PART {
                        return Err(ConfigError::Message(format!(
                            "Invalid content configuration: [content.s3].part_size ({part_size}) is below the minimum S3 accepts for every part that is not the last ({S3_MINIMUM_PART}). Set HODEI_CONTENT__S3__PART_SIZE at or above it"
                        )));
                    }
                }
                if table.max_inflight_parts == Some(0) {
                    return Err(ConfigError::Message(
                        "Invalid content configuration: [content.s3].max_inflight_parts cannot be zero: a session that may hold no part cannot ever write. Set HODEI_CONTENT__S3__MAX_INFLIGHT_PARTS to at least 1".to_string(),
                    ));
                }
                // The small-object threshold (HSP-412) lives UNDER the
                // budget: the small session buffers inside the same
                // reservation every session holds (`part_size`), so a
                // threshold above it would let a "small" write grow
                // outside the write budget. Absent keeps the store's own
                // 1 MiB.
                if let Some(threshold) = table.small_object_threshold {
                    let part_size = table.part_size.unwrap_or(8 * 1024 * 1024);
                    if threshold > part_size {
                        return Err(ConfigError::Message(format!(
                            "Invalid content configuration: [content.s3].small_object_threshold ({threshold}) is above part_size ({part_size}): the small path buffers inside the same reservation every write session holds, and a threshold above it grows outside the budget. Set HODEI_CONTENT__S3__SMALL_OBJECT_THRESHOLD at or below part_size"
                        )));
                    }
                }
                match &table.profile {
                    None => Ok(()),
                    Some(name) if name.trim().is_empty() => Ok(()),
                    Some(name) => match hodei_hub_s3::S3BackendProfile::from_name(name) {
                        Some(_) => Ok(()),
                        None => Err(ConfigError::Message(format!(
                            "Invalid content configuration: [content.s3].profile = \"{}\" is not a declared backend family; use one of aws, garage, rustfs, seaweedfs, ceph, localstack, unknown (or leave it absent for the conservative path)",
                            name
                        ))),
                    },
                }
            }
            _ => Ok(()),
        }
    }
}

impl ContentConfig {
    /// Check that the content directory can be written when the backend is
    /// the filesystem.
    ///
    /// The S3 backend has its own preflight at bootstrap (it needs the
    /// network); here only the local machine is asked. The message names
    /// the path, the cause and the corrective action.
    pub fn preflight_storage(&self) -> Result<(), ConfigError> {
        if self.backend != ContentBackend::Filesystem {
            return Ok(());
        }
        let path = std::path::Path::new(&self.cas_path);
        if let Err(error) = std::fs::create_dir_all(path) {
            return Err(ConfigError::Message(format!(
                "Content directory '{}' cannot be created: {error}. \
                 Create it and give the service user write permission, or set HODEI_CONTENT__CAS_PATH to a writable directory.",
                path.display()
            )));
        }
        let probe = path.join(".hodei_test_write");
        match std::fs::write(&probe, b"probe") {
            Ok(()) => {
                let _ = std::fs::remove_file(probe);
                Ok(())
            }
            Err(error) => Err(ConfigError::Message(format!(
                "Content directory '{}' is not writable: {error}. \
                 Fix its ownership or permissions (for example chown/chmod for the service user), or set HODEI_CONTENT__CAS_PATH to a writable directory.",
                path.display()
            ))),
        }
    }

    /// The directory the verified read stages content above
    /// 1 MiB in: the declared spool path, DECOUPLED from the durable CAS.
    /// This is the one resolution seam: the profile
    /// wiring, the boot preflight and any diagnostic read the spool place
    /// through it, and none of them ever derives it from `cas_path`.
    pub fn the_verified_spool_dir(&self) -> std::path::PathBuf {
        std::path::PathBuf::from(&self.verified_spool_path)
    }

    /// Preflight of the verified spool: the place
    /// must exist and be writable, and whatever the LAST life of this
    /// replica left behind is reclaimed — the spool files the strict
    /// reader names (`verified-<pid>-<nanos>-<counter>.spool`, the same
    /// discipline `hodei_hub::verified_read` creates them with) are this
    /// product's own leftovers after a crash and are removed; ANYTHING
    /// else in that directory is not ours and is never touched.
    ///
    /// The containment against the durable CAS is judged twice: the
    /// configuration validation refuses the declared forms that resolve
    /// inside it, and here — once the directory EXISTS — the verdict is
    /// re-taken against the filesystem's own truth, because
    /// canonicalization can only see traversals and aliases once the
    /// place is on disk. A spool that landed inside the CAS (or that
    /// swallowed it) is refused with both canonical paths named, and the
    /// place this preflight just made is removed best effort:
    /// `remove_dir` succeeds only while the place is empty, so it can
    /// never delete content.
    ///
    /// A spool place that cannot be written stops the boot: every
    /// download above 1 MiB stages there, so an unwritable spool is a
    /// serving surface that only looks healthy.
    ///
    /// Returns the number of own leftovers reclaimed.
    pub fn preflight_verified_spool(&self) -> Result<usize, ConfigError> {
        let path = self.the_verified_spool_dir();
        if let Err(error) = std::fs::create_dir_all(&path) {
            return Err(ConfigError::Message(format!(
                "Verified spool directory '{}' cannot be created: {error}. \
                 Give the deployment a writable volume at HODEI_CONTENT__VERIFIED_SPOOL_PATH \
                 (for example an emptyDir with a size limit); the verified read above 1 MiB \
                 stages there, and there is no fallback to the CAS or to the rootfs.",
                path.display()
            )));
        }
        {
            let spool_root = match std::fs::canonicalize(&path) {
                Ok(path) => path,
                Err(_) => the_lexically_resolved(&path)?,
            };
            let cas_root = std::path::PathBuf::from(&self.cas_path);
            let cas_root = match std::fs::canonicalize(&cas_root) {
                Ok(path) => path,
                Err(_) => the_lexically_resolved(&cas_root)?,
            };
            if spool_root == cas_root
                || spool_root.starts_with(&cas_root)
                || cas_root.starts_with(&spool_root)
            {
                let _ = std::fs::remove_dir(&path);
                return Err(ConfigError::Message(format!(
                    "Verified spool directory '{}' resolves inside the content directory '{}': \
                     the spool is ephemeral scratch with its own disk budget and must live on \
                     a separate writable volume. Set HODEI_CONTENT__VERIFIED_SPOOL_PATH to a \
                     directory the CAS can never reach",
                    spool_root.display(),
                    cas_root.display()
                )));
            }
        }
        let probe = path.join(".hodei_verified_spool_probe");
        if let Err(error) = std::fs::write(&probe, b"probe") {
            return Err(ConfigError::Message(format!(
                "Verified spool directory '{}' is not writable: {error}. \
                 Fix the volume mounted at HODEI_CONTENT__VERIFIED_SPOOL_PATH (ownership, \
                 permissions, free space); the verified read above 1 MiB stages there, \
                 and there is no fallback to the CAS or to the rootfs.",
                path.display()
            )));
        }
        let _ = std::fs::remove_file(probe);
        sweep_verified_spool_leftovers(&path).map_err(|error| {
            ConfigError::Message(format!(
                "Verified spool directory '{}' cannot be read to reclaim its leftovers: {error}. \
                 Fix the volume mounted at HODEI_CONTENT__VERIFIED_SPOOL_PATH.",
                path.display()
            ))
        })
    }
}

/// Whether a file name is one of THIS product's verified spool leftovers:
/// the exact shape `hodei_hub::verified_read` names its files with
/// (`verified-<pid>-<nanos:x>-<counter:x>.spool`). Anything else — a
/// differently shaped name, another product's files, an operator's
/// notes — is foreign and must never be removed by the boot.
fn is_a_verified_spool_leftover(name: &str) -> bool {
    let Some(body) = name
        .strip_prefix("verified-")
        .and_then(|rest| rest.strip_suffix(".spool"))
    else {
        return false;
    };
    let parts: Vec<&str> = body.split('-').collect();
    let [pid, nanos, counter] = parts.as_slice() else {
        return false;
    };
    let is_decimal = |value: &str| !value.is_empty() && value.bytes().all(|b| b.is_ascii_digit());
    let is_hex = |value: &str| {
        !value.is_empty()
            && value
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    };
    is_decimal(pid) && is_hex(nanos) && is_hex(counter)
}

/// Resolves the `.` and `..` components of a path LEXICALLY, without
/// asking the filesystem: `a/b/../c` becomes `a/c`. It is the honest form
/// of a path whose final components do not exist yet (canonicalization
/// needs them on disk): a containment comparison on the raw form would
/// compare the traversal verbatim — `Path::starts_with` never resolves
/// `..` — and `a/cas/../cas/spool` would slip past a `starts_with`
/// against `a/cas`, only for the OS to resolve the traversal later and
/// land the spool inside the CAS. The path is first anchored to the
/// current directory so it can be compared with canonical absolute
/// paths, and a `..` climbing past the root clamps at the root.
fn the_lexically_resolved(path: &std::path::Path) -> Result<std::path::PathBuf, ConfigError> {
    let absolute = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()
            .map_err(|error| {
                ConfigError::Message(format!("Cannot resolve relative path: {error}"))
            })?
            .join(path)
    };
    let mut resolved = std::path::PathBuf::new();
    for component in absolute.components() {
        match component {
            std::path::Component::CurDir => {}
            std::path::Component::ParentDir => {
                // `absolute` is anchored at the root, so `..` at root clamps at
                // root instead of pushing a literal `..` segment.
                let _ = resolved.pop();
            }
            other => resolved.push(other.as_os_str()),
        }
    }
    Ok(resolved)
}

/// Removes the verified spool files a previous life of this replica left
/// behind (crash, power loss), and nothing else. The count of reclaimed
/// files is returned; a leftover that cannot be removed is reported and
/// skipped — the boot never dies for a dead file it already refuses to
/// serve from.
fn sweep_verified_spool_leftovers(dir: &std::path::Path) -> std::io::Result<usize> {
    let mut reclaimed = 0usize;
    for entry in std::fs::read_dir(dir)? {
        let entry = entry?;
        if !entry.file_type()?.is_file() {
            continue;
        }
        let name = entry.file_name();
        let Some(name) = name.to_str() else {
            continue;
        };
        if !is_a_verified_spool_leftover(name) {
            continue;
        }
        match std::fs::remove_file(entry.path()) {
            Ok(()) => reclaimed += 1,
            Err(error) => {
                tracing::warn!(
                    path = %entry.path().display(),
                    %error,
                    "a verified spool leftover could not be reclaimed; it is never served from"
                );
            }
        }
    }
    Ok(reclaimed)
}

impl Default for ContentConfig {
    fn default() -> Self {
        Self {
            cas_path: the_default_cas_path(),
            staging_max_age_secs: the_default_staging_max_age_secs(),
            gc_grace_secs: the_default_gc_grace_secs(),
            backend: ContentBackend::default(),
            s3: None,
            repair_source_path: None,
            repair_max_bytes: the_default_repair_max_bytes(),
            migration_destination_path: None,
            migration_max_blob_bytes: the_default_repair_max_bytes(),
            migration_max_request_bytes: the_default_migration_max_request_bytes(),
            hot_cache: ContentHotCacheConfig::default(),
            migration_destination: None,
            verified_spool_path: the_default_verified_spool_path(),
            located_read_max_bytes: the_default_located_read_max_bytes(),
            manifest: ManifestRouteConfig::default(),
        }
    }
}

/// The trust plane: which policy decides what may be promoted.
///
/// Promotion to the trusted channel is evaluated against a trust policy.
/// Without a policy file the service has nothing to evaluate with, and
/// every promotion is refused with a recorded decision: a missing policy
/// is never a permit.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TrustConfig {
    /// A JSON file with the trust policy (`TrustPolicy`).
    ///
    /// Default: none.
    #[serde(default)]
    pub policy_file: Option<String>,
    /// A JSON object file mapping advisory HRN to severity
    /// (`"critical"` or `"other"`): the minimum catalog that lets the
    /// risk facts say which of the advisories reaching a subject block
    /// it. Without it no severity is known, no risk is established, and
    /// a policy that demands the risk grants nothing -- UNKNOWN is not
    /// zero.
    ///
    /// Default: none.
    #[serde(default)]
    pub risk_catalog_file: Option<String>,
    /// A JSON file with the roots of trust of the passport verification
    /// (`POST /api/v1/passports/verify`, HSP-321): the provenance roots with
    /// their validity windows, the OpenPGP certificates that may sign a
    /// passport, the policy a passport must have been written under, the
    /// maximum age and the clock skew. It is the **only** source of trust of
    /// that route: nothing the request or the passport carries is ever a
    /// root. A declared file that is unreadable or invalid stops the boot;
    /// without it the route answers 501.
    ///
    /// Default: none.
    #[serde(default)]
    pub passport_verification_file: Option<String>,
    /// The identifier under which the policy is activated and requested.
    ///
    /// Default: `default`.
    #[serde(default = "the_default_trust_policy_id")]
    pub policy_id: String,
    /// Ceiling, in seconds, of the validity of a newly issued trust
    /// grant. The grant lives until the earliest expiry the decision
    /// demanded (an applied exception), but never past this ceiling:
    /// past it the bytes have to pass a new decision before the trusted
    /// channel keeps serving them. A deployment that wants slower
    /// revalidation raises it; nothing runs the channel unbounded.
    ///
    /// Default: 86400 (one day). Minimum: 1.
    #[serde(default = "the_default_grant_max_validity_secs")]
    pub grant_max_validity_secs: u64,
    /// Interval, in seconds, of the sweep that re-evaluates grants
    /// whose validity has run out or whose policy is no longer the active one, and of the
    /// consumption of deltas that materializes the impact view (HSP-137).
    ///
    /// The serving path already rejects an expired grant
    /// (HSP-135); the sweep is what makes the truth get re-evaluated
    /// and written, not merely noticed on read. `0` disables the
    /// loop: the cycle stays alive through advisory intake and the
    /// `resume` de arranque.
    ///
    /// Default: 60.
    #[serde(default = "the_default_trust_sweep_interval_secs")]
    pub sweep_interval_secs: u64,
    /// Lease, in seconds, with which the admission cache checks the
    /// invalidation watermark of the shared authority (HSP-146 / HSP-320):
    /// how often a cached permit asks again whether another node revoked
    /// something. It is the upper bound of how long a node can keep honoring
    /// a trust revoked by another node; without the signal it would be the
    /// cache TTL (60 s). `0` is the strict profile: every request checks the
    /// authority. Losing the signal never renews a cached ALLOW.
    ///
    /// Default: 5.
    #[serde(default = "the_default_revocation_verify_secs")]
    pub revocation_verify_secs: u64,
    /// Maximum number of grants the admission cache keeps in memory
    /// (HSP-330). When it is full, the least recently used entry is evicted
    /// deterministically. It is a memory bound, never a trust decision: an
    /// evicted entry behaves like an absence and is re-read from the live
    /// ledger, so lowering it only costs extra reads, never an extra ALLOW.
    ///
    /// Default: 65536. Valid range: 1 to 1048576; a value outside it stops
    /// the boot.
    #[serde(default = "the_default_cache_max_entries")]
    pub cache_max_entries: usize,
}

/// Smallest accepted `trust.cache_max_entries`.
pub const MIN_TRUST_CACHE_ENTRIES: usize = 1;
/// Largest accepted `trust.cache_max_entries`.
pub const MAX_TRUST_CACHE_ENTRIES: usize = 1_048_576;

impl TrustConfig {
    /// Check the trust section: the cache bound must be inside its range.
    pub fn validate(&self) -> Result<(), ConfigError> {
        if !(MIN_TRUST_CACHE_ENTRIES..=MAX_TRUST_CACHE_ENTRIES).contains(&self.cache_max_entries) {
            return Err(ConfigError::Message(format!(
                "Invalid trust.cache_max_entries {}: it must be between {} and {}. \
                 Set HODEI_TRUST__CACHE_MAX_ENTRIES inside that range (default {}).",
                self.cache_max_entries,
                MIN_TRUST_CACHE_ENTRIES,
                MAX_TRUST_CACHE_ENTRIES,
                crate::trust::cache::DEFAULT_CAPACITY
            )));
        }
        Ok(())
    }
}

impl Default for TrustConfig {
    fn default() -> Self {
        Self {
            policy_file: None,
            risk_catalog_file: None,
            passport_verification_file: None,
            policy_id: the_default_trust_policy_id(),
            grant_max_validity_secs: the_default_grant_max_validity_secs(),
            sweep_interval_secs: the_default_trust_sweep_interval_secs(),
            revocation_verify_secs: the_default_revocation_verify_secs(),
            cache_max_entries: the_default_cache_max_entries(),
        }
    }
}

fn the_default_trust_policy_id() -> String {
    "default".to_string()
}

fn the_default_grant_max_validity_secs() -> u64 {
    86_400
}

fn the_default_trust_sweep_interval_secs() -> u64 {
    60
}

fn the_default_revocation_verify_secs() -> u64 {
    5
}

fn the_default_cache_max_entries() -> usize {
    crate::trust::cache::DEFAULT_CAPACITY
}

/// The public address of the deployment.
///
/// It is what the registry tells its clients: the absolute URL of a
/// package, of a feed and of the token endpoint. A deployment that
/// declares nothing says that its address is the authority of the
/// request, and nothing more: the forwarded headers of a proxy are heard
/// only when the deployment says that proxy is trusted, and trust is
/// never the default.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct PublicUrlConfig {
    /// The public base URL of the deployment.
    ///
    /// Default: none. Without it the public address is the authority of
    /// the request, when that authority is a valid one.
    #[serde(default)]
    pub public_base_url: Option<String>,
    /// The reverse proxies whose forwarded headers are believed.
    ///
    /// An entry is an address (`10.0.0.1`) or a network of addresses
    /// (`10.0.0.0/8`).
    ///
    /// Default: none, and a deployment that trusts no proxy ignores every
    /// forwarded header it receives.
    #[serde(default)]
    pub trusted_proxies: Vec<String>,
}

impl PublicUrlConfig {
    /// The public address, resolved.
    ///
    /// # Errors
    ///
    /// A message saying what is wrong when the base URL is not a usable
    /// public address, or when a trusted proxy is not an address or a
    /// network. A configuration that cannot be understood does not boot.
    pub fn the_public_url(&self) -> Result<crate::public_url::PublicUrl, String> {
        crate::public_url::PublicUrl::of(self.public_base_url.as_deref(), &self.trusted_proxies)
    }

    /// Check that the public address of the deployment can be used.
    pub fn validate(&self) -> Result<(), ConfigError> {
        self.the_public_url().map(|_| ()).map_err(|error| {
            ConfigError::Message(format!("Invalid public URL configuration: {error}"))
        })
    }
}

/// The packslip profile: the signed releases Hodei serves.
///
/// The profile is written down at <https://packslip.dev/release/v1/> and it
/// is what a `mise` client reads through its `packslip:` backend. Hodei is
/// two things in it, and the two have two different identities:
///
/// - the **publisher** of a tool of its own, whose release list is signed
///   with the publisher key;
/// - a **stamper**, which approves the releases of other vendors with the
///   stamper key.
///
/// The two keys are two different keys on purpose: an approval signed with
/// the key of a publisher could be read as the signature of that
/// publisher, and an approval must never be that.
///
/// The keys are named by **path**, and never written here: a key in a
/// configuration file is a key in every copy of it.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PackslipConfig {
    /// Whether the deployment publishes packslip releases at all.
    ///
    /// Default: false. A deployment without it answers 404 at the
    /// well-known paths of the profile.
    #[serde(default)]
    pub enabled: bool,
    /// The account the deployment publishes in.
    ///
    /// The profile signs **always** over this account: the lists it serves
    /// describe the repository of the deployment and never the repository of
    /// whoever asks. Without it the deployment would sign, with its own
    /// publisher key, a list of whatever repository the caller happens to
    /// have, and that list would be indistinguishable from a list of the
    /// deployment's own releases.
    ///
    /// It is required when the profile is enabled: a deployment that does
    /// not say in which account it publishes does not boot.
    #[serde(default)]
    pub account: String,
    /// The project Hodei publishes as its own tool: a host name, such as
    /// `mytool.example.com`.
    ///
    /// It must be the host of the public address of the deployment: a
    /// client reads the release list of a domain project at
    /// `https://<host>/.well-known/packslip.json`, and a project whose host
    /// is another one would be read from a place where the deployment does
    /// not answer.
    #[serde(default)]
    pub project: String,
    /// The hosted raw repository where the bundles and the artifacts live.
    #[serde(default)]
    pub repository: String,
    /// The secret key Hodei signs its own release lists with.
    #[serde(default)]
    pub publisher_key_path: String,
    /// The public key that goes with it.
    #[serde(default)]
    pub publisher_public_key_path: String,
    /// The secret key Hodei signs its approval lists with.
    #[serde(default)]
    pub stamper_key_path: String,
    /// The public key that goes with it.
    #[serde(default)]
    pub stamper_public_key_path: String,
    /// The public keys of the vendors whose bundles Hodei verifies before it
    /// approves them.
    #[serde(default)]
    pub vendor_public_key_paths: Vec<String>,
    /// How long a signed list is valid, in seconds.
    ///
    /// Default: 86400 (a day). A consumer refuses a list that expired, and
    /// the list is signed when it is served, so the lifetime is the window
    /// in which a consumer that read it once may act on it.
    #[serde(default = "the_default_packslip_list_ttl_secs")]
    pub list_ttl_secs: u64,
}

impl Default for PackslipConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            account: String::new(),
            project: String::new(),
            repository: String::new(),
            publisher_key_path: String::new(),
            publisher_public_key_path: String::new(),
            stamper_key_path: String::new(),
            stamper_public_key_path: String::new(),
            vendor_public_key_paths: Vec::new(),
            list_ttl_secs: the_default_packslip_list_ttl_secs(),
        }
    }
}

fn the_default_packslip_list_ttl_secs() -> u64 {
    86_400
}

/// The signing of short-lived URLs.
///
/// Some clients download an archive without any credential (the Terraform
/// CLI does so for the archive of a provider mirror). The hub answers an
/// authenticated read with a URL for that archive alone, signed and valid
/// for a few minutes. The signature needs a secret that **only the
/// operator provides**: there is no default key, and nothing is derived from
/// the JWT or JWKS material. Without a key the mirror does not issue
/// archive URLs and says so.
///
/// The keys form a ring: the FIRST key signs, ALL of them verify, so a key
/// can be rotated without cutting the URLs in flight. Every replica must be
/// given the same ring.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SigningConfig {
    /// The keys of the ring. The secret of a key is read from a file or from
    /// an environment variable, never written in the configuration.
    ///
    /// In the environment the ring is written with indexes:
    /// `HODEI_SIGNING__KEYS__0__ID`, `HODEI_SIGNING__KEYS__0__SECRET_ENV`.
    ///
    /// Default: empty, which disables the archive URLs of the mirror.
    #[serde(default, deserialize_with = "the_signing_keys")]
    pub keys: Vec<SigningKeyConfig>,
    /// The lifetime of an issued URL, in seconds.
    ///
    /// Default: 300. Minimum: 1. Maximum: 3600.
    #[serde(default = "the_default_signing_ttl_secs")]
    pub ttl_secs: u64,
}

impl Default for SigningConfig {
    fn default() -> Self {
        Self {
            keys: Vec::new(),
            ttl_secs: the_default_signing_ttl_secs(),
        }
    }
}

fn the_default_signing_ttl_secs() -> u64 {
    crate::signed_url::DEFAULT_TTL_SECS
}

/// The most keys a ring may hold: a ring is a rotation window, not a
/// registry.
const THE_MAXIMUM_SIGNING_KEYS: usize = 8;

/// One key of the ring: where to read its secret, not the secret.
#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SigningKeyConfig {
    /// The id of the key: 1 to 32 letters, digits, `-` or `_`. It travels
    /// in the URLs, so it names the key and reveals nothing about it.
    pub id: String,
    /// A file with the secret (at least 32 bytes; surrounding whitespace is
    /// ignored). Exactly one of `secret_file` and `secret_env`.
    #[serde(default, skip_serializing)]
    pub secret_file: Option<String>,
    /// The environment variable that holds the secret. Exactly one of
    /// `secret_file` and `secret_env`.
    #[serde(default, skip_serializing)]
    pub secret_env: Option<String>,
}

impl std::fmt::Debug for SigningKeyConfig {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("SigningKeyConfig")
            .field("id", &self.id)
            .field(
                "secret_file",
                &self.secret_file.as_ref().map(|_| "<redacted>"),
            )
            .field(
                "secret_env",
                &self.secret_env.as_ref().map(|_| "<redacted>"),
            )
            .finish()
    }
}

/// The keys as a list, or as a table with numeric indexes (the shape that
/// environment variables can express).
fn the_signing_keys<'de, D>(deserializer: D) -> Result<Vec<SigningKeyConfig>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum Shape {
        List(Vec<SigningKeyConfig>),
        Indexed(std::collections::BTreeMap<String, SigningKeyConfig>),
    }
    match Shape::deserialize(deserializer)? {
        Shape::List(keys) => Ok(keys),
        Shape::Indexed(table) => {
            let mut indexed = Vec::with_capacity(table.len());
            for (index, key) in table {
                let index: usize = index.parse().map_err(|_| {
                    serde::de::Error::custom(format!(
                        "signing key index `{index}` is not a number: write HODEI_SIGNING__KEYS__0__ID"
                    ))
                })?;
                indexed.push((index, key));
            }
            indexed.sort_by_key(|(index, _)| *index);
            Ok(indexed.into_iter().map(|(_, key)| key).collect())
        }
    }
}

impl SigningConfig {
    /// Check the shape of the ring, without reading any secret.
    pub fn validate(&self) -> Result<(), ConfigError> {
        let invalid = |reason: String| {
            ConfigError::Message(format!("Invalid signing configuration: {reason}"))
        };
        if !(1..=crate::signed_url::MAXIMUM_TTL_SECS).contains(&self.ttl_secs) {
            return Err(invalid(format!(
                "ttl_secs must be between 1 and {}, and {} was given",
                crate::signed_url::MAXIMUM_TTL_SECS,
                self.ttl_secs
            )));
        }
        if self.keys.len() > THE_MAXIMUM_SIGNING_KEYS {
            return Err(invalid(format!(
                "a ring holds at most {THE_MAXIMUM_SIGNING_KEYS} keys, and {} were given",
                self.keys.len()
            )));
        }
        for (index, key) in self.keys.iter().enumerate() {
            if !crate::signed_url::is_valid_key_id(&key.id) {
                return Err(invalid(format!(
                    "the key id `{}` is not valid: use 1 to 32 characters among letters, digits, `-` and `_`",
                    key.id
                )));
            }
            if self.keys[..index].iter().any(|other| other.id == key.id) {
                return Err(invalid(format!("the key id `{}` is repeated", key.id)));
            }
            match (&key.secret_file, &key.secret_env) {
                (Some(_), Some(_)) | (None, None) => {
                    return Err(invalid(format!(
                        "the key `{}` needs exactly one of secret_file and secret_env",
                        key.id
                    )));
                }
                (Some(file), None) if file.trim().is_empty() => {
                    return Err(invalid(format!(
                        "the key `{}` has an empty secret_file",
                        key.id
                    )));
                }
                (None, Some(name)) if name.trim().is_empty() => {
                    return Err(invalid(format!(
                        "the key `{}` has an empty secret_env",
                        key.id
                    )));
                }
                _ => {}
            }
        }
        Ok(())
    }

    /// Read the secrets and build the ring.
    ///
    /// This touches the filesystem and the environment, so it runs when the
    /// service starts and not when a configuration is validated. A key that
    /// is named and cannot be read, or whose secret is too short, stops the
    /// boot: a half-working ring would sign with some keys and not verify
    /// with others. An empty ring is valid and means "no archive URLs".
    ///
    /// # Errors
    ///
    /// A message naming the key and what is wrong with it; it never
    /// contains a secret.
    pub fn the_ring(&self) -> Result<crate::signed_url::SignedUrls, String> {
        self.the_ring_from(|name| env::var(name).ok())
    }

    /// [`Self::the_ring`] with the environment given as a lookup, so that a
    /// test never has to change the environment of the process.
    fn the_ring_from(
        &self,
        environment: impl Fn(&str) -> Option<String>,
    ) -> Result<crate::signed_url::SignedUrls, String> {
        let mut keys = Vec::with_capacity(self.keys.len());
        for key in &self.keys {
            let secret = match (&key.secret_file, &key.secret_env) {
                (Some(path), None) => std::fs::read_to_string(path).map_err(|error| {
                    format!(
                        "the secret of the signing key `{}` cannot be read from `{path}`: {}",
                        key.id,
                        error.kind()
                    )
                })?,
                (None, Some(name)) => environment(name).ok_or_else(|| {
                    format!(
                        "the secret of the signing key `{}` is not in the environment variable `{name}`",
                        key.id
                    )
                })?,
                _ => {
                    return Err(format!(
                        "the key `{}` needs exactly one of secret_file and secret_env",
                        key.id
                    ));
                }
            };
            keys.push(crate::signed_url::SigningKey::new(
                &key.id,
                secret.trim().as_bytes(),
            )?);
        }
        crate::signed_url::SignedUrls::new(keys, self.ttl_secs)
    }
}

/// The per-account quotas.
///
/// Not saying is not saying zero: every limit here is an `Option`, and
/// a deployment that writes nothing runs exactly as it ran before
/// quotas existed. A limit that is not written is a limit that is not
/// enforced, and that decision belongs to the operator, in the open.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct QuotaConfig {
    /// The most bytes one account may have stored.
    ///
    /// Default: none (unlimited).
    #[serde(default)]
    pub max_stored_bytes_per_account: Option<u64>,
    /// The most uploads of one account in flight at the same time.
    ///
    /// Default: none (unlimited).
    #[serde(default)]
    pub max_concurrent_uploads_per_account: Option<usize>,
    /// The seconds `Retry-After` carries when the concurrency gate
    /// refuses. A `0` here would be a `Retry-After` that says "now",
    /// which is not a hint, so the minimum is one.
    ///
    /// Default: 1.
    #[serde(default = "the_default_quota_retry_after_secs")]
    pub retry_after_secs: u64,
}

fn the_default_quota_retry_after_secs() -> u64 {
    1
}

impl Default for QuotaConfig {
    fn default() -> Self {
        Self {
            max_stored_bytes_per_account: None,
            max_concurrent_uploads_per_account: None,
            retry_after_secs: the_default_quota_retry_after_secs(),
        }
    }
}

impl QuotaConfig {
    /// Check that the values of the quota configuration make sense.
    pub fn validate(&self) -> Result<(), ConfigError> {
        if self.max_stored_bytes_per_account == Some(0) {
            return Err(ConfigError::Message(
                "Invalid quota configuration: max_stored_bytes_per_account of zero is not a quota, it is a shutdown; say nothing instead".to_string(),
            ));
        }
        if self.retry_after_secs == 0 {
            return Err(ConfigError::Message(
                "Invalid quota configuration: retry_after_secs must be at least one second, and 0 was given".to_string(),
            ));
        }
        Ok(())
    }

    /// The same decision in the language of the ledger.
    pub fn the_limits(&self) -> crate::quota::QuotaLimits {
        crate::quota::QuotaLimits {
            max_stored_bytes_per_account: self.max_stored_bytes_per_account,
            max_concurrent_uploads_per_account: self.max_concurrent_uploads_per_account,
            retry_after_secs: self.retry_after_secs,
        }
    }
}

/// Memory and concurrency budgets for package uploads (npm and PyPI, HSP-338).
///
/// Separates per-request metadata bytes from artifact payload bytes, and bounds
/// process-wide in-flight memory and concurrency so concurrent publishes cannot
/// exhaust RSS. Every field has a safe, backward-compatible default; invalid
/// or incoherent values fail validation at startup.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct UploadBudgetConfig {
    /// Maximum metadata bytes accepted in a single upload request (PyPI text
    /// form fields and ignored parts; npm JSON excluding the base64 tarball
    /// payload, plus dist-tag and deprecate bodies).
    ///
    /// Default: 262144 (256 KiB).
    #[serde(default = "the_default_upload_max_metadata_bytes")]
    pub max_metadata_bytes: usize,
    /// Maximum decoded artifact payload bytes accepted in a single npm or PyPI
    /// upload. When absent, inherits `server.max_body_size`. Must be greater
    /// than zero and must not exceed `server.max_body_size`.
    ///
    /// Default: absent (inherits `server.max_body_size`).
    #[serde(default)]
    pub max_payload_bytes: Option<usize>,
    /// Global in-flight RAM budget, in bytes, shared across concurrent npm and
    /// PyPI uploads.
    ///
    /// Default: 134217728 (128 MiB).
    #[serde(default = "the_default_upload_max_in_flight_bytes")]
    pub max_in_flight_bytes: usize,
    /// Maximum number of concurrent npm and PyPI upload/write requests in
    /// flight across the deployment.
    ///
    /// Default: 16.
    #[serde(default = "the_default_upload_max_concurrent_uploads")]
    pub max_concurrent_uploads: usize,
    /// Maximum time, in milliseconds, an upload waits for global budget
    /// capacity (backpressure window) before failing closed with `503`. `0`
    /// disables waiting (immediate non-blocking rejection when saturated).
    ///
    /// Default: 5000 (5 seconds).
    #[serde(default = "the_default_upload_acquire_timeout_ms")]
    pub acquire_timeout_ms: u64,
    /// Seconds advertised in `Retry-After` when the global upload budget is
    /// saturated. Minimum: 1.
    ///
    /// Default: 1.
    #[serde(default = "the_default_upload_retry_after_secs")]
    pub retry_after_secs: u64,
    /// The named bundle of joint limits the data plane resolves (HSP-403):
    /// `lean`, `balanced` or `throughput`. The absent profile is
    /// `balanced` — a deployment that says nothing gets what it had plus
    /// the joint classes. A name outside the set is refused with the
    /// declared names, the same fail-closed shape the S3 capability
    /// profile uses (HSP-402): an incompatible profile is never guessed.
    ///
    /// Default: absent (balanced).
    #[serde(default)]
    pub profile: Option<String>,
    /// Concurrent validation workers: the validation CPU has its own
    /// turns, decoupled from the upload turnstile. Must be at least 1.
    ///
    /// Default: the profile's (balanced: 4).
    #[serde(default)]
    pub max_concurrent_validations: Option<usize>,
    /// Concurrent live staging streams (multipart sessions). Must be at
    /// least 1.
    ///
    /// Default: the profile's (balanced: 4).
    #[serde(default)]
    pub max_multipart_sessions: Option<usize>,
    /// Bytes the multipart class holds at once: the parts pending and the
    /// one being built, across every live session. Must stay below
    /// `max_in_flight_bytes` (equality would let the class draw the whole
    /// pool); when the S3 backend is declared it must fit at least one
    /// full session (`part_size * (max_inflight_parts + 1)`).
    ///
    /// Default: the profile's (balanced: half the pool).
    #[serde(default)]
    pub max_multipart_bytes: Option<usize>,
    /// Concurrent maintenance transfers (collection sweeps, verification,
    /// repairs). Must be at least 1.
    ///
    /// Default: the profile's (balanced: 1).
    #[serde(default)]
    pub max_maintenance_transfers: Option<usize>,
    /// Bytes maintenance holds at once: a SHARE of the pool, never the
    /// whole, so a sweep cannot monopolize the interactive traffic. Must
    /// stay below `max_in_flight_bytes` (equality would let one sweep
    /// draw every byte of the replica).
    ///
    /// Default: the profile's (balanced: a quarter of the pool).
    #[serde(default)]
    pub max_maintenance_bytes: Option<usize>,
    /// Live leases per account (HSP-403 AC#3): the fairness the budget
    /// enforces without saying anything about whether a blob exists and
    /// without ever replacing the per-request authorization. `0` is the
    /// DECLARED unlimited, and it is valid.
    ///
    /// Default: 0 (the declared unlimited).
    #[serde(default)]
    pub max_concurrent_per_account: Option<usize>,
    /// Staging disk ceiling, in bytes: the
    /// spool gate is its own budget, not the RAM pool. It is FINITE by
    /// default — an undeclared disk budget must never amount to an
    /// unlimited one — and an explicit `0` remains the DECLARED
    /// unlimited for the deployment that measured its margin and wants
    /// it. Must be at most `u32::MAX` spool permits (1 MiB each), so any
    /// single admission inside the ceiling converts to permits.
    ///
    /// Default: 2147483648 (2 GiB).
    #[serde(default)]
    pub max_spool_bytes: Option<usize>,
    /// How many replicas the deployment runs. The deployment's ceiling is
    /// per replica TIMES replicas, EXPOSED for operators and observability
    /// and NEVER a semaphore: each replica keeps enforcing its own pool,
    /// because a semaphore of one process does not know about the replicas
    /// it does not live in. Must be at least 1.
    ///
    /// Default: 1.
    #[serde(default = "the_default_deployment_replicas")]
    pub deployment_replicas: u32,
}

fn the_default_deployment_replicas() -> u32 {
    1
}

fn the_default_upload_max_metadata_bytes() -> usize {
    crate::upload_budget::DEFAULT_MAX_METADATA_BYTES
}

fn the_default_upload_max_in_flight_bytes() -> usize {
    crate::upload_budget::DEFAULT_MAX_IN_FLIGHT_BYTES
}

fn the_default_upload_max_concurrent_uploads() -> usize {
    crate::upload_budget::DEFAULT_MAX_CONCURRENT_UPLOADS
}

fn the_default_upload_acquire_timeout_ms() -> u64 {
    crate::upload_budget::DEFAULT_ACQUIRE_TIMEOUT_MS
}

fn the_default_upload_retry_after_secs() -> u64 {
    crate::upload_budget::DEFAULT_RETRY_AFTER_SECS
}

impl Default for UploadBudgetConfig {
    fn default() -> Self {
        Self {
            max_metadata_bytes: the_default_upload_max_metadata_bytes(),
            max_payload_bytes: None,
            max_in_flight_bytes: the_default_upload_max_in_flight_bytes(),
            max_concurrent_uploads: the_default_upload_max_concurrent_uploads(),
            acquire_timeout_ms: the_default_upload_acquire_timeout_ms(),
            retry_after_secs: the_default_upload_retry_after_secs(),
            profile: None,
            max_concurrent_validations: None,
            max_multipart_sessions: None,
            max_multipart_bytes: None,
            max_maintenance_transfers: None,
            max_maintenance_bytes: None,
            max_concurrent_per_account: None,
            max_spool_bytes: None,
            deployment_replicas: the_default_deployment_replicas(),
        }
    }
}

impl UploadBudgetConfig {
    /// The pool of this configuration: the in-flight bytes every class of
    /// the replica draws from.
    fn the_pool(&self) -> usize {
        self.max_in_flight_bytes
    }

    /// Validates upload budget fields and coherence against `server.max_body_size`,
    /// the joint classes included (HSP-403): a profile outside the declared
    /// names is refused with them; zero turns and zero replicas are
    /// refused; a class cap at or above the pool (the class would draw
    /// the whole pool) or past the semaphore's permit range is refused; a DECLARED profile whose minimum memory the pool
    /// does not meet is refused with its name. `0` per account and `0`
    /// spool are the declared unlimited, and they are valid; an absent
    /// spool ceiling resolves FINITE, and a declared one
    /// must stay inside the range any single admission can convert to
    /// permits.
    pub fn validate(&self, server_max_body_size: usize) -> Result<(), ConfigError> {
        if self.max_metadata_bytes == 0 {
            return Err(ConfigError::Message(
                "Invalid upload_budget configuration: max_metadata_bytes must be greater than zero. Set HODEI_UPLOAD_BUDGET__MAX_METADATA_BYTES to a positive byte limit".to_string(),
            ));
        }
        if let Some(payload) = self.max_payload_bytes {
            if payload == 0 {
                return Err(ConfigError::Message(
                    "Invalid upload_budget configuration: max_payload_bytes must be greater than zero. Set HODEI_UPLOAD_BUDGET__MAX_PAYLOAD_BYTES to a positive byte limit or omit it".to_string(),
                ));
            }
            if payload > server_max_body_size {
                return Err(ConfigError::Message(format!(
                    "Invalid upload_budget configuration: max_payload_bytes ({payload}) cannot exceed server.max_body_size ({server_max_body_size})"
                )));
            }
        }
        if self.max_in_flight_bytes == 0 || self.max_in_flight_bytes > u32::MAX as usize {
            return Err(ConfigError::Message(format!(
                "Invalid upload_budget configuration: max_in_flight_bytes ({}) must be between 1 and {}. Set HODEI_UPLOAD_BUDGET__MAX_IN_FLIGHT_BYTES inside that range",
                self.max_in_flight_bytes,
                u32::MAX
            )));
        }
        if self.max_in_flight_bytes < self.max_metadata_bytes {
            return Err(ConfigError::Message(format!(
                "Invalid upload_budget configuration: max_in_flight_bytes ({}) must be at least max_metadata_bytes ({})",
                self.max_in_flight_bytes, self.max_metadata_bytes
            )));
        }
        if self.max_concurrent_uploads == 0 {
            return Err(ConfigError::Message(
                "Invalid upload_budget configuration: max_concurrent_uploads must be greater than zero. Set HODEI_UPLOAD_BUDGET__MAX_CONCURRENT_UPLOADS to at least 1".to_string(),
            ));
        }
        if self.retry_after_secs == 0 {
            return Err(ConfigError::Message(
                "Invalid upload_budget configuration: retry_after_secs must be at least 1 second, and 0 was given".to_string(),
            ));
        }
        // The joint classes (HSP-403): the same fail-closed shapes, one
        // declaration at a time.
        let profile = self.the_profile()?;
        if let Some(name) = &self.profile {
            // A DECLARED profile brings its minimum memory: below it the
            // class shares would be nonsense, and the refusal names the
            // profile and the minimum it needs.
            let minimum = profile.the_minimum_pool();
            if self.the_pool() < minimum {
                return Err(ConfigError::Message(format!(
                    "Invalid upload_budget configuration: profile '{}' needs a max_in_flight_bytes of at least {minimum} bytes, and {} was given",
                    name,
                    self.the_pool()
                )));
            }
        }
        for (value, field) in [
            (
                self.max_concurrent_validations,
                "max_concurrent_validations",
            ),
            (self.max_multipart_sessions, "max_multipart_sessions"),
            (self.max_maintenance_transfers, "max_maintenance_transfers"),
        ] {
            if value == Some(0) {
                return Err(ConfigError::Message(format!(
                    "Invalid upload_budget configuration: {field} must be at least 1: a class with zero turns cannot ever be admitted. Set HODEI_UPLOAD_BUDGET__{0} to at least 1",
                    field.to_uppercase()
                )));
            }
        }
        if self.deployment_replicas == 0 {
            return Err(ConfigError::Message(
                "Invalid upload_budget configuration: deployment_replicas must be at least 1: a deployment runs at least the replica reading this. Set HODEI_UPLOAD_BUDGET__DEPLOYMENT_REPLICAS to at least 1".to_string(),
            ));
        }
        let pool = self.the_pool();
        for (value, field, class) in [
            (self.max_multipart_bytes, "max_multipart_bytes", "multipart"),
            (
                self.max_maintenance_bytes,
                "max_maintenance_bytes",
                "maintenance",
            ),
        ] {
            if let Some(value) = value {
                if value == 0 {
                    return Err(ConfigError::Message(format!(
                        "Invalid upload_budget configuration: {field} must be greater than zero: a class share of zero bytes starves the class forever. Set HODEI_UPLOAD_BUDGET__{0} to a positive byte share",
                        field.to_uppercase()
                    )));
                }
                if value > u32::MAX as usize {
                    return Err(ConfigError::Message(format!(
                        "Invalid upload_budget configuration: {field} ({value}) must be at most {} (the semaphore's permit range)",
                        u32::MAX
                    )));
                }
                if value >= pool {
                    return Err(ConfigError::Message(format!(
                        "Invalid upload_budget configuration: {field} ({value}) must stay BELOW max_in_flight_bytes ({pool}): the {class} class holds a share of the pool, never the whole -- equality would let one {class} transfer draw every byte of the replica (goldfish P2-B)"
                    )));
                }
            }
        }
        // The spool ceiling: explicit `0` is the declared
        // unlimited; a declared ceiling must stay inside the range any
        // single admission can convert to the semaphore's 1 MiB permits,
        // so no size the ceiling holds is ever refused by the conversion.
        if let Some(ceiling) = self.max_spool_bytes {
            const THE_SPOOL_PERMIT_RANGE: usize =
                u32::MAX as usize * crate::upload_budget::THE_SPOOL_PERMIT_BYTES;
            if ceiling > THE_SPOOL_PERMIT_RANGE {
                return Err(ConfigError::Message(format!(
                    "Invalid upload_budget configuration: max_spool_bytes ({ceiling}) must be at most {THE_SPOOL_PERMIT_RANGE} ({} spool permits of {} bytes): above it a single admission could not convert to permits, and a size the ceiling holds would be refused by arithmetic. Set HODEI_UPLOAD_BUDGET__MAX_SPOOL_BYTES inside that range, or 0 to declare it unlimited",
                    u32::MAX,
                    crate::upload_budget::THE_SPOOL_PERMIT_BYTES
                )));
            }
        }
        Ok(())
    }

    /// The declared profile, refused with the names when outside them.
    fn the_profile(&self) -> Result<crate::upload_budget::BudgetProfile, ConfigError> {
        match &self.profile {
            None => Ok(crate::upload_budget::BudgetProfile::Balanced),
            Some(name) => crate::upload_budget::BudgetProfile::from_name(name).ok_or_else(|| {
                ConfigError::Message(format!(
                    "Invalid upload_budget configuration: profile = \"{}\" is not a declared \
                     bundle; use one of lean, balanced, throughput (or leave it absent for \
                     the balanced defaults)",
                    name
                ))
            }),
        }
    }

    /// Resolves the joint per-replica limits (HSP-403): the profile's
    /// coherent bundle over the pool, the explicit overrides winning, the
    /// declared unlimited (`0`) for per-account, and the FINITE default
    /// spool ceiling ([`crate::upload_budget::DEFAULT_MAX_SPOOL_BYTES`])
    /// when the deployment says nothing: an undeclared
    /// disk budget is never an unlimited one.
    pub fn the_joint_limits(&self) -> Result<crate::upload_budget::DataPlaneLimits, ConfigError> {
        let profile = self.the_profile()?;
        let pool = self.the_pool();
        let (validations, sessions, multipart, transfers, maintenance) =
            profile.the_class_defaults(pool);
        let resolved = crate::upload_budget::DataPlaneLimits {
            profile,
            max_concurrent_validations: self.max_concurrent_validations.unwrap_or(validations),
            max_multipart_sessions: self.max_multipart_sessions.unwrap_or(sessions),
            max_multipart_bytes: self.max_multipart_bytes.unwrap_or(multipart),
            max_maintenance_transfers: self.max_maintenance_transfers.unwrap_or(transfers),
            max_maintenance_bytes: self.max_maintenance_bytes.unwrap_or(maintenance),
            max_concurrent_per_account: self.max_concurrent_per_account.unwrap_or(0),
            max_spool_bytes: self
                .max_spool_bytes
                .unwrap_or(crate::upload_budget::DEFAULT_MAX_SPOOL_BYTES),
            replicas: self.deployment_replicas,
            per_replica_bytes: pool,
        };
        Ok(resolved)
    }

    /// Builds the runtime [`crate::upload_budget::UploadBudget`] anchored to
    /// `server.max_body_size`, JOINT over the resolved data-plane limits
    /// (HSP-403): the upload gate the npm and PyPI contracts know, plus
    /// the joint classes drawn over the very same pool.
    ///
    /// # Panics
    ///
    /// Panics when the configuration was never validated: every caller
    /// validates first (`AppConfig::validate`), the same contract
    /// `UploadBudget::new` has always had with its zero invariants.
    pub fn the_budget(&self, server_max_body_size: usize) -> crate::upload_budget::UploadBudget {
        let limits = crate::upload_budget::UploadBudgetLimits {
            max_metadata_bytes: self.max_metadata_bytes,
            max_payload_bytes: self.max_payload_bytes.unwrap_or(server_max_body_size),
            max_in_flight_bytes: self.max_in_flight_bytes,
            max_concurrent_uploads: self.max_concurrent_uploads,
            acquire_timeout: std::time::Duration::from_millis(self.acquire_timeout_ms),
            retry_after_secs: self.retry_after_secs,
        };
        let joint = self
            .the_joint_limits()
            .expect("the upload budget configuration is validated before the budget is built");
        crate::upload_budget::UploadBudget::the_joint_budget(limits, joint)
    }
}

/// The deployment's real resources, declared so the budget can be checked
/// against them (HSP-403 AC#2, AC#4).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ResourcesConfig {
    /// The limits of the container the replica runs in.
    #[serde(default)]
    pub limits: ResourceLimits,
}

/// The limits of the container the replica runs in.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ResourceLimits {
    /// The memory the container gives this replica, in bytes. When it is
    /// declared, the joint budget plus the DECLARED uncovered margin
    /// (SDK read windows, TLS buffers, framing buffers, allocator
    /// overhead) has to fit inside it: a budget that eats the whole
    /// container starves everything the budget cannot name, and the
    /// refusal says both numbers.
    ///
    /// Default: absent (no container claim to check against).
    #[serde(default)]
    pub memory_bytes: Option<u64>,
}

/// The mirror of an upstream MCP registry (HSP-380).
///
/// The mirror is **absent** by default: a deployment that does not declare
/// it does not mirror anything, and the surface that would mirror says so
/// instead of pretending that it did.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct McpConfig {
    /// The mirror of the upstream.
    #[serde(default)]
    pub mirror: Option<MirrorConfig>,
}

impl McpConfig {
    /// The configuration has to make sense before the service starts.
    pub fn validate(&self) -> Result<(), ConfigError> {
        if let Some(mirror) = &self.mirror {
            mirror.validate()?;
        }
        Ok(())
    }
}

/// The mirror of one upstream.
///
/// The upstream is declared with the **same shape** that the proxy
/// declares its upstream with: a base, a set of scopes and, maybe, a
/// reference to a credential. That is deliberate: the destination of the
/// mirror is judged by the egress policy of the deployment exactly like the
/// destination of a proxy repository, and the scopes say what may be asked
/// for.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MirrorConfig {
    /// The upstream the mirror reads.
    pub upstream: MirrorUpstreamConfig,
    /// How long a synced descriptor stays fresh, in seconds.
    #[serde(default = "the_default_mirror_ttl_secs")]
    pub ttl_secs: u64,
    /// The maximum number of pages one run of the synchronization reads.
    #[serde(default = "the_default_mirror_max_pages")]
    pub max_pages: usize,
    /// The number of records a page brings.
    #[serde(default = "the_default_mirror_page_limit")]
    pub page_limit: usize,
}

impl MirrorConfig {
    /// The configuration has to make sense before the service starts.
    pub fn validate(&self) -> Result<(), ConfigError> {
        if self.ttl_secs == 0 || self.ttl_secs > hodei_catalog::mcp::mirror::MAX_TTL_SECS {
            return Err(ConfigError::Message(format!(
                "Invalid mirror configuration: ttl_secs must be between 1 and {} seconds",
                hodei_catalog::mcp::mirror::MAX_TTL_SECS
            )));
        }
        if self.max_pages == 0 || self.max_pages > hodei_catalog::mcp::mirror::MAX_PAGES_CEILING {
            return Err(ConfigError::Message(format!(
                "Invalid mirror configuration: max_pages must be between 1 and {}",
                hodei_catalog::mcp::mirror::MAX_PAGES_CEILING
            )));
        }
        if self.page_limit == 0 || self.page_limit > hodei_catalog::mcp::mirror::MAX_PAGE_LIMIT {
            return Err(ConfigError::Message(format!(
                "Invalid mirror configuration: page_limit must be between 1 and {}",
                hodei_catalog::mcp::mirror::MAX_PAGE_LIMIT
            )));
        }
        self.upstream.to_upstream().map_err(|error| {
            ConfigError::Message(format!("Invalid mirror configuration: {error}"))
        })?;
        Ok(())
    }
}

/// The upstream the mirror reads, as it is written in the configuration.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MirrorUpstreamConfig {
    /// The identifier of the upstream.
    pub id: String,
    /// The base of the upstream.
    pub url: String,
    /// The path prefixes that may be asked for.
    pub scopes: Vec<String>,
    /// Where the credential comes from, if the upstream asks for one.
    #[serde(default)]
    pub credential_ref: Option<String>,
    /// The redirects that are followed.
    #[serde(default)]
    pub redirects: Option<MirrorRedirectsConfig>,
    /// The byte cap of a response, if the mirror narrows it.
    #[serde(default)]
    pub max_bytes: Option<u64>,
    /// Whether the upstream has to declare the checksum of what it sends.
    #[serde(default)]
    pub require_checksum: bool,
}

/// The redirects that the mirror follows.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MirrorRedirectsConfig {
    /// How many redirects are followed at most.
    #[serde(default)]
    pub max: Option<u8>,
    /// Whether a redirect to another origin is allowed.
    #[serde(default)]
    pub cross_origin: bool,
}

impl MirrorUpstreamConfig {
    /// The upstream, already validated.
    ///
    /// The validation is the one of the proxy's upstream: the same shape,
    /// the same rules and the same refusals.
    pub fn to_upstream(
        &self,
    ) -> Result<hodei_catalog::UpstreamConfig, hodei_catalog::UpstreamConfigError> {
        let value = serde_json::to_value(self)
            .map_err(|error| hodei_catalog::UpstreamConfigError(error.to_string()))?;
        hodei_catalog::UpstreamConfig::parse(&value)
    }
}

/// The default validity of a synced descriptor, in seconds.
fn the_default_mirror_ttl_secs() -> u64 {
    hodei_catalog::mcp::mirror::DEFAULT_TTL_SECS
}

/// The default number of pages one run of the synchronization reads.
fn the_default_mirror_max_pages() -> usize {
    hodei_catalog::mcp::mirror::DEFAULT_MAX_PAGES
}

/// The default number of records a page brings.
fn the_default_mirror_page_limit() -> usize {
    hodei_catalog::mcp::mirror::DEFAULT_PAGE_LIMIT
}

/// The egress of the remote proxy: where the service may fetch from.
///
/// A proxy repository names an upstream, but the repository configuration
/// is not what decides that the service may reach it: this list does. A
/// host that is not in `allowed_hosts` is never contacted, whatever the
/// repository says. The default list is empty, so a service with no
/// `[proxy]` section makes no outbound request at all.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProxyConfig {
    /// The hosts the service may fetch from.
    ///
    /// Default: none.
    #[serde(default)]
    pub allowed_hosts: Vec<crate::proxy::egress::AllowedHost>,
    /// The names of the environment variables a repository may use as the
    /// credential of its upstream (`credential_ref = "env:NAME"`).
    ///
    /// A repository only names a variable; this list is what lets the
    /// service read it. Default: none, so no credential is ever sent.
    #[serde(default)]
    pub allowed_credentials: Vec<String>,
    /// Seconds to wait for a connection and for a name to resolve.
    ///
    /// Default: 5.
    #[serde(default = "the_default_proxy_connect_timeout_secs")]
    pub connect_timeout_secs: u64,
    /// Seconds a whole resolution may last, redirects and body included.
    ///
    /// Default: 300.
    #[serde(default = "the_default_proxy_total_timeout_secs")]
    pub total_timeout_secs: u64,
    /// The most bytes a single fetch may bring. A repository may lower it,
    /// never raise it.
    ///
    /// Default: 1 GiB.
    #[serde(default = "the_default_proxy_max_bytes")]
    pub max_bytes: u64,
    /// The most fetches in flight at the same time.
    ///
    /// Default: 8.
    #[serde(default = "the_default_proxy_max_concurrent")]
    pub max_concurrent: usize,
    /// Whether the service refuses to reach any upstream.
    ///
    /// In offline mode a proxy repository serves only the content it
    /// already holds with a receipt that proves where it came from; any
    /// other path fails with an explicit error and no request leaves the
    /// service. A repository may also go offline on its own
    /// (`proxy.cache.offline`); this switch is the operator's and wins.
    ///
    /// Default: false.
    #[serde(default)]
    pub offline: bool,
}

impl Default for ProxyConfig {
    fn default() -> Self {
        Self {
            allowed_hosts: Vec::new(),
            allowed_credentials: Vec::new(),
            connect_timeout_secs: the_default_proxy_connect_timeout_secs(),
            total_timeout_secs: the_default_proxy_total_timeout_secs(),
            max_bytes: the_default_proxy_max_bytes(),
            max_concurrent: the_default_proxy_max_concurrent(),
            offline: false,
        }
    }
}

fn the_default_proxy_connect_timeout_secs() -> u64 {
    5
}

fn the_default_proxy_total_timeout_secs() -> u64 {
    300
}

fn the_default_proxy_max_bytes() -> u64 {
    1 << 30
}

fn the_default_proxy_max_concurrent() -> usize {
    8
}

/// The default directory of the content.
fn the_default_cas_path() -> String {
    "./data/hodei.cas".to_string()
}

/// The default ceiling of the bytes one repair may move.
fn the_default_repair_max_bytes() -> u64 {
    256 * 1024 * 1024
}

/// The default ceiling of the bytes one migration request may copy.
fn the_default_migration_max_request_bytes() -> u64 {
    1024 * 1024 * 1024
}

/// The default age of an interrupted write that the store cleans up.
fn the_default_staging_max_age_secs() -> u64 {
    3600
}

/// The default grace of an unreferenced blob before it is reclaimable.
fn the_default_gc_grace_secs() -> u64 {
    86_400
}

/// The smallest grace the collection accepts: zero would make a blob that
/// is being published reclaimable at the instant it arrives.
fn the_minimum_gc_grace_secs() -> u64 {
    1
}

/// The default life of an upload session that nobody finishes.
fn default_oci_upload_ttl_secs() -> u64 {
    3600
}

/// The default number of upload sessions alive at the same time.
fn default_oci_max_concurrent_uploads() -> usize {
    64
}

/// The smallest age that still is a margin of prudence.
///
/// Below a minute, the age of a staging file says nothing: the file is
/// either being written right now or it was left behind a moment ago, and
/// the two are told apart by the lock, not by the date.
fn the_minimum_staging_max_age_secs() -> u64 {
    60
}

/// What the service says when the configuration does not declare `[graph]`.
///
/// The graph is the single authority of the metadata. The embedded engine
/// (SurrealDB over RocksDB) and its operator tools were retired
/// (HSP-213, HSP-314 F4): a deployment that still carries the old profile
/// is refused here, with the way out, and nothing local is created.
pub const GRAPH_PROFILE_REQUIRED: &str = "the embedded engine (SurrealDB over RocksDB) is \
retired (HSP-213, HSP-314 F4): declare a [graph] section so the Dgraph alpha is the single \
authority of the metadata (RUN_MODE=dgraph reads config/dgraph.toml); a local store from an \
older release has to be migrated with a release that still shipped the operator tools";

/// The start of the refusal of a `[database] db_type` that is not the graph.
pub const REFUSED_DATABASE_TYPE: &str = "Unsupported database type";

/// The Kubernetes deployment collector (HSP-475): the inventory of
/// which artifact digest each Deployment is actually running.
///
/// OFF by default. When enabled, the service polls the Kubernetes API
/// (list only, never watch, never secrets) of the declared namespaces
/// and admits one deployment observation per (Deployment, container)
/// whose digest a running pod resolved. An unknown field in this
/// section, or an incoherent value while enabled, stops the boot:
/// a collector that announces an inventory it cannot take is worse
/// than one that is absent.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct DeploymentsConfig {
    /// Whether the collector runs. Default: false.
    pub enabled: bool,
    /// The account the observations belong to.
    pub account: String,
    /// The region the observations belong to.
    pub region: String,
    /// The cluster name the observations are attributed to.
    pub cluster_id: String,
    /// The namespace allowlist. Required when enabled: the collector
    /// never reads a namespace the deployment did not name.
    pub namespaces: Vec<String>,
    /// The producer principal the observations are admitted under.
    /// Empty (the default) derives
    /// `hrn:hodei:artifacts:{region}:{account}:iam:user/k8s-deployment-collector`.
    pub principal: String,
    /// The kubeconfig to read when the collector does not run
    /// in-cluster. Absent: in-cluster credentials.
    pub kubeconfig: Option<String>,
    /// The kubeconfig context to use, when several live there.
    pub kubeconfig_context: Option<String>,
    /// The service-account token file, when it is not at the
    /// in-cluster default path.
    pub sa_token_path: Option<String>,
    /// How often the collector polls, in seconds. Default: 60.
    #[serde(default = "the_default_deployments_poll_interval_secs")]
    pub poll_interval_secs: u64,
    /// How long an observation is asserted, in seconds. Must exceed
    /// the poll interval: an observation that expires before the
    /// next poll would declare a running deployment stale in between.
    /// Default: 300.
    #[serde(default = "the_default_deployments_ttl_secs")]
    pub ttl_secs: u64,
}

impl Default for DeploymentsConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            account: String::new(),
            region: String::new(),
            cluster_id: String::new(),
            namespaces: Vec::new(),
            principal: String::new(),
            kubeconfig: None,
            kubeconfig_context: None,
            sa_token_path: None,
            poll_interval_secs: the_default_deployments_poll_interval_secs(),
            ttl_secs: the_default_deployments_ttl_secs(),
        }
    }
}

/// How often the deployment collector polls by default.
fn the_default_deployments_poll_interval_secs() -> u64 {
    60
}

/// How long a deployment observation is asserted by default.
fn the_default_deployments_ttl_secs() -> u64 {
    300
}

impl DeploymentsConfig {
    /// The principal the observations are admitted under: the
    /// declared one, or the derived collector identity.
    pub fn the_principal(&self) -> String {
        if !self.principal.trim().is_empty() {
            self.principal.clone()
        } else {
            format!(
                "hrn:hodei:artifacts:{}:{}:iam:user/k8s-deployment-collector",
                self.region, self.account
            )
        }
    }

    /// Rejects an incoherent collector configuration before serving:
    /// while enabled, the account, region, cluster and the namespace
    /// allowlist are required, and the TTL must outlive the poll.
    pub fn validate(&self) -> Result<(), ConfigError> {
        if self.poll_interval_secs == 0 {
            return Err(ConfigError::Message(
                "Invalid deployments configuration: poll_interval_secs must be above zero"
                    .to_string(),
            ));
        }
        if self.ttl_secs <= self.poll_interval_secs {
            return Err(ConfigError::Message(
                "Invalid deployments configuration: ttl_secs must exceed poll_interval_secs, \
                 or an observation expires before the next poll notices it running"
                    .to_string(),
            ));
        }
        if !self.principal.trim().is_empty()
            && kernel::Hrn::from_string(self.principal.trim()).is_none()
        {
            return Err(ConfigError::Message(format!(
                "Invalid deployments configuration: the principal {} does not name an HRN",
                self.principal
            )));
        }
        if self.enabled {
            for (value, field) in [
                (&self.account, "account"),
                (&self.region, "region"),
                (&self.cluster_id, "cluster_id"),
            ] {
                if value.trim().is_empty() {
                    return Err(ConfigError::Message(format!(
                        "Invalid deployments configuration: {field} is required while the collector is enabled"
                    )));
                }
            }
            if self.namespaces.is_empty()
                || self.namespaces.iter().any(|ns| ns.trim().is_empty())
            {
                return Err(ConfigError::Message(
                    "Invalid deployments configuration: the namespace allowlist is required \
                     while the collector is enabled"
                        .to_string(),
                ));
            }
        }
        Ok(())
    }
}

/// Main application configuration
///
/// This struct holds all configuration parameters for the Hodei Artifacts API.
/// Configuration is loaded from multiple sources with the following precedence:
/// 1. Environment variables (HODEI_ prefix)
/// 2. config/local.toml
/// 3. config/{RUN_MODE}.toml
/// 4. config/default.toml
/// 5. Hardcoded defaults
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct AppConfig {
    /// Server configuration
    pub server: ServerConfig,

    /// The web console of the deployment.
    ///
    /// The console is a build of static files that this same service
    /// serves, from this same origin. The address of the API that the
    /// console calls is written into the document at runtime: the build
    /// carries no address, so a deployment that publishes the API under
    /// another name does not have to rebuild the console.
    #[serde(default)]
    pub console: ConsoleConfig,

    /// Security configuration
    #[serde(default)]
    pub security: SecurityConfig,

    /// Where the content of the artifacts lives.
    #[serde(default)]
    pub content: ContentConfig,

    /// The tiers, thresholds and cost bounds of the read-only tiering advisor
    /// (HSP-326). Absent: `GET /api/v1/storage/tiering/advice` answers 501. A
    /// section with an unknown field or an out-of-range value stops the boot.
    #[serde(default)]
    pub tiering: Option<crate::tiering::TieringConfig>,

    /// The limits of the investigation surface.
    #[serde(default)]
    pub investigation: InvestigationConfig,

    /// The trust policy that decides promotions to the trusted channel.
    #[serde(default)]
    pub trust: TrustConfig,

    /// The egress of the remote proxy.
    #[serde(default)]
    pub proxy: ProxyConfig,

    /// Resource limits for external artifact migrations.
    #[serde(default)]
    pub migration_import: MigrationImportConfig,

    /// The mirror of an upstream MCP registry (HSP-380).
    ///
    /// Absent: the deployment does not mirror any registry, and the
    /// surface of the mirror says so instead of pretending that it did.
    #[serde(default)]
    pub mcp: McpConfig,

    /// The keys that sign the short-lived URLs of the provider mirror.
    #[serde(default)]
    pub signing: SigningConfig,

    /// The per-account quotas: what one account may store and how much
    /// it may do at once.
    #[serde(default)]
    pub quota: QuotaConfig,

    /// Memory and concurrency budgets for npm and PyPI package uploads (HSP-338).
    #[serde(default)]
    pub upload_budget: UploadBudgetConfig,

    /// The real resources the replica runs in (HSP-403): the claim the
    /// joint budget is checked against, with the declared uncovered
    /// margin. Absent is a deployment that made no container claim.
    #[serde(default)]
    pub resources: Option<ResourcesConfig>,

    /// The public address of the deployment: the URL the clients are
    /// told about, and the proxies whose forwarded headers are believed.
    #[serde(default)]
    pub public_url: PublicUrlConfig,

    /// The packslip profile: the signed releases Hodei publishes and the
    /// approvals it signs.
    #[serde(default)]
    pub packslip: PackslipConfig,

    /// The authority of the graph: the Dgraph deployment this service
    /// reads and writes. It is the single authority of the metadata and it
    /// is required: a configuration that does not declare it is refused
    /// with [`GRAPH_PROFILE_REQUIRED`], and a profile that cannot be
    /// validated against the server stops the boot instead of degrading
    /// (HSP-209, HSP-314 F4).
    #[serde(default)]
    pub graph: Option<hodei_graph_client::GraphClientConfig>,

    /// Database configuration
    pub database: DatabaseConfig,

    /// Schema configuration
    pub schema: SchemaConfig,

    /// Logging configuration
    pub logging: LoggingConfig,

    /// The Kubernetes deployment collector (HSP-475). Off by default;
    /// an unknown field or an incoherent value stops the boot.
    #[serde(default)]
    pub deployments: DeploymentsConfig,
}

/// Server configuration
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ServerConfig {
    /// Host to bind to (default: 0.0.0.0)
    pub host: String,

    /// Port to bind to (default: 3000)
    pub port: u16,

    /// Request timeout in seconds (default: 30)
    pub request_timeout_secs: u64,

    /// Maximum request body size in bytes (default: 10MB)
    pub max_body_size: usize,
}

/// The web console of the deployment.
///
/// The console is the build of static files that the browser loads. This
/// service serves it from its own origin, so the console and the API
/// answer under the same name and the browser talks to one of them.
///
/// The configuration of the console is decided at runtime, never at build
/// time: `api_base_url` is written into the document that the browser
/// loads, and the build itself carries no address of any API. A console
/// built once is therefore valid for every deployment that serves it.
///
/// Nothing in this section is a secret. What the browser reads is public
/// by definition: it is the address of the API it has to reach and the
/// version of the service that answers.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ConsoleConfig {
    /// The directory that holds the built console.
    ///
    /// Empty (the default): the deployment serves no console and the paths
    /// that belong to no surface answer 404. A directory that is declared
    /// and does not exist stops the boot: a deployment that asks for the
    /// console and does not get it is worse than a deployment that says
    /// it has none.
    #[serde(default)]
    pub root: String,

    /// The address of the API that the console calls.
    ///
    /// Either a path of the same origin (`/api/v1`) or an absolute URL
    /// (`https://artifacts.example.com/api/v1`) for a console that is
    /// published somewhere else. The default is the versioned surface of
    /// the same origin.
    #[serde(default = "default_console_api_base_url")]
    pub api_base_url: String,

    /// The prefix the console is served under.
    ///
    /// `/` (the default) serves the console at the root of the origin.
    /// Any other prefix serves it under that prefix, and the paths of the
    /// API keep their own names.
    #[serde(default = "default_console_base_path")]
    pub base_path: String,
}

/// The API the console calls when the deployment does not say otherwise.
fn default_console_api_base_url() -> String {
    "/api/v1".to_string()
}

/// The prefix the console is served under when the deployment does not say
/// otherwise.
fn default_console_base_path() -> String {
    "/".to_string()
}

/// Security configuration
///
/// The administrative API is closed by default. `admin_api_enabled` only
/// opens it when the application state has both an authenticator and an
/// authorizer; every request then needs a bearer credential and a Cedar
/// permit.
#[derive(Clone, Serialize, Deserialize)]
pub struct SecurityConfig {
    /// Whether the `/api/v1` administrative surface is reachable.
    ///
    /// Default: `false`. When false every administrative route is answered
    /// with `403 Forbidden` before any handler runs. The repository routes have
    /// their own credential gate. CORS preflight is answered by the outer CORS
    /// layer and never reaches a handler; unknown routes remain `404`.
    #[serde(default)]
    pub admin_api_enabled: bool,

    /// Whether the raw content surface is reachable.
    ///
    /// Default: `false`. The surface is closed by default for the same
    /// reason the administrative one is: the Cedar bundle has to declare
    /// the `UploadAsset` and `DownloadAsset` actions, and a bundle that
    /// does not declare them cannot grant them. Turning this on without a
    /// bundle that declares them is a deployment that says "yes" to
    /// nothing.
    #[serde(default)]
    pub raw_api_enabled: bool,
    /// Whether the OCI distribution pull surface (`/v2`) is served.
    ///
    /// Same shape as `raw_api_enabled`: the surface has its own credential
    /// and authorization gate, and the default denies before any handler
    /// runs.
    #[serde(default)]
    pub oci_api_enabled: bool,

    /// Whether the investigation surface (`/api/v1/investigations`) is served.
    ///
    /// Same shape as `raw_api_enabled`: the surface asks for its own Cedar
    /// action, and a bundle that does not declare it cannot grant it. The
    /// default denies before any handler runs, and turning this on without
    /// a bundle that declares the action is a deployment that says "yes" to
    /// nothing.
    #[serde(default)]
    pub investigation_api_enabled: bool,

    /// How long an upload session lives without being touched, in seconds.
    ///
    /// The protocol of push is by chunks, and a session that nobody
    /// finishes is a session that holds a staging file on disk. The
    /// session is *forgettable*: after this time it is not there, and the
    /// client gets an explicit error instead of a upload that never ends.
    #[serde(default = "default_oci_upload_ttl_secs")]
    pub oci_upload_ttl_secs: u64,

    /// How many upload sessions can be alive at the same time.
    ///
    /// A cap, and not a queue: a client that opens sessions and abandons
    /// them cannot fill the registry.
    #[serde(default = "default_oci_max_concurrent_uploads")]
    pub oci_max_concurrent_uploads: usize,

    /// Browser origins allowed by CORS.
    ///
    /// Default: empty, which means no cross-origin access. Wildcards are
    /// rejected so the permissive policy cannot be reintroduced by
    /// configuration.
    #[serde(default)]
    pub cors_allowed_origins: Vec<String>,

    /// HS256 secret (at least 32 bytes) or a JWKS file for production JWTs (exactly one).
    #[serde(default, skip_serializing)]
    pub auth_jwt_secret: Option<String>,
    /// Local JWKS used for asymmetric tokens (RS256/384/512, ES256/384, PS256/384/512). Never logged or serialized.
    #[serde(default, skip_serializing)]
    pub auth_jwks_path: Option<String>,
    /// Explicit opt-in allowing a JWT without a `kid` header to verify against a
    /// single-key JWKS. Default: `false` (fail-closed). Unknown `kid` values are
    /// always rejected regardless of this setting.
    #[serde(default)]
    pub auth_jwks_allow_single_key_without_kid: bool,
    /// Expected JWT issuer.
    #[serde(default)]
    pub auth_issuer: Option<String>,
    /// Expected JWT audience.
    #[serde(default)]
    pub auth_audience: Option<String>,
    /// Cedar policy bundle for production authorization.
    #[serde(default)]
    pub authorization_policy_path: Option<String>,
    /// Cedar schema used to validate the policy bundle.
    #[serde(default)]
    pub authorization_schema_path: Option<String>,
    /// Secret (at least 32 bytes) from which the key that signs the short
    /// credentials of the trusted publishers (HSP-152) is derived. Without
    /// it the OIDC exchange is not mounted. Distinct from `auth_jwt_secret`
    /// on purpose: a user token can never be a publisher credential.
    #[serde(default, skip_serializing)]
    pub publisher_credential_secret: Option<String>,
    /// Authorization execution mode: `embedded` (default, in-process
    /// evaluation over the local bundle) or `grpc` (remote service).
    /// `snapshot` is not supported by this binary and is refused.
    /// Mapped to the `hodei-authz` `SecurityConfig` startup gate in
    /// `effective_authorization::profile_gate`.
    #[serde(default)]
    pub authorization_execution: Option<String>,
    /// Remote authorization service endpoint (required in `grpc` mode,
    /// forbidden in `embedded` mode). Never the graph endpoint.
    #[serde(default)]
    pub authorization_endpoint: Option<String>,
    /// Remote authorization policy store reference (required in `grpc`
    /// mode). It names the store the caller is authorized for; it is
    /// checked against the caller credential, never trusted because it
    /// appears in configuration alone.
    #[serde(default)]
    pub authorization_policy_store_ref: Option<String>,
    /// Deadline for one remote decision, in milliseconds. Required to
    /// be positive when declared; the chart declares 200 by default.
    #[serde(default)]
    pub authorization_deadline_ms: Option<u64>,
    /// Workload transport identity for the remote authorization service
    /// (required in `grpc` mode). It authenticates the caller to HVP and
    /// never the subject. Secret by reference only; never logged.
    #[serde(default, skip_serializing)]
    pub authorization_transport_identity: Option<String>,
    /// Browser human-login provider (HSP-570): `oidc` is the only
    /// supported value, meaning authorization-code + PKCE against the
    /// declared issuer. The declaration shape (all-or-none, exactly one
    /// key source, rotation agreement) is validated here; the provider
    /// invariants and URL discipline are `hodei-authn`'s, enforced by
    /// `ProviderConfig::validate` when `crate::login` wires the
    /// declaration at startup. Declaring it mounts the login routes;
    /// it is never a silent bearer-only fallback. Distinct from the
    /// resource-server bundle above (`auth_*`): a login id-token's
    /// audience is the client id.
    #[serde(default)]
    pub authentication_provider: Option<String>,
    /// Exact OIDC issuer for the browser login flow.
    #[serde(default)]
    pub authentication_issuer: Option<String>,
    /// OAuth client id of the login flow.
    #[serde(default)]
    pub authentication_client_id: Option<String>,
    /// Exact callback URI registered with the provider.
    #[serde(default)]
    pub authentication_redirect_uri: Option<String>,
    /// Login verification key source: `remote-jwks`, `local-jwks-file`
    /// or `hs256`. Exactly one source may be declared.
    #[serde(default)]
    pub authentication_key_source: Option<String>,
    /// JWKS URI for `remote-jwks` (rotation reloads by cache refresh).
    #[serde(default)]
    pub authentication_jwks_url: Option<String>,
    /// JWKS file path for `local-jwks-file` (rotation by restart).
    #[serde(default)]
    pub authentication_jwks_path: Option<String>,
    /// Declared rotation semantics: `reload` (remote JWKS only) or
    /// `restart` (local file / HS256). Must agree with the key source.
    #[serde(default)]
    pub authentication_rotation: Option<String>,
    /// Confidential-client secret, materialized from a Secret
    /// reference by the chart/host. Absent means a public PKCE client.
    /// Never logged or serialized.
    #[serde(default, skip_serializing)]
    pub authentication_client_secret: Option<String>,
    /// HS256 signing secret for the `hs256` key source only, from a
    /// Secret reference. Never logged or serialized.
    #[serde(default, skip_serializing)]
    pub authentication_hs256_secret: Option<String>,

    /// Whether IAM administration (HSP-572) is served: identities,
    /// `(issuer, subject)` links, groups, memberships and
    /// assignments through the gate, and the login link authority
    /// behind them. Default `false`: no `/iam-admin/*` route is
    /// mounted and browser login resolves no link (fail closed).
    /// Enabling it requires the authorization bundle to declare
    /// the `Iam` actions the service decides with (checked at
    /// startup), and the first administrator to arrive by the
    /// audited bootstrap declaration below — never by an endpoint.
    #[serde(default)]
    pub iam_admin_enabled: bool,
    /// Bootstrap administrator subject HRN (IAM User/ServiceAccount
    /// in the deployment account). All-or-none with the two fields
    /// below, and only meaningful with `iam_admin_enabled`.
    #[serde(default)]
    pub iam_bootstrap_admin_subject: Option<String>,
    /// Bootstrap administrator's verified external issuer.
    #[serde(default)]
    pub iam_bootstrap_admin_issuer: Option<String>,
    /// Bootstrap administrator's external subject at that issuer.
    #[serde(default)]
    pub iam_bootstrap_admin_external_subject: Option<String>,
}

/// The default value of the security configuration.
///
/// Everything closed and without credentials: a deployment that says nothing
/// does not say yes to anything. And the OCI surface limits have their
/// values, because a limit that is zero is not a limit: it is a
/// surface that does not work.
impl Default for SecurityConfig {
    fn default() -> Self {
        Self {
            admin_api_enabled: false,
            raw_api_enabled: false,
            oci_api_enabled: false,
            investigation_api_enabled: false,
            oci_upload_ttl_secs: default_oci_upload_ttl_secs(),
            oci_max_concurrent_uploads: default_oci_max_concurrent_uploads(),
            cors_allowed_origins: Vec::new(),
            auth_jwt_secret: None,
            auth_jwks_path: None,
            auth_jwks_allow_single_key_without_kid: false,
            auth_issuer: None,
            auth_audience: None,
            authorization_policy_path: None,
            authorization_schema_path: None,
            publisher_credential_secret: None,
            authorization_execution: None,
            authorization_endpoint: None,
            authorization_policy_store_ref: None,
            authorization_deadline_ms: None,
            authorization_transport_identity: None,
            authentication_provider: None,
            authentication_issuer: None,
            authentication_client_id: None,
            authentication_redirect_uri: None,
            authentication_key_source: None,
            authentication_jwks_url: None,
            authentication_jwks_path: None,
            authentication_rotation: None,
            authentication_client_secret: None,
            authentication_hs256_secret: None,
            iam_admin_enabled: false,
            iam_bootstrap_admin_subject: None,
            iam_bootstrap_admin_issuer: None,
            iam_bootstrap_admin_external_subject: None,
        }
    }
}

impl std::fmt::Debug for SecurityConfig {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("SecurityConfig")
            .field("admin_api_enabled", &self.admin_api_enabled)
            .field("cors_allowed_origins", &self.cors_allowed_origins)
            .field(
                "auth_jwt_secret",
                &self.auth_jwt_secret.as_ref().map(|_| "<redacted>"),
            )
            .field("auth_jwks_path", &self.auth_jwks_path)
            .field(
                "auth_jwks_allow_single_key_without_kid",
                &self.auth_jwks_allow_single_key_without_kid,
            )
            .field("auth_issuer", &self.auth_issuer)
            .field("auth_audience", &self.auth_audience)
            .field("authorization_policy_path", &self.authorization_policy_path)
            .field("authorization_schema_path", &self.authorization_schema_path)
            .field(
                "publisher_credential_secret",
                &self
                    .publisher_credential_secret
                    .as_ref()
                    .map(|_| "<redacted>"),
            )
            .field("authentication_provider", &self.authentication_provider)
            .field("authentication_issuer", &self.authentication_issuer)
            .field("authentication_client_id", &self.authentication_client_id)
            .field(
                "authentication_redirect_uri",
                &self.authentication_redirect_uri,
            )
            .field("authentication_key_source", &self.authentication_key_source)
            .field("authentication_jwks_url", &self.authentication_jwks_url)
            .field("authentication_jwks_path", &self.authentication_jwks_path)
            .field("authentication_rotation", &self.authentication_rotation)
            .field(
                "authentication_client_secret",
                &self
                    .authentication_client_secret
                    .as_ref()
                    .map(|_| "<redacted>"),
            )
            .field(
                "authentication_hs256_secret",
                &self
                    .authentication_hs256_secret
                    .as_ref()
                    .map(|_| "<redacted>"),
            )
            .field("iam_admin_enabled", &self.iam_admin_enabled)
            .field(
                "iam_bootstrap_admin_subject",
                &self.iam_bootstrap_admin_subject,
            )
            .field(
                "iam_bootstrap_admin_issuer",
                &self.iam_bootstrap_admin_issuer,
            )
            .field(
                "iam_bootstrap_admin_external_subject",
                &self.iam_bootstrap_admin_external_subject,
            )
            .finish()
    }
}

impl SecurityConfig {
    /// Validate only the production auth/authorization bundle.
    pub fn validate_production_auth(&self) -> Result<(), ConfigError> {
        let auth_any = self.auth_jwt_secret.is_some()
            || self.auth_jwks_path.is_some()
            || self.auth_issuer.is_some()
            || self.auth_audience.is_some()
            || self.authorization_policy_path.is_some()
            || self.authorization_schema_path.is_some();
        if auth_any {
            if self.auth_jwt_secret.is_some() == self.auth_jwks_path.is_some() {
                return Err(ConfigError::Message(
                    "Production security requires exactly one of auth_jwt_secret or auth_jwks_path. Set exactly one of HODEI_SECURITY__AUTH_JWT_SECRET or HODEI_SECURITY__AUTH_JWKS_PATH (or the keys in [security] of config/default.toml) and unset the other"
                        .to_string(),
                ));
            }
            if self.auth_issuer.is_none()
                || self.auth_audience.is_none()
                || self.authorization_policy_path.is_none()
                || self.authorization_schema_path.is_none()
            {
                return Err(ConfigError::Message(
                    "Production security requires auth_issuer, auth_audience, authorization_policy_path and authorization_schema_path together. Set HODEI_SECURITY__AUTH_ISSUER, HODEI_SECURITY__AUTH_AUDIENCE, HODEI_SECURITY__AUTHORIZATION_POLICY_PATH and HODEI_SECURITY__AUTHORIZATION_SCHEMA_PATH, or remove every auth key to run without production auth".to_string(),
                ));
            }
        }
        if self.auth_issuer.as_deref().is_some_and(str::is_empty)
            || self.auth_audience.as_deref().is_some_and(str::is_empty)
            || self
                .auth_jwt_secret
                .as_deref()
                .is_some_and(|secret| secret.trim().is_empty())
            || self.auth_jwks_path.as_deref().is_some_and(str::is_empty)
        {
            return Err(ConfigError::Message(
                "Production auth issuer, audience, JWT secret and JWKS path cannot be empty. Give HODEI_SECURITY__AUTH_ISSUER, HODEI_SECURITY__AUTH_AUDIENCE, HODEI_SECURITY__AUTH_JWT_SECRET and HODEI_SECURITY__AUTH_JWKS_PATH a value, or unset the ones you do not use"
                    .to_string(),
            ));
        }
        if let Some(secret) = self.auth_jwt_secret.as_deref()
            && secret.len() < crate::auth::MIN_HS256_SECRET_BYTES
        {
            return Err(ConfigError::Message(format!(
                "Production auth JWT secret must be at least {} bytes for HS256 (got {} bytes). Set HODEI_SECURITY__AUTH_JWT_SECRET to a high-entropy secret of at least {} bytes (for example `openssl rand -hex 32`), or switch to HODEI_SECURITY__AUTH_JWKS_PATH",
                crate::auth::MIN_HS256_SECRET_BYTES,
                secret.len(),
                crate::auth::MIN_HS256_SECRET_BYTES,
            )));
        }
        self.validate_authentication_login()?;
        self.validate_iam_admin()
    }

    /// Validate the IAM administration declaration (HSP-572). The
    /// bootstrap trio is all-or-none and requires the surface to be
    /// enabled: a partial bootstrap or a bootstrap for a closed
    /// surface is a startup error naming the exact cause, never a
    /// silently open administration.
    ///
    /// Decision (HSP-572 corrective): `iam_admin_enabled` without
    /// the bootstrap trio is also rejected at startup. Enabling the
    /// surface without declaring the first administrator would wire
    /// an authority nobody can use (no identity holds an `Iam`
    /// permit) while capabilities announce `iam_admin` available —
    /// an announced dead surface. Rejecting the declaration is
    /// safer than mounting it: declare the audited bootstrap trio
    /// or disable IAM administration.
    pub fn validate_iam_admin(&self) -> Result<(), ConfigError> {
        fn present(value: &Option<String>) -> bool {
            value.as_deref().is_some_and(|v| !v.trim().is_empty())
        }
        let declared = [
            ("iam_bootstrap_admin_subject", &self.iam_bootstrap_admin_subject),
            ("iam_bootstrap_admin_issuer", &self.iam_bootstrap_admin_issuer),
            (
                "iam_bootstrap_admin_external_subject",
                &self.iam_bootstrap_admin_external_subject,
            ),
        ];
        let missing: Vec<&str> = declared
            .iter()
            .filter(|(_, value)| !present(value))
            .map(|(name, _)| *name)
            .collect();
        let any = missing.len() != declared.len();
        if any && !missing.is_empty() {
            return Err(ConfigError::Message(format!(
                "IAM bootstrap (security.iam_bootstrap_admin_*): the subject, issuer and external subject are required together. Missing: {}. Set all three (or the keys in [security] of config/default.toml), or remove every iam_bootstrap_admin_* key",
                missing.join(", ")
            )));
        }
        if any && !self.iam_admin_enabled {
            return Err(ConfigError::Message(
                "IAM bootstrap declared but security.iam_admin_enabled is false: enable IAM administration or remove the iam_bootstrap_admin_* keys".to_string(),
            ));
        }
        if self.iam_admin_enabled && !missing.is_empty() {
            return Err(ConfigError::Message(format!(
                "security.iam_admin_enabled is true but the IAM bootstrap administrator is not declared (missing: {}). An enabled IAM surface without its first administrator is dead on arrival: declare the audited bootstrap trio (iam_bootstrap_admin_subject, iam_bootstrap_admin_issuer, iam_bootstrap_admin_external_subject), or set security.iam_admin_enabled to false",
                missing.join(", ")
            )));
        }
        Ok(())
    }

    /// Validate a declared browser human-login bundle (HSP-570). Any
    /// `authentication_*` field present opens the declaration, and a
    /// partial one is a startup error naming the missing variables —
    /// never a silent degradation to bearer-only auth. The key source
    /// and rotation must agree: remote JWKS reloads by cache refresh;
    /// a local JWKS file or HS256 secret rotates only by restart.
    /// Secrets arrive by reference (chart/host materialization); this
    /// validator never echoes their values. URL discipline (https,
    /// loopback-only http, no fragment/userinfo, no `?` in the issuer)
    /// is not mirrored here: `hodei-authn`'s `ProviderConfig::validate`
    /// is the authority, applied by `crate::login` at wiring time.
    pub fn validate_authentication_login(&self) -> Result<(), ConfigError> {
        let any = self.authentication_provider.is_some()
            || self.authentication_issuer.is_some()
            || self.authentication_client_id.is_some()
            || self.authentication_redirect_uri.is_some()
            || self.authentication_key_source.is_some()
            || self.authentication_jwks_url.is_some()
            || self.authentication_jwks_path.is_some()
            || self.authentication_rotation.is_some()
            || self.authentication_client_secret.is_some()
            || self.authentication_hs256_secret.is_some();
        if !any {
            return Ok(());
        }
        let message = |text: String| Err(ConfigError::Message(text));
        let present =
            |value: &Option<String>| value.as_deref().is_some_and(|v| !v.trim().is_empty());
        if self.authentication_provider.as_deref() != Some("oidc") {
            return message(
                "Browser login requires HODEI_SECURITY__AUTHENTICATION_PROVIDER=oidc (the only supported value). Set it, or remove every authentication_* key to run without browser login"
                    .to_string(),
            );
        }
        let mut missing: Vec<&str> = Vec::new();
        if !present(&self.authentication_issuer) {
            missing.push("HODEI_SECURITY__AUTHENTICATION_ISSUER");
        }
        if !present(&self.authentication_client_id) {
            missing.push("HODEI_SECURITY__AUTHENTICATION_CLIENT_ID");
        }
        if !present(&self.authentication_redirect_uri) {
            missing.push("HODEI_SECURITY__AUTHENTICATION_REDIRECT_URI");
        }
        if !present(&self.authentication_key_source) {
            missing.push("HODEI_SECURITY__AUTHENTICATION_KEY_SOURCE");
        }
        if !present(&self.authentication_rotation) {
            missing.push("HODEI_SECURITY__AUTHENTICATION_ROTATION");
        }
        if !missing.is_empty() {
            return message(format!(
                "Browser login (oidc) requires issuer, client id, redirect URI, key source and rotation together. Missing: {}. Set them (or the keys in [security] of config/default.toml), or remove every authentication_* key",
                missing.join(", ")
            ));
        }
        if self
            .authentication_client_secret
            .as_deref()
            .is_some_and(|secret| secret.trim().is_empty())
        {
            return message(
                "HODEI_SECURITY__AUTHENTICATION_CLIENT_SECRET cannot be empty when declared. Supply it from the declared Secret reference, or unset it for a public PKCE client"
                    .to_string(),
            );
        }
        match self.authentication_key_source.as_deref() {
            Some("remote-jwks") => {
                if !present(&self.authentication_jwks_url) {
                    return message(
                        "remote-jwks login requires HODEI_SECURITY__AUTHENTICATION_JWKS_URL. Set it, or switch HODEI_SECURITY__AUTHENTICATION_KEY_SOURCE"
                            .to_string(),
                    );
                }
                if self.authentication_jwks_path.is_some()
                    || self.authentication_hs256_secret.is_some()
                {
                    return message(
                        "remote-jwks login forbids HODEI_SECURITY__AUTHENTICATION_JWKS_PATH and HODEI_SECURITY__AUTHENTICATION_HS256_SECRET: exactly one key source may be declared. Unset the others"
                            .to_string(),
                    );
                }
                if self.authentication_rotation.as_deref() != Some("reload") {
                    return message(
                        "remote-jwks rotation is a cache reload: set HODEI_SECURITY__AUTHENTICATION_ROTATION=reload (no restart)"
                            .to_string(),
                    );
                }
            }
            Some("local-jwks-file") => {
                if !present(&self.authentication_jwks_path) {
                    return message(
                        "local-jwks-file login requires HODEI_SECURITY__AUTHENTICATION_JWKS_PATH. Set it, or switch HODEI_SECURITY__AUTHENTICATION_KEY_SOURCE"
                            .to_string(),
                    );
                }
                if self.authentication_jwks_url.is_some()
                    || self.authentication_hs256_secret.is_some()
                {
                    return message(
                        "local-jwks-file login forbids HODEI_SECURITY__AUTHENTICATION_JWKS_URL and HODEI_SECURITY__AUTHENTICATION_HS256_SECRET: exactly one key source may be declared. Unset the others"
                            .to_string(),
                    );
                }
                if self.authentication_rotation.as_deref() != Some("restart") {
                    return message(
                        "a startup-supplied JWKS file rotates only by restart: set HODEI_SECURITY__AUTHENTICATION_ROTATION=restart"
                            .to_string(),
                    );
                }
            }
            Some("hs256") => {
                let Some(secret) = self.authentication_hs256_secret.as_deref() else {
                    return message(
                        "hs256 login requires HODEI_SECURITY__AUTHENTICATION_HS256_SECRET supplied from a Secret reference. Set it, or switch HODEI_SECURITY__AUTHENTICATION_KEY_SOURCE"
                            .to_string(),
                    );
                };
                if secret.len() < hodei_authn::MIN_HS256_SECRET_BYTES {
                    return message(format!(
                        "HODEI_SECURITY__AUTHENTICATION_HS256_SECRET must be at least {} bytes for HS256 (got {} bytes)",
                        hodei_authn::MIN_HS256_SECRET_BYTES,
                        secret.len()
                    ));
                }
                if self.authentication_jwks_url.is_some() || self.authentication_jwks_path.is_some()
                {
                    return message(
                        "hs256 login forbids HODEI_SECURITY__AUTHENTICATION_JWKS_URL and HODEI_SECURITY__AUTHENTICATION_JWKS_PATH: exactly one key source may be declared. Unset the others"
                            .to_string(),
                    );
                }
                if self.authentication_rotation.as_deref() != Some("restart") {
                    return message(
                        "an HS256 secret rotates only by restart: set HODEI_SECURITY__AUTHENTICATION_ROTATION=restart"
                            .to_string(),
                    );
                }
            }
            other => {
                return message(format!(
                    "unsupported authentication key source {other:?}: declare remote-jwks, local-jwks-file or hs256 in HODEI_SECURITY__AUTHENTICATION_KEY_SOURCE"
                ));
            }
        }
        Ok(())
    }

    /// Validate the authorization execution profile: the same invariants
    /// the chart renders and the startup gate enforces. `embedded` needs
    /// no remote fields and forbids them; `grpc` requires endpoint and
    /// policy store reference; `snapshot` is unsupported, not a mode.
    pub fn validate_authorization_profile(&self) -> Result<(), ConfigError> {
        let mode = self
            .authorization_execution
            .as_deref()
            .unwrap_or("embedded");
        match mode {
            "embedded" => {
                if self.authorization_endpoint.is_some()
                    || self.authorization_policy_store_ref.is_some()
                    || self.authorization_transport_identity.is_some()
                {
                    return Err(ConfigError::Message(
                        "embedded authorization forbids a remote endpoint/policy store reference. Remove HODEI_SECURITY__AUTHORIZATION_ENDPOINT and HODEI_SECURITY__AUTHORIZATION_POLICY_STORE_REF, or set HODEI_SECURITY__AUTHORIZATION_EXECUTION=grpc".to_string(),
                    ));
                }
            }
            "grpc" => {
                if self
                    .authorization_endpoint
                    .as_deref()
                    .is_none_or(|value| value.trim().is_empty())
                {
                    return Err(ConfigError::Message(
                        "grpc authorization requires an endpoint. Set HODEI_SECURITY__AUTHORIZATION_ENDPOINT to the HVP service address (never the graph endpoint)".to_string(),
                    ));
                }
                if self
                    .authorization_policy_store_ref
                    .as_deref()
                    .is_none_or(|value| value.trim().is_empty())
                {
                    return Err(ConfigError::Message(
                        "grpc authorization requires a policy store reference. Set HODEI_SECURITY__AUTHORIZATION_POLICY_STORE_REF".to_string(),
                    ));
                }
                if self
                    .authorization_transport_identity
                    .as_deref()
                    .is_none_or(|value| value.trim().is_empty())
                {
                    return Err(ConfigError::Message(
                        "grpc authorization requires a workload transport identity. Set HODEI_SECURITY__AUTHORIZATION_TRANSPORT_IDENTITY from the declared Secret reference".to_string(),
                    ));
                }
            }
            other => {
                return Err(ConfigError::Message(format!(
                    "unsupported authorization execution mode {other:?}: declare embedded or grpc (snapshot local projection is not supported by this binary)"
                )));
            }
        }
        if self.authorization_deadline_ms == Some(0) {
            return Err(ConfigError::Message(
                "authorization deadline must be positive when declared. Set HODEI_SECURITY__AUTHORIZATION_DEADLINE_MS to a value above zero".to_string(),
            ));
        }
        Ok(())
    }

    /// Validate the full security configuration.
    pub fn validate(&self) -> Result<(), ConfigError> {
        self.validate_authorization_profile()?;
        self.validate_production_auth()?;
        for origin in &self.cors_allowed_origins {
            if origin.trim().is_empty() {
                return Err(ConfigError::Message(
                    "CORS origin cannot be empty. Set HODEI_SECURITY__CORS_ALLOWED_ORIGINS or remove the entry".to_string(),
                ));
            }
            if origin.trim() == "*" {
                return Err(ConfigError::Message(
                    "CORS wildcard is not allowed. List explicit origins instead of '*'"
                        .to_string(),
                ));
            }
            if origin != &origin.to_ascii_lowercase() {
                return Err(ConfigError::Message(format!(
                    "Invalid CORS origin '{}'. Use lowercase scheme and host",
                    origin
                )));
            }
            if origin.contains('#') {
                return Err(ConfigError::Message(format!(
                    "Invalid CORS origin '{}'. Origins cannot contain a fragment",
                    origin
                )));
            }
            let uri: axum::http::Uri = origin.parse().map_err(|_| {
                ConfigError::Message(format!(
                    "Invalid CORS origin '{}'. Use a valid origin such as https://app.example",
                    origin
                ))
            })?;
            let default_port = match uri.scheme_str() {
                Some("http") => uri.port_u16() == Some(80),
                Some("https") => uri.port_u16() == Some(443),
                _ => false,
            };
            let non_canonical_port = uri.authority().is_some_and(|authority| {
                authority
                    .as_str()
                    .rsplit_once(':')
                    .is_some_and(|(_, port)| port.len() > 1 && port.starts_with('0'))
            });
            let valid_authority = uri
                .authority()
                .is_some_and(|authority| !authority.as_str().contains('@'))
                && uri.host().is_some_and(|host| !host.contains('*'))
                && matches!(uri.scheme_str(), Some("http" | "https"))
                && (uri.path().is_empty() || uri.path() == "/")
                && uri.query().is_none()
                && !default_port
                && !non_canonical_port;
            if !valid_authority {
                return Err(ConfigError::Message(format!(
                    "Invalid CORS origin '{}'. Use scheme and authority only, such as https://app.example",
                    origin
                )));
            }
            HeaderValue::from_str(origin).map_err(|_| {
                ConfigError::Message(format!(
                    "Invalid CORS origin '{}'. Use a valid origin such as https://app.example",
                    origin
                ))
            })?;
        }
        Ok(())
    }
}

/// Database configuration: the declaration of the metadata backend.
///
/// There is a single backend, the graph (`"dgraph"`), and the declaration
/// stays in the file so an operator reads which authority a profile uses.
/// Any other value is refused by name at validation.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DatabaseConfig {
    /// Database type (only "dgraph" supported)
    pub db_type: String,
}

/// Schema configuration
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SchemaConfig {
    /// Whether to register IAM schema on startup (default: false)
    pub register_iam_on_startup: bool,

    /// Specific schema version to use (optional)
    pub version: Option<String>,

    /// Whether to validate schemas after building (default: true)
    pub validate: bool,

    /// Schema storage type (default: "dgraph")
    pub storage_type: String,
}

/// Logging configuration
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LoggingConfig {
    /// Log level (default: "info")
    /// Valid values: "trace", "debug", "info", "warn", "error"
    pub level: String,

    /// Log format (default: "pretty")
    /// Valid values: "pretty", "json", "compact"
    pub format: String,

    /// Whether to include timestamps (default: true)
    pub include_timestamps: bool,

    /// Whether to include file/line information (default: false)
    pub include_location: bool,
}

// Default derived for AppConfig

impl Default for ServerConfig {
    fn default() -> Self {
        Self {
            host: "0.0.0.0".to_string(),
            port: 3000,
            request_timeout_secs: 30,
            max_body_size: 10 * 1024 * 1024, // 10MB
        }
    }
}

impl Default for DatabaseConfig {
    fn default() -> Self {
        Self {
            db_type: "dgraph".to_string(),
        }
    }
}

impl Default for ConsoleConfig {
    fn default() -> Self {
        Self {
            root: String::new(),
            api_base_url: default_console_api_base_url(),
            base_path: default_console_base_path(),
        }
    }
}

impl Default for SchemaConfig {
    fn default() -> Self {
        Self {
            register_iam_on_startup: false,
            version: None,
            validate: true,
            storage_type: "dgraph".to_string(),
        }
    }
}

impl Default for LoggingConfig {
    fn default() -> Self {
        Self {
            level: "info".to_string(),
            format: "pretty".to_string(),
            include_timestamps: true,
            include_location: false,
        }
    }
}

impl AppConfig {
    /// Load configuration from multiple sources with hierarchical precedence
    ///
    /// Sources (in order of precedence, highest first):
    /// 1. Environment variables (HODEI_ prefix)
    /// 2. config/local.toml
    /// 3. config/{RUN_MODE}.toml
    /// 4. config/default.toml
    /// 5. Hardcoded defaults
    ///
    /// # Returns
    ///
    /// A validated AppConfig instance or a ConfigError with clear messages
    pub fn new() -> Result<Self, ConfigError> {
        build_config(environment_source())
    }

    /// Validate the entire configuration
    ///
    /// # Returns
    ///
    /// Ok(()) if configuration is valid, ConfigError with clear message if invalid
    pub fn validate(&self) -> Result<(), ConfigError> {
        self.server.validate()?;
        self.console.validate()?;
        self.security.validate()?;
        // The graph is the only authority of the metadata: a configuration
        // that does not declare it is refused with the way out (HSP-209,
        // HSP-314 F4).
        let graph = self
            .graph
            .as_ref()
            .ok_or_else(|| ConfigError::Message(GRAPH_PROFILE_REQUIRED.to_string()))?;
        self.database.validate()?;
        graph
            .validate()
            .map_err(|error| ConfigError::Message(error.to_string()))?;
        self.logging.validate()?;
        self.content.validate()?;
        if let Some(tiering) = &self.tiering {
            tiering.validate().map_err(ConfigError::Message)?;
        }
        self.investigation.validate()?;
        self.migration_import.validate()?;
        self.quota.validate()?;
        self.upload_budget.validate(self.server.max_body_size)?;
        self.validate_data_plane()?;
        self.public_url.validate()?;
        self.signing.validate()?;
        self.trust.validate()?;
        self.mcp.validate()?;
        self.deployments.validate()?;
        Ok(())
    }

    /// The joint data plane checked ACROSS tables (HSP-403): the multipart
    /// class must fit at least one full write session of the declared S3
    /// backend (the parts pending and the one being built), and the joint
    /// budget plus the DECLARED uncovered margin must fit the memory the
    /// container claims in `[resources.limits]`.
    fn validate_data_plane(&self) -> Result<(), ConfigError> {
        let joint = self.upload_budget.the_joint_limits()?;
        if self.content.backend == ContentBackend::S3
            && let Some(table) = &self.content.s3
        {
            let part_size = table.part_size.unwrap_or(8 * 1024 * 1024);
            let inflight = table.max_inflight_parts.unwrap_or(4) as u64;
            // The parts pending and the one being built: inflight + 1
            // parts of the part size, per session.
            let one_session = part_size.saturating_mul(inflight.saturating_add(1));
            let class_bytes = joint.max_multipart_bytes as u64;
            if class_bytes < one_session {
                return Err(ConfigError::Message(format!(
                    "Invalid upload_budget configuration: max_multipart_bytes ({}) cannot hold one session of parts of the declared S3 backend (part_size {part_size} x {} parts in flight plus the one being built = {one_session} bytes). Raise max_multipart_bytes, lower part_size or max_inflight_parts",
                    joint.max_multipart_bytes, inflight
                )));
            }
        }
        if let Some(memory_bytes) = self
            .resources
            .as_ref()
            .and_then(|resources| resources.limits.memory_bytes)
        {
            let need = self
                .upload_budget
                .max_in_flight_bytes
                .saturating_add(crate::upload_budget::THE_DECLARED_UNBUDGETED_MARGIN_BYTES);
            if need as u64 > memory_bytes {
                return Err(ConfigError::Message(format!(
                    "Invalid upload_budget configuration: the joint budget ({}) plus the declared uncovered margin ({}) needs {} bytes and [resources.limits] memory_bytes declares {}: a budget that eats the whole container starves everything the budget cannot name. Lower max_in_flight_bytes or raise memory_bytes",
                    self.upload_budget.max_in_flight_bytes,
                    crate::upload_budget::THE_DECLARED_UNBUDGETED_MARGIN_BYTES,
                    need,
                    memory_bytes
                )));
            }
        }
        Ok(())
    }

    /// Check that the storage the configuration names can actually be used.
    ///
    /// This is the infrastructure preflight, and it is the part that touches
    /// the filesystem. It runs when the service starts, not when somebody
    /// validates a configuration, and its failures say that the problem is
    /// the storage and not the configuration.
    ///
    /// What the service preflights is its own content store; the reachability
    /// of the alpha is checked with a real connection and a version probe in
    /// the bootstrap, which is where the network question belongs.
    pub fn preflight_storage(&self) -> Result<(), ConfigError> {
        self.content.preflight_storage()
    }

    /// Get the server bind address
    ///
    /// Returns a string in the format "host:port"
    pub fn server_address(&self) -> String {
        format!("{}:{}", self.server.host, self.server.port)
    }
}

/// The environment source that overrides the configuration.
///
/// The prefix separator has to be stated explicitly. Without it, config-rs
/// falls back to the *key* separator when one is given, so the prefix would
/// be looked for as `HODEI__` instead of `HODEI_`, and every
/// `HODEI_<SECTION>__<KEY>` variable would be **silently discarded**: the
/// documented override would be inert and the service would always boot with
/// the values from the TOML file.
///
/// `try_parsing` makes the collected values be parsed as numbers and booleans
/// instead of staying strings, which is what the typed configuration needs.
fn environment_source() -> Environment {
    Environment::with_prefix("HODEI")
        .prefix_separator("_")
        .separator("__")
        .try_parsing(true)
        .list_separator(",")
        .with_list_parse_key("security.cors_allowed_origins")
        .with_list_parse_key("proxy.allowed_hosts")
        .with_list_parse_key("proxy.allowed_credentials")
        .with_list_parse_key("public_url.trusted_proxies")
        // The scopes of the mirror's upstream are a list too: a deployment
        // that declares the mirror through the environment writes them
        // comma-separated, exactly like the hosts of the egress policy.
        .with_list_parse_key("mcp.mirror.upstream.scopes")
        .with_list_parse_key("deployments.namespaces")
}

/// Builds the configuration from the file sources and the environment source.
///
/// The environment source is a parameter so that the precedence rules can be
/// exercised without mutating the process environment, which is shared by
/// every test running in the same binary.
fn build_config(environment: Environment) -> Result<AppConfig, ConfigError> {
    let run_mode = env::var("RUN_MODE").unwrap_or_else(|_| "development".into());

    let s = Config::builder()
        // Default values (lowest precedence)
        .add_source(File::with_name("config/default").required(false))
        // Environment-specific configuration
        .add_source(File::with_name(&format!("config/{}", run_mode)).required(false))
        // Local overrides (higher precedence)
        .add_source(File::with_name("config/local").required(false))
        // Environment variables with HODEI_ prefix (highest precedence)
        .add_source(environment)
        .build()?;

    let app_config: AppConfig = s.try_deserialize()?;

    // Validate the configuration
    app_config.validate()?;

    Ok(app_config)
}

impl ServerConfig {
    /// Validate server configuration
    pub fn validate(&self) -> Result<(), ConfigError> {
        if self.port == 0 {
            return Err(ConfigError::Message(
                "Server port cannot be 0. Please set HODEI_SERVER__PORT to a valid port number (1-65535)".to_string()
            ));
        }

        if self.host.is_empty() {
            return Err(ConfigError::Message(
                "Server host cannot be empty. Please set HODEI_SERVER__HOST".to_string(),
            ));
        }

        if self.request_timeout_secs == 0 {
            return Err(ConfigError::Message(
                "Request timeout cannot be 0. Please set HODEI_SERVER__REQUEST_TIMEOUT_SECS to a positive value".to_string()
            ));
        }

        if self.max_body_size == 0 {
            return Err(ConfigError::Message(
                "Max body size cannot be 0. Please set HODEI_SERVER__MAX_BODY_SIZE to a positive value".to_string()
            ));
        }

        Ok(())
    }
}

impl ConsoleConfig {
    /// Validates the configuration of the console.
    ///
    /// The checks are about the shape of the values and not about the
    /// filesystem: the directory is checked when the service starts, where
    /// the disk is already there.
    pub fn validate(&self) -> Result<(), ConfigError> {
        let root = self.root.trim();
        if !root.is_empty() && !root.starts_with('/') {
            return Err(ConfigError::Message(format!(
                "Invalid console configuration: root {root:?} must be an absolute path: it is the directory the browser's files are read from and a relative one would depend on where the process was started"
            )));
        }

        let api_base_url = self.api_base_url.trim();
        if api_base_url.is_empty() {
            return Err(ConfigError::Message(
                "Invalid console configuration: api_base_url cannot be empty. Please set HODEI_CONSOLE__API_BASE_URL to the address the browser calls (for example /api/v1)".to_string(),
            ));
        }
        if !api_base_url.starts_with('/') && !api_base_url.contains("://") {
            return Err(ConfigError::Message(format!(
                "Invalid console configuration: api_base_url {api_base_url:?} must be a path of the origin (for example /api/v1) or an absolute URL (for example https://artifacts.example.com/api/v1); anything else would be resolved against the page"
            )));
        }

        let base_path = self.base_path.trim();
        if !base_path.is_empty() && !base_path.starts_with('/') {
            return Err(ConfigError::Message(format!(
                "Invalid console configuration: base_path {base_path:?} must start with '/'"
            )));
        }
        if base_path.len() > 1 && base_path.ends_with('/') {
            return Err(ConfigError::Message(format!(
                "Invalid console configuration: base_path {base_path:?} must not end with '/' (except for the root itself)"
            )));
        }

        Ok(())
    }

    /// Checks that the declared console is really there.
    ///
    /// This is the preflight of the boot, like the one of the content
    /// store: a deployment that declares a console and does not have one
    /// stops instead of answering an API without an interface and calling
    /// it a success.
    pub fn preflight(&self) -> Result<(), ConfigError> {
        let root = self.root.trim();
        if root.is_empty() {
            return Ok(());
        }

        let directory = std::path::Path::new(root);
        if !directory.is_dir() {
            return Err(ConfigError::Message(format!(
                "Invalid console configuration: the directory {root:?} does not exist. Please set HODEI_CONSOLE__ROOT to the directory that holds the built console"
            )));
        }
        if !directory.join("index.html").is_file() {
            return Err(ConfigError::Message(format!(
                "Invalid console configuration: the directory {root:?} holds no index.html, so there is no console to serve"
            )));
        }

        Ok(())
    }
}

impl DatabaseConfig {
    /// Validate database configuration: the graph is the only backend, and
    /// any other declaration is refused by name (HSP-209, HSP-314 F4).
    pub fn validate(&self) -> Result<(), ConfigError> {
        if self.db_type != "dgraph" {
            return Err(ConfigError::Message(format!(
                "{REFUSED_DATABASE_TYPE} '{}'. Only 'dgraph' is supported: the graph declared in [graph] is the single authority of the metadata. Please set HODEI_DATABASE__DB_TYPE to 'dgraph'",
                self.db_type
            )));
        }
        Ok(())
    }
}

/// The configuration files the loader looks for, relative to the working
/// directory, in ascending precedence.
fn the_config_file_names(run_mode: &str) -> [String; 3] {
    [
        "config/default.toml".to_string(),
        format!("config/{run_mode}.toml"),
        "config/local.toml".to_string(),
    ]
}

/// Replace the value of anything that looks like a secret with `[REDACTED]`.
///
/// Startup errors can echo what the underlying library saw: a connection
/// string, an `Authorization` header, an environment dump. Whatever the
/// source, the text goes through here before it reaches the operator.
pub fn redact_secrets(text: &str) -> String {
    let text = redact_private_key_blocks(text);
    let text = text.as_str();
    const SENSITIVE: [&str; 8] = [
        "token",
        "password",
        "passwd",
        "secret",
        "private_key",
        "api_key",
        "apikey",
        "credential",
    ];
    let is_sensitive = |key: &str| {
        let key = key.to_ascii_lowercase();
        SENSITIVE.iter().any(|word| key.contains(word)) || key.ends_with("_key")
    };
    let mut out: Vec<String> = Vec::new();
    let mut redact_next = false;
    for word in text.split(' ') {
        if redact_next && !word.is_empty() {
            out.push("[REDACTED]".to_string());
            redact_next = false;
            continue;
        }
        let lowered = word.to_ascii_lowercase();
        if lowered == "bearer" || lowered == "basic" {
            redact_next = true;
            out.push(word.to_string());
            continue;
        }
        if let Some(index) = word.find(['=', ':']) {
            let (key, rest) = word.split_at(index);
            let value = &rest[1..];
            if is_sensitive(key) {
                if value.is_empty() {
                    // `password: hunter2` -- the value is the next word.
                    redact_next = true;
                    out.push(word.to_string());
                } else {
                    out.push(format!("{key}{}[REDACTED]", &rest[..1]));
                }
                continue;
            }
        }
        if word.starts_with("AKIA") && word.len() >= 16 {
            out.push("[REDACTED]".to_string());
            continue;
        }
        out.push(word.to_string());
    }
    out.join(" ")
}

/// Replace every PEM private-key block with `[REDACTED]`.
///
/// A key pasted into a variable reaches the error text with its markers and
/// base64 body, on several lines or flattened onto one. Everything from the
/// `-----BEGIN ... PRIVATE KEY-----` marker to the matching `-----END`
/// marker goes; a block that never closes is cut to the end of the text,
/// because what follows an unterminated key is most likely its body.
fn redact_private_key_blocks(text: &str) -> String {
    const BEGIN: &str = "-----BEGIN ";
    const KEY: &str = "PRIVATE KEY-----";
    const END: &str = "-----END ";
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(start) = rest.find(BEGIN) {
        let after_begin = &rest[start + BEGIN.len()..];
        let is_private = after_begin
            .find("-----")
            .is_some_and(|close| after_begin[..close + 5].ends_with(KEY));
        if !is_private {
            out.push_str(&rest[..start + BEGIN.len()]);
            rest = after_begin;
            continue;
        }
        out.push_str(&rest[..start]);
        out.push_str("[REDACTED]");
        let body_start = start + BEGIN.len();
        let tail = &rest[body_start..];
        rest = tail
            .find(END)
            .and_then(|end| {
                let after_end = &tail[end + END.len()..];
                after_end.find(KEY).map(|k| &after_end[k + KEY.len()..])
            })
            .unwrap_or_default();
    }
    out.push_str(rest);
    out
}

/// Explain a failed configuration load to the operator.
///
/// Names the files that were looked for (and which of them exist under
/// `base`), the environment variable that would supply a missing value, and
/// the action to take. The text is redacted before it is returned.
pub fn explain_config_error(error: &ConfigError, base: &std::path::Path, run_mode: &str) -> String {
    let raw = error.to_string();
    let mut lines = vec![format!("Configuration error: {}", redact_secrets(&raw))];
    let files = the_config_file_names(run_mode);
    let found: Vec<&String> = files.iter().filter(|f| base.join(f).is_file()).collect();
    if found.is_empty() {
        lines.push(format!(
            "No configuration file found. Expected '{}' (working directory: '{}'); also looked for '{}' and '{}'.",
            base.join(&files[0]).display(),
            base.display(),
            files[1],
            files[2]
        ));
        lines.push(
            "Action: run the service from the directory that contains config/ (the distribution ships config/default.toml), or copy config/default.toml there, or provide every required value through HODEI_<SECTION>__<KEY> environment variables."
                .to_string(),
        );
    } else {
        let names: Vec<&str> = found.iter().map(|f| f.as_str()).collect();
        lines.push(format!("Configuration files read: {}.", names.join(", ")));
    }
    if let Some(field) = raw
        .split("missing field `")
        .nth(1)
        .and_then(|rest| rest.split('`').next())
    {
        const SECTIONS: [&str; 4] = ["server", "database", "schema", "logging"];
        if SECTIONS.contains(&field) {
            lines.push(format!(
                "Required section missing: '[{field}]'. Add it to config/default.toml, or set its keys as HODEI_{}__<KEY> (for example HODEI_SERVER__PORT=3000).",
                field.to_ascii_uppercase()
            ));
        } else {
            lines.push(format!(
                "Required key missing: '{field}'. Set it in its section of config/default.toml, or as HODEI_<SECTION>__{} (for example HODEI_DATABASE__DB_TYPE=dgraph).",
                field.to_ascii_uppercase()
            ));
        }
    }
    lines.join("\n")
}

impl LoggingConfig {
    /// Validate logging configuration
    pub fn validate(&self) -> Result<(), ConfigError> {
        let valid_levels = ["trace", "debug", "info", "warn", "error"];
        if !valid_levels.contains(&self.level.as_str()) {
            return Err(ConfigError::Message(format!(
                "Invalid log level '{}'. Valid values: {}. Please set HODEI_LOGGING__LEVEL to one of these",
                self.level,
                valid_levels.join(", ")
            )));
        }

        let valid_formats = ["pretty", "json", "compact"];
        if !valid_formats.contains(&self.format.as_str()) {
            return Err(ConfigError::Message(format!(
                "Invalid log format '{}'. Valid values: {}. Please set HODEI_LOGGING__FORMAT to one of these",
                self.format,
                valid_formats.join(", ")
            )));
        }

        Ok(())
    }
}

#[cfg(test)]
mod tests {
    /// The error the loader really produces for a TOML text, not a hand-made one.
    fn the_real_load_error(toml: &str) -> ConfigError {
        Config::builder()
            .add_source(File::from_str(toml, ::config::FileFormat::Toml))
            .build()
            .expect("the text is valid TOML")
            .try_deserialize::<AppConfig>()
            .expect_err("the text lacks required sections")
    }

    /// The vendor keys cannot be given by the environment.
    ///
    /// The environment writes one value per variable, and the list separator
    /// only applies to the declared keys: `vendor_public_key_paths` is not
    /// one of them, and its value arrives as a string where the
    /// configuration expects a sequence. The load of the configuration
    /// fails, and with it the startup: the list of the vendor keys goes in
    /// the configuration file.
    #[test]
    fn the_vendor_keys_cannot_be_given_by_the_environment() {
        let mut map = std::collections::HashMap::new();
        map.insert(
            "HODEI_PACKSLIP__VENDOR_PUBLIC_KEY_PATHS".to_string(),
            "/etc/hodei/vendor.pub".to_string(),
        );
        let environment = Environment::with_prefix("HODEI")
            .prefix_separator("_")
            .separator("__")
            .try_parsing(true)
            .list_separator(",")
            .with_list_parse_key("security.cors_allowed_origins")
            .with_list_parse_key("proxy.allowed_hosts")
            .with_list_parse_key("proxy.allowed_credentials")
            .with_list_parse_key("public_url.trusted_proxies")
            .with_list_parse_key("mcp.mirror.upstream.scopes")
            .source(Some(map));
        let built = Config::builder()
            .add_source(File::with_name("config/default").required(false))
            .add_source(environment)
            .build()
            .expect("the configuration is built");
        let error = built
            .try_deserialize::<AppConfig>()
            .expect_err("the list of the vendor keys cannot come from the environment");
        let text = error.to_string();
        assert!(
            text.contains("expected a sequence"),
            "the failure names the type that the environment wrote: {text}"
        );
    }

    #[test]
    fn a_missing_config_file_names_the_expected_path_and_the_action() {
        let tmp = tempfile::tempdir().unwrap();
        let error = the_real_load_error("");
        let text = explain_config_error(&error, tmp.path(), "development");
        let expected = tmp.path().join("config/default.toml");
        assert!(text.contains(&expected.display().to_string()), "{text}");
        assert!(text.contains("Action:"), "{text}");
        assert!(text.contains("HODEI_SERVER__"), "{text}");
    }

    #[test]
    fn a_present_config_file_is_reported_as_read() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::create_dir(tmp.path().join("config")).unwrap();
        std::fs::write(tmp.path().join("config/default.toml"), "").unwrap();
        let error = the_real_load_error(
            "[server]\nhost = \"h\"\nport = 1\nrequest_timeout_secs = 1\nmax_body_size = 1\n",
        );
        let text = explain_config_error(&error, tmp.path(), "development");
        assert!(text.contains("config/default.toml"), "{text}");
        assert!(!text.contains("No configuration file found"), "{text}");
        assert!(text.contains("HODEI_DATABASE__"), "{text}");
    }

    #[cfg(unix)]
    #[test]
    #[ignore = "root bypasses permission bits, so it cannot observe the failure; run unprivileged with --ignored (the root-valid path is covered by a_content_directory_below_a_regular_file_names_the_path_and_the_fix)"]
    fn an_unwritable_content_directory_names_the_path_and_the_fix() {
        use std::os::unix::fs::PermissionsExt;
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("cas");
        std::fs::create_dir(&dir).unwrap();
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o555)).unwrap();
        assert!(
            std::fs::write(dir.join("probe"), b"x").is_err(),
            "permission bits are not enforced for this user; run this test unprivileged"
        );
        let content = ContentConfig {
            cas_path: dir.to_string_lossy().into_owned(),
            ..Default::default()
        };
        let error = content.preflight_storage().expect_err("not writable");
        let text = error.to_string();
        assert!(text.contains(&dir.display().to_string()), "{text}");
        assert!(text.contains("HODEI_CONTENT__CAS_PATH"), "{text}");
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o755)).unwrap();
    }

    /// Valid for every user, root included: no permission bit is involved.
    #[test]
    fn a_content_directory_below_a_regular_file_names_the_path_and_the_fix() {
        let tmp = tempfile::tempdir().unwrap();
        let blocker = tmp.path().join("file");
        std::fs::write(&blocker, "x").unwrap();
        let content = ContentConfig {
            cas_path: blocker.join("cas").to_string_lossy().into_owned(),
            ..Default::default()
        };
        let text = content
            .preflight_storage()
            .expect_err("cannot exist")
            .to_string();
        assert!(text.contains(&blocker.display().to_string()), "{text}");
        assert!(text.contains("HODEI_CONTENT__CAS_PATH"), "{text}");
    }

    const PEM_BODY: &str = "MIIEvQIBADANBgkqhkiG9w0BAQEFAASCBKcwggSjAgEAAoIBAQC7VJTUt9Us8cKj";

    fn the_pem(kind: &str) -> String {
        format!("-----BEGIN {kind}-----\n{PEM_BODY}\nMIIEvQ2ndLine==\n-----END {kind}-----")
    }

    #[test]
    fn a_private_key_block_never_reaches_the_operator() {
        for kind in [
            "PRIVATE KEY",
            "RSA PRIVATE KEY",
            "EC PRIVATE KEY",
            "ENCRYPTED PRIVATE KEY",
        ] {
            let pem = the_pem(kind);
            let flat = pem.replace('\n', " ");
            let escaped = pem.replace('\n', "\\n");
            for block in [pem, flat, escaped] {
                let raw = format!("invalid value {block} for key; endpoint=http://h:9000");
                let redacted = redact_secrets(&raw);
                for leaked in ["BEGIN", "-----", PEM_BODY, "MIIEvQ2ndLine", "END"] {
                    assert!(!redacted.contains(leaked), "{leaked} leaked: {redacted}");
                }
                assert!(redacted.contains("endpoint=http://h:9000"), "{redacted}");
                let error = ConfigError::Message(raw);
                let text = explain_config_error(
                    &error,
                    std::path::Path::new("/nonexistent"),
                    "development",
                );
                for leaked in ["BEGIN", PEM_BODY, "MIIEvQ2ndLine"] {
                    assert!(!text.contains(leaked), "{leaked} leaked: {text}");
                }
            }
        }
    }

    #[test]
    fn an_unterminated_private_key_block_is_cut_to_the_end() {
        let raw = format!("bad: -----BEGIN PRIVATE KEY-----\n{PEM_BODY}");
        let redacted = redact_secrets(&raw);
        assert!(
            !redacted.contains(PEM_BODY) && !redacted.contains("BEGIN"),
            "{redacted}"
        );
    }

    #[test]
    fn a_public_certificate_marker_is_left_alone() {
        let raw = "-----BEGIN CERTIFICATE----- abc -----END CERTIFICATE-----";
        assert_eq!(redact_secrets(raw), raw);
    }

    #[test]
    fn the_production_auth_errors_name_the_variable_and_the_action() {
        let both = SecurityConfig {
            auth_jwt_secret: Some("s".into()),
            auth_jwks_path: Some("p".into()),
            ..SecurityConfig::default()
        };
        let text = both.validate_production_auth().unwrap_err().to_string();
        assert!(text.contains("HODEI_SECURITY__AUTH_JWT_SECRET"), "{text}");
        assert!(text.contains("HODEI_SECURITY__AUTH_JWKS_PATH"), "{text}");

        let partial = SecurityConfig {
            auth_jwt_secret: Some("s".into()),
            ..SecurityConfig::default()
        };
        let text = partial.validate_production_auth().unwrap_err().to_string();
        assert!(text.contains("HODEI_SECURITY__AUTH_ISSUER"), "{text}");
        assert!(
            text.contains("HODEI_SECURITY__AUTHORIZATION_SCHEMA_PATH"),
            "{text}"
        );

        let empty = SecurityConfig {
            auth_jwt_secret: Some("s".into()),
            auth_issuer: Some(String::new()),
            auth_audience: Some("a".into()),
            authorization_policy_path: Some("p".into()),
            authorization_schema_path: Some("s".into()),
            ..SecurityConfig::default()
        };
        let text = empty.validate_production_auth().unwrap_err().to_string();
        assert!(text.contains("HODEI_SECURITY__AUTH_ISSUER"), "{text}");
    }

    #[test]
    fn production_auth_rejects_hs256_secret_shorter_than_32_bytes_and_whitespace() {
        let short_secret = "too-short-secret-31-bytes-12345";
        assert_eq!(short_secret.len(), 31);
        let short = SecurityConfig {
            auth_jwt_secret: Some(short_secret.into()),
            auth_issuer: Some("https://issuer.example".into()),
            auth_audience: Some("hodei-artifacts".into()),
            authorization_policy_path: Some("policies.cedar".into()),
            authorization_schema_path: Some("schema.json".into()),
            ..SecurityConfig::default()
        };
        let err = short.validate_production_auth().unwrap_err().to_string();
        assert!(err.contains("at least 32 bytes"), "{err}");
        assert!(err.contains("HODEI_SECURITY__AUTH_JWT_SECRET"), "{err}");
        assert!(!err.contains(short_secret), "secret leaked: {err}");

        let whitespace = SecurityConfig {
            auth_jwt_secret: Some(" ".repeat(32)),
            auth_issuer: Some("https://issuer.example".into()),
            auth_audience: Some("hodei-artifacts".into()),
            authorization_policy_path: Some("policies.cedar".into()),
            authorization_schema_path: Some("schema.json".into()),
            ..SecurityConfig::default()
        };
        assert!(whitespace.validate_production_auth().is_err());

        let valid_32 = SecurityConfig {
            auth_jwt_secret: Some("0123456789abcdef0123456789abcdef".into()),
            auth_issuer: Some("https://issuer.example".into()),
            auth_audience: Some("hodei-artifacts".into()),
            authorization_policy_path: Some("policies.cedar".into()),
            authorization_schema_path: Some("schema.json".into()),
            ..SecurityConfig::default()
        };
        assert!(valid_32.validate_production_auth().is_ok());
        assert!(
            !SecurityConfig::default().auth_jwks_allow_single_key_without_kid,
            "JWKS missing-kid fallback must default to fail-closed"
        );
    }

    #[test]
    fn authentication_login_declaration_is_all_or_nothing_with_one_key_source() {
        fn remote_oidc() -> SecurityConfig {
            SecurityConfig {
                authentication_provider: Some("oidc".into()),
                authentication_issuer: Some("https://idp.example.test".into()),
                authentication_client_id: Some("hodei-web".into()),
                authentication_redirect_uri: Some("https://app.example.test/auth/callback".into()),
                authentication_key_source: Some("remote-jwks".into()),
                authentication_jwks_url: Some("https://idp.example.test/jwks".into()),
                authentication_rotation: Some("reload".into()),
                ..SecurityConfig::default()
            }
        }

        // Undeclared stays undeclared; a complete remote declaration is
        // valid here (provider invariants and URL discipline are the
        // crate's, applied at wiring time in `crate::login`).
        assert!(
            SecurityConfig::default()
                .validate_authentication_login()
                .is_ok()
        );
        assert!(remote_oidc().validate_authentication_login().is_ok());
        assert!(remote_oidc().validate_production_auth().is_ok());

        // Partial declaration names the missing variables.
        let partial = SecurityConfig {
            authentication_provider: Some("oidc".into()),
            authentication_issuer: Some("https://idp.example.test".into()),
            ..SecurityConfig::default()
        };
        let text = partial
            .validate_authentication_login()
            .unwrap_err()
            .to_string();
        assert!(text.contains("AUTHENTICATION_CLIENT_ID"), "{text}");
        assert!(text.contains("AUTHENTICATION_ROTATION"), "{text}");

        // A provider other than oidc is not a declaration this binary
        // understands.
        let mut other = remote_oidc();
        other.authentication_provider = Some("password".into());
        let text = other
            .validate_authentication_login()
            .unwrap_err()
            .to_string();
        assert!(text.contains("AUTHENTICATION_PROVIDER"), "{text}");

        // Plain-http remote issuers are refused by the crate at wiring
        // time (loopback is the only http exception there); this
        // validator no longer mirrors URL rules, so the declaration
        // shape alone is accepted here and `crate::login` tests prove
        // the crate rejects it.
        let mut plain = remote_oidc();
        plain.authentication_issuer = Some("http://idp.example.test".into());
        assert!(plain.validate_authentication_login().is_ok());

        // Rotation must agree with the key source: remote reloads,
        // the startup-material sources restart.
        let mut wrong_rotation = remote_oidc();
        wrong_rotation.authentication_rotation = Some("restart".into());
        let text = wrong_rotation
            .validate_authentication_login()
            .unwrap_err()
            .to_string();
        assert!(text.contains("reload"), "{text}");

        // Two key sources at once are refused.
        let mut two_sources = remote_oidc();
        two_sources.authentication_jwks_path = Some("config/jwks.json".into());
        assert!(two_sources.validate_authentication_login().is_err());

        // Local-file source needs its path and restart semantics.
        let local = SecurityConfig {
            authentication_key_source: Some("local-jwks-file".into()),
            authentication_jwks_path: Some("config/jwks.json".into()),
            authentication_jwks_url: None,
            authentication_rotation: Some("restart".into()),
            ..remote_oidc()
        };
        assert!(local.validate_authentication_login().is_ok());

        // HS256 source needs a >=32-byte secret and never echoes it.
        let weak_secret = "hs256-login-secret-too-short";
        let mut hs256 = remote_oidc();
        hs256.authentication_key_source = Some("hs256".into());
        hs256.authentication_jwks_url = None;
        hs256.authentication_rotation = Some("restart".into());
        hs256.authentication_hs256_secret = Some(weak_secret.into());
        let text = hs256
            .validate_authentication_login()
            .unwrap_err()
            .to_string();
        assert!(text.contains("at least 32 bytes"), "{text}");
        assert!(!text.contains(weak_secret), "secret leaked: {text}");
        hs256.authentication_hs256_secret = Some("0123456789abcdef0123456789abcdef".into());
        assert!(hs256.validate_authentication_login().is_ok());

        // Debug redacts both secret fields.
        let mut with_secrets = remote_oidc();
        with_secrets.authentication_client_secret = Some("client-canary".into());
        with_secrets.authentication_hs256_secret = Some("0123456789abcdef0123456789abcdef".into());
        let rendered = format!("{with_secrets:?}");
        assert!(!rendered.contains("client-canary"), "{rendered}");
        assert!(!rendered.contains("0123456789abcdef"), "{rendered}");
        assert!(rendered.contains("<redacted>"), "{rendered}");
    }

    #[test]
    fn a_writable_content_directory_passes_the_preflight_and_is_created() {
        let tmp = tempfile::tempdir().unwrap();
        let content = ContentConfig {
            cas_path: tmp.path().join("new/cas").to_string_lossy().into_owned(),
            ..Default::default()
        };
        content.preflight_storage().expect("created and writable");
    }

    #[test]
    fn startup_messages_never_print_secrets() {
        let raw = "connect failed: password=hunter2 token:abc123 Authorization: Bearer eyJhbGciOi.secret.sig \
                   AWS_SECRET_ACCESS_KEY=wJalrXUtnFEMI aws_access_key=AKIAIOSFODNN7EXAMPLE endpoint=http://h:9000";
        let redacted = redact_secrets(raw);
        for secret in [
            "hunter2",
            "abc123",
            "eyJhbGciOi",
            "wJalrXUtnFEMI",
            "AKIAIOSFODNN7EXAMPLE",
        ] {
            assert!(!redacted.contains(secret), "{secret} leaked: {redacted}");
        }
        assert!(redacted.contains("endpoint=http://h:9000"), "{redacted}");
        let error = ConfigError::Message("bad value password=hunter2".to_string());
        let text =
            explain_config_error(&error, std::path::Path::new("/nonexistent"), "development");
        assert!(!text.contains("hunter2"), "{text}");
    }
    use super::*;

    /// The environment variables that must override the file configuration.
    ///
    /// The values are injected into the environment source instead of the
    /// process environment, so the test does not depend on the order in
    /// which the tests of this binary run.
    fn overrides() -> std::collections::HashMap<String, String> {
        [
            ("HODEI_SERVER__PORT", "41535"),
            ("HODEI_SERVER__HOST", "127.0.0.1"),
            ("HODEI_DATABASE__DB_TYPE", "dgraph"),
            // The graph profile is required: declare the alpha by environment.
            ("HODEI_GRAPH__ENDPOINT", "127.0.0.1:9080"),
            ("HODEI_GRAPH__TLS__ENABLED", "false"),
            ("HODEI_SCHEMA__REGISTER_IAM_ON_STARTUP", "true"),
            ("HODEI_LOGGING__LEVEL", "warn"),
        ]
        .into_iter()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect()
    }

    /// The documented environment override has to reach the configuration
    ///
    /// `HODEI_<SECTION>__<KEY>` is the documented way to configure the
    /// service per environment, and it is advertised by the startup error
    /// message. It used to be inert: config-rs looked for the prefix as
    /// `HODEI__` and discarded every variable, so the service always booted
    /// with the values from the TOML file.
    #[test]
    fn environment_variables_override_the_configuration() {
        let config = build_config(environment_source().source(Some(overrides())))
            .expect("the configuration must be loadable");

        assert_eq!(
            config.server.port, 41535,
            "HODEI_SERVER__PORT must override the configured port"
        );
        assert_eq!(
            config.server.host, "127.0.0.1",
            "HODEI_SERVER__HOST must override the configured host"
        );
        assert_eq!(
            config.database.db_type, "dgraph",
            "HODEI_DATABASE__DB_TYPE must override the configured backend"
        );
        assert!(
            config.schema.register_iam_on_startup,
            "HODEI_SCHEMA__REGISTER_IAM_ON_STARTUP must override the configured flag"
        );
        assert_eq!(
            config.logging.level, "warn",
            "HODEI_LOGGING__LEVEL must override the configured log level"
        );
    }

    /// An invalid environment override has to be rejected, not ignored
    ///
    /// An override that cannot be parsed must not be silently dropped: a
    /// service that boots with a configuration nobody asked for is worse
    /// than one that refuses to boot.
    #[test]
    fn an_invalid_environment_override_is_rejected() {
        let mut invalid = overrides();
        invalid.insert("HODEI_SERVER__PORT".to_string(), "not-a-port".to_string());

        let result = build_config(environment_source().source(Some(invalid)));

        assert!(
            result.is_err(),
            "an environment override that cannot be parsed must be rejected"
        );
    }

    /// The public address of the deployment has to be configurable
    ///
    /// The base URL and the list of trusted proxies are the only way a
    /// deployment says where it lives, so they have to arrive from the
    /// environment like everything else.
    #[test]
    fn the_public_address_comes_from_the_environment() {
        let mut variables = overrides();
        variables.insert(
            "HODEI_PUBLIC_URL__PUBLIC_BASE_URL".to_string(),
            "https://artifacts.example".to_string(),
        );
        variables.insert(
            "HODEI_PUBLIC_URL__TRUSTED_PROXIES".to_string(),
            "127.0.0.1/32,10.0.0.0/8".to_string(),
        );

        let config = build_config(environment_source().source(Some(variables)))
            .expect("the configuration must be loadable");

        assert_eq!(
            config.public_url.public_base_url.as_deref(),
            Some("https://artifacts.example"),
            "HODEI_PUBLIC_URL__PUBLIC_BASE_URL must reach the configuration"
        );
        assert_eq!(
            config.public_url.trusted_proxies,
            vec!["127.0.0.1/32".to_string(), "10.0.0.0/8".to_string()],
            "HODEI_PUBLIC_URL__TRUSTED_PROXIES must reach the configuration as a list"
        );
    }

    #[test]
    fn test_default_config() {
        let config = AppConfig::default();
        assert_eq!(config.server.host, "0.0.0.0");
        assert_eq!(config.server.port, 3000);
        assert_eq!(config.database.db_type, "dgraph");
        assert!(!config.schema.register_iam_on_startup);
        assert_eq!(config.logging.level, "info");
    }

    /// The staging of an interrupted upload is cleaned up, but not too soon.
    ///
    /// The default has to be generous: the staging of a **live** upload
    /// belongs to another process, and taking it away breaks an upload
    /// that is working.
    #[test]
    fn the_staging_of_an_interrupted_upload_expires_but_not_at_once() {
        let config = AppConfig::default();
        assert_eq!(config.content.staging_max_age_secs, 3600);
        assert!(config.content.staging_max_age_secs > 0);
    }

    /// The age of the staging has a floor.
    ///
    /// Below a minute the age stops being a margin of prudence and starts
    /// being a way of deleting what other processes are writing, so a
    /// configuration that asks for it is rejected instead of obeyed.
    #[test]
    fn the_age_of_the_staging_has_a_floor() {
        let mut config = a_graph_config();
        config.content.staging_max_age_secs = 0;
        let error = config.validate().expect_err("an age of zero is refused");
        assert!(
            error.to_string().contains("staging_max_age_secs"),
            "the error says what is wrong: {error}"
        );

        let mut config = a_graph_config();
        config.content.staging_max_age_secs = 59;
        assert!(
            config.validate().is_err(),
            "an age below the floor is refused"
        );

        let mut config = a_graph_config();
        config.content.staging_max_age_secs = 60;
        assert!(config.validate().is_ok(), "the floor itself is allowed");
    }

    /// HSP-330: a trust cache bound out of range stops the whole boot.
    #[test]
    fn a_trust_cache_bound_out_of_range_refuses_the_configuration() {
        let mut config = a_graph_config();
        config.trust.cache_max_entries = 0;
        let error = config.validate().expect_err("zero is out of range");
        assert!(error.to_string().contains("trust.cache_max_entries"));
        config.trust.cache_max_entries = MAX_TRUST_CACHE_ENTRIES + 1;
        assert!(config.validate().is_err());
        config.trust.cache_max_entries = 1;
        assert!(config.validate().is_ok());
    }

    #[test]
    fn test_config_validation() {
        // The graph is required: a configuration without `[graph]` is the
        // retired embedded profile and is refused with the way out.
        let error = AppConfig::default()
            .validate()
            .expect_err("a configuration without [graph] must be refused");
        assert!(
            error.to_string().contains(GRAPH_PROFILE_REQUIRED),
            "the refusal must carry the migration message: {error}"
        );

        let config = a_graph_config();
        assert!(config.validate().is_ok());

        let mut invalid_config = a_graph_config();
        invalid_config.server.port = 0;
        assert!(invalid_config.validate().is_err());

        // Any backend that is not the graph is refused by name, the
        // retired embedded engine included.
        for refused in ["rocksdb", "postgres"] {
            let mut invalid_config = a_graph_config();
            invalid_config.database.db_type = refused.to_string();
            let error = invalid_config
                .validate()
                .expect_err("a backend that is not the graph must be refused");
            let text = error.to_string();
            assert!(
                text.contains(REFUSED_DATABASE_TYPE) && text.contains(refused),
                "the refusal must name the offending value: {text}"
            );
        }

        let mut invalid_config = a_graph_config();
        invalid_config.logging.level = "invalid".to_string();
        assert!(invalid_config.validate().is_err());
    }

    /// A valid graph profile, the base the validation tests perturb.
    fn a_graph_config() -> AppConfig {
        AppConfig {
            graph: Some(hodei_graph_client::GraphClientConfig {
                endpoint: "127.0.0.1:9080".to_string(),
                tls: hodei_graph_client::GraphTlsConfig {
                    enabled: false,
                    ca_cert_path: None,
                    client_cert_path: None,
                    client_key_path: None,
                    server_name: None,
                },
                credentials: None,
                connect_timeout_ms: 5_000,
                request_timeout_ms: 30_000,
                namespace: 0,
            }),
            ..AppConfig::default()
        }
    }

    #[test]
    fn security_defaults_are_closed() {
        let config = AppConfig::default();
        assert!(
            !config.security.admin_api_enabled,
            "the administrative surface must be closed by default"
        );
        assert!(
            config.security.cors_allowed_origins.is_empty(),
            "no browser origin is allowed by default"
        );
    }

    #[test]
    fn security_rejects_permissive_cors_configuration() {
        let mut config = a_graph_config();
        config.security.cors_allowed_origins = vec!["*".to_string()];
        assert!(config.validate().is_err());

        config.security.cors_allowed_origins = vec!["".to_string()];
        assert!(config.validate().is_err());

        config.security.cors_allowed_origins = vec!["not an origin".to_string()];
        assert!(config.validate().is_err());

        config.security.cors_allowed_origins = vec!["https://app.example/".to_string()];
        assert!(config.validate().is_ok());

        config.security.cors_allowed_origins = vec!["https://user@app.example".to_string()];
        assert!(config.validate().is_err());

        config.security.cors_allowed_origins = vec!["HTTPS://app.example".to_string()];
        assert!(config.validate().is_err());

        config.security.cors_allowed_origins = vec!["https://*.example.com".to_string()];
        assert!(config.validate().is_err());

        config.security.cors_allowed_origins = vec!["https://app.example:443".to_string()];
        assert!(config.validate().is_err());

        config.security.cors_allowed_origins = vec!["https://app.example#fragment".to_string()];
        assert!(config.validate().is_err());

        config.security.cors_allowed_origins = vec!["https://app.example:08443".to_string()];
        assert!(config.validate().is_err());

        config.security.cors_allowed_origins = vec!["https://app.example".to_string()];
        assert!(config.validate().is_ok());

        config.security.cors_allowed_origins = vec![
            "http://localhost:8080".to_string(),
            "https://[::1]:8443".to_string(),
            "https://app.example:8443".to_string(),
        ];
        assert!(config.validate().is_ok());
    }

    #[test]
    fn security_environment_overrides_are_honored() {
        let mut overrides = overrides();
        overrides.insert(
            "HODEI_SECURITY__ADMIN_API_ENABLED".to_string(),
            "true".to_string(),
        );
        overrides.insert(
            "HODEI_SECURITY__CORS_ALLOWED_ORIGINS".to_string(),
            "https://app.example,https://admin.example".to_string(),
        );

        let config = build_config(environment_source().source(Some(overrides)))
            .expect("security environment overrides must parse");

        assert!(config.security.admin_api_enabled);
        assert_eq!(
            config.security.cors_allowed_origins,
            vec![
                "https://app.example".to_string(),
                "https://admin.example".to_string()
            ]
        );
    }

    #[test]
    fn deployed_config_files_keep_the_admin_surface_closed() {
        for name in ["config/default", "config/dgraph"] {
            let config: AppConfig = Config::builder()
                .add_source(File::with_name(name))
                .build()
                .expect("config file must load")
                .try_deserialize()
                .expect("config file must deserialize");
            assert!(
                !config.security.admin_api_enabled,
                "{name} must keep the administrative surface closed"
            );
            assert!(
                config.security.cors_allowed_origins.is_empty(),
                "{name} must not allow browser origins by default"
            );
        }
    }

    #[test]
    fn test_server_address() {
        let config = AppConfig::default();
        assert_eq!(config.server_address(), "0.0.0.0:3000");

        let mut config = AppConfig::default();
        config.server.host = "127.0.0.1".to_string();
        config.server.port = 8080;
        assert_eq!(config.server_address(), "127.0.0.1:8080");
    }

    /// The content table read as the service would read it from a TOML.
    fn the_content_from(toml: &str) -> ContentConfig {
        let built = ::config::Config::builder()
            .add_source(::config::File::from_str(toml, ::config::FileFormat::Toml))
            .build()
            .expect("the table is valid TOML");
        built
            .get::<ContentConfig>("content")
            .expect("the table deserializes into the content configuration")
    }

    /// A deployment that says nothing keeps what it had: the directory.
    /// The backend is a decision of the deployment, and the default of
    /// the configuration is the backend of every deployment so far.
    #[test]
    fn the_backend_of_a_table_that_says_nothing_is_the_directory() {
        let content = the_content_from("[content]\ncas_path = \"/srv/cas\"\n");
        assert_eq!(content.backend, ContentBackend::Filesystem);
        assert_eq!(content.s3, None);
        content.validate().expect("the directory needs no table");
    }

    /// The chosen backend is read from the table, with its whole shape.
    #[test]
    fn the_s3_backend_is_read_with_its_bucket_and_its_reach() {
        let content = the_content_from(
            r#"
[content]
backend = "s3"
[content.s3]
bucket = "hodei-content"
endpoint = "s3.eu-west-1.amazonaws.com"
region = "eu-west-1"
"#,
        );
        assert_eq!(content.backend, ContentBackend::S3);
        let table = content.s3.as_ref().expect("the table was given");
        assert_eq!(table.bucket, "hodei-content");
        assert_eq!(
            table.endpoint.as_deref(),
            Some("s3.eu-west-1.amazonaws.com")
        );
        assert_eq!(table.region.as_deref(), Some("eu-west-1"));
        // TLS is on unless the deployment says otherwise: turning it
        // off is the dangerous direction, so the safe one is the default.
        assert!(table.tls, "tls defaults to on");
        content.validate().expect("a full table is a valid choice");
    }

    /// AC1 of the backend selection, from the configuration side:
    /// choosing S3 without saying which bucket is refused, and the
    /// refusal names the absence -- there is no fallback to hide behind.
    #[test]
    fn choosing_s3_without_its_table_is_refused_not_falled_back() {
        let content = the_content_from("[content]\nbackend = \"s3\"\n");
        assert_eq!(content.backend, ContentBackend::S3);
        let error = content
            .validate()
            .expect_err("s3 without a bucket cannot boot");
        let said = error.to_string();
        assert!(
            said.contains("no fallback"),
            "the error must say there is no fallback: {said}"
        );
    }

    /// The table can be present and still not name anything: an empty
    /// bucket is the same split of the content in two places, only
    /// noisier. It is refused with the same clarity.
    #[test]
    fn an_s3_table_without_a_bucket_is_refused() {
        let content = the_content_from(
            r#"
[content]
backend = "s3"
[content.s3]
bucket = "  "
"#,
        );
        let error = content
            .validate()
            .expect_err("a bucket of spaces is no bucket");
        assert!(
            error.to_string().contains("bucket"),
            "the error must name the field: {error}"
        );
    }

    /// HSP-402 (AC1): the capability profile is explicit or absent. A
    /// name outside the declared families is refused with the list --
    /// an incompatible profile is never guessed; absent (or `unknown`)
    /// is the legitimate conservative path.
    #[test]
    fn an_unknown_capability_profile_is_refused_with_the_families() {
        let content = the_content_from(
            r#"
[content]
backend = "s3"
[content.s3]
bucket = "hodei-content"
profile = "minio"
"#,
        );
        let error = content
            .validate()
            .expect_err("a family outside the declaration is not a guess");
        let said = error.to_string();
        assert!(
            said.contains("profile") && said.contains("aws") && said.contains("garage"),
            "the refusal names the field and the declared families: {said}"
        );

        let content = the_content_from(
            r#"
[content]
backend = "s3"
[content.s3]
bucket = "hodei-content"
profile = "garage"
"#,
        );
        content.validate().expect("a declared family is accepted");

        let content = the_content_from(
            r#"
[content]
backend = "s3"
[content.s3]
bucket = "hodei-content"
"#,
        );
        content
            .validate()
            .expect("the absent profile is the conservative path and is valid");
    }

    /// An absent table under a directory backend is fine even if it
    /// would be nonsense: the deployment chose the directory, and the
    /// s3 table it did not choose stays ignored.
    #[test]
    fn the_s3_table_under_a_directory_backend_does_no_harm() {
        let content = the_content_from(
            r#"
[content]
backend = "filesystem"
[content.s3]
bucket = "hodei-content"
"#,
        );
        content
            .validate()
            .expect("the directory does not care about a table it will not use");
    }

    /// The documented env override reaches the new discriminator. The
    /// value is not a string the code has to special-case: it is the
    /// same lowercase name the TOML uses, parsed by the same serde.
    #[test]
    fn the_backend_can_be_chosen_by_the_environment() {
        let mut given = overrides();
        given.insert("HODEI_CONTENT__BACKEND".to_string(), "s3".to_string());
        // The full config validation runs inside `build_config`, and an
        // s3 backend without its table has to refuse the boot -- which
        // is the same proof, from the other side: the override was read.
        let refused = build_config(environment_source().source(Some(given.clone())))
            .expect_err("s3 chosen by env without a table must refuse the boot");
        assert!(
            refused.to_string().contains("no fallback"),
            "the refusal is the backend one: {refused}"
        );
        given.insert(
            "HODEI_CONTENT__S3__BUCKET".to_string(),
            "hodei-content".to_string(),
        );
        let config = build_config(environment_source().source(Some(given)))
            .expect("s3 with a bucket is a bootable choice");
        assert_eq!(
            config.content.backend,
            ContentBackend::S3,
            "HODEI_CONTENT__BACKEND must select the object store"
        );
        assert_eq!(
            config
                .content
                .s3
                .as_ref()
                .expect("the env table was built")
                .bucket,
            "hodei-content",
            "HODEI_CONTENT__S3__BUCKET must reach the table"
        );
    }

    fn the_signing_from(toml: &str) -> SigningConfig {
        ::config::Config::builder()
            .add_source(::config::File::from_str(toml, ::config::FileFormat::Toml))
            .build()
            .expect("the table is valid TOML")
            .get::<SigningConfig>("signing")
            .expect("the table deserializes into the signing configuration")
    }

    const THE_SECRET: &str = "0f1e2d3c4b5a69788796a5b4c3d2e1f00f1e2d3c4b5a69788796a5b4c3d2e1f0";

    #[test]
    fn a_deployment_that_says_nothing_has_no_signing_key() {
        let signing = SigningConfig::default();
        signing.validate().expect("an empty ring is valid");
        let ring = signing.the_ring().expect("an empty ring builds");
        assert!(!ring.is_configured(), "no key means no archive URLs");
        assert_eq!(ring.ttl_secs(), crate::signed_url::DEFAULT_TTL_SECS);
    }

    #[test]
    fn the_ring_is_read_from_a_list_of_tables() {
        let signing = the_signing_from(
            r#"
[signing]
ttl_secs = 120
keys = [
  { id = "k2", secret_file = "/run/secrets/k2" },
  { id = "k1", secret_env = "SIGNING_K1" },
]
"#,
        );
        signing.validate().expect("a well formed ring");
        assert_eq!(signing.ttl_secs, 120);
        let ids: Vec<&str> = signing.keys.iter().map(|key| key.id.as_str()).collect();
        assert_eq!(ids, ["k2", "k1"], "the order is the order of signing");
    }

    #[test]
    fn the_ring_is_read_from_the_environment_in_index_order() {
        let mut given = std::collections::HashMap::new();
        for (name, value) in [
            ("HODEI_SIGNING__KEYS__1__ID", "old"),
            ("HODEI_SIGNING__KEYS__1__SECRET_ENV", "SIGNING_OLD"),
            ("HODEI_SIGNING__KEYS__0__ID", "new"),
            ("HODEI_SIGNING__KEYS__0__SECRET_FILE", "/run/secrets/new"),
            ("HODEI_SIGNING__TTL_SECS", "60"),
            ("HODEI_GRAPH__ENDPOINT", "127.0.0.1:9080"),
            ("HODEI_GRAPH__TLS__ENABLED", "false"),
        ] {
            given.insert(name.to_string(), value.to_string());
        }
        let config = build_config(environment_source().source(Some(given)))
            .expect("a ring written in the environment boots");
        let ids: Vec<&str> = config
            .signing
            .keys
            .iter()
            .map(|key| key.id.as_str())
            .collect();
        assert_eq!(ids, ["new", "old"], "index 0 signs");
        assert_eq!(config.signing.ttl_secs, 60);
        assert_eq!(
            config.signing.keys[0].secret_file.as_deref(),
            Some("/run/secrets/new")
        );
    }

    #[test]
    fn a_secret_written_in_the_toml_is_refused_and_never_echoed() {
        let error = ::config::Config::builder()
            .add_source(::config::File::from_str(
                &format!("[signing]\nkeys = [{{ id = \"k1\", secret = \"{THE_SECRET}\" }}]\n"),
                ::config::FileFormat::Toml,
            ))
            .build()
            .expect("valid TOML")
            .get::<SigningConfig>("signing")
            .expect_err("a literal secret is not a field of a key");
        let text =
            explain_config_error(&error, std::path::Path::new("/nonexistent"), "development");
        assert!(!text.contains(THE_SECRET), "the secret leaked: {text}");
    }

    #[test]
    fn the_shape_of_the_ring_is_validated() {
        let key = |id: &str, file: Option<&str>, env: Option<&str>| SigningKeyConfig {
            id: id.to_string(),
            secret_file: file.map(str::to_string),
            secret_env: env.map(str::to_string),
        };
        let ring = |keys: Vec<SigningKeyConfig>, ttl_secs: u64| SigningConfig { keys, ttl_secs };
        let refused = |signing: SigningConfig, needle: &str| {
            let error = signing.validate().expect_err("must be refused").to_string();
            assert!(error.contains(needle), "{needle} not in {error}");
        };
        refused(
            ring(vec![key("a", Some("/f"), Some("E"))], 300),
            "exactly one",
        );
        refused(ring(vec![key("a", None, None)], 300), "exactly one");
        refused(ring(vec![key("a b", Some("/f"), None)], 300), "not valid");
        refused(ring(vec![key("", Some("/f"), None)], 300), "not valid");
        refused(
            ring(
                vec![key("a", Some("/f"), None), key("a", None, Some("E"))],
                300,
            ),
            "repeated",
        );
        refused(ring(vec![key("a", Some(" "), None)], 300), "empty");
        refused(ring(vec![key("a", Some("/f"), None)], 0), "ttl_secs");
        refused(
            ring(
                vec![key("a", Some("/f"), None)],
                crate::signed_url::MAXIMUM_TTL_SECS + 1,
            ),
            "ttl_secs",
        );
        let many = (0..9)
            .map(|index| key(&format!("k{index}"), Some("/f"), None))
            .collect();
        refused(ring(many, 300), "at most");
        ring(
            vec![key("a", Some("/f"), None)],
            crate::signed_url::MAXIMUM_TTL_SECS,
        )
        .validate()
        .expect("the maximum lifetime is allowed");
    }

    #[test]
    fn the_secrets_are_read_from_a_file_or_the_environment() {
        let directory = tempfile::tempdir().expect("a directory");
        let file = directory.path().join("signing-key");
        std::fs::write(&file, format!("{THE_SECRET}\n")).expect("the key file");
        let signing = SigningConfig {
            keys: vec![
                SigningKeyConfig {
                    id: "from-env".into(),
                    secret_file: None,
                    secret_env: Some("A_SECRET_VARIABLE".into()),
                },
                SigningKeyConfig {
                    id: "from-file".into(),
                    secret_file: Some(file.display().to_string()),
                    secret_env: None,
                },
            ],
            ttl_secs: 300,
        };
        let ring = signing
            .the_ring_from(|name| {
                (name == "A_SECRET_VARIABLE").then(|| format!("  {THE_SECRET}\n"))
            })
            .expect("both secrets are readable");
        assert!(ring.is_configured());
        let text = format!("{ring:?} {signing:?}");
        assert!(!text.contains(THE_SECRET), "{text}");
        assert!(!text.contains("A_SECRET_VARIABLE"), "{text}");
        assert!(!text.contains(&file.display().to_string()), "{text}");
    }

    #[test]
    fn a_key_that_cannot_be_used_stops_the_boot_without_echoing_its_secret() {
        let directory = tempfile::tempdir().expect("a directory");
        let short = directory.path().join("short");
        std::fs::write(&short, "too-short-to-be-a-key").expect("the key file");
        let named = |file: Option<String>, env: Option<&str>| SigningConfig {
            keys: vec![SigningKeyConfig {
                id: "k1".into(),
                secret_file: file,
                secret_env: env.map(str::to_string),
            }],
            ttl_secs: 300,
        };
        let error = named(Some(short.display().to_string()), None)
            .the_ring_from(|_| None)
            .expect_err("a short secret");
        assert!(error.contains("at least 32"), "{error}");
        assert!(!error.contains("too-short-to-be-a-key"), "{error}");

        let error = named(Some("/nonexistent/signing-key".into()), None)
            .the_ring_from(|_| None)
            .expect_err("a missing file");
        assert!(
            error.contains("k1") && error.contains("cannot be read"),
            "{error}"
        );

        let error = named(None, Some("UNSET_VARIABLE"))
            .the_ring_from(|_| None)
            .expect_err("an unset variable");
        assert!(error.contains("UNSET_VARIABLE"), "{error}");

        let error = named(None, Some("SHORT_VARIABLE"))
            .the_ring_from(|_| Some("another-short-secret".into()))
            .expect_err("a short secret in the environment");
        assert!(!error.contains("another-short-secret"), "{error}");
    }

    #[test]
    fn the_redaction_of_an_error_covers_the_signing_references() {
        let raw = format!(
            "bad ring: secret_env=SIGNING_K1 secret_file=/run/secrets/k1 secret={THE_SECRET} id=k1"
        );
        let redacted = redact_secrets(&raw);
        for leaked in ["SIGNING_K1", "/run/secrets/k1", THE_SECRET] {
            assert!(!redacted.contains(leaked), "{leaked} leaked: {redacted}");
        }
        assert!(redacted.contains("id=k1"), "{redacted}");
    }
}

#[cfg(test)]
mod repair_config_tests {
    use super::*;

    #[test]
    fn a_zero_repair_ceiling_is_refused_at_boot() {
        let content = ContentConfig {
            repair_max_bytes: 0,
            ..Default::default()
        };
        let error = content.validate().expect_err("zero refuses every repair");
        assert!(error.to_string().contains("repair_max_bytes"), "{error}");
    }

    #[test]
    fn the_repair_source_cannot_be_the_store_or_live_inside_it() {
        let tmp = tempfile::tempdir().unwrap();
        let cas = tmp.path().join("cas");
        std::fs::create_dir_all(cas.join("inner")).unwrap();
        for source in [cas.clone(), cas.join("inner")] {
            let content = ContentConfig {
                cas_path: cas.to_string_lossy().into_owned(),
                repair_source_path: Some(source.to_string_lossy().into_owned()),
                ..Default::default()
            };
            let error = content
                .validate()
                .expect_err("the store is not its own source");
            assert!(error.to_string().contains("repair_source_path"), "{error}");
        }
        let replica = tmp.path().join("replica");
        std::fs::create_dir_all(&replica).unwrap();
        let content = ContentConfig {
            cas_path: cas.to_string_lossy().into_owned(),
            repair_source_path: Some(replica.to_string_lossy().into_owned()),
            ..Default::default()
        };
        content
            .validate()
            .expect("a separate directory is a valid source");
    }

    #[test]
    fn the_migration_destination_is_a_separate_directory_with_sane_ceilings() {
        let tmp = tempfile::tempdir().unwrap();
        let cas = tmp.path().join("cas");
        let replica = tmp.path().join("replica");
        let dest = tmp.path().join("dest");
        for dir in [&cas, &replica, &dest, &cas.join("inner")] {
            std::fs::create_dir_all(dir).unwrap();
        }
        let with = |destination: &std::path::Path| ContentConfig {
            cas_path: cas.to_string_lossy().into_owned(),
            repair_source_path: Some(replica.to_string_lossy().into_owned()),
            migration_destination_path: Some(destination.to_string_lossy().into_owned()),
            ..Default::default()
        };
        for overlapping in [cas.clone(), cas.join("inner"), replica.clone()] {
            let error = with(&overlapping)
                .validate()
                .expect_err("the destination cannot be the origin or the repair source");
            assert!(
                error.to_string().contains("migration_destination_path"),
                "{error}"
            );
        }
        with(&dest)
            .validate()
            .expect("a separate directory is valid");
        let mut inverted = with(&dest);
        inverted.migration_max_request_bytes = inverted.migration_max_blob_bytes - 1;
        assert!(
            inverted.validate().is_err(),
            "request ceiling below blob ceiling"
        );
        let mut zero = with(&dest);
        zero.migration_max_blob_bytes = 0;
        assert!(zero.validate().is_err());
    }

    /// The ceiling of a located read belongs to the READ, and it is
    /// independent of the ceilings of the migration: a healthy content
    /// that a migration would refuse to move is still content the
    /// deployment may serve. A zero ceiling is refused at boot, never
    /// clamped silently.
    #[test]
    fn the_located_read_ceiling_is_independent_of_the_migration_ones() {
        let default = ContentConfig::default();
        assert_eq!(
            default.located_read_max_bytes,
            crate::recovery::located::DEFAULT_LOCATED_READ_MAX_BYTES
        );
        assert!(
            default.located_read_max_bytes > default.migration_max_blob_bytes,
            "the ceiling of a read is not the ceiling of a migration: {} vs {}",
            default.located_read_max_bytes,
            default.migration_max_blob_bytes
        );
        default.validate().expect("the default ceilings are valid");
        let zero = ContentConfig {
            located_read_max_bytes: 0,
            ..Default::default()
        };
        let error = zero
            .validate()
            .expect_err("a zero ceiling is refused at boot");
        assert!(
            error.to_string().contains("located_read_max_bytes"),
            "{error}"
        );
        let declared = ContentConfig {
            located_read_max_bytes: 4 * 1024 * 1024 * 1024,
            ..Default::default()
        };
        declared
            .validate()
            .expect("a declared ceiling of the read is valid");
    }

    /// HSP-418: the second destination BY REFERENCE -- a directory or an
    /// S3-compatible store named in the configuration, never both keys, never
    /// the origin itself.
    #[test]
    fn the_migration_destination_by_reference_is_an_exclusive_validated_choice() {
        let s3 = |bucket: &str, endpoint: Option<&str>, profile: Option<&str>| S3ContentConfig {
            bucket: bucket.to_string(),
            endpoint: endpoint.map(str::to_string),
            region: None,
            tls: true,
            profile: profile.map(str::to_string),
            backend_version: None,
            part_size: None,
            max_inflight_parts: None,
            small_object_threshold: None,
        };
        let tmp = tempfile::tempdir().unwrap();
        let cas = tmp.path().join("cas");
        let second = tmp.path().join("second-store");
        for dir in [&cas, &second, &cas.join("inner")] {
            std::fs::create_dir_all(dir).unwrap();
        }
        let with = |destination: MigrationDestination| ContentConfig {
            cas_path: cas.to_string_lossy().into_owned(),
            migration_destination: Some(destination),
            ..Default::default()
        };
        // A directory by reference behaves like the path form: it must exist
        // and stay clear of the origin.
        with(MigrationDestination::Filesystem {
            path: second.to_string_lossy().into_owned(),
        })
        .validate()
        .expect("a separate directory by reference is valid");
        for overlapping in [cas.clone(), cas.join("inner"), tmp.path().join("missing")] {
            let error = with(MigrationDestination::Filesystem {
                path: overlapping.to_string_lossy().into_owned(),
            })
            .validate()
            .expect_err("the reference destination obeys the path rules");
            assert!(
                error.to_string().contains("migration_destination"),
                "{error}"
            );
        }
        // An S3 destination: a bucket is required, and a foreign profile is
        // refused exactly like the origin's.
        with(MigrationDestination::S3(s3("second-bucket", None, None)))
            .validate()
            .expect("an S3 destination with a bucket is valid");
        let error = with(MigrationDestination::S3(s3("  ", None, None)))
            .validate()
            .expect_err("an S3 destination without a bucket is refused");
        assert!(error.to_string().contains("bucket"), "{error}");
        let error = with(MigrationDestination::S3(s3(
            "second-bucket",
            None,
            Some("minio"),
        )))
        .validate()
        .expect_err("a foreign backend family is refused");
        assert!(error.to_string().contains("profile"), "{error}");
        // The destination is never the origin store: the same bucket and
        // endpoint is the store the deployment already serves.
        let origin_store = ContentConfig {
            cas_path: cas.to_string_lossy().into_owned(),
            backend: ContentBackend::S3,
            s3: Some(s3(
                "same-bucket",
                Some("http://garage:3900"),
                Some("garage"),
            )),
            migration_destination: Some(MigrationDestination::S3(s3(
                "same-bucket",
                Some("http://garage:3900"),
                Some("garage"),
            ))),
            ..Default::default()
        };
        let error = origin_store
            .validate()
            .expect_err("migrating a bucket onto itself is not a migration");
        assert!(error.to_string().contains("DIFFERENT store"), "{error}");
        // A DIFFERENT bucket on the same endpoint is the case the slice is for.
        let s3_to_s3 = ContentConfig {
            backend: ContentBackend::S3,
            s3: Some(s3("origin-bucket", Some("http://garage:3900"), None)),
            migration_destination: Some(MigrationDestination::S3(s3(
                "second-bucket",
                Some("http://garage:3900"),
                None,
            ))),
            ..Default::default()
        };
        s3_to_s3
            .validate()
            .expect("S3 to S3 between different buckets is the case that exists for");
        // One deployment, one destination: the two keys together are an
        // ambiguity nobody decided.
        let mut ambiguous = with(MigrationDestination::Filesystem {
            path: second.to_string_lossy().into_owned(),
        });
        ambiguous.migration_destination_path = Some(second.to_string_lossy().into_owned());
        let error = ambiguous
            .validate()
            .expect_err("both destination keys together are refused");
        assert!(
            error.to_string().contains("ONE migration destination"),
            "{error}"
        );
    }

    /// The identity of a destination is the identity of the PLACE: the same
    /// place spelled twice answers the same reference, whatever the transfer
    /// tuning or the spelling of the endpoint, and two different places never
    /// share one.
    #[test]
    fn the_destination_identity_is_stable_across_spellings_and_tuning() {
        let s3 = |bucket: &str,
                  endpoint: Option<&str>,
                  tls: bool,
                  part_size: Option<u64>|
         -> MigrationDestination {
            MigrationDestination::S3(S3ContentConfig {
                bucket: bucket.to_string(),
                endpoint: endpoint.map(str::to_string),
                region: None,
                tls,
                profile: None,
                backend_version: None,
                part_size,
                max_inflight_parts: None,
                small_object_threshold: None,
            })
        };
        // The endpoint with or without its scheme, with or without the
        // explicit default port, in any case: the same place.
        let plain = s3("vault", Some("minio.internal"), true, None).the_stable_identity();
        for spelled in [
            "minio.internal",
            "HTTPS://MINIO.INTERNAL",
            "https://minio.internal",
            "https://minio.internal:443",
            "https://minio.internal/",
            "https://minio.internal/prefix?x=1",
        ] {
            assert_eq!(
                s3("vault", Some(spelled), true, None).the_stable_identity(),
                plain,
                "the endpoint spelled '{spelled}' names the same place"
            );
        }
        // The transfer tuning never moves the place.
        assert_eq!(
            s3("vault", Some("minio.internal"), true, Some(16 << 20)).the_stable_identity(),
            plain,
            "a transfer tuning is not a different place"
        );
        // A different bucket, host, or port is a different place.
        let others = [
            s3("other", Some("minio.internal"), true, None).the_stable_identity(),
            s3("vault", Some("minio.other"), true, None).the_stable_identity(),
            s3("vault", Some("minio.internal:9000"), true, None).the_stable_identity(),
        ];
        for other in &others {
            assert_ne!(
                &plain, other,
                "a different authority or bucket is another place"
            );
        }
        // A channel whose default port differs names another authority too.
        assert_ne!(
            s3("vault", Some("minio.internal"), false, None).the_stable_identity(),
            plain,
            "the default port of the other channel is another authority"
        );
        // Without a declared endpoint the place is AWS S3 itself, whatever the
        // region: a bucket of AWS S3 is reachable over the regional endpoints.
        let aws = |region: Option<&str>| {
            MigrationDestination::S3(S3ContentConfig {
                bucket: "vault".to_string(),
                endpoint: None,
                region: region.map(str::to_string),
                tls: true,
                profile: None,
                backend_version: None,
                part_size: None,
                max_inflight_parts: None,
                small_object_threshold: None,
            })
            .the_stable_identity()
        };
        assert_eq!(
            aws(None),
            aws(Some("eu-west-1")),
            "the region of AWS S3 is a routing decision, not a different place"
        );
        assert!(
            aws(None).starts_with("s3://s3.amazonaws.com:443/vault"),
            "{}",
            aws(None)
        );
        assert!(
            plain.starts_with("s3://minio.internal:443/vault"),
            "{plain}"
        );
    }

    /// A directory declared by path and by reference answer the same
    /// identity: the two spellings of one directory bind the journal to one
    /// reference. The identity reads nothing but the path itself.
    #[test]
    fn the_path_destination_identity_is_the_canonical_directory() {
        let tmp = tempfile::tempdir().unwrap();
        let inner = tmp.path().join("vault");
        std::fs::create_dir_all(&inner).unwrap();
        let canonical = std::fs::canonicalize(&inner).unwrap();
        let by_path = the_stable_identity_of_path(&inner.to_string_lossy());
        assert_eq!(
            by_path,
            format!("fs://{}", canonical.to_string_lossy()),
            "the identity of an existing directory is its canonical path"
        );
        // The winding spelling of the same directory resolves to the same
        // canonical place.
        let winding =
            the_stable_identity_of_path(&inner.join(".").join("sub").join("..").to_string_lossy());
        assert_eq!(winding, by_path, "a lexical detour is the same directory");
        // A directory that cannot be resolved still answers a stable,
        // absolute reference.
        let missing = the_stable_identity_of_path("/definitely/not/here/vault");
        assert!(missing.starts_with("fs:///"), "{missing}");
        assert_eq!(
            missing,
            the_stable_identity_of_path("/definitely/not/here/vault")
        );
    }
}

#[cfg(test)]
mod trust_cache_config_tests {
    use super::*;

    #[test]
    fn the_default_cache_bound_is_the_documented_one_and_valid() {
        let trust = TrustConfig::default();
        assert_eq!(trust.cache_max_entries, 65_536);
        assert!(trust.validate().is_ok());
    }

    #[test]
    fn the_cache_bound_is_validated_at_both_ends() {
        for (value, ok) in [
            (0, false),
            (1, true),
            (MAX_TRUST_CACHE_ENTRIES, true),
            (MAX_TRUST_CACHE_ENTRIES + 1, false),
        ] {
            let trust = TrustConfig {
                cache_max_entries: value,
                ..TrustConfig::default()
            };
            assert_eq!(trust.validate().is_ok(), ok, "value {value}");
            if !ok {
                assert!(
                    trust
                        .validate()
                        .unwrap_err()
                        .to_string()
                        .contains("trust.cache_max_entries")
                );
            }
        }
    }

    #[test]
    fn an_unknown_trust_field_is_refused_and_the_known_one_is_read() {
        let read = |toml: &str| {
            Config::builder()
                .add_source(File::from_str(toml, ::config::FileFormat::Toml))
                .build()
                .unwrap()
                .try_deserialize::<TrustConfig>()
        };
        assert_eq!(
            read("cache_max_entries = 128").unwrap().cache_max_entries,
            128
        );
        assert!(read("cache_max_entriez = 128").is_err());
        assert!(read("cache_max_entries = -1").is_err());
    }
}

#[cfg(test)]
mod upload_budget_config_tests {
    use super::*;

    #[test]
    fn upload_budget_defaults_are_valid_and_incoherent_values_are_rejected() {
        let defaults = UploadBudgetConfig::default();
        defaults
            .validate(10 * 1024 * 1024)
            .expect("defaults are valid for 10 MiB");
        defaults
            .validate(65_536)
            .expect("defaults remain valid when max_body_size is lowered");

        let zero_meta = UploadBudgetConfig {
            max_metadata_bytes: 0,
            ..Default::default()
        };
        assert!(zero_meta.validate(10 * 1024 * 1024).is_err());

        let zero_payload = UploadBudgetConfig {
            max_payload_bytes: Some(0),
            ..Default::default()
        };
        assert!(zero_payload.validate(10 * 1024 * 1024).is_err());

        let payload_above_server = UploadBudgetConfig {
            max_payload_bytes: Some(20 * 1024 * 1024),
            ..Default::default()
        };
        assert!(payload_above_server.validate(10 * 1024 * 1024).is_err());

        let zero_in_flight = UploadBudgetConfig {
            max_in_flight_bytes: 0,
            ..Default::default()
        };
        assert!(zero_in_flight.validate(10 * 1024 * 1024).is_err());

        let in_flight_below_meta = UploadBudgetConfig {
            max_metadata_bytes: 512 * 1024,
            max_in_flight_bytes: 256 * 1024,
            ..Default::default()
        };
        assert!(in_flight_below_meta.validate(10 * 1024 * 1024).is_err());

        let zero_slots = UploadBudgetConfig {
            max_concurrent_uploads: 0,
            ..Default::default()
        };
        assert!(zero_slots.validate(10 * 1024 * 1024).is_err());

        let zero_retry = UploadBudgetConfig {
            retry_after_secs: 0,
            ..Default::default()
        };
        assert!(zero_retry.validate(10 * 1024 * 1024).is_err());

        // acquire_timeout_ms = 0 is valid (non-blocking fail-closed mode).
        let non_blocking = UploadBudgetConfig {
            acquire_timeout_ms: 0,
            ..Default::default()
        };
        non_blocking
            .validate(10 * 1024 * 1024)
            .expect("zero timeout means non-blocking try_acquire");

        // Unknown fields are refused.
        let read = |toml: &str| {
            Config::builder()
                .add_source(File::from_str(toml, ::config::FileFormat::Toml))
                .build()
                .unwrap()
                .try_deserialize::<UploadBudgetConfig>()
        };
        assert!(read("unknown_key = 1").is_err());
        assert_eq!(
            read("max_metadata_bytes = 65536\nmax_concurrent_uploads = 4")
                .unwrap()
                .max_concurrent_uploads,
            4
        );
    }

    #[test]
    fn upload_budget_environment_overrides_are_honored() {
        let mut overrides: std::collections::HashMap<String, String> = [
            ("HODEI_SERVER__PORT", "41535"),
            ("HODEI_SERVER__HOST", "127.0.0.1"),
            ("HODEI_DATABASE__DB_TYPE", "dgraph"),
            ("HODEI_GRAPH__ENDPOINT", "127.0.0.1:9080"),
            ("HODEI_GRAPH__TLS__ENABLED", "false"),
            ("HODEI_SCHEMA__REGISTER_IAM_ON_STARTUP", "true"),
            ("HODEI_LOGGING__LEVEL", "warn"),
        ]
        .into_iter()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect();
        overrides.insert(
            "HODEI_UPLOAD_BUDGET__MAX_METADATA_BYTES".to_string(),
            "131072".to_string(),
        );
        overrides.insert(
            "HODEI_UPLOAD_BUDGET__MAX_PAYLOAD_BYTES".to_string(),
            "2097152".to_string(),
        );
        overrides.insert(
            "HODEI_UPLOAD_BUDGET__MAX_IN_FLIGHT_BYTES".to_string(),
            "16777216".to_string(),
        );
        overrides.insert(
            "HODEI_UPLOAD_BUDGET__MAX_CONCURRENT_UPLOADS".to_string(),
            "4".to_string(),
        );
        overrides.insert(
            "HODEI_UPLOAD_BUDGET__ACQUIRE_TIMEOUT_MS".to_string(),
            "250".to_string(),
        );
        overrides.insert(
            "HODEI_UPLOAD_BUDGET__RETRY_AFTER_SECS".to_string(),
            "3".to_string(),
        );

        let config = build_config(environment_source().source(Some(overrides)))
            .expect("upload_budget environment overrides must parse");
        assert_eq!(config.upload_budget.max_metadata_bytes, 131_072);
        assert_eq!(config.upload_budget.max_payload_bytes, Some(2_097_152));
        assert_eq!(config.upload_budget.max_in_flight_bytes, 16_777_216);
        assert_eq!(config.upload_budget.max_concurrent_uploads, 4);
        assert_eq!(config.upload_budget.acquire_timeout_ms, 250);
        assert_eq!(config.upload_budget.retry_after_secs, 3);
    }
}

/// The joint per-replica data-plane configuration tests (HSP-403).
///
/// Deliberate RED state: `profile`, the limits per class,
/// `deployment_replicas`, the `[resources.limits]` table, the S3 part
/// size and `the_joint_limits` do not exist yet (E0599); this module
/// fixes the verifiable configuration contract, not the delivery.
#[cfg(test)]
mod hsp403_data_plane_config_tests {
    use super::*;

    fn the_upload_budget_from(toml: &str) -> UploadBudgetConfig {
        let built = ::config::Config::builder()
            .add_source(::config::File::from_str(
                &format!("[upload_budget]\n{toml}"),
                ::config::FileFormat::Toml,
            ))
            .build()
            .expect("the table is valid TOML");
        built
            .get::<UploadBudgetConfig>("upload_budget")
            .expect("the table deserializes into the upload budget configuration")
    }

    /// The content table read as the service would read it from a TOML,
    /// the same way the content tests read it.
    fn the_content_table_from(toml: &str) -> ContentConfig {
        let built = ::config::Config::builder()
            .add_source(::config::File::from_str(toml, ::config::FileFormat::Toml))
            .build()
            .expect("the table is valid TOML");
        built
            .get::<ContentConfig>("content")
            .expect("the table deserializes into the content configuration")
    }

    /// A base the whole validation can run over: the graph profile the
    /// service requires, everything else default.
    fn an_app_config_with_graph() -> AppConfig {
        AppConfig {
            graph: Some(hodei_graph_client::GraphClientConfig {
                endpoint: "127.0.0.1:9080".to_string(),
                tls: hodei_graph_client::GraphTlsConfig {
                    enabled: false,
                    ca_cert_path: None,
                    client_cert_path: None,
                    client_key_path: None,
                    server_name: None,
                },
                credentials: None,
                connect_timeout_ms: 5_000,
                request_timeout_ms: 30_000,
                namespace: 0,
            }),
            ..AppConfig::default()
        }
    }

    /// AC#4: the three named profiles are valid and resolve coherent
    /// joint limits; the absent profile is `balanced` (backward
    /// compatible: a deployment that says nothing gets what it had plus
    /// the joint classes).
    #[test]
    fn the_three_profiles_resolve_joint_limits_and_absent_is_balanced() {
        for name in ["lean", "balanced", "throughput"] {
            let config = the_upload_budget_from(&format!(
                "max_in_flight_bytes = 33554432\nprofile = \"{name}\"\n"
            ));
            config
                .validate(64 * 1024 * 1024)
                .expect("the profile is valid");
            let joint = config
                .the_joint_limits()
                .expect("a valid config resolves its joint limits");
            assert_eq!(joint.replicas, 1, "one replica by default");
            assert!(
                joint.max_concurrent_validations >= 1
                    && joint.max_multipart_sessions >= 1
                    && joint.max_maintenance_transfers >= 1,
                "every class keeps at least one turn ({name})"
            );
            assert!(
                joint.max_maintenance_bytes <= 33_554_432,
                "the maintenance share never exceeds the pool ({name})"
            );
            assert!(
                joint.max_multipart_bytes <= 33_554_432,
                "the multipart cap never exceeds the pool ({name})"
            );
        }
        let absent = the_upload_budget_from("max_in_flight_bytes = 33554432\n");
        absent
            .validate(64 * 1024 * 1024)
            .expect("the absent profile is valid");
        assert_eq!(
            absent.the_joint_limits().expect("resolved").profile_name(),
            "balanced",
            "the absent profile is balanced"
        );
    }

    /// AC#4: a profile outside the declared names is refused with the
    /// families, the same fail-closed shape the S3 capability profile
    /// uses (HSP-402): an incompatible profile is never guessed.
    #[test]
    fn an_unknown_budget_profile_is_refused_with_the_names() {
        let config = the_upload_budget_from("profile = \"turbo\"\n");
        let error = config
            .validate(64 * 1024 * 1024)
            .expect_err("a profile outside the names is not a guess");
        let said = error.to_string();
        assert!(
            said.contains("profile")
                && said.contains("lean")
                && said.contains("balanced")
                && said.contains("throughput"),
            "the refusal names the field and the declared profiles: {said}"
        );
    }

    /// AC#4: zero turns or zero replicas are refused; the declared
    /// unlimited (per-account 0, spool 0) is VALID and documented: 0 is
    /// a declaration about scope, not a broken ceiling.
    #[test]
    fn zero_turns_are_refused_and_declared_unlimited_is_valid() {
        let pool = 32 * 1024 * 1024;
        for (toml, field) in [
            (
                "max_concurrent_validations = 0",
                "max_concurrent_validations",
            ),
            ("max_multipart_sessions = 0", "max_multipart_sessions"),
            ("max_maintenance_transfers = 0", "max_maintenance_transfers"),
            ("deployment_replicas = 0", "deployment_replicas"),
        ] {
            let config = the_upload_budget_from(&format!("max_in_flight_bytes = {pool}\n{toml}\n"));
            let error = config
                .validate(64 * 1024 * 1024)
                .expect_err(&format!("{field} = 0 is refused"));
            assert!(
                error.to_string().contains(field),
                "the refusal names the field: {error}"
            );
        }
        let unlimited = the_upload_budget_from(&format!(
            "max_in_flight_bytes = {pool}\nmax_concurrent_per_account = 0\nmax_spool_bytes = 0\n"
        ));
        unlimited
            .validate(64 * 1024 * 1024)
            .expect("0 per-account and 0 spool are the declared unlimited");
    }

    /// AC#4: overflow and nonsense ceilings fail explicitly: a class cap
    /// past the semaphore's permit range or past the pool itself cannot
    /// start silently.
    #[test]
    fn overflow_and_caps_above_the_pool_fail_explicitly() {
        let pool = 16 * 1024 * 1024;
        let overflow = the_upload_budget_from(&format!(
            "max_in_flight_bytes = {pool}\nmax_maintenance_bytes = 8589934592\n"
        ));
        let error = overflow
            .validate(64 * 1024 * 1024)
            .expect_err("past u32::MAX there is no semaphore");
        assert!(
            error.to_string().contains("max_maintenance_bytes"),
            "the refusal names the field: {error}"
        );
        // Equality buys the whole pool too (goldfish P2-B): the class
        // holds a SHARE, never the whole, and the refusal names the
        // class.
        let whole_multipart = the_upload_budget_from(&format!(
            "max_in_flight_bytes = {pool}\nmax_multipart_bytes = {pool}\n"
        ));
        let error = whole_multipart
            .validate(64 * 1024 * 1024)
            .expect_err("a multipart cap equal to the pool is the whole pool");
        assert!(
            error.to_string().contains("max_multipart_bytes")
                && error.to_string().contains("multipart"),
            "the refusal names the field and the class: {error}"
        );
        let whole_maintenance = the_upload_budget_from(&format!(
            "max_in_flight_bytes = {pool}\nmax_maintenance_bytes = {pool}\n"
        ));
        let error = whole_maintenance
            .validate(64 * 1024 * 1024)
            .expect_err("a maintenance cap equal to the pool is the whole pool");
        assert!(
            error.to_string().contains("max_maintenance_bytes")
                && error.to_string().contains("maintenance"),
            "the refusal names the field and the class: {error}"
        );
        // One byte below the pool stays coherent: a share, not the whole.
        let a_share = the_upload_budget_from(&format!(
            "max_in_flight_bytes = {pool}\nmax_multipart_bytes = {}\nmax_maintenance_bytes = {}\n",
            pool - 1,
            pool - 1
        ));
        a_share
            .validate(64 * 1024 * 1024)
            .expect("a share below the pool is the coherent class");
        let past_pool = the_upload_budget_from(&format!(
            "max_in_flight_bytes = {pool}\nmax_multipart_bytes = {}\n",
            pool + 1
        ));
        let error = past_pool
            .validate(64 * 1024 * 1024)
            .expect_err("a class cap past the pool is incoherent");
        assert!(
            error.to_string().contains("max_in_flight_bytes"),
            "the refusal names the pool the cap exceeds: {error}"
        );
    }

    /// AC#4: every profile has a minimum memory: `balanced` over a 1 MiB
    /// pool cannot keep its coherent classes and fails with its name.
    #[test]
    fn a_profile_with_memory_below_its_minimum_fails_with_its_name() {
        let tiny =
            the_upload_budget_from("max_in_flight_bytes = 1048576\nprofile = \"balanced\"\n");
        let error = tiny
            .validate(64 * 1024 * 1024)
            .expect_err("balanced over 1 MiB cannot keep its classes");
        assert!(
            error.to_string().contains("balanced"),
            "the refusal names the profile and its minimum: {error}"
        );
        let lean = the_upload_budget_from("max_in_flight_bytes = 1048576\nprofile = \"lean\"\n");
        lean.validate(64 * 1024 * 1024)
            .expect("lean is coherent over 1 MiB");
    }

    /// AC#4 + the S3 multipart limits: the part size keeps the S3
    /// minimum of five megabytes, there cannot be zero in-flight parts,
    /// and the multipart class must fit at least one full session (the
    /// parts pending and the one being built) when the S3 backend is
    /// declared. Incompatible combinations fail naming both sides.
    #[test]
    fn the_s3_part_configuration_is_validated_against_the_multipart_class() {
        let config = the_content_table_from(
            r#"
[content]
backend = "s3"
[content.s3]
bucket = "hodei-content"
part_size = 4194304
"#,
        );
        let error = config
            .validate()
            .expect_err("the S3 part minimum is five megabytes");
        assert!(
            error.to_string().contains("part_size"),
            "the refusal names the field: {error}"
        );

        let config = the_content_table_from(
            r#"
[content]
backend = "s3"
[content.s3]
bucket = "hodei-content"
max_inflight_parts = 0
"#,
        );
        let error = config
            .validate()
            .expect_err("there cannot be zero in-flight parts");
        assert!(
            error.to_string().contains("max_inflight_parts"),
            "the refusal names the field: {error}"
        );

        // Defaults are valid and coherent: the store's own part budget
        // (8 MiB x (4 + 1) = 40 MiB) must fit the multipart class of a
        // pool that declares the S3 backend and a balanced profile.
        let config = the_content_table_from(
            r#"
[content]
backend = "s3"
[content.s3]
bucket = "hodei-content"
"#,
        );
        config.validate().expect("the defaults are valid");

        let mut app = an_app_config_with_graph();
        app.content = the_content_table_from(
            r#"
[content]
backend = "s3"
[content.s3]
bucket = "hodei-content"
"#,
        );
        app.upload_budget = the_upload_budget_from(
            "max_in_flight_bytes = 104857600\nmax_multipart_bytes = 1048576\n",
        );
        let error = app
            .validate()
            .expect_err("one session of parts does not fit the multipart class");
        assert!(
            error.to_string().contains("max_multipart_bytes") && error.to_string().contains("part"),
            "the refusal names the class cap and the session it cannot hold: {error}"
        );
    }

    /// AC#2 + AC#4: `[resources.limits] memory_bytes` is the deployment's
    /// real memory: the joint budget plus the DECLARED uncovered margin
    /// (SDK windows, TLS buffers, allocator overhead) has to fit inside
    /// it; a budget that eats the whole container is refused with both
    /// numbers.
    #[test]
    fn the_budget_and_its_declared_margin_must_fit_resources_limits() {
        let mut app = an_app_config_with_graph();
        app.upload_budget = the_upload_budget_from("max_in_flight_bytes = 134217728\n");
        app.resources = Some(ResourcesConfig {
            limits: ResourceLimits {
                memory_bytes: Some(268435456),
            },
        });
        app.validate()
            .expect("128 MiB of pool + the declared margin fits 256 MiB");

        app.resources = Some(ResourcesConfig {
            limits: ResourceLimits {
                memory_bytes: Some(150994944),
            },
        });
        let error = app
            .validate()
            .expect_err("144 MiB of need does not fit 144 MiB of container");
        let said = error.to_string();
        assert!(
            said.contains("memory_bytes") && said.contains("margin"),
            "the refusal names the limit and the declared margin: {said}"
        );
    }

    /// The deployment ceiling is EXPOSED, per replica x replicas, never
    /// a semaphore: the resolved limits carry the replicas and the
    /// ceiling is their product.
    #[test]
    fn the_deployment_ceiling_is_per_replica_times_replicas() {
        let pool = 8 * 1024 * 1024;
        let config = the_upload_budget_from(&format!(
            "max_in_flight_bytes = {pool}\ndeployment_replicas = 3\nmax_concurrent_per_account = 0\nmax_spool_bytes = 0\n"
        ));
        config
            .validate(64 * 1024 * 1024)
            .expect("replicas are a declaration, not a semaphore");
        let joint = config.the_joint_limits().expect("resolved");
        assert_eq!(joint.replicas, 3);
        assert_eq!(joint.per_replica_bytes, pool);
        assert_eq!(joint.the_deployment_ceiling(), pool * 3);
    }

    /// AC#4: the credentials stay outside the TOML: a table that carries
    /// fake credential keys reads EXACTLY like the table without them,
    /// because there is no field that could consume them.
    #[test]
    fn no_credential_key_of_the_s3_table_is_consumed() {
        let clean = the_content_table_from(
            r#"
[content]
backend = "s3"
[content.s3]
bucket = "hodei-content"
"#,
        );
        let with_fake_credentials = the_content_table_from(
            r#"
[content]
backend = "s3"
[content.s3]
bucket = "hodei-content"
access_key = "AKIAIOSFODNN7EXAMPLE"
secret_key = "wJalrXUtnFEMI"
"#,
        );
        assert_eq!(
            serde_json::to_value(&clean).expect("the table serializes"),
            serde_json::to_value(&with_fake_credentials).expect("the table serializes"),
            "no credential key reaches the configuration"
        );
    }
}
