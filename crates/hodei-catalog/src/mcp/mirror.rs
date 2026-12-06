//! The mirror of an upstream MCP registry (HSP-380).
//!
//! A **mirror** is not a proxy of a session and not a cache of binaries: it
//! is a **copy of the descriptors** that an upstream registry publishes, with
//! the provenance of every copy and a revision that decides whether the copy
//! is served.
//!
//! # What it is
//!
//! The mirror reads the **reading** dialect of an upstream MCP registry
//! (the one measured in `docs/community/mcp-registry-upstream.md`), page by
//! page, and stores what it reads in the catalog of the account:
//!
//! - the **document** of the manufacturer, **verbatim**: the mirror does not
//!   rewrite it, does not re-sign it and does not compose one of its own.
//!   The digest that identifies the copy is the digest of the
//!   manufacturer's document;
//! - the **record**: the provenance (which upstream, which status, which
//!   revision of the manufacturer it carries, when it was read), the
//!   **revision** (who approved it, and whether the approval was revoked)
//!   and the state of its packages.
//!
//! # What it is not
//!
//! - It is **not** a proxy of a session: no MCP session is proxied, and no
//!   server is ever run.
//! - It does **not** download remotes: a mirrored descriptor never triggers
//!   a download.
//! - It does **not** execute any instruction that comes with a descriptor.
//! - It does **not** let the addresses of a descriptor decide where the
//!   service goes: the destination is the **configured** upstream, and that
//!   destination is judged by the egress policy of the deployment.
//!
//! # Synchronization
//!
//! The synchronization is **paginated**, **idempotent** and **resumable**:
//!
//! - it is paginated because the upstream paginates, and its cursor is
//!   **opaque**: it is stored and re-sent, never built;
//! - it is idempotent because reading the same page again produces the same
//!   state: a document that is already there with the same digest is not
//!   written again;
//! - it is resumable because the state keeps the **cursor** and the
//!   **watermark** (`updated_since`), and a run that stops at its page limit
//!   leaves both where they were, so that the next run asks the upstream
//!   exactly the same thing and continues where this one stopped.
//!
//! The watermark is the `updated_since` that the upstream filters with, and
//! it only moves when a run **completes**: a run that is cut short keeps the
//! old watermark and the cursor, because the upstream's `updated_since`
//! implies `include_deleted` and that is what makes a retirement visible
//! instead of lost.

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::{ServerName, version_is_sane};

/// The key of the catalog repository that holds the mirror of an account.
///
/// The descriptors of the mirror live in a repository of the account, so
/// that the catalog, the audit trail and the garbage collector know about
/// them without knowing about MCP. It is a repository of the `raw` format:
/// a mirrored document is a document at a path.
pub const MIRROR_REPOSITORY_KEY: &str = "mcp-mirror";

/// The default number of records a page of the upstream brings.
pub const DEFAULT_PAGE_LIMIT: usize = 30;

/// The maximum number of records a page of the upstream brings.
///
/// It is the same ceiling that the private registry puts on its own listing:
/// a page that brings more than a hundred records is not a page a client
/// can hold.
pub const MAX_PAGE_LIMIT: usize = 100;

/// The default number of pages one run of the synchronization reads.
pub const DEFAULT_MAX_PAGES: usize = 10;

/// The maximum number of pages one run of the synchronization reads.
pub const MAX_PAGES_CEILING: usize = 1_000;

/// The default validity of a synced descriptor, in seconds.
pub const DEFAULT_TTL_SECS: u64 = 3_600;

/// The maximum validity of a synced descriptor, in seconds.
pub const MAX_TTL_SECS: u64 = 86_400;

/// The key of the `_meta` of the upstream that carries the state of a record.
pub const REGISTRY_META: &str = "io.modelcontextprotocol.registry/official";

// ---------------------------------------------------------------------------
// The state of a descriptor in the upstream
// ---------------------------------------------------------------------------

/// The state of a descriptor in the upstream.
///
/// The upstream declares three: `active` (visible), `deprecated` (visible,
/// with a warning) and `deleted` (hidden from the listings by default).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum UpstreamStatus {
    /// The descriptor is published and visible.
    Active,
    /// The descriptor is published but deprecated: it is still visible, with
    /// a warning.
    Deprecated,
    /// The descriptor is retired: the upstream hides it from its listings.
    Deleted,
}

impl UpstreamStatus {
    /// The status, if the upstream declares one of the three.
    ///
    /// A status that is not one of the three is **not** read as `active`:
    /// an unreadable state fails on the closed side, because a descriptor
    /// whose state nobody can read is not a descriptor that may be served.
    pub fn parse(text: &str) -> Option<Self> {
        match text {
            "active" => Some(Self::Active),
            "deprecated" => Some(Self::Deprecated),
            "deleted" => Some(Self::Deleted),
            _ => None,
        }
    }

    /// The status, as it goes on the wire.
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Active => "active",
            Self::Deprecated => "deprecated",
            Self::Deleted => "deleted",
        }
    }

    /// Whether the descriptor is in the listings of the upstream by default.
    pub fn is_listed(&self) -> bool {
        !matches!(self, Self::Deleted)
    }
}

// ---------------------------------------------------------------------------
// The revision of a synced descriptor
// ---------------------------------------------------------------------------

/// The revision of a synced descriptor: who approved it, and whether the
/// approval was revoked.
///
/// A descriptor that is synchronized is **pending**: the synchronization
/// publishes nothing that a client can see. The approval is a separate,
/// deliberate act, and its revocation is a separate act too.
///
/// The rules are the ones of the trust grants ([`crate::trust`]): an
/// approval that is revoked does not come back by repeating itself, and
/// approving again is a **new decision** of a new actor.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum Approval {
    /// Nobody has approved it yet.
    #[default]
    Pending,
    /// Somebody approved it.
    Approved {
        /// Who approved it.
        by: String,
        /// When.
        at: DateTime<Utc>,
    },
    /// The approval was revoked.
    Revoked {
        /// Who revoked it.
        by: String,
        /// When.
        at: DateTime<Utc>,
        /// Why, if they said so.
        reason: Option<String>,
    },
}

impl Approval {
    /// Whether the descriptor is approved and the approval stands.
    pub fn is_approved(&self) -> bool {
        matches!(self, Self::Approved { .. })
    }

    /// Approves the descriptor.
    ///
    /// Approving an approved descriptor does not change it: the approval
    /// that stands is the first one, and repeating the act is not a new
    /// decision. Approving a revoked descriptor **is** a new decision, and
    /// it says who took it and when.
    pub fn approve(&mut self, by: &str, at: DateTime<Utc>) {
        if self.is_approved() {
            return;
        }
        *self = Self::Approved {
            by: by.to_string(),
            at,
        };
    }

    /// Revokes the approval.
    ///
    /// Revoking what is not approved is not a contradiction: it says that
    /// nobody may serve it, which is what the caller wanted.
    pub fn revoke(&mut self, by: &str, at: DateTime<Utc>, reason: Option<&str>) {
        *self = Self::Revoked {
            by: by.to_string(),
            at,
            reason: reason.map(str::to_string),
        };
    }
}

// ---------------------------------------------------------------------------
// The state of the packages of a synced descriptor
// ---------------------------------------------------------------------------

/// What this deployment can do with a package of a mirrored descriptor.
///
/// The distinction that matters is between a **catalog of descriptors** and
/// a **cache of binaries**: a mirrored descriptor is not a downloaded
/// package, and the state of the package says so explicitly.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum PackageState {
    /// The package is **hosted** by this deployment.
    Hosted {
        /// The repository of the account that holds it.
        repository: String,
        /// The digest of the artifact in the catalog.
        digest: String,
    },
    /// The package can be fetched through the **mirror** of this deployment
    /// for that ecosystem.
    ///
    /// The mirror is a repository of the account in `proxy` mode: the
    /// deployment resolves it against the upstream of that repository, with
    /// its own egress policy. Nothing is downloaded by the synchronization.
    Mirrorable {
        /// The repository of the account that mirrors that ecosystem.
        repository: String,
        /// The format of the repository.
        format: String,
        /// The path of the package in that surface, when it can be computed
        /// without asking the upstream.
        path: Option<String>,
    },
    /// The package is a reference to a registry that is **not** this one, and
    /// this deployment neither hosts it nor mirrors it.
    ///
    /// Nothing is downloaded: the mirror does not fetch packages on its own.
    NotVendored,
    /// The package would be fetched through the mirror of this deployment,
    /// but the deployment **cannot reach the upstream now**.
    ///
    /// It is the honest state of a deployment that is offline: the
    /// descriptor is there, and the bytes are not.
    NotReadyOffline,
}

/// A package of a mirrored descriptor, and what this deployment can do with
/// it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PackageLink {
    /// The kind of registry the package comes from.
    pub registry_type: String,
    /// The name of the package.
    pub identifier: String,
    /// The version the descriptor declares, if it declares one.
    pub version: Option<String>,
    /// The digest the descriptor declares, if it declares one.
    pub file_sha256: Option<String>,
    /// The address of the registry the package comes from.
    pub registry_base_url: Option<String>,
    /// What this deployment can do with it.
    pub state: PackageState,
}

impl PackageLink {
    /// The link of a package of a document, with the state that says it is
    /// not vendored.
    ///
    /// It is the state of a package that this deployment does not host and
    /// does not mirror: the reference is recorded and nothing is promised.
    pub fn of(
        registry_type: &str,
        identifier: &str,
        version: Option<&str>,
        file_sha256: Option<&str>,
        registry_base_url: Option<&str>,
    ) -> Self {
        Self {
            registry_type: registry_type.to_string(),
            identifier: identifier.to_string(),
            version: version.map(str::to_string),
            file_sha256: file_sha256.map(str::to_string),
            registry_base_url: registry_base_url.map(str::to_string),
            state: PackageState::NotVendored,
        }
    }
}

// ---------------------------------------------------------------------------
// The provenance and the record
// ---------------------------------------------------------------------------

/// Where a mirrored descriptor came from.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Provenance {
    /// The identifier of the upstream it was read from.
    pub upstream_id: String,
    /// The base of that upstream, as it was configured.
    pub upstream_base: String,
    /// The state the upstream declares for it.
    pub status: UpstreamStatus,
    /// The warning the upstream declares with it, if it declares one.
    pub status_message: Option<String>,
    /// When the upstream published it, if it says so.
    pub published_at: Option<DateTime<Utc>>,
    /// Whether the upstream marks it as the latest version of its server.
    ///
    /// The mark is the upstream's, and it is **kept**: the order of the
    /// listing of the upstream is textual, and the mark is calculated by
    /// precedence. The mirror does not recalculate it, because a recalculation
    /// would be a second rule of `latest` (see
    /// `docs/community/mcp-registry-upstream.md`).
    pub is_latest: bool,
    /// When the upstream last **moved** the descriptor, if it says so.
    ///
    /// It is the **revision** of the manufacturer: the moment the watermark
    /// of the synchronization follows, conserved here so that the domain
    /// decides whether one reading is newer than another with it — and not
    /// with [`Self::retrieved_at`], which is the local moment a run built
    /// its record, and says nothing about how fresh the upstream's answer
    /// was. Two runs that read different listings are ordered by this
    /// moment, whatever order they built their records in.
    ///
    /// An absent revision is the revision of a record persisted before the
    /// mirror conserved it (or an upstream that does not declare it): the
    /// comparisons treat it as the beginning of time.
    #[serde(default)]
    pub upstream_updated_at: Option<DateTime<Utc>>,
    /// When the mirror read it.
    pub retrieved_at: DateTime<Utc>,
    /// The digest of the manufacturer's document.
    pub document_digest: String,
}

/// Whether `one` carries a **newer revision** of the manufacturer than
/// `other`.
///
/// The revision is the upstream's own [`Provenance::upstream_updated_at`]:
/// the moment of the last movement the watermark follows. It is the only
/// authority over which reading of the upstream is the fresher one — the
/// local retrieval moment says when a record was built, not how fresh the
/// answer it came from was, and a run that read **earlier** can still
/// build its record **later**.
///
/// An absent revision is the beginning of time: a reading that carries a
/// revision is newer than one that does not, and two readings without one
/// are of the same age — neither wins.
pub fn the_newer_revision(one: &Provenance, other: &Provenance) -> bool {
    match (one.upstream_updated_at, other.upstream_updated_at) {
        (Some(one), Some(other)) => one > other,
        (Some(_), None) => true,
        (None, _) => false,
    }
}

/// A mirrored descriptor, as the mirror knows it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MirrorRecord {
    /// The name of the server.
    pub name: String,
    /// The version of the server.
    pub version: String,
    /// Where it came from.
    pub provenance: Provenance,
    /// The revision: who approved it.
    pub approval: Approval,
    /// Its packages, and what this deployment can do with them.
    pub packages: Vec<PackageLink>,
    /// Until when the copy is fresh.
    pub valid_until: Option<DateTime<Utc>>,
}

impl MirrorRecord {
    /// Whether the record may be served to a client of the private listing.
    ///
    /// Three conditions and no charity: it has to be **approved**, the
    /// upstream must not have **retired** it, and it must not be **stale**.
    ///
    /// The staleness is the TTL: a copy that was not refreshed within its
    /// validity is still known, but it is not promised, and a deployment
    /// that cannot refresh it says so instead of serving it as if it were
    /// fresh.
    pub fn is_servable(&self, now: DateTime<Utc>) -> bool {
        self.is_visible(now) && self.is_fresh(now)
    }

    /// Whether the record is in the private listing: approved and not
    /// retired by the upstream.
    pub fn is_visible(&self, _now: DateTime<Utc>) -> bool {
        self.approval.is_approved() && self.provenance.status.is_listed()
    }

    /// Whether the copy is fresh.
    pub fn is_fresh(&self, now: DateTime<Utc>) -> bool {
        self.valid_until.is_none_or(|until| until > now)
    }
}

// ---------------------------------------------------------------------------
// The state of the synchronization
// ---------------------------------------------------------------------------

/// What one run of the synchronization did.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SyncReport {
    /// The identifier of the upstream that was read.
    pub upstream_id: String,
    /// How many pages were read.
    pub pages: usize,
    /// How many records the upstream sent.
    pub records: usize,
    /// How many copies were written.
    pub created: usize,
    /// How many copies were already there, unchanged.
    pub unchanged: usize,
    /// How many copies were retired (the upstream says `deleted`).
    pub retired: usize,
    /// How many records the upstream sent that the mirror refused.
    pub refused: usize,
    /// How many copies the upstream changed and the mirror did not rewrite.
    pub conflicts: usize,
    /// Whether the run reached the end of the listing.
    pub completed: bool,
    /// The cursor the run started from, if it resumed one.
    pub resumed_from: Option<String>,
    /// The cursor of the next page, if there is one.
    pub next_cursor: Option<String>,
    /// The watermark the run asked the upstream with.
    pub updated_since: Option<DateTime<Utc>>,
    /// The watermark the run leaves behind.
    pub watermark: Option<DateTime<Utc>>,
    /// The greatest moment of the upstream the run observed, whether it
    /// completed or not: the **checkpoint** it leaves behind. It is the
    /// observed story; [`Self::watermark`] is the confirmed one.
    #[serde(default)]
    pub observed_watermark: Option<DateTime<Utc>>,
}

/// The state of the synchronization of an upstream.
///
/// It is what makes the synchronization **resumable**: the cursor is the
/// upstream's own, opaque, and the watermark is the moment the next run
/// filters from.
///
/// The state separates two moments, and neither substitutes the other:
/// the **confirmed** filter ([`Self::updated_since`]) is the moment the
/// next run asks the upstream with, and it only moves when a run
/// **completes**; the **checkpoint** ([`Self::observed_since`]) is the
/// greatest moment any run observed, even one that stopped at its page
/// limit. A run that is cut short has already seen moments of the
/// upstream, and the run that resumes reads the **rest** of the listing —
/// the pages the cut run read are not read again. Without the checkpoint
/// those observed moments are lost, and the run that follows asks the
/// upstream for what another run already saw.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MirrorState {
    /// The identifier of the upstream.
    pub upstream_id: String,
    /// The cursor of the next page, as the upstream wrote it.
    pub cursor: Option<String>,
    /// The moment the next run filters from: the **confirmed** watermark,
    /// moved only by a run that completed.
    pub updated_since: Option<DateTime<Utc>>,
    /// The greatest moment any run observed: the **checkpoint**. A run
    /// that does not complete still commits what it saw, so the moment is
    /// never lost to the run that resumes.
    #[serde(default)]
    pub observed_since: Option<DateTime<Utc>>,
    /// When the last run happened.
    pub last_run_at: Option<DateTime<Utc>>,
    /// What the last run did.
    pub last_report: Option<SyncReport>,
}

impl MirrorState {
    /// The state of an upstream that has never been read.
    pub fn of(upstream_id: &str) -> Self {
        Self {
            upstream_id: upstream_id.to_string(),
            cursor: None,
            updated_since: None,
            observed_since: None,
            last_run_at: None,
            last_report: None,
        }
    }
}

/// The state that survives when a **completed** run loses the race of its
/// own commit: it read the state at a moment, and another run committed
/// since, so its write arrives with a precondition that no longer holds.
///
/// The surviving state is not the stale one and not the fresh one, it is
/// the one that keeps every promise:
///
/// - the confirmed watermark is the **greatest** of the two moments, and
///   it never moves backwards: a run that asks the upstream with an older
///   moment asks for less than what another run already saw;
/// - the checkpoint is the **greatest** of the two observations, and it
///   never moves backwards either: what any run observed, the state
///   keeps;
/// - the cursor is **cleared**: a run that completed read the listing to
///   its end, and its pass invalidates any cursor a partial run left
///   behind — the next run starts from the beginning, with the greatest
///   moment, and a pass with `updated_since` sees the retirements;
/// - the run that went last tells the story: its moment and its report
///   stand.
pub fn the_surviving_state(stored: &MirrorState, mine: &MirrorState) -> MirrorState {
    MirrorState {
        upstream_id: stored.upstream_id.clone(),
        cursor: None,
        updated_since: the_later_moment(stored.updated_since, mine.updated_since),
        observed_since: the_later_moment(stored.observed_since, mine.observed_since),
        last_run_at: the_later_moment(stored.last_run_at, mine.last_run_at),
        last_report: if mine.last_run_at >= stored.last_run_at {
            mine.last_report.clone()
        } else {
            stored.last_report.clone()
        },
    }
}

/// The greatest of two moments, where an absent moment is the beginning
/// of time: the greater always stands.
fn the_later_moment(
    one: Option<DateTime<Utc>>,
    other: Option<DateTime<Utc>>,
) -> Option<DateTime<Utc>> {
    match (one, other) {
        (Some(one), Some(other)) => Some(one.max(other)),
        (one, other) => one.or(other),
    }
}

// ---------------------------------------------------------------------------
// The paths of the mirror
// ---------------------------------------------------------------------------

/// The prefix of the catalog that holds the documents of the
/// manufacturers: the rows the walk of the mirror reads, whose coordinates
/// are the identity of the descriptor.
pub const THE_DOCUMENTS_PREFIX: &str = "descriptors/";

/// The prefix of the catalog that holds the records of the mirror: the
/// mutable companions of the documents, whose coordinates name the
/// descriptor with the mark of a record (`{name}#record`) and carry the
/// digest of the record itself.
pub const THE_RECORDS_PREFIX: &str = "records/";

/// The path of the manufacturer's document of a mirrored descriptor.
pub fn document_path(namespace: &str, name: &str, version: &str) -> String {
    format!("descriptors/{namespace}/{name}/{version}.json")
}

/// The path of the mirror's record of a mirrored descriptor.
pub fn record_path(namespace: &str, name: &str, version: &str) -> String {
    format!("records/{namespace}/{name}/{version}.json")
}

/// The path of the state of the synchronization.
pub fn state_path() -> String {
    "state.json".to_string()
}

/// The name and the version that the path of a mirrored document carries.
///
/// The path of the manufacturer's document is
/// `descriptors/{namespace}/{name}/{version}.json`, and the coordinates of
/// the asset that holds it are the name of the server and its version.
/// Both at the same time is the mark of a document the synchronization
/// wrote: a file another surface put under `descriptors/` is at a path and
/// carries the coordinates of that path, and the two do not agree.
pub fn the_document_at(path: &str) -> Option<(String, String)> {
    let rest = path.strip_prefix("descriptors/")?;
    let mut segments = rest.split('/');
    let namespace = segments.next()?;
    let name = segments.next()?;
    let file = segments.next()?;
    if segments.next().is_some() {
        return None;
    }
    let version = file.strip_suffix(".json")?;
    if !version_is_sane(version) {
        return None;
    }
    Some((format!("{namespace}/{name}"), version.to_string()))
}

/// The name and the version that the path of a record carries.
///
/// The path is `records/{namespace}/{name}/{version}.json`, and the mark of
/// a record is the pair: a file that another surface wrote is at a path and
/// carries the coordinates of that path, and the two do not agree.
pub fn the_record_at(path: &str) -> Option<(String, String)> {
    let rest = path.strip_prefix("records/")?;
    let mut segments = rest.split('/');
    let namespace = segments.next()?;
    let name = segments.next()?;
    let file = segments.next()?;
    if segments.next().is_some() {
        return None;
    }
    let version = file.strip_suffix(".json")?;
    if !version_is_sane(version) {
        return None;
    }
    Some((format!("{namespace}/{name}"), version.to_string()))
}

// ---------------------------------------------------------------------------
// The reading of the upstream
// ---------------------------------------------------------------------------

/// One record of the listing of the upstream, as the mirror reads it.
#[derive(Debug, Clone, PartialEq)]
pub struct UpstreamEntry {
    /// The name of the server.
    pub name: String,
    /// The version of the server.
    pub version: String,
    /// The document of the manufacturer, verbatim.
    pub document: Value,
    /// The state the upstream declares.
    pub status: UpstreamStatus,
    /// The warning the upstream declares, if it declares one.
    pub status_message: Option<String>,
    /// When the upstream published it, if it says so.
    pub published_at: Option<DateTime<Utc>>,
    /// When the upstream last moved it, if it says so.
    ///
    /// It is the moment the watermark of the synchronization follows: the
    /// upstream filters with `updated_since`, and the filter is on the
    /// movement, not on the publication.
    pub updated_at: Option<DateTime<Utc>>,
    /// Whether the upstream marks it as the latest of its server.
    pub is_latest: bool,
}

/// A page of the listing of the upstream.
#[derive(Debug, Clone, PartialEq)]
pub struct UpstreamPage {
    /// The records of the page.
    pub entries: Vec<UpstreamEntry>,
    /// The cursor of the next page, if there is one.
    pub next_cursor: Option<String>,
}

/// Why a page of the upstream is not a page.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum PageError {
    /// The answer is not an object.
    #[error("the answer of the upstream is not an object")]
    NotAnObject,
    /// The answer does not carry the listing.
    #[error("the answer of the upstream does not carry a listing")]
    NoListing,
}

/// Why a record of the upstream is refused.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum EntryError {
    /// The record does not carry a document.
    #[error("the record does not carry a document")]
    NoDocument,
    /// The name of the document is not a name of a server.
    #[error("the name of the document is not a name of a server")]
    BadName,
    /// The version of the document is not a version.
    #[error("the version of the document is not a version")]
    BadVersion,
    /// The state of the record is not one of the three.
    #[error("the state of the record is not one of the three of the upstream")]
    BadStatus,
}

/// The reading of a page of the upstream.
///
/// The page is **read as it is**: the document of the manufacturer is kept
/// verbatim, and only the state that the upstream declares around it is
/// interpreted. A record that cannot be read is **refused** and the rest of
/// the page is kept: one bad record does not lose the page.
pub fn the_page(answer: &Value) -> Result<(UpstreamPage, usize), PageError> {
    let object = answer.as_object().ok_or(PageError::NotAnObject)?;
    let Some(listing) = object.get("servers").and_then(Value::as_array) else {
        return Err(PageError::NoListing);
    };
    let mut entries = Vec::with_capacity(listing.len());
    let mut refused = 0usize;
    for item in listing {
        match the_entry(item) {
            Ok(entry) => entries.push(entry),
            Err(_) => refused += 1,
        }
    }
    let next_cursor = object
        .get("metadata")
        .and_then(|metadata| metadata.get("nextCursor"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|cursor| !cursor.is_empty())
        .map(str::to_string);
    Ok((
        UpstreamPage {
            entries,
            next_cursor,
        },
        refused,
    ))
}

/// The reading of one record of the upstream.
pub fn the_entry(item: &Value) -> Result<UpstreamEntry, EntryError> {
    let object = item.as_object().ok_or(EntryError::NoDocument)?;
    let document = object.get("server").ok_or(EntryError::NoDocument)?;
    let name = document
        .get("name")
        .and_then(Value::as_str)
        .ok_or(EntryError::BadName)?;
    let version = document
        .get("version")
        .and_then(Value::as_str)
        .ok_or(EntryError::BadVersion)?;
    let _parsed = ServerName::parse(name).map_err(|_| EntryError::BadName)?;
    if !version_is_sane(version) {
        return Err(EntryError::BadVersion);
    }
    let meta = object
        .get("_meta")
        .and_then(|meta| meta.get(REGISTRY_META))
        .ok_or(EntryError::BadStatus)?;
    let status = meta
        .get("status")
        .and_then(Value::as_str)
        .and_then(UpstreamStatus::parse)
        .ok_or(EntryError::BadStatus)?;
    let status_message = meta
        .get("statusMessage")
        .and_then(Value::as_str)
        .map(str::to_string);
    let published_at = meta
        .get("publishedAt")
        .and_then(Value::as_str)
        .and_then(|text| DateTime::parse_from_rfc3339(text).ok())
        .map(|moment| moment.with_timezone(&Utc));
    let updated_at = meta
        .get("updatedAt")
        .and_then(Value::as_str)
        .and_then(|text| DateTime::parse_from_rfc3339(text).ok())
        .map(|moment| moment.with_timezone(&Utc));
    let is_latest = meta
        .get("isLatest")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    Ok(UpstreamEntry {
        name: name.to_string(),
        version: version.to_string(),
        document: document.clone(),
        status,
        status_message,
        published_at,
        updated_at,
        is_latest,
    })
}

// ---------------------------------------------------------------------------
// The verdict of the synchronization
// ---------------------------------------------------------------------------

/// What the mirror does with a record it read.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Verdict {
    /// The copy is not there: it is written.
    Create,
    /// The copy is there and it is the same one: nothing is written.
    Unchanged,
    /// The copy is there and it is **another** one: the mirror does not
    /// rewrite what the manufacturer published.
    Conflict,
}

/// The verdict of the synchronization about a record.
///
/// The mirror is idempotent by construction: a document that is already
/// there **with the same digest** is not written again, and a document that
/// is there **with another digest** is not rewritten (the manufacturer does
/// not rewrite either).
pub fn the_verdict(stored: Option<&str>, incoming: &str) -> Verdict {
    match stored {
        None => Verdict::Create,
        Some(digest) if digest == incoming => Verdict::Unchanged,
        Some(_) => Verdict::Conflict,
    }
}

/// The watermark that a run leaves behind.
///
/// It is the **greatest** moment the upstream declared among the records
/// that were read, and it never moves backwards. A run that does not
/// complete leaves the watermark where it was: the records that were not
/// read are not lost, because the next run asks the upstream with the same
/// filter and continues from the cursor.
pub fn the_watermark(
    previous: Option<DateTime<Utc>>,
    seen: impl Iterator<Item = Option<DateTime<Utc>>>,
) -> Option<DateTime<Utc>> {
    seen.flatten().chain(previous).max()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn a_moment(text: &str) -> DateTime<Utc> {
        DateTime::parse_from_rfc3339(text)
            .expect("the moment")
            .with_timezone(&Utc)
    }

    /// A record of the upstream, as it answers.
    fn a_record(name: &str, version: &str, status: &str, is_latest: bool) -> Value {
        json!({
            "server": {
                "$schema": "https://static.modelcontextprotocol.io/schemas/2025-12-11/server.schema.json",
                "name": name,
                "description": "the description of the manufacturer",
                "version": version
            },
            "_meta": {
                REGISTRY_META: {
                    "status": status,
                    "publishedAt": "2026-01-01T10:30:00Z",
                    "isLatest": is_latest
                }
            }
        })
    }

    #[test]
    fn a_status_is_one_of_the_three_of_the_upstream() {
        assert_eq!(
            UpstreamStatus::parse("active"),
            Some(UpstreamStatus::Active)
        );
        assert_eq!(
            UpstreamStatus::parse("deprecated"),
            Some(UpstreamStatus::Deprecated)
        );
        assert_eq!(
            UpstreamStatus::parse("deleted"),
            Some(UpstreamStatus::Deleted)
        );
        // A state that is not one of the three is not `active`.
        assert_eq!(UpstreamStatus::parse("ACTIVE"), None);
        assert_eq!(UpstreamStatus::parse("retired"), None);
        assert_eq!(UpstreamStatus::parse(""), None);
    }

    #[test]
    fn a_retired_descriptor_is_not_listed_and_a_deprecated_one_is() {
        assert!(UpstreamStatus::Active.is_listed());
        assert!(UpstreamStatus::Deprecated.is_listed());
        assert!(!UpstreamStatus::Deleted.is_listed());
    }

    #[test]
    fn a_synchronized_descriptor_is_pending_until_somebody_approves_it() {
        let record = MirrorRecord {
            name: "acme/weather".to_string(),
            version: "1.0.0".to_string(),
            provenance: Provenance {
                upstream_id: "official".to_string(),
                upstream_base: "https://registry.modelcontextprotocol.io/".to_string(),
                status: UpstreamStatus::Active,
                status_message: None,
                published_at: Some(a_moment("2026-01-01T10:30:00Z")),
                is_latest: true,
                upstream_updated_at: Some(a_moment("2026-11-01T00:00:00Z")),
                retrieved_at: a_moment("2026-12-05T10:00:00Z"),
                document_digest: "sha256:abc".to_string(),
            },
            approval: Approval::Pending,
            packages: Vec::new(),
            valid_until: Some(a_moment("2026-12-05T11:00:00Z")),
        };
        let now = a_moment("2026-12-05T10:30:00Z");
        assert!(
            !record.is_servable(now),
            "a pending descriptor is not served"
        );

        let mut approved = record.clone();
        approved.approval.approve("alice", now);
        assert!(approved.is_servable(now), "an approved one is served");

        // A revocation ends it.
        approved.approval.revoke("alice", now, Some("not anymore"));
        assert!(!approved.is_servable(now), "a revoked one is not served");

        // And the TTL: a copy that was not refreshed is stale.
        let mut fresh = record.clone();
        fresh.approval.approve("alice", now);
        assert!(
            !fresh.is_servable(a_moment("2026-12-05T12:00:00Z")),
            "a stale copy is not served"
        );
    }

    #[test]
    fn a_retired_descriptor_is_not_served_even_when_it_is_approved() {
        let mut record = MirrorRecord {
            name: "acme/weather".to_string(),
            version: "1.0.0".to_string(),
            provenance: Provenance {
                upstream_id: "official".to_string(),
                upstream_base: "https://registry.modelcontextprotocol.io/".to_string(),
                status: UpstreamStatus::Deleted,
                status_message: None,
                published_at: None,
                is_latest: true,
                upstream_updated_at: Some(a_moment("2026-11-02T00:00:00Z")),
                retrieved_at: a_moment("2026-12-05T10:00:00Z"),
                document_digest: "sha256:abc".to_string(),
            },
            approval: Approval::Pending,
            packages: Vec::new(),
            valid_until: None,
        };
        let now = a_moment("2026-12-05T10:30:00Z");
        record.approval.approve("alice", now);
        assert!(
            !record.is_servable(now),
            "a retired descriptor is not served, even approved and even marked as the latest"
        );
    }

    #[test]
    fn an_approval_that_is_revoked_does_not_come_back_by_repeating_it() {
        let now = a_moment("2026-12-05T10:30:00Z");
        let mut approval = Approval::Pending;
        approval.approve("alice", now);
        approval.revoke("bob", now, Some("it was a mistake"));
        assert!(!approval.is_approved());
        // Approving again is a **new decision**, of a new actor.
        approval.approve("carol", now);
        assert!(approval.is_approved());
        match &approval {
            Approval::Approved { by, .. } => assert_eq!(by, "carol"),
            other => panic!("{other:?} is not an approval"),
        }
    }

    #[test]
    fn a_page_is_read_as_it_is_and_a_bad_record_does_not_lose_it() {
        let answer = json!({
            "servers": [
                a_record("acme/weather", "1.0.0", "active", true),
                { "server": { "name": "not a name", "version": "1.0.0" } },
                a_record("acme/weather", "2.0.0", "deprecated", false),
            ],
            "metadata": { "count": 3, "nextCursor": "acme/weather:2.0.0" }
        });
        let (page, refused) = the_page(&answer).expect("the page");
        assert_eq!(page.entries.len(), 2, "the good records are kept");
        assert_eq!(refused, 1, "the bad record is refused");
        assert_eq!(
            page.next_cursor.as_deref(),
            Some("acme/weather:2.0.0"),
            "the cursor of the upstream is kept as it is"
        );
        assert_eq!(page.entries[0].name, "acme/weather");
        assert_eq!(page.entries[0].version, "1.0.0");
        assert!(page.entries[0].is_latest);
        assert_eq!(page.entries[1].status, UpstreamStatus::Deprecated);
    }

    #[test]
    fn an_answer_that_is_not_a_page_is_refused() {
        assert_eq!(the_page(&json!({})), Err(PageError::NoListing));
        assert_eq!(the_page(&json!([])), Err(PageError::NotAnObject));
        assert_eq!(
            the_page(&json!({ "servers": "nope" })),
            Err(PageError::NoListing)
        );
    }

    #[test]
    fn a_record_whose_name_is_not_a_name_is_refused() {
        let mut record = a_record("acme/weather", "1.0.0", "active", true);
        record["server"]["name"] = json!("not a name");
        assert_eq!(the_entry(&record), Err(EntryError::BadName));
    }

    #[test]
    fn a_record_whose_version_is_a_range_is_refused() {
        let mut record = a_record("acme/weather", "1.0.0", "active", true);
        record["server"]["version"] = json!("^1.0.0");
        assert_eq!(the_entry(&record), Err(EntryError::BadVersion));
    }

    #[test]
    fn a_record_with_a_state_nobody_can_read_is_refused() {
        let mut record = a_record("acme/weather", "1.0.0", "active", true);
        record["_meta"][REGISTRY_META]["status"] = json!("retired");
        assert_eq!(the_entry(&record), Err(EntryError::BadStatus));
    }

    #[test]
    fn the_synchronization_is_idempotent() {
        assert_eq!(the_verdict(None, "sha256:abc"), Verdict::Create);
        assert_eq!(
            the_verdict(Some("sha256:abc"), "sha256:abc"),
            Verdict::Unchanged
        );
        assert_eq!(
            the_verdict(Some("sha256:abc"), "sha256:other"),
            Verdict::Conflict
        );
    }

    #[test]
    fn the_watermark_is_the_greatest_moment_and_never_moves_backwards() {
        let older = a_moment("2026-01-01T00:00:00Z");
        let newer = a_moment("2026-06-01T00:00:00Z");
        assert_eq!(
            the_watermark(Some(older), [Some(older), Some(newer)].into_iter()),
            Some(newer)
        );
        assert_eq!(
            the_watermark(Some(newer), [Some(older)].into_iter()),
            Some(newer),
            "the watermark never moves backwards"
        );
        assert_eq!(the_watermark(None, [None].into_iter()), None);
    }

    /// A provenance with the revision that is given: the moment of the
    /// upstream's last movement, conserved.
    fn a_provenance(revision: Option<&str>) -> Provenance {
        Provenance {
            upstream_id: "official".to_string(),
            upstream_base: "https://registry.modelcontextprotocol.io/".to_string(),
            status: UpstreamStatus::Active,
            status_message: None,
            published_at: None,
            is_latest: true,
            upstream_updated_at: revision.map(a_moment),
            retrieved_at: a_moment("2026-12-05T10:00:00Z"),
            document_digest: "sha256:abc".to_string(),
        }
    }

    #[test]
    fn the_revision_of_the_manufacturer_decides_which_reading_is_newer() {
        // The reading that saw the later movement of the upstream is the
        // newer one, whichever record was built first on the local clock.
        assert!(
            the_newer_revision(
                &a_provenance(Some("2026-11-02T00:00:00Z")),
                &a_provenance(Some("2026-11-01T00:00:00Z"))
            ),
            "the later movement is the newer revision"
        );
        assert!(
            !the_newer_revision(
                &a_provenance(Some("2026-11-01T00:00:00Z")),
                &a_provenance(Some("2026-11-02T00:00:00Z"))
            ),
            "the earlier movement is not the newer revision"
        );
        assert!(
            !the_newer_revision(
                &a_provenance(Some("2026-11-01T00:00:00Z")),
                &a_provenance(Some("2026-11-01T00:00:00Z"))
            ),
            "the same revision is of the same age: neither wins"
        );
        assert!(
            the_newer_revision(
                &a_provenance(Some("2026-11-01T00:00:00Z")),
                &a_provenance(None)
            ),
            "a reading that carries a revision beats one without it"
        );
        assert!(
            !the_newer_revision(
                &a_provenance(None),
                &a_provenance(Some("2026-11-01T00:00:00Z"))
            ),
            "a reading without a revision does not beat one with it"
        );
        assert!(
            !the_newer_revision(&a_provenance(None), &a_provenance(None)),
            "two readings without a revision are of the same age"
        );
    }

    #[test]
    fn an_old_provenance_without_the_upstream_revision_still_loads() {
        // The provenance a deployment persisted before the mirror
        // conserved the revision of the manufacturer: no
        // `upstream_updated_at` there. It loads, and its revision is the
        // beginning of time.
        let text = r#"{
            "upstream_id": "official",
            "upstream_base": "https://registry.modelcontextprotocol.io/",
            "status": "active",
            "status_message": null,
            "published_at": "2026-01-01T10:30:00Z",
            "is_latest": true,
            "retrieved_at": "2026-12-05T10:00:00Z",
            "document_digest": "sha256:abc"
        }"#;
        let provenance: Provenance = serde_json::from_str(text).expect("the old provenance loads");
        assert_eq!(
            provenance.upstream_updated_at, None,
            "the revision of an old provenance is the beginning of time"
        );
        assert_eq!(provenance.status, UpstreamStatus::Active);
        assert_eq!(
            provenance.published_at,
            Some(a_moment("2026-01-01T10:30:00Z"))
        );
    }

    #[test]
    fn the_paths_of_the_mirror_carry_their_name_and_their_version() {
        assert_eq!(
            document_path("acme", "weather", "1.0.0"),
            "descriptors/acme/weather/1.0.0.json"
        );
        assert_eq!(
            record_path("acme", "weather", "1.0.0"),
            "records/acme/weather/1.0.0.json"
        );
        assert_eq!(
            the_record_at("records/acme/weather/1.0.0.json"),
            Some(("acme/weather".to_string(), "1.0.0".to_string()))
        );
        assert_eq!(
            the_document_at("descriptors/acme/weather/1.0.0.json"),
            Some(("acme/weather".to_string(), "1.0.0".to_string()))
        );
        assert_eq!(the_document_at("records/acme/weather/1.0.0.json"), None);
        assert_eq!(
            the_document_at("descriptors/acme/weather/1.0.0.json/extra"),
            None
        );
        assert_eq!(the_record_at("descriptors/acme/weather/1.0.0.json"), None);
        assert_eq!(the_record_at("records/acme/weather/1.0.0.json/extra"), None);
    }
}
// ---------------------------------------------------------------------------
// The races of the state (HSP-386)
// ---------------------------------------------------------------------------

#[cfg(test)]
mod state_race_tests {
    use super::*;

    fn a_moment(text: &str) -> DateTime<Utc> {
        DateTime::parse_from_rfc3339(text)
            .expect("the moment")
            .with_timezone(&Utc)
    }

    fn a_state(cursor: Option<&str>, watermark: Option<&str>) -> MirrorState {
        MirrorState {
            upstream_id: "official".to_string(),
            cursor: cursor.map(str::to_string),
            updated_since: watermark.map(a_moment),
            observed_since: watermark.map(a_moment),
            last_run_at: None,
            last_report: None,
        }
    }

    #[test]
    fn the_watermark_of_the_surviving_state_is_the_greatest_moment() {
        let stored = a_state(None, Some("2026-11-02T00:00:00Z"));
        let mine = a_state(None, Some("2026-11-01T00:00:00Z"));
        assert_eq!(
            the_surviving_state(&stored, &mine).updated_since,
            Some(a_moment("2026-11-02T00:00:00Z")),
            "a stale writer does not move the watermark backwards"
        );
        let the_other_way = the_surviving_state(&mine, &stored);
        assert_eq!(
            the_other_way.updated_since,
            Some(a_moment("2026-11-02T00:00:00Z")),
            "the greatest moment stands whichever way the race went"
        );
    }

    #[test]
    fn a_completed_run_that_loses_the_race_clears_the_cursor() {
        let stored = a_state(Some("acme/weather:1.0.0"), Some("2026-11-02T00:00:00Z"));
        let mine = a_state(None, Some("2026-11-01T00:00:00Z"));
        assert_eq!(
            the_surviving_state(&stored, &mine).cursor,
            None,
            "a complete pass invalidates the cursor of a partial run"
        );
    }

    #[test]
    fn an_absent_watermark_is_the_beginning_of_time() {
        let stored = a_state(None, Some("2026-11-02T00:00:00Z"));
        let mine = a_state(None, None);
        assert_eq!(
            the_surviving_state(&stored, &mine).updated_since,
            Some(a_moment("2026-11-02T00:00:00Z")),
            "a writer that saw no watermark does not erase the one that is there"
        );
    }

    #[test]
    fn the_checkpoint_of_the_surviving_state_is_the_greatest_observation() {
        // The confirmed filter of the runner-up is behind the checkpoint
        // the stored state observed (a partial run committed what it saw,
        // and its filter stayed behind): the surviving state keeps the
        // greatest observation, whichever way the race went.
        let mut stored = a_state(None, Some("2026-11-02T00:00:00Z"));
        stored.observed_since = Some(a_moment("2026-11-04T00:00:00Z"));
        let mine = a_state(None, Some("2026-11-01T00:00:00Z"));
        let survivor = the_surviving_state(&stored, &mine);
        assert_eq!(
            survivor.observed_since,
            Some(a_moment("2026-11-04T00:00:00Z")),
            "the checkpoint never moves backwards"
        );
        assert_eq!(
            survivor.updated_since,
            Some(a_moment("2026-11-02T00:00:00Z")),
            "the confirmed filter is the greatest of the confirmed ones"
        );
    }

    #[test]
    fn an_old_state_without_the_checkpoint_still_loads() {
        // The state a deployment persisted before the checkpoint existed:
        // no `observed_since` in the state, no `observed_watermark` in the
        // report. It loads, and its checkpoint is the beginning of time.
        let text = r#"{
            "upstream_id": "official",
            "cursor": "acme/weather:2.0.0",
            "updated_since": "2026-11-02T00:00:00Z",
            "last_run_at": "2026-11-02T01:00:00Z",
            "last_report": {
                "upstream_id": "official",
                "pages": 2,
                "records": 3,
                "created": 3,
                "unchanged": 0,
                "retired": 0,
                "refused": 0,
                "conflicts": 0,
                "completed": true,
                "resumed_from": null,
                "next_cursor": null,
                "updated_since": null,
                "watermark": "2026-11-02T00:00:00Z"
            }
        }"#;
        let state: MirrorState = serde_json::from_str(text).expect("the old state loads");
        assert_eq!(
            state.observed_since, None,
            "the checkpoint of an old state is the beginning of time"
        );
        assert_eq!(state.updated_since, Some(a_moment("2026-11-02T00:00:00Z")));
        assert_eq!(state.cursor.as_deref(), Some("acme/weather:2.0.0"));
        let report = state.last_report.expect("the old report");
        assert_eq!(
            report.observed_watermark, None,
            "the checkpoint of an old report is the beginning of time"
        );
        assert_eq!(report.watermark, Some(a_moment("2026-11-02T00:00:00Z")));
    }
}
