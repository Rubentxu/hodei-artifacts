//! The **apm** grammar of the APM Registry HTTP API v1 (experimental).
//!
//! This holds the **pure** part of the dialect the Microsoft `apm` client
//! speaks (`apm-registry`, fixed by the APM Registry HTTP API v1 reference):
//! the route table, the percent-encoded `{owner}/{repo}` identity, the
//! versions document, and the fail-closed validation of a package ZIP —
//! the manifest `apm.yml` at the archive root and the Agent Skills layout
//! (`SKILL.md` under `.apm/skills/`). The effects live in the HTTP adapter.
//!
//! The wire, per the v1 reference:
//!
//! 1. `GET /v1/packages/{owner}/{repo}/versions`: the versions document
//!    (`package`, `versions[]` with `version`, `digest` (`sha256:` + 64
//!    lowercase hex), `published_at` and `size_bytes`), all snake_case,
//!    `versions[]` present even when empty.
//! 2. `GET /v1/packages/{owner}/{repo}/versions/{version}/download`: the
//!    archive bytes (`application/zip`), with `Content-Length`, `Digest`
//!    (RFC 3230) and `ETag` recommended. The client verifies the body hash
//!    against `versions[].digest` and fails closed on a mismatch.
//! 3. `PUT /v1/packages/{owner}/{repo}/versions/{version}`: the publish,
//!    **hosted only**. The adapter gates it with Cedar (`upload_asset`)
//!    before the mode, validates the archive fail-closed (below) before
//!    any byte is committed, and refuses a second publication of the same
//!    version with other bytes (`409`): versions are immutable.
//!
//! The identity is `{owner}/{repo}` where **each parameter arrives
//! percent-encoded** (GitLab's `gitlab.com/acme/repo` owner travels as
//! `gitlab.com%2Facme`); the server decodes before lookup. The decoded
//! owner may carry path segments (a host prefix); the name may not.
//!
//! A version is an **opaque selector**: never a path. Versions are
//! immutable — the catalog refuses a second publication of the same
//! coordinates — and a package that does not carry a valid `apm.yml`
//! naming the URL identity, with at least one Agent Skill laid out as
//! `.apm/skills/{skill}/SKILL.md`, is not published at all. The archive
//! entries must be safe (no absolute paths, no `..` traversal, no
//! symlinks) and the server never executes, nor even extracts to disk,
//! anything a package carries: the archive is only read in memory.
//!
//! ## APM YAML Restricted Subset Contract
//!
//! Both `apm.yml` and the YAML frontmatter of `SKILL.md` are Hodei-validated
//! metadata documents parsed by a dedicated, linear-time restricted-subset
//! parser (never `serde_yaml` / `libyaml`):
//!
//! - **Allowed:** block mappings (`key: value` and nested indented mappings),
//!   block sequences (`- item`, `- key: value`, `- |` / `- >`), plain scalars
//!   (mid-scalar `*` and `&` such as `Lint *.rs files` or `a & b` are literal
//!   content), single- and double-quoted scalars (single-line and multiline),
//!   block scalars (`|` and `>` with optional chomp/indent indicators), and
//!   `#` comments.
//! - **Forbidden (fail closed):** flow collections (`[`, `]`, `{`, `}` outside
//!   quotes/block scalars), YAML anchors (`&name`) and aliases (`*name`) at
//!   scalar-token start, tags (`!`), duplicate keys at the same mapping level,
//!   nesting depth above [`MAX_YAML_DEPTH`] (8), entry/key count above
//!   [`MAX_YAML_KEYS`] (256), and document size above [`MAX_YAML_BYTES`]
//!   (64 KiB). The native `apm` CLI emits strictly within this subset.

use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::io::Read as _;
use url::Url;

/// The manifest every package must carry at the archive root.
pub const MANIFEST_NAME: &str = "apm.yml";

/// The prefix of the Agent Skills layout inside the archive.
pub const SKILLS_PREFIX: &str = ".apm/skills/";

/// The manifest of one Agent Skill.
pub const SKILL_MANIFEST: &str = "SKILL.md";

/// The archive size limit: the 50 MB default the v1 reference suggests.
pub const MAX_ARCHIVE_BYTES: usize = 50 * 1024 * 1024;

/// The version of this validator (HSP-388 REV-03), part of every recorded
/// "validated once" verdict: a verdict recorded under one version is never
/// inherited by another one. Changing how the dialect judges an archive
/// (a new guard, a new limit, a new rule) means bumping this constant, and
/// every recorded mark stops applying the moment it changes.
pub const VALIDATOR_VERSION: &str = "apm-verify-1";

/// The entry count limit: a package of Agent Skills is a handful of
/// directories, not a filesystem.
pub const MAX_ENTRIES: usize = 4_096;

/// The total uncompressed size limit: the guard against a decompression
/// bomb wearing a small ZIP as a disguise.
pub const MAX_UNCOMPRESSED_BYTES: u64 = 256 * 1024 * 1024;

/// The per-entry uncompressed size limit, enforced against what the
/// stream actually yields, not against the header's claim.
pub const MAX_ENTRY_BYTES: u64 = 64 * 1024 * 1024;

/// The size limit of one document read for validation (`apm.yml`, a
/// `SKILL.md`): a manifest or a skill manifest of more than this is not
/// one, whatever its header claims.
pub const MAX_DOCUMENT_BYTES: u64 = 1024 * 1024;

/// Maximum byte length of a YAML metadata section (`apm.yml` or the
/// frontmatter block of a `SKILL.md`).
pub const MAX_YAML_BYTES: usize = 64 * 1024;

/// Maximum nesting depth permitted in the APM YAML restricted subset.
pub const MAX_YAML_DEPTH: usize = 8;

/// Maximum total mapping keys and sequence items permitted in one YAML
/// metadata section (`apm.yml` or `SKILL.md` frontmatter).
pub const MAX_YAML_KEYS: usize = 256;

/// Maximum byte length of a `name` field in `apm.yml` or `SKILL.md`.
pub const MAX_NAME_BYTES: usize = 256;

/// Maximum byte length of a `description` field in `SKILL.md`.
pub const MAX_DESCRIPTION_BYTES: usize = 2_048;

/// The expansion ratio no legitimate package reaches: more measured
/// bytes than this times `compressed.max(RATIO_FLOOR_BYTES)` is a bomb.
/// Flooring the divisor prevents tiny genuinely-compressible documents from
/// misfiring while still catching entries whose header claims zero or
/// tiny compressed sizes.
pub const MAX_COMPRESSION_RATIO: u64 = 100;

/// The compressed-size floor used as the minimum denominator for the
/// expansion ratio check (so entries below 100 KiB uncompressed never
/// misfire, while anything above 100 KiB is bounded by its actual ratio).
pub const RATIO_FLOOR_BYTES: u64 = 1024;

/// The identity of a package: `{owner}/{repo}`, the client's
/// `{owner}/{repo}` after the percent-encoding of the wire is undone.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PackageRef {
    /// The owner. May carry path segments (`gitlab.com/acme`); each one
    /// must be a legitimate segment.
    pub owner: String,
    /// The package name. One segment.
    pub name: String,
}

impl PackageRef {
    /// The identity as the documents name it: `{owner}/{repo}`.
    pub fn id(&self) -> String {
        format!("{}/{}", self.owner, self.name)
    }

    /// The catalog prefix of all the package's archives:
    /// `packages/{owner}/{name}/`.
    pub fn asset_prefix(&self) -> String {
        format!("packages/{}/{}/", self.owner, self.name)
    }

    /// The catalog asset of a version's archive.
    pub fn asset_path(&self, version: &str) -> String {
        format!("{}.zip", self.the_version_asset(version))
    }

    /// The catalog asset of a version, without the extension:
    /// `packages/{owner}/{name}/{version}`.
    fn the_version_asset(&self, version: &str) -> String {
        format!("{}{}", self.asset_prefix(), version)
    }

    /// The version an archive asset names, when the asset is one:
    /// the file name without the `.zip` the layout fixes.
    pub fn the_version_of(asset_path: &str, prefix: &str) -> Option<String> {
        let filename = asset_path.strip_prefix(prefix)?;
        let version = filename.strip_suffix(".zip")?;
        // A nested file under the prefix is not a version: the layout is
        // flat, one archive per version.
        if version.contains('/') || version.is_empty() {
            return None;
        }
        Some(version.to_string())
    }

    /// The path of the versions document, relative to the base of the
    /// upstream: `v1/packages/{owner}/{name}/versions`.
    ///
    /// The path is the one of the dialect, and the owner travels as the
    /// wire carries it: the segments of an owner that has more than one
    /// (`gitlab.com/acme`) are joined by `%2F`, because the owner is
    /// **one** segment of the path and the grammar is the only thing that
    /// may read a `%2f`.
    pub fn the_versions_path(&self) -> String {
        format!(
            "v1/packages/{}/{}/versions",
            the_wire_owner(&self.owner),
            self.name
        )
    }

    /// The path of the download of a version, relative to the base of the
    /// upstream: `v1/packages/{owner}/{name}/versions/{version}/download`.
    ///
    /// It is the path of the dialect, and the proxy keeps the upstream's
    /// path as the asset it caches: the scopes the configuration declares
    /// are then the paths that may be asked upstream.
    pub fn the_download_path(&self, version: &str) -> String {
        format!(
            "{}/{}/download",
            self.the_versions_path(),
            the_wire_version(version)
        )
    }
}

/// The suffix of the path of an archive of a version: the download of
/// the dialect.
pub const DOWNLOAD_SUFFIX: &str = "/download";

/// Whether the asset path holds the bytes of a package.
///
/// The archive of a version is the **content** of the dialect: its
/// identity is the package and the version that own it, and the bytes of
/// a published version do not change. Everything else the surface asks
/// for — the versions document — is **metadata**: the upstream
/// republishes it when it publishes a version, and a change in it is an
/// update and not a breach.
///
/// The rule holds for both modalities: the path of the archive in the
/// hosted surface is the one of the catalog (`{version}.zip`) and the one
/// of the proxy surface is the path of the download.
pub fn is_content_path(asset_path: &str) -> bool {
    asset_path.ends_with(DOWNLOAD_SUFFIX) || asset_path.ends_with(".zip")
}

/// The owner as the wire carries it: its segments joined by `%2F`.
fn the_wire_owner(owner: &str) -> String {
    owner.split('/').collect::<Vec<_>>().join("%2F")
}

/// The version as the wire carries it: the selector is opaque and the
/// only character of it that has to travel encoded is the `+` of a build.
fn the_wire_version(version: &str) -> String {
    version.replace('+', "%2B")
}

/// The URL of a path of the dialect in the upstream.
///
/// The path carries the encoding of the identity — the owner of more than
/// one segment travels as one (`%2F`) — and the URL has to carry it as it
/// is. A URL whose segments are appended one by one encodes the `%` again
/// (`%252F`) and the upstream would read another identity, so the path is
/// resolved against the base as the reference it is.
///
/// The path is the one the grammar built: a segment that is empty, that is
/// `.` or that is `..` is not a path of this dialect, and a URL that is
/// not one is no URL.
pub fn the_upstream_url(base: &Url, path: &str) -> Option<Url> {
    if path
        .split('/')
        .any(|segment| segment.is_empty() || segment == "." || segment == "..")
    {
        return None;
    }
    base.join(path).ok()
}

/// A part of the decoded identity, or the name itself.
///
/// Letters, digits, hyphen, dot and underscore, and it starts with a
/// letter or digit: `.` and `..` hide paths, and a leading dot is a
/// hidden name. None of that is an identity segment.
fn valid_segment(text: &str) -> bool {
    !text.is_empty()
        && text.len() <= 128
        && text != "."
        && text != ".."
        && text
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.'))
        && text
            .bytes()
            .next()
            .is_some_and(|byte| byte.is_ascii_alphanumeric())
}

/// Whether a decoded owner is a legitimate one: one or more segments
/// joined by `/` (a host prefix like `gitlab.com/acme` is an owner).
fn valid_owner(text: &str) -> bool {
    !text.is_empty()
        && text.len() <= 256
        && !text.starts_with('/')
        && !text.ends_with('/')
        && text.split('/').all(valid_segment)
}

/// Whether a decoded name is a legitimate one: a single segment.
fn valid_name(text: &str) -> bool {
    valid_segment(text) && !text.contains('/')
}

/// A version: a **non-empty opaque selector**, never a path.
///
/// No control characters, no separators, no `.` or `..` alone: a version
/// that reads as a path is a version that must not be served, because the
/// URL it would build is not the URL the caller asked for.
pub fn valid_version(text: &str) -> bool {
    !text.is_empty()
        && text.len() <= 128
        && text != "."
        && text != ".."
        && !text.contains('/')
        && !text.contains('\\')
        && text
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b'+'))
        && text
            .bytes()
            .next()
            .is_some_and(|byte| byte.is_ascii_alphanumeric())
}

/// A sha256 digest, as the documents carry it: 64 lowercase hex.
pub fn valid_sha256(text: &str) -> bool {
    text.len() == 64
        && text
            .bytes()
            .all(|byte| byte.is_ascii_digit() || matches!(byte, b'a'..=b'f'))
}

/// What the client can request on the surface of an apm repository.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Route {
    /// `GET /v1/packages/{owner}/{repo}/versions`: the versions document.
    Versions(PackageRef),
    /// `GET /v1/packages/{owner}/{repo}/versions/{version}/download`: the
    /// archive bytes. A `HEAD` reads the same metadata without the bytes.
    Download(PackageRef, String),
    /// `PUT /v1/packages/{owner}/{repo}/versions/{version}`: the publish
    /// of the dialect. The route table names it — the wire fixes it — and
    /// the adapter serves it on hosted repositories through the shared
    /// write gate: Cedar first, the fail-closed validation of the
    /// archive second, the immutable publication last.
    Publish(PackageRef, String),
}

/// The percent-encoded value of an identity parameter, decoded.
///
/// The identity parameters arrive percent-encoded (`gitlab.com%2Facme`)
/// and the grammar is the only one that may look at a `%2f`: the decode
/// happens here, and an escape that does not decode is an identity that
/// does not say what it says.
fn percent_decode(value: &str) -> Option<String> {
    fn hex(byte: Option<&u8>) -> Option<u8> {
        match byte? {
            b'0'..=b'9' => Some(byte.unwrap() - b'0'),
            b'a'..=b'f' => Some(byte.unwrap() - b'a' + 10),
            b'A'..=b'F' => Some(byte.unwrap() - b'A' + 10),
            _ => None,
        }
    }
    let bytes = value.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        match bytes[index] {
            b'%' => {
                let high = hex(bytes.get(index + 1))?;
                let low = hex(bytes.get(index + 2))?;
                out.push((high << 4) | low);
                index += 3;
            }
            byte => {
                out.push(byte);
                index += 1;
            }
        }
    }
    String::from_utf8(out).ok()
}

fn the_package(owner: &str, name: &str) -> Option<PackageRef> {
    let owner = percent_decode(owner)?;
    let name = percent_decode(name)?;
    if !valid_owner(&owner) || !valid_name(&name) {
        return None;
    }
    Some(PackageRef { owner, name })
}

/// The version selector of a route, decoded and checked.
///
/// Like the identity, the version arrives percent-encoded on the wire
/// (`1.0.0%2Bbuild` is `1.0.0+build`), and the grammar is the only one
/// that decodes it: a selector that does not decode, or that decodes to
/// something that reads as a path, is a route nobody asked for.
fn the_version(version: &str) -> Option<String> {
    let version = percent_decode(version)?;
    valid_version(&version).then_some(version)
}

/// The requested route, already interpreted.
///
/// The input is what remains of `/apm/{repository}/` in the URI, **not**
/// decoded: the protocol grammar is the only one that may look at a
/// `%2f`. Trailing slashes are trimmed before the grammar looks, so a
/// route with them is the same route without them.
pub fn parse(rest: &str) -> Option<Route> {
    let rest = rest.trim_start_matches('/').trim_end_matches('/');
    let segments: Vec<&str> = rest.split('/').collect();
    match segments.as_slice() {
        ["v1", "packages", owner, name, "versions"] => {
            Some(Route::Versions(the_package(owner, name)?))
        }
        [
            "v1",
            "packages",
            owner,
            name,
            "versions",
            version,
            "download",
        ] => {
            let version = the_version(version)?;
            Some(Route::Download(the_package(owner, name)?, version))
        }
        ["v1", "packages", owner, name, "versions", version] => {
            let version = the_version(version)?;
            Some(Route::Publish(the_package(owner, name)?, version))
        }
        _ => None,
    }
}

/// The timestamp carried by the documents, in the format the client reads
/// without inspecting (`ISO 8601` with seconds, the `published_at` form).
pub fn the_timestamp(at: chrono::DateTime<chrono::Utc>) -> String {
    use chrono::SecondsFormat;
    at.to_rfc3339_opts(SecondsFormat::Secs, true)
}

/// The `digest` of a version document: `sha256:` + the lowercase hex.
pub fn the_digest_id(hex: &str) -> String {
    format!("sha256:{hex}")
}

/// One entry of the versions document.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VersionEntry {
    /// The version selector.
    pub version: String,
    /// The sha256 of the archive, lowercase hex.
    pub digest_hex: String,
    /// The `published_at` timestamp, already in the wire format.
    pub published_at: String,
    /// The size of the archive in bytes.
    pub size_bytes: u64,
}

/// The versions document of a package: `package` and `versions[]`.
///
/// The versions arrive in the deterministic order of the catalog listing
/// (sorted by version selector). An empty package carries an **empty**
/// list: the field is present even when nothing is published.
pub fn versions_document(package: &PackageRef, versions: &[VersionEntry]) -> Value {
    json!({
        "package": package.id(),
        "versions": versions
            .iter()
            .map(|entry| {
                json!({
                    "version": entry.version,
                    "digest": the_digest_id(&entry.digest_hex),
                    "published_at": entry.published_at,
                    "size_bytes": entry.size_bytes,
                })
            })
            .collect::<Vec<_>>(),
    })
}

/// The versions of a versions document, when the document is one.
///
/// The document of an upstream is read **fail-closed**: a version whose
/// selector is not a selector, whose digest is not a sha256, whose size
/// is not a number or whose timestamp is not a string is not a version,
/// and a document that carries one is a document this dialect cannot
/// serve. A proxy does not repair an upstream's document: it refuses it.
pub fn the_versions_of(document: &Value) -> Option<Vec<VersionEntry>> {
    let versions = document.get("versions")?.as_array()?;
    let mut entries = Vec::with_capacity(versions.len());
    for version in versions {
        let selector = version.get("version")?.as_str()?;
        if !valid_version(selector) {
            return None;
        }
        let digest = version.get("digest")?.as_str()?;
        let digest_hex = digest.strip_prefix("sha256:")?;
        if !valid_sha256(digest_hex) {
            return None;
        }
        let published_at = version.get("published_at")?.as_str()?.to_string();
        let size_bytes = version.get("size_bytes")?.as_u64()?;
        entries.push(VersionEntry {
            version: selector.to_string(),
            digest_hex: digest_hex.to_string(),
            published_at,
            size_bytes,
        });
    }
    Some(entries)
}

/// The package a versions document names, when it names one.
pub fn the_package_of(document: &Value) -> Option<String> {
    document.get("package")?.as_str().map(str::to_string)
}

// ---------------------------------------------------------------------------
// The composition of a group
// ---------------------------------------------------------------------------

/// A version of a package and the member of a group that **owns** it.
///
/// The owner is the first member in the order of precedence that declares
/// the version: the group does not compose a version out of two members,
/// it names the one that owns it. That member serves the archive, with its
/// digest and from its own origin.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OwnedVersion {
    /// The version selector.
    pub version: String,
    /// The sha256 of the archive, lowercase hex.
    pub digest_hex: String,
    /// The `published_at` timestamp, already in the wire format.
    pub published_at: String,
    /// The size of the archive in bytes.
    pub size_bytes: u64,
    /// The key of the member that owns this version.
    pub owner: String,
}

impl OwnedVersion {
    /// The entry of the versions document this version is.
    pub fn the_entry(&self) -> VersionEntry {
        VersionEntry {
            version: self.version.clone(),
            digest_hex: self.digest_hex.clone(),
            published_at: self.published_at.clone(),
            size_bytes: self.size_bytes,
        }
    }
}

/// Two members that declare the same version with different bytes.
///
/// A version is an identity and not a name: two members that declare the
/// same version have to declare the same archive, and when they do not the
/// group refuses instead of composing one identity out of two — the bytes
/// of a version would depend on which member answered, and a version whose
/// bytes move is not a version.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error(
    "the version {version} of {package} is declared with different bytes by {first} and by {second}"
)]
pub struct VersionConflict {
    /// The identity of the package.
    pub package: String,
    /// The version selector.
    pub version: String,
    /// The key of the member that declared it first.
    pub first: String,
    /// The key of the member that declared it with other bytes.
    pub second: String,
}

/// Composes the versions that the members of a group declare.
///
/// The members are offered in the order of precedence and the **first**
/// member that declares a version owns it: the version is served by that
/// member and by no other. A later member that declares the same version
/// with the **same** bytes adds nothing —one origin, one set of bytes— and
/// a later member that declares it with **other** bytes is a
/// [`VersionConflict`]: a composition that silently chose would serve bytes
/// that no member is sure about.
///
/// The result is ordered by the version selector, the same order the
/// hosted surface uses.
pub fn compose_versions(
    package: &PackageRef,
    offered: &[(&str, Vec<VersionEntry>)],
) -> Result<Vec<OwnedVersion>, VersionConflict> {
    let mut owners: BTreeMap<String, OwnedVersion> = BTreeMap::new();
    for (member, entries) in offered {
        for entry in entries {
            match owners.get(&entry.version) {
                Some(known) if known.digest_hex != entry.digest_hex => {
                    return Err(VersionConflict {
                        package: package.id(),
                        version: entry.version.clone(),
                        first: known.owner.clone(),
                        second: (*member).to_string(),
                    });
                }
                Some(_) => {}
                None => {
                    owners.insert(
                        entry.version.clone(),
                        OwnedVersion {
                            version: entry.version.clone(),
                            digest_hex: entry.digest_hex.clone(),
                            published_at: entry.published_at.clone(),
                            size_bytes: entry.size_bytes,
                            owner: (*member).to_string(),
                        },
                    );
                }
            }
        }
    }
    Ok(owners.into_values().collect())
}

/// The `apm.yml` manifest of a package.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Manifest {
    /// The package identity the manifest declares (`{owner}/{repo}`).
    pub name: String,
    /// The version the manifest declares.
    pub version: String,
}

/// Why a package is not published.
///
/// Every reason is one a client or an operator can act on: the manifest is
/// missing, unreadable, incomplete, or it does not name the identity the
/// URL names; the layout is not one of Agent Skills, or the skills it
/// hosts are not Agent Skills; an entry is unsafe, duplicated, or not a
/// regular file; the archive lies about its size or carries a bomb.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PackageError {
    /// The archive is bigger than the declared limit.
    TooLarge,
    /// The bytes do not parse as a ZIP archive.
    NotAZip,
    /// The archive carries too many entries.
    TooManyEntries,
    /// The archive decompresses to more than the declared limit, or an
    /// entry expands beyond its compressed size by a ratio no legitimate
    /// package reaches: a bomb, whatever its headers say.
    DecompressionBomb,
    /// An entry decompresses to more bytes than the per-entry limit
    /// allows, **measured** on what actually came out of the stream, not
    /// on what its header claimed.
    EntryTooLarge(String),
    /// The same entry name appears twice: the second could shadow the
    /// first, and which one a reader would see is nobody's promise.
    DuplicateEntry(String),
    /// The archive does not carry `apm.yml` at its root.
    MissingManifest,
    /// `apm.yml` is not a YAML mapping, is unreadably large, or
    /// `name`/`version` are missing or not strings.
    InvalidManifest(String),
    /// `apm.yml.name` does not name the identity the URL names.
    NameMismatch {
        /// What the manifest declares.
        declared: String,
        /// What the URL names.
        expected: String,
    },
    /// `apm.yml.version` is not the version being published.
    VersionMismatch {
        /// What the manifest declares.
        declared: String,
        /// What the publication names.
        expected: String,
    },
    /// The archive hosts no Agent Skill:
    /// `.apm/skills/{skill}/SKILL.md` is not there.
    NoSkill,
    /// A `SKILL.md` is not an Agent Skill manifest: unreadable, empty,
    /// or without the frontmatter the skill contract fixes.
    InvalidSkill {
        /// The path of the skill manifest inside the archive.
        path: String,
        /// Why it is not one.
        reason: String,
    },
    /// An entry path is not safe: absolute, backslash-separated, with a
    /// `.`/`..` segment, a Windows drive letter, or a control byte.
    UnsafeEntry(String),
    /// An entry is not a regular file (a symlink, a FIFO, a device, a
    /// socket): the layout of a package carries files and directories,
    /// and anything else is a promise about elsewhere or about the
    /// machine that the server will not keep.
    NotRegularFile(String),
}

impl std::fmt::Display for PackageError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            PackageError::TooLarge => write!(
                f,
                "the archive exceeds the limit of {} bytes",
                MAX_ARCHIVE_BYTES
            ),
            PackageError::NotAZip => write!(f, "the archive does not parse as a ZIP"),
            PackageError::TooManyEntries => {
                write!(f, "the archive carries more than {} entries", MAX_ENTRIES)
            }
            PackageError::DecompressionBomb => write!(
                f,
                "the archive decompresses beyond the limits ({} bytes total, {}x ratio): \
                 a bomb, whatever its headers say",
                MAX_UNCOMPRESSED_BYTES, MAX_COMPRESSION_RATIO
            ),
            PackageError::EntryTooLarge(path) => write!(
                f,
                "the entry `{path}` decompresses beyond the limit of {} bytes",
                MAX_ENTRY_BYTES
            ),
            PackageError::DuplicateEntry(path) => {
                write!(f, "the entry `{path}` appears more than once")
            }
            PackageError::MissingManifest => {
                write!(f, "the archive does not carry {MANIFEST_NAME} at its root")
            }
            PackageError::InvalidManifest(detail) => {
                write!(f, "{MANIFEST_NAME} is not a valid manifest: {detail}")
            }
            PackageError::NameMismatch { declared, expected } => write!(
                f,
                "{MANIFEST_NAME} names `{declared}`, but the identity requested is `{expected}`"
            ),
            PackageError::VersionMismatch { declared, expected } => write!(
                f,
                "{MANIFEST_NAME} declares version `{declared}`, but the version requested is `{expected}`"
            ),
            PackageError::NoSkill => write!(
                f,
                "the archive hosts no Agent Skill: no {SKILLS_PREFIX}{{skill}}/{SKILL_MANIFEST}"
            ),
            PackageError::InvalidSkill { path, reason } => {
                write!(f, "`{path}` is not a skill manifest: {reason}")
            }
            PackageError::UnsafeEntry(path) => write!(f, "the entry `{path}` is not a safe path"),
            PackageError::NotRegularFile(path) => {
                write!(f, "the entry `{path}` is not a regular file")
            }
        }
    }
}

impl std::error::Error for PackageError {}

/// Whether an entry path inside an archive is a safe one.
///
/// No absolute path, no backslash, no empty or `.`/`..` segment, no
/// Windows drive letter (`C:`, `C:evil`), no C0/DEL/C1 Unicode control
/// character: the paths a package carries are relative, forward-separated,
/// printable and within the archive, or the package is not published.
fn safe_entry_path(path: &str) -> Result<(), PackageError> {
    let is_drive_letter = |segment: &str| {
        let bytes = segment.as_bytes();
        bytes.len() >= 2 && bytes[1] == b':' && bytes[0].is_ascii_alphabetic()
    };
    if path.is_empty()
        || path.chars().any(char::is_control)
        || path.starts_with('/')
        || path.contains('\\')
        || path.split('/').any(|segment| {
            segment.is_empty() || segment == "." || segment == ".." || is_drive_letter(segment)
        })
    {
        return Err(PackageError::UnsafeEntry(path.to_string()));
    }
    Ok(())
}

/// Canonical collision key for duplicate detection across POSIX, macOS
/// (case-insensitive APFS/HFS+), and Windows (case-insensitive, strips
/// trailing spaces and dots per segment) extractors.
///
/// Strips at most one trailing `/` so file-vs-directory collisions
/// (`foo` vs `foo/`) collapse to the same key, while `escape//` still
/// leaves a trailing `/` that [`safe_entry_path`] rejects.
fn canonical_entry_key(path: &str) -> String {
    let trimmed = path.strip_suffix('/').unwrap_or(path);
    trimmed
        .split('/')
        .map(|segment| segment.trim_end_matches([' ', '.']).to_lowercase())
        .collect::<Vec<_>>()
        .join("/")
}

/// CD-row mode guard (MANDATE 2): inspects `version_made_by >> 8`
/// (`create_system`) and `external_attributes >> 16` directly from the
/// Central Directory row rather than relying on `zip::ZipFile::unix_mode()`.
///
/// `zip` 3.0 only maps `create_system` 3 (Unix) and 0 (DOS), returning
/// `None` for Darwin (`create_system == 19`) even when POSIX `st_mode` bits
/// (such as `0o120_777` symlink) are stored in the high 16 bits.
///
/// Rules (fail closed):
/// - Regardless of `create_system`, if the high-16 POSIX file-type nibble
///   (`high16 & 0o170_000`) is non-zero, regular entries only allow
///   `0o100_000` (`S_IFREG`) and directory entries only allow `0o040_000`
///   (`S_IFDIR`).
/// - For systems outside `{0 (DOS), 3 (Unix), 19 (Darwin)}`, ANY non-zero
///   high-16 bits are refused fail-closed.
fn guard_cd_entry_mode(
    path: &str,
    is_dir: bool,
    create_system: u8,
    external_high16: u16,
) -> Result<(), PackageError> {
    if is_dir {
        let stripped = path
            .strip_suffix('/')
            .ok_or_else(|| PackageError::UnsafeEntry(path.to_string()))?;
        safe_entry_path(stripped)?;
    } else {
        safe_entry_path(path)?;
    }
    let file_type = external_high16 & 0o170_000;
    if is_dir {
        if file_type != 0 && file_type != 0o040_000 {
            return Err(PackageError::NotRegularFile(path.to_string()));
        }
    } else if file_type != 0 && file_type != 0o100_000 {
        return Err(PackageError::NotRegularFile(path.to_string()));
    }
    if !matches!(create_system, 0 | 3 | 19) && external_high16 != 0 {
        return Err(PackageError::NotRegularFile(path.to_string()));
    }
    Ok(())
}

/// Secondary crate-level Unix mode guard (kept alongside [`guard_cd_entry_mode`]
/// as defense in depth and for unit-level mode checks).
fn the_entry_guard(path: &str, mode: Option<u32>) -> Result<(), PackageError> {
    safe_entry_path(path)?;
    if let Some(mode) = mode {
        let kind = mode & 0o170_000;
        if kind != 0 && kind != 0o100_000 {
            return Err(PackageError::NotRegularFile(path.to_string()));
        }
    }
    Ok(())
}

/// Secondary crate-level directory mode guard.
fn the_dir_guard(path: &str, mode: Option<u32>) -> Result<(), PackageError> {
    let stripped = path
        .strip_suffix('/')
        .ok_or_else(|| PackageError::UnsafeEntry(path.to_string()))?;
    safe_entry_path(stripped)?;
    if let Some(mode) = mode {
        let kind = mode & 0o170_000;
        if kind != 0 && kind != 0o040_000 {
            return Err(PackageError::NotRegularFile(path.to_string()));
        }
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Restricted-subset YAML parser (MANDATE 3 — zero external YAML / libyaml)
// ---------------------------------------------------------------------------

/// A value parsed by the APM YAML restricted-subset parser.
///
/// Top-level fields of interest (`name`, `version`, `description`) must be
/// `Scalar(String)`; nested mappings/sequences are validated for subset
/// conformance (no flow collections, no anchors/aliases, bounded depth and
/// key count) and represented as `Compound` / `Null`.
#[derive(Debug, Clone, PartialEq, Eq)]
enum SubsetValue {
    Scalar(String),
    Compound,
    Null,
}

/// Linear-time, bounded parser for the Hodei APM YAML restricted subset.
///
/// Never calls `serde_yaml` / `libyaml`. Guarantees O(n) time and O(n) memory
/// with strict depth ([`MAX_YAML_DEPTH`]) and key/item ([`MAX_YAML_KEYS`])
/// caps, rejecting all flow collections (`[ ] { }`), anchors (`&`), aliases
/// (`*`), and tags (`!`).
struct SubsetYamlParser<'a> {
    lines: Vec<&'a str>,
    pos: usize,
    entries_seen: usize,
}

impl<'a> SubsetYamlParser<'a> {
    fn new(yaml: &'a str) -> Result<Self, String> {
        if yaml.len() > MAX_YAML_BYTES {
            return Err("document exceeds the YAML size limit".to_string());
        }
        let lines: Vec<&'a str> = yaml
            .lines()
            .map(|line| line.trim_end_matches('\r'))
            .collect();
        Ok(Self {
            lines,
            pos: 0,
            entries_seen: 0,
        })
    }

    fn bump_entries(&mut self) -> Result<(), String> {
        self.entries_seen += 1;
        if self.entries_seen > MAX_YAML_KEYS {
            return Err("YAML document exceeds the maximum key/item count".to_string());
        }
        Ok(())
    }

    /// Skips blank lines and full-line `#` comments.
    fn skip_trivia(&mut self) -> Result<(), String> {
        while self.pos < self.lines.len() {
            let line = self.lines[self.pos];
            if line.trim().is_empty() {
                self.pos += 1;
                continue;
            }
            if line.starts_with('\t') {
                return Err("tabs are not permitted for YAML indentation".to_string());
            }
            let trimmed = line.trim_start_matches(' ');
            if trimmed.starts_with('\t') {
                return Err("tabs are not permitted for YAML indentation".to_string());
            }
            if trimmed.starts_with('#') {
                self.pos += 1;
                continue;
            }
            break;
        }
        Ok(())
    }

    fn line_indent(line: &str) -> Result<usize, String> {
        let indent = line.bytes().take_while(|&b| b == b' ').count();
        if line.as_bytes().get(indent) == Some(&b'\t') {
            return Err("tabs are not permitted for YAML indentation".to_string());
        }
        Ok(indent)
    }

    /// Parses a top-level YAML block mapping and returns its key -> value map.
    fn parse_root_mapping(
        &mut self,
        allow_doc_markers: bool,
    ) -> Result<std::collections::BTreeMap<String, SubsetValue>, String> {
        self.skip_trivia()?;
        if allow_doc_markers
            && self.pos < self.lines.len()
            && self.lines[self.pos].trim_end_matches([' ', '\t']) == "---"
        {
            self.pos += 1;
            self.skip_trivia()?;
        }
        if self.pos >= self.lines.len() {
            return Err("the YAML document is empty".to_string());
        }
        let root_indent = Self::line_indent(self.lines[self.pos])?;
        let trimmed = &self.lines[self.pos][root_indent..];
        if Self::starts_with_forbidden_indicator(trimmed) || Self::is_seq_item(trimmed) {
            return Err("the YAML root must be a block mapping".to_string());
        }
        let map = self.parse_mapping(root_indent, 0)?;
        self.skip_trivia()?;
        if allow_doc_markers
            && self.pos < self.lines.len()
            && self.lines[self.pos].trim_end_matches([' ', '\t']) == "..."
        {
            self.pos += 1;
            self.skip_trivia()?;
        }
        if self.pos < self.lines.len() {
            return Err("unexpected trailing content in YAML document".to_string());
        }
        Ok(map)
    }

    fn is_seq_item(trimmed: &str) -> bool {
        trimmed == "-" || trimmed.starts_with("- ")
    }

    fn starts_with_forbidden_indicator(s: &str) -> bool {
        matches!(
            s.as_bytes().first(),
            Some(b'[' | b']' | b'{' | b'}' | b'&' | b'*' | b'!' | b'@' | b'`')
        )
    }

    fn parse_mapping(
        &mut self,
        expected_indent: usize,
        depth: usize,
    ) -> Result<std::collections::BTreeMap<String, SubsetValue>, String> {
        if depth > MAX_YAML_DEPTH {
            return Err("YAML nesting exceeds maximum depth".to_string());
        }
        let mut map = std::collections::BTreeMap::new();
        loop {
            self.skip_trivia()?;
            if self.pos >= self.lines.len() {
                break;
            }
            let line = self.lines[self.pos];
            if expected_indent == 0 && matches!(line.trim_end_matches([' ', '\t']), "---" | "...") {
                break;
            }
            let indent = Self::line_indent(line)?;
            if indent < expected_indent {
                break;
            }
            if indent > expected_indent {
                return Err("unexpected indentation inside YAML mapping".to_string());
            }
            let content = &line[indent..];
            if Self::starts_with_forbidden_indicator(content) {
                return Err("flow collections, anchors, aliases and tags are forbidden".to_string());
            }
            if Self::is_seq_item(content) {
                return Err("unexpected sequence item inside YAML mapping".to_string());
            }
            self.bump_entries()?;
            let (key, value_rest) = Self::split_mapping_line(content)?;
            if map.contains_key(&key) {
                return Err(format!("duplicate YAML key `{key}`"));
            }
            self.pos += 1;
            let value = self.parse_value(value_rest, expected_indent, depth)?;
            map.insert(key, value);
        }
        Ok(map)
    }

    fn parse_sequence(&mut self, expected_indent: usize, depth: usize) -> Result<(), String> {
        if depth > MAX_YAML_DEPTH {
            return Err("YAML nesting exceeds maximum depth".to_string());
        }
        loop {
            self.skip_trivia()?;
            if self.pos >= self.lines.len() {
                break;
            }
            let line = self.lines[self.pos];
            let indent = Self::line_indent(line)?;
            if indent < expected_indent {
                break;
            }
            if indent > expected_indent {
                return Err("unexpected indentation inside YAML sequence".to_string());
            }
            let content = &line[indent..];
            if !Self::is_seq_item(content) {
                break;
            }
            self.bump_entries()?;
            let after_dash = content.strip_prefix('-').unwrap_or("");
            let item_rest = after_dash.strip_prefix(' ').unwrap_or(after_dash);
            self.pos += 1;
            let trimmed_item = item_rest.trim_start_matches(' ');
            // Support inline mapping item inside a sequence (`- key: value`).
            if !trimmed_item.is_empty()
                && !trimmed_item.starts_with('#')
                && !trimmed_item.starts_with('"')
                && !trimmed_item.starts_with('\'')
                && !trimmed_item.starts_with('|')
                && !trimmed_item.starts_with('>')
                && !Self::starts_with_forbidden_indicator(trimmed_item)
                && Self::split_mapping_line(trimmed_item).is_ok()
            {
                let item_indent = expected_indent + 2;
                let (_, val_rest) = Self::split_mapping_line(trimmed_item)?;
                let _ = self.parse_value(val_rest, item_indent, depth + 1)?;
                // Consume any sibling keys belonging to this inline sequence mapping item.
                self.skip_trivia()?;
                if self.pos < self.lines.len()
                    && Self::line_indent(self.lines[self.pos])? == item_indent
                    && !Self::is_seq_item(&self.lines[self.pos][item_indent..])
                {
                    let _ = self.parse_mapping(item_indent, depth + 1)?;
                }
            } else {
                let _ = self.parse_value(item_rest, expected_indent, depth)?;
            }
        }
        Ok(())
    }

    fn split_mapping_line(content: &str) -> Result<(String, &str), String> {
        let bytes = content.as_bytes();
        if bytes.is_empty() {
            return Err("empty mapping line".to_string());
        }
        if bytes[0] == b'"' || bytes[0] == b'\'' {
            let quote = bytes[0];
            let mut i = 1usize;
            let mut escaped = false;
            while i < bytes.len() {
                let b = bytes[i];
                if quote == b'"' {
                    if escaped {
                        escaped = false;
                    } else if b == b'\\' {
                        escaped = true;
                    } else if b == b'"' {
                        let key = Self::unescape_double_quoted(&content[1..i])?;
                        let rest = content[i + 1..].trim_start_matches(' ');
                        let after_colon = rest
                            .strip_prefix(':')
                            .ok_or_else(|| "expected `:` after quoted key".to_string())?;
                        if !after_colon.is_empty()
                            && !after_colon.starts_with(' ')
                            && !after_colon.starts_with('\t')
                        {
                            return Err("expected space or end-of-line after `:`".to_string());
                        }
                        return Ok((key, after_colon));
                    }
                } else if b == b'\'' {
                    if i + 1 < bytes.len() && bytes[i + 1] == b'\'' {
                        i += 2;
                        continue;
                    }
                    let key = content[1..i].replace("''", "'");
                    let rest = content[i + 1..].trim_start_matches(' ');
                    let after_colon = rest
                        .strip_prefix(':')
                        .ok_or_else(|| "expected `:` after quoted key".to_string())?;
                    if !after_colon.is_empty()
                        && !after_colon.starts_with(' ')
                        && !after_colon.starts_with('\t')
                    {
                        return Err("expected space or end-of-line after `:`".to_string());
                    }
                    return Ok((key, after_colon));
                }
                i += 1;
            }
            return Err("unterminated quoted mapping key".to_string());
        }
        // Unquoted mapping key: find first `:` followed by EOL, space, or tab.
        for (idx, &b) in bytes.iter().enumerate() {
            if b == b':'
                && (idx + 1 == bytes.len() || bytes[idx + 1] == b' ' || bytes[idx + 1] == b'\t')
            {
                let key = content[..idx].trim_end_matches([' ', '\t']);
                if key.is_empty() || Self::starts_with_forbidden_indicator(key) {
                    return Err("invalid mapping key".to_string());
                }
                return Ok((key.to_string(), &content[idx + 1..]));
            }
        }
        Err("expected `key: value` mapping entry".to_string())
    }

    fn parse_value(
        &mut self,
        raw_rest: &'a str,
        parent_indent: usize,
        depth: usize,
    ) -> Result<SubsetValue, String> {
        let rest = raw_rest.trim_start_matches([' ', '\t']);
        if rest.is_empty() || rest.starts_with('#') {
            self.skip_trivia()?;
            if self.pos >= self.lines.len() {
                return Ok(SubsetValue::Null);
            }
            let next_indent = Self::line_indent(self.lines[self.pos])?;
            if next_indent <= parent_indent {
                return Ok(SubsetValue::Null);
            }
            let next_trimmed = &self.lines[self.pos][next_indent..];
            if Self::starts_with_forbidden_indicator(next_trimmed) {
                return Err("flow collections, anchors, aliases and tags are forbidden".to_string());
            }
            if Self::is_seq_item(next_trimmed) {
                self.parse_sequence(next_indent, depth + 1)?;
            } else {
                let _ = self.parse_mapping(next_indent, depth + 1)?;
            }
            return Ok(SubsetValue::Compound);
        }

        if Self::starts_with_forbidden_indicator(rest) {
            return Err(
                "flow collections, YAML anchors, aliases and tags are not permitted".to_string(),
            );
        }

        match rest.as_bytes()[0] {
            b'|' | b'>' => {
                let text = self.parse_block_scalar(rest, parent_indent)?;
                Ok(SubsetValue::Scalar(text))
            }
            b'"' => {
                let text = self.parse_double_quoted_scalar(rest)?;
                Ok(SubsetValue::Scalar(text))
            }
            b'\'' => {
                let text = self.parse_single_quoted_scalar(rest)?;
                Ok(SubsetValue::Scalar(text))
            }
            _ => {
                let mut text = Self::strip_plain_comment(rest).to_string();
                // Support indented plain scalar continuation lines (not nested keys/seqs).
                while self.pos < self.lines.len() {
                    let line = self.lines[self.pos];
                    if line.trim().is_empty() {
                        break;
                    }
                    let indent = Self::line_indent(line)?;
                    if indent <= parent_indent {
                        break;
                    }
                    let cont = &line[indent..];
                    if cont.starts_with('#') {
                        self.pos += 1;
                        continue;
                    }
                    if Self::starts_with_forbidden_indicator(cont) {
                        return Err(
                            "flow collections, anchors, aliases and tags are forbidden".to_string()
                        );
                    }
                    if Self::is_seq_item(cont) || Self::split_mapping_line(cont).is_ok() {
                        return Err("unexpected block structure inside plain scalar".to_string());
                    }
                    let piece = Self::strip_plain_comment(cont);
                    if !piece.is_empty() {
                        text.push(' ');
                        text.push_str(piece);
                    }
                    self.pos += 1;
                }
                Ok(SubsetValue::Scalar(text))
            }
        }
    }

    fn strip_plain_comment(s: &str) -> &str {
        let bytes = s.as_bytes();
        for i in 0..bytes.len() {
            if bytes[i] == b'#' && (i == 0 || bytes[i - 1] == b' ' || bytes[i - 1] == b'\t') {
                return s[..i].trim_end_matches([' ', '\t']);
            }
        }
        s.trim_end_matches([' ', '\t'])
    }

    fn parse_block_scalar(&mut self, header: &str, parent_indent: usize) -> Result<String, String> {
        let folded = header.as_bytes()[0] == b'>';
        let after_style = &header[1..];
        // Strict block scalar header: optional `-`/`+` and optional `1..=9`
        // followed ONLY by EOL or whitespace + optional `# comment`.
        // Note: `|#` (no whitespace before `#`) is rejected here.
        let mut chomp = b' '; // clip
        let mut explicit_indent: Option<usize> = None;
        let bytes = after_style.as_bytes();
        let mut i = 0usize;
        while i < bytes.len() {
            match bytes[i] {
                b'-' | b'+' if chomp == b' ' => {
                    chomp = bytes[i];
                    i += 1;
                }
                d @ b'1'..=b'9' if explicit_indent.is_none() => {
                    explicit_indent = Some((d - b'0') as usize);
                    i += 1;
                }
                b' ' | b'\t' => {
                    let tail = after_style[i..].trim_start_matches([' ', '\t']);
                    if !tail.is_empty() && !tail.starts_with('#') {
                        return Err("invalid trailing tokens in block scalar header".to_string());
                    }
                    break;
                }
                _ => {
                    return Err("invalid block scalar header".to_string());
                }
            }
        }

        let mut raw_lines: Vec<&str> = Vec::new();
        let mut content_indent: Option<usize> = explicit_indent.map(|d| parent_indent + d);
        while self.pos < self.lines.len() {
            let line = self.lines[self.pos];
            if line.trim().is_empty() {
                raw_lines.push(line);
                self.pos += 1;
                continue;
            }
            let indent = line.bytes().take_while(|&b| b == b' ').count();
            if indent <= parent_indent {
                break;
            }
            if content_indent.is_none() {
                content_indent = Some(indent);
            }
            let min_indent = content_indent.unwrap();
            if indent < min_indent {
                return Err("inconsistent indentation inside block scalar".to_string());
            }
            raw_lines.push(line);
            self.pos += 1;
        }

        let strip_n = content_indent.unwrap_or(parent_indent + 1);
        // Trim trailing empty lines according to chomping mode.
        let mut trailing_empty = 0usize;
        while raw_lines.last().is_some_and(|l| l.trim().is_empty()) {
            raw_lines.pop();
            trailing_empty += 1;
        }

        let mut out = String::new();
        for (idx, line) in raw_lines.iter().enumerate() {
            let slice = if line.trim().is_empty() {
                ""
            } else {
                // Non-empty lines were verified above to begin with at least
                // `strip_n` ASCII space bytes, so `strip_n` is always a valid
                // UTF-8 boundary.
                &line[strip_n..]
            };
            if idx > 0 {
                if folded && !slice.is_empty() && !out.ends_with('\n') {
                    out.push(' ');
                } else {
                    out.push('\n');
                }
            }
            out.push_str(slice);
        }
        match chomp {
            b'-' => {}
            b'+' => {
                if !raw_lines.is_empty() || trailing_empty > 0 {
                    out.push('\n');
                    for _ in 0..trailing_empty {
                        out.push('\n');
                    }
                }
            }
            _ => {
                if !raw_lines.is_empty() {
                    out.push('\n');
                }
            }
        }
        Ok(out)
    }

    fn parse_double_quoted_scalar(&mut self, first: &'a str) -> Result<String, String> {
        let mut raw = String::new();
        let mut current = &first[1..];
        let mut first_line = true;
        loop {
            let bytes = current.as_bytes();
            let mut i = 0usize;
            let mut escaped = false;
            while i < bytes.len() {
                let b = bytes[i];
                if escaped {
                    escaped = false;
                } else if b == b'\\' {
                    escaped = true;
                } else if b == b'"' {
                    if !first_line {
                        raw.push(' ');
                    }
                    raw.push_str(&current[..i]);
                    let trailing = current[i + 1..].trim_start_matches([' ', '\t']);
                    if !trailing.is_empty() && !trailing.starts_with('#') {
                        return Err(
                            "unexpected trailing tokens after double-quoted scalar".to_string()
                        );
                    }
                    return Self::unescape_double_quoted(&raw);
                }
                i += 1;
            }
            if !first_line {
                raw.push(' ');
            }
            if escaped {
                // Line continuation backslash strips newline.
                raw.push_str(&current[..current.len() - 1]);
            } else {
                raw.push_str(current.trim_end_matches([' ', '\t']));
            }
            first_line = false;
            if self.pos >= self.lines.len() {
                return Err("unterminated double-quoted scalar".to_string());
            }
            let next_line = self.lines[self.pos];
            self.pos += 1;
            if next_line.trim().is_empty() {
                raw.push('\n');
                current = "";
                first_line = true;
            } else {
                current = next_line.trim_start_matches([' ', '\t']);
            }
        }
    }

    fn unescape_double_quoted(raw: &str) -> Result<String, String> {
        let mut out = String::with_capacity(raw.len());
        let mut chars = raw.chars();
        while let Some(c) = chars.next() {
            if c != '\\' {
                out.push(c);
                continue;
            }
            let esc = chars
                .next()
                .ok_or_else(|| "trailing backslash in double-quoted scalar".to_string())?;
            match esc {
                '\\' => out.push('\\'),
                '"' => out.push('"'),
                '/' => out.push('/'),
                '0' => out.push('\0'),
                'a' => out.push('\x07'),
                'b' => out.push('\x08'),
                't' | '\t' => out.push('\t'),
                'n' => out.push('\n'),
                'v' => out.push('\x0b'),
                'f' => out.push('\x0c'),
                'r' => out.push('\r'),
                'e' => out.push('\x1b'),
                ' ' => out.push(' '),
                'x' => {
                    let code = Self::read_hex_escape(&mut chars, 2)?;
                    out.push(char::from_u32(code).ok_or_else(|| "invalid \\x escape".to_string())?);
                }
                'u' => {
                    let code = Self::read_hex_escape(&mut chars, 4)?;
                    out.push(char::from_u32(code).ok_or_else(|| "invalid \\u escape".to_string())?);
                }
                'U' => {
                    let code = Self::read_hex_escape(&mut chars, 8)?;
                    out.push(char::from_u32(code).ok_or_else(|| "invalid \\U escape".to_string())?);
                }
                _ => {
                    return Err(format!(
                        "unsupported escape `\\{esc}` in double-quoted scalar"
                    ));
                }
            }
        }
        Ok(out)
    }

    fn read_hex_escape(chars: &mut std::str::Chars<'_>, digits: usize) -> Result<u32, String> {
        let mut value = 0u32;
        for _ in 0..digits {
            let c = chars
                .next()
                .ok_or_else(|| "truncated hex escape in double-quoted scalar".to_string())?;
            let d = c
                .to_digit(16)
                .ok_or_else(|| "invalid hex digit in escape".to_string())?;
            value = (value << 4) | d;
        }
        Ok(value)
    }

    fn parse_single_quoted_scalar(&mut self, first: &'a str) -> Result<String, String> {
        let mut out = String::new();
        let mut current = &first[1..];
        let mut first_line = true;
        loop {
            while let Some(idx) = current.find('\'') {
                if !first_line {
                    out.push(' ');
                    first_line = true;
                }
                out.push_str(&current[..idx]);
                let after = &current[idx + 1..];
                if let Some(rest) = after.strip_prefix('\'') {
                    out.push('\'');
                    current = rest;
                    continue;
                }
                let trailing = after.trim_start_matches([' ', '\t']);
                if !trailing.is_empty() && !trailing.starts_with('#') {
                    return Err("unexpected trailing tokens after single-quoted scalar".to_string());
                }
                return Ok(out);
            }
            if !first_line {
                out.push(' ');
            }
            out.push_str(current.trim_end_matches([' ', '\t']));
            first_line = false;
            if self.pos >= self.lines.len() {
                return Err("unterminated single-quoted scalar".to_string());
            }
            let next_line = self.lines[self.pos];
            self.pos += 1;
            if next_line.trim().is_empty() {
                out.push('\n');
                current = "";
                first_line = true;
            } else {
                current = next_line.trim_start_matches([' ', '\t']);
            }
        }
    }
}

/// Typed `apm.yml` view extracted directly by [`SubsetYamlParser`].
#[derive(Debug)]
struct RawManifest {
    name: String,
    version: String,
}

/// Typed `SKILL.md` frontmatter view extracted directly by [`SubsetYamlParser`].
#[derive(Debug)]
struct RawSkillFrontmatter {
    name: String,
    description: String,
}

/// The `apm.yml` manifest, read and checked via the APM YAML restricted
/// subset parser (zero `serde_yaml` / `libyaml`).
///
/// Required fields `name` and `version`, both non-empty strings bounded in
/// length and free of control characters: the two the v1 reference fixes.
fn parse_manifest(yaml: &str) -> Result<Manifest, PackageError> {
    let mut parser = SubsetYamlParser::new(yaml).map_err(PackageError::InvalidManifest)?;
    let map = parser
        .parse_root_mapping(true)
        .map_err(PackageError::InvalidManifest)?;
    let get_str = |key: &str| -> Result<String, PackageError> {
        match map.get(key) {
            Some(SubsetValue::Scalar(s)) => Ok(s.clone()),
            _ => Err(PackageError::InvalidManifest(format!(
                "`{key}` is missing or not a string"
            ))),
        }
    };
    let raw = RawManifest {
        name: get_str("name")?,
        version: get_str("version")?,
    };
    if raw.name.is_empty() || raw.name.len() > MAX_NAME_BYTES {
        return Err(PackageError::InvalidManifest(
            "`name` is missing, empty, or exceeds the length limit".to_string(),
        ));
    }
    if raw.name.chars().any(char::is_control) {
        return Err(PackageError::InvalidManifest(
            "`name` contains control characters".to_string(),
        ));
    }
    if raw.version.is_empty() || raw.version.len() > 128 {
        return Err(PackageError::InvalidManifest(
            "`version` is missing, empty, or exceeds the length limit".to_string(),
        ));
    }
    if raw.version.chars().any(char::is_control) {
        return Err(PackageError::InvalidManifest(
            "`version` contains control characters".to_string(),
        ));
    }
    Ok(Manifest {
        name: raw.name,
        version: raw.version,
    })
}

/// The contract an Agent Skill manifest carries.
///
/// A `SKILL.md` is a skill when it opens a valid YAML frontmatter (`---`
/// at column 0, a restricted-subset YAML mapping, `---` at column 0) that
/// names the skill (`name`) and says what it is for (`description`), both
/// non-empty strings within [`MAX_NAME_BYTES`] / [`MAX_DESCRIPTION_BYTES`]
/// and free of control characters. Indented `---` lines inside YAML block
/// scalars do not prematurely terminate the frontmatter.
fn validate_skill_doc(path: &str, bytes: &[u8]) -> Result<(), PackageError> {
    let invalid = |reason: &str| PackageError::InvalidSkill {
        path: path.to_string(),
        reason: reason.to_string(),
    };
    let text = std::str::from_utf8(bytes).map_err(|_| invalid("the file is not UTF-8 text"))?;
    let text = text.trim_start_matches('\u{feff}');
    let mut lines = text.lines();
    // Frontmatter delimiters must begin at column 0 (no leading indentation)
    // so an indented `---` inside a YAML block scalar does not cut the header.
    let is_delimiter = |line: &str| line.trim_end_matches([' ', '\t', '\r']) == "---";
    if lines.next().is_none_or(|first| !is_delimiter(first)) {
        return Err(invalid(
            "the file does not open a YAML frontmatter with `---`",
        ));
    }
    let mut frontmatter = String::new();
    let mut closed = false;
    for line in lines {
        if is_delimiter(line) {
            closed = true;
            break;
        }
        frontmatter.push_str(line);
        frontmatter.push('\n');
        if frontmatter.len() > MAX_YAML_BYTES {
            return Err(invalid("the frontmatter exceeds the YAML size limit"));
        }
    }
    if !closed {
        return Err(invalid("the frontmatter never closes with `---`"));
    }
    let mut parser = SubsetYamlParser::new(&frontmatter).map_err(|e| invalid(&e))?;
    let map = parser.parse_root_mapping(false).map_err(|e| invalid(&e))?;
    let get_str = |key: &str| -> Result<String, PackageError> {
        match map.get(key) {
            Some(SubsetValue::Scalar(s)) => Ok(s.clone()),
            _ => Err(invalid(&format!(
                "the frontmatter carries no string `{key}`"
            ))),
        }
    };
    let raw = RawSkillFrontmatter {
        name: get_str("name")?,
        description: get_str("description")?,
    };
    if raw.name.trim().is_empty() || raw.name.len() > MAX_NAME_BYTES {
        return Err(invalid(
            "the frontmatter `name` is empty or exceeds the length limit",
        ));
    }
    if raw.name.chars().any(char::is_control) {
        return Err(invalid(
            "the frontmatter `name` contains control characters",
        ));
    }
    if raw.description.trim().is_empty() || raw.description.len() > MAX_DESCRIPTION_BYTES {
        return Err(invalid(
            "the frontmatter `description` is empty or exceeds the length limit",
        ));
    }
    // Multiline YAML block scalars produce `\n`; reject every other control
    // character (C0, CR, DEL, C1 Unicode controls).
    if raw.description.chars().any(|c| c.is_control() && c != '\n') {
        return Err(invalid(
            "the frontmatter `description` contains control characters",
        ));
    }
    Ok(())
}

/// One validated Central Directory row, anchored per-entry against
/// `zip::ZipArchive` in [`verify_package`].
struct CentralDirectoryRow {
    name: String,
    local_offset: u64,
    compressed_size: u64,
    uncompressed_size: u64,
    create_system: u8,
    external_high16: u16,
}

/// Summary produced by [`validate_central_directory`] for strict anchoring
/// against `zip::ZipArchive`.
struct CentralDirectorySummary {
    cd_start: u64,
    rows: Vec<CentralDirectoryRow>,
}

/// Strictly validates the extra field slice of a Central Directory entry
/// (MANDATE 1):
/// - Rejects `0x7075` (Info-ZIP Unicode Path) unconditionally (name-swap).
/// - Accepts `0x0001` (ZIP64 Extended Information) ONLY when at least one
///   32/16-bit sentinel is present, with a SINGLE occurrence, and with data
///   length matching the exact APPNOTE.TXT §4.5.3 sentinel sum (rejecting
///   `len >= 24` without sentinels, wrong lengths, and duplicate `0x0001`).
/// - Rejects any truncated extra field record.
fn parse_cd_extra_fields(
    extra: &[u8],
    uncompressed_u32: u32,
    compressed_u32: u32,
    local_offset_u32: u32,
    disk_start_u16: u16,
) -> Result<(u64, u64, u64, u32), PackageError> {
    const TAG_ZIP64: u16 = 0x0001;
    const TAG_UNICODE_PATH: u16 = 0x7075;

    let need_uncompressed = uncompressed_u32 == 0xFFFF_FFFF;
    let need_compressed = compressed_u32 == 0xFFFF_FFFF;
    let need_offset = local_offset_u32 == 0xFFFF_FFFF;
    let need_disk = disk_start_u16 == 0xFFFF;
    let expected_z64_len = (usize::from(need_uncompressed) * 8)
        + (usize::from(need_compressed) * 8)
        + (usize::from(need_offset) * 8)
        + (usize::from(need_disk) * 4);

    let mut uncompressed = uncompressed_u32 as u64;
    let mut compressed = compressed_u32 as u64;
    let mut local_offset = local_offset_u32 as u64;
    let mut disk_start = disk_start_u16 as u32;
    let mut z64_count = 0usize;

    let mut pos = 0usize;
    while pos < extra.len() {
        if pos + 4 > extra.len() {
            return Err(PackageError::NotAZip);
        }
        let header_id = u16::from_le_bytes([extra[pos], extra[pos + 1]]);
        let data_size = u16::from_le_bytes([extra[pos + 2], extra[pos + 3]]) as usize;
        let data_start = pos + 4;
        let data_end = data_start
            .checked_add(data_size)
            .ok_or(PackageError::NotAZip)?;
        if data_end > extra.len() {
            return Err(PackageError::NotAZip);
        }

        if header_id == TAG_UNICODE_PATH {
            return Err(PackageError::NotAZip);
        }
        if header_id == TAG_ZIP64 {
            z64_count += 1;
            if z64_count > 1 || expected_z64_len == 0 || data_size != expected_z64_len {
                return Err(PackageError::NotAZip);
            }
            let data = &extra[data_start..data_end];
            let mut field_pos = 0usize;
            if need_uncompressed {
                uncompressed = u64::from_le_bytes(
                    data[field_pos..field_pos + 8]
                        .try_into()
                        .map_err(|_| PackageError::NotAZip)?,
                );
                field_pos += 8;
            }
            if need_compressed {
                compressed = u64::from_le_bytes(
                    data[field_pos..field_pos + 8]
                        .try_into()
                        .map_err(|_| PackageError::NotAZip)?,
                );
                field_pos += 8;
            }
            if need_offset {
                local_offset = u64::from_le_bytes(
                    data[field_pos..field_pos + 8]
                        .try_into()
                        .map_err(|_| PackageError::NotAZip)?,
                );
                field_pos += 8;
            }
            if need_disk {
                disk_start = u32::from_le_bytes(
                    data[field_pos..field_pos + 4]
                        .try_into()
                        .map_err(|_| PackageError::NotAZip)?,
                );
            }
        }
        pos = data_end;
    }

    if expected_z64_len > 0 && z64_count != 1 {
        return Err(PackageError::NotAZip);
    }

    Ok((uncompressed, compressed, local_offset, disk_start))
}

/// Validates a Local File Header's extra field slice to reject `0x7075`
/// (Info-ZIP Unicode Path) and malformed extra records there as well.
fn reject_unsafe_local_extra_fields(extra: &[u8]) -> Result<(), PackageError> {
    const TAG_UNICODE_PATH: u16 = 0x7075;
    let mut pos = 0usize;
    while pos < extra.len() {
        if pos + 4 > extra.len() {
            return Err(PackageError::NotAZip);
        }
        let header_id = u16::from_le_bytes([extra[pos], extra[pos + 1]]);
        let data_size = u16::from_le_bytes([extra[pos + 2], extra[pos + 3]]) as usize;
        let data_end = (pos + 4)
            .checked_add(data_size)
            .ok_or(PackageError::NotAZip)?;
        if data_end > extra.len() {
            return Err(PackageError::NotAZip);
        }
        if header_id == TAG_UNICODE_PATH {
            return Err(PackageError::NotAZip);
        }
        pos = data_end;
    }
    Ok(())
}

/// Strictly validates the ZIP End of Central Directory (EOCD), optional
/// ZIP64 EOCD, every Central Directory entry, and every Local File Header,
/// returning a [`CentralDirectorySummary`] that [`verify_package`] then
/// anchors directly against `zip::ZipArchive`'s own parsed view.
///
/// Fails closed on ANY parser-divergence ambiguity:
/// 1. Single-EOCD invariant enforced by scanning the archive for `PK\x05\x06`:
///    any second `PK\x05\x06` signature anywhere in the archive is refused;
///    trailing bytes after EOCD + comment must be zero (never non-zero slack).
/// 2. Single-disk only (`disk_number == 0 && cd_disk == 0`) and
///    `entries_on_this_disk == entries_total`.
/// 3. ZIP64 trigger matches `zip` 3.0's `may_be_zip64()` exactly
///    (`entries_total == 0xFFFF || cd_offset_32 == 0xFFFF_FFFF`), and EOCD64
///    requires `version_needed_to_extract <= version_made_by` (matching
///    `zip` 3.0 so silent EOCD64 backtracking is impossible).
/// 4. Walks `cd_size` completely (`cd_start..cd_end`), requiring
///    `cursor == cd_end && scanned == cd_entries && cd_end == expected_cd_end`.
/// 5. Extra fields: rejects `0x7075` (Info-ZIP Unicode Path) everywhere;
///    accepts a single `0x0001` ZIP64 extra ONLY when sentinels are set and
///    its length matches APPNOTE.TXT §4.5.3 exactly.
/// 6. Verifies EVERY entry's Local File Header signature, filename bytes,
///    and UTF-8 flag match its CD entry, and rejects duplicate entries across
///    exact, file/dir, case-insensitive, and trailing-space/dot collisions as
///    well as non-ASCII names lacking UTF-8 bit 11 (CP437 divergence).
fn validate_central_directory(bytes: &[u8]) -> Result<CentralDirectorySummary, PackageError> {
    const EOCD_SIG: [u8; 4] = [0x50, 0x4b, 0x05, 0x06];
    const CD_SIG: [u8; 4] = [0x50, 0x4b, 0x01, 0x02];
    const LOCAL_SIG: [u8; 4] = [0x50, 0x4b, 0x03, 0x04];
    const ZIP64_LOCATOR_SIG: [u8; 4] = [0x50, 0x4b, 0x06, 0x07];
    const ZIP64_EOCD_SIG: [u8; 4] = [0x50, 0x4b, 0x06, 0x06];
    const UTF8_FLAG: u16 = 0x0800;

    let read_u16 = |offset: usize| -> Result<u16, PackageError> {
        let slice = bytes.get(offset..offset + 2).ok_or(PackageError::NotAZip)?;
        Ok(u16::from_le_bytes([slice[0], slice[1]]))
    };
    let read_u32 = |offset: usize| -> Result<u32, PackageError> {
        let slice = bytes.get(offset..offset + 4).ok_or(PackageError::NotAZip)?;
        Ok(u32::from_le_bytes([slice[0], slice[1], slice[2], slice[3]]))
    };
    let read_u64 = |offset: usize| -> Result<u64, PackageError> {
        let slice = bytes.get(offset..offset + 8).ok_or(PackageError::NotAZip)?;
        Ok(u64::from_le_bytes([
            slice[0], slice[1], slice[2], slice[3], slice[4], slice[5], slice[6], slice[7],
        ]))
    };

    if bytes.len() < 22 {
        return Err(PackageError::NotAZip);
    }

    // Single-EOCD invariant enforced by scanning ALL bytes for `PK\x05\x06`,
    // eliminating any earlier EOCD that `zip` 3.0 could backtrack to and any
    // second signature hidden in comment or trailing slack.
    let mut eocd_pos: Option<usize> = None;
    for (pos, window) in bytes.windows(4).enumerate() {
        if window == EOCD_SIG {
            if eocd_pos.is_some() {
                return Err(PackageError::NotAZip);
            }
            eocd_pos = Some(pos);
        }
    }
    let eocd_pos = eocd_pos.ok_or(PackageError::NotAZip)?;
    if eocd_pos.checked_add(22).is_none_or(|end| end > bytes.len()) {
        return Err(PackageError::NotAZip);
    }
    let comment_len = read_u16(eocd_pos + 20)? as usize;
    let eocd_end = eocd_pos
        .checked_add(22)
        .and_then(|v| v.checked_add(comment_len))
        .ok_or(PackageError::NotAZip)?;
    if eocd_end > bytes.len() {
        return Err(PackageError::NotAZip);
    }
    // Trailing bytes after EOCD + comment must be all zero (never non-zero
    // trailing garbage or hidden records).
    if bytes[eocd_end..].iter().any(|&b| b != 0) {
        return Err(PackageError::NotAZip);
    }

    let disk_number = read_u16(eocd_pos + 4)?;
    let cd_disk = read_u16(eocd_pos + 6)?;
    let entries_disk = read_u16(eocd_pos + 8)?;
    let entries_total = read_u16(eocd_pos + 10)?;
    let cd_size_32 = read_u32(eocd_pos + 12)?;
    let cd_offset_32 = read_u32(eocd_pos + 16)?;

    // Single-disk archives only: reject non-zero disk numbers including
    // `0xFFFF` (which does NOT trigger `zip` 3.0's `may_be_zip64()`).
    if disk_number != 0 || cd_disk != 0 || entries_disk != entries_total {
        return Err(PackageError::NotAZip);
    }

    // Match `zip` 3.0's `may_be_zip64()` exactly: ONLY `entries == 0xFFFF`
    // or `cd_offset == 0xFFFF_FFFF`. Setting `cd_size == 0xFFFF_FFFF` alone
    // causes a ZIP64/ZIP32 split and is rejected.
    let zip_triggers_z64 = entries_total == 0xFFFF || cd_offset_32 == 0xFFFF_FFFF;
    let any_z64_sentinel = zip_triggers_z64 || cd_size_32 == 0xFFFF_FFFF;
    let has_z64_locator =
        eocd_pos >= 20 && bytes.get(eocd_pos - 20..eocd_pos - 16) == Some(&ZIP64_LOCATOR_SIG);

    let (cd_entries, cd_size, cd_offset, expected_cd_end) = if any_z64_sentinel {
        if !zip_triggers_z64 || !has_z64_locator {
            return Err(PackageError::NotAZip);
        }
        let loc_pos = eocd_pos - 20;
        let z64_disk = read_u32(loc_pos + 4)?;
        let z64_offset =
            usize::try_from(read_u64(loc_pos + 8)?).map_err(|_| PackageError::NotAZip)?;
        let total_disks = read_u32(loc_pos + 16)?;
        if z64_disk != 0 || total_disks > 1 {
            return Err(PackageError::NotAZip);
        }
        if z64_offset.checked_add(56).is_none_or(|end| end > loc_pos)
            || bytes.get(z64_offset..z64_offset + 4) != Some(&ZIP64_EOCD_SIG)
        {
            return Err(PackageError::NotAZip);
        }
        let z64_record_size = read_u64(z64_offset + 4)?;
        if z64_record_size < 44 {
            return Err(PackageError::NotAZip);
        }
        let z64_record_end = (z64_offset as u64)
            .checked_add(12)
            .and_then(|v| v.checked_add(z64_record_size))
            .ok_or(PackageError::NotAZip)?;
        if z64_record_end != loc_pos as u64 {
            return Err(PackageError::NotAZip);
        }
        // `zip` 3.0 rejects EOCD64 when `version_needed_to_extract > version_made_by`
        // and silently backtracks to an earlier EOCD. Reject outright here.
        let z64_version_made_by = read_u16(z64_offset + 12)?;
        let z64_version_needed = read_u16(z64_offset + 14)?;
        if z64_version_needed > z64_version_made_by {
            return Err(PackageError::NotAZip);
        }
        let z64_disk_num = read_u32(z64_offset + 16)?;
        let z64_cd_disk = read_u32(z64_offset + 20)?;
        let z64_entries_disk = read_u64(z64_offset + 24)?;
        let z64_entries_total = read_u64(z64_offset + 32)?;
        let z64_cd_size = read_u64(z64_offset + 40)?;
        let z64_cd_offset = read_u64(z64_offset + 48)?;
        if z64_disk_num != 0 || z64_cd_disk != 0 || z64_entries_disk != z64_entries_total {
            return Err(PackageError::NotAZip);
        }
        if entries_total != 0xFFFF && entries_total as u64 != z64_entries_total {
            return Err(PackageError::NotAZip);
        }
        if cd_size_32 != 0xFFFF_FFFF && cd_size_32 as u64 != z64_cd_size {
            return Err(PackageError::NotAZip);
        }
        if cd_offset_32 != 0xFFFF_FFFF && cd_offset_32 as u64 != z64_cd_offset {
            return Err(PackageError::NotAZip);
        }
        (z64_entries_total, z64_cd_size, z64_cd_offset, z64_offset)
    } else {
        if has_z64_locator {
            return Err(PackageError::NotAZip);
        }
        (
            entries_total as u64,
            cd_size_32 as u64,
            cd_offset_32 as u64,
            eocd_pos,
        )
    };

    if cd_entries > MAX_ENTRIES as u64 {
        return Err(PackageError::TooManyEntries);
    }

    let cd_start = usize::try_from(cd_offset).map_err(|_| PackageError::NotAZip)?;
    let cd_len = usize::try_from(cd_size).map_err(|_| PackageError::NotAZip)?;
    let cd_end = cd_start.checked_add(cd_len).ok_or(PackageError::NotAZip)?;
    if cd_end != expected_cd_end {
        return Err(PackageError::NotAZip);
    }

    let mut seen_canonical: std::collections::BTreeSet<String> = std::collections::BTreeSet::new();
    let mut rows: Vec<CentralDirectoryRow> = Vec::with_capacity(cd_entries as usize);
    let mut cursor = cd_start;
    let mut scanned: u64 = 0;

    while cursor < cd_end {
        scanned = scanned.checked_add(1).ok_or(PackageError::TooManyEntries)?;
        if scanned > MAX_ENTRIES as u64 {
            return Err(PackageError::TooManyEntries);
        }
        if cursor.checked_add(46).is_none_or(|end| end > cd_end) {
            return Err(PackageError::NotAZip);
        }
        if bytes[cursor..cursor + 4] != CD_SIG {
            return Err(PackageError::NotAZip);
        }
        let version_made_by = read_u16(cursor + 4)?;
        let create_system = (version_made_by >> 8) as u8;
        let cd_flags = read_u16(cursor + 8)?;
        let compressed_u32 = read_u32(cursor + 20)?;
        let uncompressed_u32 = read_u32(cursor + 24)?;
        let name_len = read_u16(cursor + 28)? as usize;
        let extra_len = read_u16(cursor + 30)? as usize;
        let comment_len = read_u16(cursor + 32)? as usize;
        let disk_start_u16 = read_u16(cursor + 34)?;
        let external_attrs = read_u32(cursor + 38)?;
        let external_high16 = (external_attrs >> 16) as u16;
        let local_offset_u32 = read_u32(cursor + 42)?;
        let name_start = cursor + 46;
        let name_end = name_start
            .checked_add(name_len)
            .ok_or(PackageError::NotAZip)?;
        let extra_end = name_end
            .checked_add(extra_len)
            .ok_or(PackageError::NotAZip)?;
        let next = extra_end
            .checked_add(comment_len)
            .ok_or(PackageError::NotAZip)?;
        if next > cd_end {
            return Err(PackageError::NotAZip);
        }
        let name_bytes = &bytes[name_start..name_end];
        let extra_bytes = &bytes[name_end..extra_end];

        // Prevent CP437-vs-UTF-8 filename divergence across extractors.
        let has_non_ascii = name_bytes.iter().any(|&b| b >= 0x80);
        if has_non_ascii && (cd_flags & UTF8_FLAG) == 0 {
            return Err(PackageError::NotAZip);
        }
        let name = std::str::from_utf8(name_bytes).map_err(|_| PackageError::NotAZip)?;

        let canonical = canonical_entry_key(name);
        if !seen_canonical.insert(canonical) {
            return Err(PackageError::DuplicateEntry(name.to_string()));
        }

        // Strict extra field validation (rejects 0x7075, duplicate/unmarked/wrong-len 0x0001).
        let (uncompressed_size, compressed_size, local_offset, resolved_disk) =
            parse_cd_extra_fields(
                extra_bytes,
                uncompressed_u32,
                compressed_u32,
                local_offset_u32,
                disk_start_u16,
            )?;
        if resolved_disk != 0 {
            return Err(PackageError::NotAZip);
        }

        let local_pos = usize::try_from(local_offset).map_err(|_| PackageError::NotAZip)?;
        if local_pos.checked_add(30).is_none_or(|end| end > cd_start)
            || bytes[local_pos..local_pos + 4] != LOCAL_SIG
        {
            return Err(PackageError::NotAZip);
        }
        let local_flags = read_u16(local_pos + 6)?;
        if (local_flags & UTF8_FLAG) != (cd_flags & UTF8_FLAG) {
            return Err(PackageError::NotAZip);
        }
        let local_name_len = read_u16(local_pos + 26)? as usize;
        let local_extra_len = read_u16(local_pos + 28)? as usize;
        let local_name_end = (local_pos + 30)
            .checked_add(local_name_len)
            .ok_or(PackageError::NotAZip)?;
        let local_extra_end = local_name_end
            .checked_add(local_extra_len)
            .ok_or(PackageError::NotAZip)?;
        if local_extra_end > cd_start || &bytes[local_pos + 30..local_name_end] != name_bytes {
            return Err(PackageError::NotAZip);
        }
        reject_unsafe_local_extra_fields(&bytes[local_name_end..local_extra_end])?;

        rows.push(CentralDirectoryRow {
            name: name.to_string(),
            local_offset,
            compressed_size,
            uncompressed_size,
            create_system,
            external_high16,
        });

        cursor = next;
    }

    if cursor != cd_end || scanned != cd_entries {
        return Err(PackageError::NotAZip);
    }

    Ok(CentralDirectorySummary {
        cd_start: cd_start as u64,
        rows,
    })
}

/// A package whose bytes passed the fail-closed validation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VerifiedPackage {
    /// The manifest the archive carries, already checked.
    pub manifest: Manifest,
    /// The Agent Skills the archive hosts, in the order of the listing.
    pub skills: Vec<String>,
}

/// The fail-closed validation of a package ZIP.
///
/// Anchors the strict Central Directory scan directly to `zip::ZipArchive`'s
/// parsed view (`offset == 0`, `central_directory_start == cd_start`, exact
/// entry count and exact per-entry match of `(name, header_start,
/// compressed_size, size)`), enforces CD-row POSIX/system mode guards
/// (including Darwin `create_system == 19`), decompresses and measures every
/// entry chunk-by-chunk with in-loop ratio and total bounds, and parses
/// `apm.yml` and `SKILL.md` frontmatter with the restricted-subset YAML
/// parser (zero `serde_yaml`).
pub fn verify_package(
    bytes: &[u8],
    package: &PackageRef,
    version: &str,
) -> Result<VerifiedPackage, PackageError> {
    if bytes.len() > MAX_ARCHIVE_BYTES {
        return Err(PackageError::TooLarge);
    }
    let cd = validate_central_directory(bytes)?;
    let mut archive = zip::ZipArchive::new(std::io::Cursor::new(bytes)).map_err(|error| {
        let text = error.to_string();
        match text.strip_prefix("Duplicate filename: ") {
            Some(name) => PackageError::DuplicateEntry(name.to_string()),
            None => PackageError::NotAZip,
        }
    })?;
    // MANDATE 1: Anchor our CD scan to `zip::ZipArchive`'s own view. Any
    // divergence in archive offset, CD start, or entry count fails closed.
    if archive.offset() != 0
        || archive.central_directory_start() != cd.cd_start
        || archive.len() != cd.rows.len()
    {
        return Err(PackageError::NotAZip);
    }
    if archive.len() > MAX_ENTRIES {
        return Err(PackageError::TooManyEntries);
    }
    let mut seen: std::collections::BTreeSet<String> = std::collections::BTreeSet::new();
    let mut manifest_bytes: Option<Vec<u8>> = None;
    let mut skills: Vec<String> = Vec::new();
    let mut uncompressed: u64 = 0;
    let archive_len = bytes.len() as u64;
    let global_ratio_limit = archive_len
        .max(RATIO_FLOOR_BYTES)
        .saturating_mul(MAX_COMPRESSION_RATIO);

    for (index, row) in cd.rows.iter().enumerate() {
        let entry = archive.by_index(index).map_err(|_| PackageError::NotAZip)?;
        // Exact per-entry parity between our CD row and what `zip` serves.
        if entry.name() != row.name
            || entry.header_start() != row.local_offset
            || entry.compressed_size() != row.compressed_size
            || entry.size() != row.uncompressed_size
        {
            return Err(PackageError::NotAZip);
        }
        let path = entry.name().to_string();
        let is_dir = entry.is_dir();
        // MANDATE 2: Enforce mode directly from CD row (`create_system` +
        // `external_attributes >> 16`) so Darwin (19) and unknown systems
        // never bypass mode checks when `unix_mode()` returns `None`.
        guard_cd_entry_mode(&path, is_dir, row.create_system, row.external_high16)?;
        if is_dir {
            the_dir_guard(&path, entry.unix_mode())?;
        } else {
            the_entry_guard(&path, entry.unix_mode())?;
        }
        let canonical = canonical_entry_key(&path);
        if !seen.insert(canonical) {
            return Err(PackageError::DuplicateEntry(path));
        }

        // Cap the compressed-size claim at the total archive length so a
        // forged header claiming a huge compressed size cannot hide an
        // excessive expansion ratio.
        let compressed_bound = row.compressed_size.min(archive_len);
        let entry_ratio_limit = compressed_bound
            .max(RATIO_FLOOR_BYTES)
            .saturating_mul(MAX_COMPRESSION_RATIO);

        let skill = if is_dir {
            None
        } else {
            path.strip_prefix(SKILLS_PREFIX)
                .and_then(|rest| rest.strip_suffix(&format!("/{SKILL_MANIFEST}")))
                .map(str::to_string)
        };
        if let Some(skill) = &skill {
            // One `SKILL.md` per skill directory: the segment between the
            // prefix and the manifest is the skill name, and it must be a
            // single safe segment.
            if skill.contains('/') || !valid_segment(skill) {
                return Err(PackageError::UnsafeEntry(path));
            }
        }

        // Every entry — including directory entries — is decompressed and
        // **measured** chunk-by-chunk: per-entry size, per-entry ratio,
        // cumulative uncompressed total, and global ratio are enforced
        // INSIDE the 16 KiB loop so a bomb aborts on the first violating
        // chunk instead of expanding 64 MiB first.
        let mut reader = entry.take(MAX_ENTRY_BYTES.saturating_add(1));
        let mut measured: u64 = 0;
        let mut captured: Option<Vec<u8>> =
            (!is_dir && (path == MANIFEST_NAME || skill.is_some())).then(Vec::new);
        let mut buffer = [0u8; 16 * 1024];
        loop {
            let read = reader
                .read(&mut buffer)
                .map_err(|_| PackageError::NotAZip)?;
            if read == 0 {
                break;
            }
            let chunk = read as u64;
            measured = measured
                .checked_add(chunk)
                .ok_or(PackageError::DecompressionBomb)?;
            if is_dir && measured > 0 {
                // A genuine directory entry carries zero payload bytes; a
                // trailing-slash entry carrying bytes (e.g. symlink target
                // `/etc/passwd` or hidden payload) is refused.
                return Err(PackageError::NotRegularFile(path));
            }
            if measured > MAX_ENTRY_BYTES {
                return Err(PackageError::EntryTooLarge(path));
            }
            if measured > entry_ratio_limit {
                return Err(PackageError::DecompressionBomb);
            }
            uncompressed = uncompressed
                .checked_add(chunk)
                .ok_or(PackageError::DecompressionBomb)?;
            if uncompressed > MAX_UNCOMPRESSED_BYTES || uncompressed > global_ratio_limit {
                return Err(PackageError::DecompressionBomb);
            }
            if let Some(document) = captured.as_mut() {
                document.extend_from_slice(&buffer[..read]);
                if document.len() as u64 > MAX_DOCUMENT_BYTES {
                    return Err(PackageError::EntryTooLarge(path));
                }
            }
        }
        if is_dir {
            continue;
        }
        if path == MANIFEST_NAME {
            manifest_bytes = captured;
        } else if let Some(skill) = skill {
            let document = captured.unwrap_or_default();
            validate_skill_doc(&path, &document)?;
            if !skills.iter().any(|known| known == &skill) {
                skills.push(skill);
            }
        }
    }
    if seen.len() != cd.rows.len() {
        return Err(PackageError::NotAZip);
    }
    let manifest_bytes = manifest_bytes.ok_or(PackageError::MissingManifest)?;
    let manifest_text = String::from_utf8(manifest_bytes)
        .map_err(|_| PackageError::InvalidManifest("the manifest is not text".to_string()))?;
    let manifest = parse_manifest(&manifest_text)?;
    if manifest.name != package.id() {
        return Err(PackageError::NameMismatch {
            declared: manifest.name,
            expected: package.id(),
        });
    }
    if manifest.version != version {
        return Err(PackageError::VersionMismatch {
            declared: manifest.version,
            expected: version.to_string(),
        });
    }
    if skills.is_empty() {
        return Err(PackageError::NoSkill);
    }
    skills.sort();
    Ok(VerifiedPackage { manifest, skills })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write as _;

    /// The skill manifest the valid fixtures carry: the contract of
    /// B4, frontmatter and all.
    const THE_SKILL_DOC: &str = "---\nname: hello\ndescription: says hello\n---\n\n# hello\n";

    /// A ZIP built in memory, entry by entry, with a Unix mode per entry.
    fn a_zip(entries: &[(&str, &[u8], Option<u32>)]) -> Vec<u8> {
        let mut writer = zip::ZipWriter::new(std::io::Cursor::new(Vec::new()));
        for (path, body, mode) in entries {
            let mut options = zip::write::SimpleFileOptions::default()
                .compression_method(zip::CompressionMethod::Stored);
            if let Some(mode) = mode {
                options = options.unix_permissions(*mode);
            }
            writer
                .start_file((*path).to_string(), options)
                .expect("entry");
            writer.write_all(body).expect("body");
        }
        writer.finish().expect("zip").into_inner()
    }

    fn the_manifest(name: &str, version: &str) -> String {
        format!("name: {name}\nversion: {version}\n")
    }

    fn a_valid_package() -> Vec<u8> {
        a_zip(&[
            (
                "apm.yml",
                the_manifest("acme/web-skills", "1.0.0").as_bytes(),
                None,
            ),
            (
                ".apm/skills/hello/SKILL.md",
                b"---\nname: hello\ndescription: says hello\n---\n\nHello.\n",
                None,
            ),
            ("README.md", b"readme", None),
        ])
    }

    fn the_package() -> PackageRef {
        PackageRef {
            owner: "acme".to_string(),
            name: "web-skills".to_string(),
        }
    }

    /// A version entry of the dialect, for the composition of a group.
    fn the_entry(version: &str, digest: &str) -> VersionEntry {
        VersionEntry {
            version: version.to_string(),
            digest_hex: digest.to_string(),
            published_at: "2026-12-01T00:00:00Z".to_string(),
            size_bytes: 42,
        }
    }

    #[test]
    fn the_first_member_that_declares_a_version_owns_it() {
        let digest = "a".repeat(64);
        let other = "b".repeat(64);
        let composed = compose_versions(
            &the_package(),
            &[
                ("internal", vec![the_entry("1.0.0", &digest)]),
                ("mirror", vec![the_entry("1.1.0", &other)]),
            ],
        )
        .expect("the composition holds");
        assert_eq!(composed.len(), 2, "both versions are offered");
        assert_eq!(composed[0].version, "1.0.0");
        assert_eq!(composed[0].owner, "internal");
        assert_eq!(composed[1].version, "1.1.0");
        assert_eq!(composed[1].owner, "mirror");
    }

    #[test]
    fn a_version_that_two_members_declare_with_the_same_bytes_has_one_owner() {
        let digest = "a".repeat(64);
        let composed = compose_versions(
            &the_package(),
            &[
                ("internal", vec![the_entry("1.0.0", &digest)]),
                ("mirror", vec![the_entry("1.0.0", &digest)]),
            ],
        )
        .expect("the composition holds");
        assert_eq!(composed.len(), 1, "one origin, one set of bytes");
        assert_eq!(composed[0].owner, "internal", "the first member owns it");
    }

    #[test]
    fn a_version_that_two_members_declare_with_other_bytes_is_a_conflict() {
        let digest = "a".repeat(64);
        let other = "b".repeat(64);
        let conflict = compose_versions(
            &the_package(),
            &[
                ("internal", vec![the_entry("1.0.0", &digest)]),
                ("mirror", vec![the_entry("1.0.0", &other)]),
            ],
        )
        .expect_err("the bytes of a version do not depend on the member that answers");
        assert_eq!(conflict.package, "acme/web-skills");
        assert_eq!(conflict.version, "1.0.0");
        assert_eq!(conflict.first, "internal");
        assert_eq!(conflict.second, "mirror");
    }

    #[test]
    fn the_composition_is_ordered_by_the_version_selector() {
        let digest = "a".repeat(64);
        let composed = compose_versions(
            &the_package(),
            &[(
                "internal",
                vec![
                    the_entry("1.10.0", &digest),
                    the_entry("1.2.0", &digest),
                    the_entry("1.0.0", &digest),
                ],
            )],
        )
        .expect("the composition holds");
        let versions: Vec<&str> = composed
            .iter()
            .map(|owned| owned.version.as_str())
            .collect();
        assert_eq!(versions, vec!["1.0.0", "1.10.0", "1.2.0"]);
    }

    #[test]
    fn the_routes_of_the_v1_grammar_are_parsed() {
        assert_eq!(
            parse("v1/packages/acme/web-skills/versions"),
            Some(Route::Versions(the_package()))
        );
        assert_eq!(
            parse("v1/packages/acme/web-skills/versions/1.0.0/download"),
            Some(Route::Download(the_package(), "1.0.0".to_string()))
        );
        // The publish of the dialect is part of the route table the wire
        // fixes: the grammar names it so the adapter can refuse it with
        // its own answer, not with the absence of a route.
        assert_eq!(
            parse("v1/packages/acme/web-skills/versions/1.0.0"),
            Some(Route::Publish(the_package(), "1.0.0".to_string()))
        );
        // A version that is not a selector is not a publish route either.
        assert_eq!(parse("v1/packages/acme/web-skills/versions/.."), None);
    }

    #[test]
    fn the_owner_arrives_percent_encoded_and_is_decoded_before_lookup() {
        let route = parse("v1/packages/gitlab.com%2Facme/web-skills/versions");
        let Some(Route::Versions(package)) = route else {
            panic!("the route of a percent-encoded owner parses");
        };
        assert_eq!(package.owner, "gitlab.com/acme");
        assert_eq!(package.id(), "gitlab.com/acme/web-skills");
    }

    #[test]
    fn an_identity_that_does_not_decode_or_validate_is_not_served() {
        // An escape that does not close.
        assert_eq!(parse("v1/packages/acme%2/web-skills/versions"), None);
        // A decoded owner with a `..` segment.
        assert_eq!(parse("v1/packages/acme%2F..%2Fx/y/versions"), None);
        // A name with a decoded slash is not a name.
        assert_eq!(parse("v1/packages/acme/one%2Ftwo/versions"), None);
        // Trailing pieces are not routes.
        assert_eq!(parse("v1/packages/acme/web-skills"), None);
        assert_eq!(parse("v2/packages/acme/web-skills/versions"), None);
    }

    #[test]
    fn the_version_arrives_percent_encoded_and_is_decoded() {
        // `+` travels encoded on the wire: the selector the client named
        // is the one the route carries.
        let route = parse("v1/packages/acme/web-skills/versions/1.0.0%2Bbuild/download");
        assert_eq!(
            route,
            Some(Route::Download(the_package(), "1.0.0+build".to_string()))
        );
        // An encoded `..` decodes to a path: not a version, not served.
        assert_eq!(
            parse("v1/packages/acme/web-skills/versions/%2E%2E/download"),
            None
        );
        // An escape that does not decode is not a route.
        assert_eq!(
            parse("v1/packages/acme/web-skills/versions/1%2ZZZZ/download"),
            None
        );
    }

    #[test]
    fn a_version_is_an_opaque_selector_never_a_path() {
        assert!(valid_version("1.0.0"));
        assert!(valid_version("2026-12-01"));
        assert!(valid_version("v1-beta+build"));
        assert!(!valid_version(""));
        assert!(!valid_version("."));
        assert!(!valid_version(".."));
        assert!(!valid_version("a/b"));
        assert!(!valid_version("a\\b"));
        assert!(!valid_version("../etc"));
        assert!(!valid_version("-leading"));
        assert!(!valid_version("with space"));
        assert_eq!(
            parse("v1/packages/acme/web-skills/versions/../etc/download"),
            None,
            "a version that reads as a path is not served"
        );
    }

    #[test]
    fn the_versions_document_carries_the_snake_case_contract() {
        let document = versions_document(
            &the_package(),
            &[VersionEntry {
                version: "1.0.0".to_string(),
                digest_hex: "a".repeat(64),
                published_at: "2026-12-01T00:00:00Z".to_string(),
                size_bytes: 24576,
            }],
        );
        assert_eq!(document["package"], "acme/web-skills");
        let versions = document["versions"].as_array().expect("the versions");
        assert_eq!(versions.len(), 1);
        assert_eq!(versions[0]["version"], "1.0.0");
        assert_eq!(versions[0]["digest"], format!("sha256:{}", "a".repeat(64)));
        assert_eq!(versions[0]["published_at"], "2026-12-01T00:00:00Z");
        assert_eq!(versions[0]["size_bytes"], 24576);
        let empty = versions_document(&the_package(), &[]);
        assert!(
            empty["versions"].as_array().is_some_and(Vec::is_empty),
            "the empty package carries an empty list, not an absent field"
        );
    }

    #[test]
    fn a_valid_package_verifies_and_names_its_skills() {
        let verified = verify_package(&a_valid_package(), &the_package(), "1.0.0")
            .expect("the package verifies");
        assert_eq!(verified.manifest.name, "acme/web-skills");
        assert_eq!(verified.skills, vec!["hello".to_string()]);
    }

    #[test]
    fn the_paths_of_the_proxy_are_the_paths_of_the_dialect() {
        let package = the_package();
        assert_eq!(
            package.the_versions_path(),
            "v1/packages/acme/web-skills/versions"
        );
        assert_eq!(
            package.the_download_path("1.0.0"),
            "v1/packages/acme/web-skills/versions/1.0.0/download"
        );
        // The owner of more than one segment travels as one segment: the
        // grammar is the only thing that may read a `%2f`.
        let nested = PackageRef {
            owner: "gitlab.com/acme".to_string(),
            name: "web-skills".to_string(),
        };
        assert_eq!(
            nested.the_versions_path(),
            "v1/packages/gitlab.com%2Facme/web-skills/versions"
        );
        // The build of a version travels encoded.
        assert_eq!(
            package.the_download_path("1.0.0+build"),
            "v1/packages/acme/web-skills/versions/1.0.0%2Bbuild/download"
        );
    }

    #[test]
    fn the_upstream_url_keeps_the_encoding_of_the_identity() {
        let upstream = crate::proxy::UpstreamConfig::parse(&serde_json::json!({
            "id": "apm-upstream",
            "url": "http://127.0.0.1:8080/apm/mirror/",
            "scopes": ["v1/packages/"],
        }))
        .expect("the upstream is valid");
        let package = PackageRef {
            owner: "gitlab.com/acme".to_string(),
            name: "web-skills".to_string(),
        };
        let url = the_upstream_url(&upstream.base, &package.the_versions_path())
            .expect("the path is one");
        assert_eq!(
            url.as_str(),
            "http://127.0.0.1:8080/apm/mirror/v1/packages/gitlab.com%2Facme/web-skills/versions"
        );
        // The path of the version travels encoded as well.
        let url = the_upstream_url(&upstream.base, &package.the_download_path("1.0.0+build"))
            .expect("the path is one");
        assert_eq!(
            url.as_str(),
            "http://127.0.0.1:8080/apm/mirror/v1/packages/gitlab.com%2Facme/web-skills/versions/1.0.0%2Bbuild/download"
        );
        // A path that is not one is no URL.
        assert!(the_upstream_url(&upstream.base, "v1/packages/../etc/passwd").is_none());
        assert!(the_upstream_url(&upstream.base, "v1//packages").is_none());
        // And the scopes of the configuration are the paths that may be
        // asked upstream.
        assert!(upstream.in_scope(&package.the_versions_path()));
        assert!(!upstream.in_scope("elsewhere/thing"));
    }

    #[test]
    fn the_versions_of_an_upstream_document_are_read_fail_closed() {
        let document = versions_document(
            &the_package(),
            &[VersionEntry {
                version: "1.0.0".to_string(),
                digest_hex: "a".repeat(64),
                published_at: "2026-12-01T00:00:00Z".to_string(),
                size_bytes: 24576,
            }],
        );
        let versions = the_versions_of(&document).expect("the document is one");
        assert_eq!(versions.len(), 1);
        assert_eq!(versions[0].version, "1.0.0");
        assert_eq!(versions[0].digest_hex, "a".repeat(64));
        assert_eq!(versions[0].size_bytes, 24576);
        assert_eq!(
            the_package_of(&document).as_deref(),
            Some("acme/web-skills")
        );

        // A digest that is not a sha256, a version that is not a selector
        // and a size that is not a number are all refusals.
        let mut broken = document.clone();
        broken["versions"][0]["digest"] = json!("sha256:not-a-digest");
        assert!(the_versions_of(&broken).is_none());
        let mut broken = document.clone();
        broken["versions"][0]["version"] = json!("../escape");
        assert!(the_versions_of(&broken).is_none());
        let mut broken = document.clone();
        broken["versions"][0]["size_bytes"] = json!("big");
        assert!(the_versions_of(&broken).is_none());
        assert!(the_versions_of(&json!({"package": "acme/web-skills"})).is_none());
    }

    #[test]
    fn a_package_without_a_manifest_is_not_published() {
        let bytes = a_zip(&[(
            ".apm/skills/hello/SKILL.md",
            b"---\nname: hello\ndescription: says hello\n---\n\n# hello\n",
            None,
        )]);
        let error = verify_package(&bytes, &the_package(), "1.0.0")
            .expect_err("a package without apm.yml is not published");
        assert_eq!(error, PackageError::MissingManifest);
    }

    #[test]
    fn a_manifest_that_does_not_name_the_identity_is_not_published() {
        let bytes = a_zip(&[
            (
                "apm.yml",
                the_manifest("other/where-else", "1.0.0").as_bytes(),
                None,
            ),
            (
                ".apm/skills/hello/SKILL.md",
                b"---\nname: hello\ndescription: says hello\n---\n\n# hello\n",
                None,
            ),
        ]);
        let error = verify_package(&bytes, &the_package(), "1.0.0")
            .expect_err("the manifest names another identity");
        assert_eq!(
            error,
            PackageError::NameMismatch {
                declared: "other/where-else".to_string(),
                expected: "acme/web-skills".to_string(),
            }
        );
    }

    #[test]
    fn a_manifest_that_declares_another_version_is_not_published() {
        let bytes = a_zip(&[
            (
                "apm.yml",
                the_manifest("acme/web-skills", "9.9.9").as_bytes(),
                None,
            ),
            (
                ".apm/skills/hello/SKILL.md",
                b"---\nname: hello\ndescription: says hello\n---\n\n# hello\n",
                None,
            ),
        ]);
        let error = verify_package(&bytes, &the_package(), "1.0.0")
            .expect_err("the manifest declares another version");
        assert_eq!(
            error,
            PackageError::VersionMismatch {
                declared: "9.9.9".to_string(),
                expected: "1.0.0".to_string(),
            }
        );
    }

    #[test]
    fn an_archive_without_skills_is_not_published() {
        let bytes = a_zip(&[
            (
                "apm.yml",
                the_manifest("acme/web-skills", "1.0.0").as_bytes(),
                None,
            ),
            ("docs/readme.md", b"no skills here", None),
        ]);
        let error = verify_package(&bytes, &the_package(), "1.0.0")
            .expect_err("an archive without skills is not a package");
        assert_eq!(error, PackageError::NoSkill);
    }

    #[test]
    fn a_traversal_entry_is_refused() {
        for path in ["../escape.yml", "/absolute.yml", "a/../../b", "back\\slash"] {
            let bytes = a_zip(&[
                (
                    "apm.yml",
                    the_manifest("acme/web-skills", "1.0.0").as_bytes(),
                    None,
                ),
                (
                    ".apm/skills/hello/SKILL.md",
                    b"---\nname: hello\ndescription: says hello\n---\n\n# hello\n",
                    None,
                ),
                (path, b"payload", None),
            ]);
            let error = verify_package(&bytes, &the_package(), "1.0.0")
                .expect_err("an unsafe entry is refused");
            assert!(
                matches!(error, PackageError::UnsafeEntry(_)),
                "`{path}` is refused as unsafe, got: {error}"
            );
        }
    }

    #[test]
    fn a_non_regular_entry_is_refused() {
        // The guard is judged at its own seam: the writer of this crate
        // cannot even produce a symlink-marked entry (it normalizes the
        // Unix mode to a regular file), so the archives that carry one —
        // or a FIFO, a device, a socket — are foreign-built, and the
        // guard is what refuses them.
        for mode in [0o120_777, 0o010_644, 0o020_600, 0o060_600, 0o140_644] {
            let error = the_entry_guard(".apm/skills/link", Some(mode))
                .expect_err("a non-regular entry is refused");
            assert!(
                matches!(error, PackageError::NotRegularFile(_)),
                "mode {mode:o} is refused as non-regular, got: {error}"
            );
        }
        // Permission-only modes (no file-type bits) are regular files by
        // default, and an absent mode is too: that is what plain writers
        // produce.
        assert!(the_entry_guard("README.md", Some(0o100_644)).is_ok());
        assert!(the_entry_guard("README.md", Some(0o644)).is_ok());
        assert!(the_entry_guard("README.md", None).is_ok());
    }

    /// IEEE CRC-32 so hand-built raw ZIP fixtures are valid ZIP archives
    /// that `zip::ZipArchive` would happily open and decompress if our own
    /// Central Directory duplicate check were absent.
    fn crc32_ieee(bytes: &[u8]) -> u32 {
        let mut crc = 0xFFFF_FFFFu32;
        for &byte in bytes {
            crc ^= byte as u32;
            for _ in 0..8 {
                let mask = (crc & 1).wrapping_neg();
                crc = (crc >> 1) ^ (0xEDB8_8320 & mask);
            }
        }
        !crc
    }

    /// A raw ZIP built byte by byte (bypassing `zip::ZipWriter`'s own
    /// duplicate check) with valid CRC-32 checksums and arbitrary entries.
    fn a_raw_zip(entries: &[(&str, &[u8])]) -> Vec<u8> {
        fn record(name: &str, body: &[u8]) -> (Vec<u8>, u32, u32) {
            let crc = crc32_ieee(body);
            let size = body.len() as u32;
            let mut local = Vec::new();
            local.extend_from_slice(&0x0403_4b50u32.to_le_bytes()); // local signature
            local.extend_from_slice(&20u16.to_le_bytes()); // version needed
            local.extend_from_slice(&0u16.to_le_bytes()); // flags
            local.extend_from_slice(&0u16.to_le_bytes()); // method: stored
            local.extend_from_slice(&0u16.to_le_bytes()); // time
            local.extend_from_slice(&0u16.to_le_bytes()); // date
            local.extend_from_slice(&crc.to_le_bytes()); // crc
            local.extend_from_slice(&size.to_le_bytes());
            local.extend_from_slice(&size.to_le_bytes());
            local.extend_from_slice(&(name.len() as u16).to_le_bytes());
            local.extend_from_slice(&0u16.to_le_bytes()); // extra length
            local.extend_from_slice(name.as_bytes());
            local.extend_from_slice(body);
            (local, crc, size)
        }
        fn central(name: &str, crc: u32, size: u32, offset: u32) -> Vec<u8> {
            let mut central = Vec::new();
            central.extend_from_slice(&0x0201_4b50u32.to_le_bytes()); // central signature
            central.extend_from_slice(&20u16.to_le_bytes()); // version made by
            central.extend_from_slice(&20u16.to_le_bytes()); // version needed
            central.extend_from_slice(&0u16.to_le_bytes()); // flags
            central.extend_from_slice(&0u16.to_le_bytes()); // method
            central.extend_from_slice(&0u16.to_le_bytes()); // time
            central.extend_from_slice(&0u16.to_le_bytes()); // date
            central.extend_from_slice(&crc.to_le_bytes()); // crc
            central.extend_from_slice(&size.to_le_bytes()); // compressed
            central.extend_from_slice(&size.to_le_bytes()); // uncompressed
            central.extend_from_slice(&(name.len() as u16).to_le_bytes());
            central.extend_from_slice(&0u16.to_le_bytes()); // extra
            central.extend_from_slice(&0u16.to_le_bytes()); // comment
            central.extend_from_slice(&0u16.to_le_bytes()); // disk start
            central.extend_from_slice(&0u16.to_le_bytes()); // internal attrs
            central.extend_from_slice(&0u32.to_le_bytes()); // external attrs
            central.extend_from_slice(&offset.to_le_bytes()); // local offset
            central.extend_from_slice(name.as_bytes());
            central
        }
        let mut out = Vec::new();
        let mut central_directory = Vec::new();
        let mut offset = 0u32;
        for (name, body) in entries {
            let (local, crc, size) = record(name, body);
            out.extend_from_slice(&local);
            central_directory.extend_from_slice(&central(name, crc, size, offset));
            offset += local.len() as u32;
        }
        let central_offset = offset;
        let count = entries.len() as u16;
        out.extend_from_slice(&central_directory);
        out.extend_from_slice(&0x0605_4b50u32.to_le_bytes()); // EOCD signature
        out.extend_from_slice(&0u16.to_le_bytes()); // this disk
        out.extend_from_slice(&0u16.to_le_bytes()); // central disk
        out.extend_from_slice(&count.to_le_bytes()); // entries this disk
        out.extend_from_slice(&count.to_le_bytes()); // entries total
        out.extend_from_slice(&(central_directory.len() as u32).to_le_bytes());
        out.extend_from_slice(&central_offset.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes()); // comment length
        out
    }

    #[test]
    fn a_duplicate_entry_is_refused() {
        // Two `apm.yml` entries (or two identical SKILL.md paths): whichever
        // a downstream reader would see is nobody's promise, and `zip` 3.x
        // silently deduplicates them, so the Central Directory scan refuses
        // the archive before `ZipArchive::new` ever hides the duplicate.
        let manifest = the_manifest("acme/web-skills", "1.0.0").into_bytes();
        let shadowed = the_manifest("acme/web-skills", "9.9.9").into_bytes();
        let dup_manifest = a_raw_zip(&[
            ("apm.yml", manifest.as_slice()),
            ("apm.yml", shadowed.as_slice()),
            (".apm/skills/hello/SKILL.md", THE_SKILL_DOC.as_bytes()),
        ]);
        let error = verify_package(&dup_manifest, &the_package(), "1.0.0")
            .expect_err("a duplicated manifest is refused");
        assert_eq!(error, PackageError::DuplicateEntry("apm.yml".to_string()));

        let dup_skill = a_raw_zip(&[
            ("apm.yml", manifest.as_slice()),
            (".apm/skills/hello/SKILL.md", THE_SKILL_DOC.as_bytes()),
            (".apm/skills/hello/SKILL.md", THE_SKILL_DOC.as_bytes()),
        ]);
        let error = verify_package(&dup_skill, &the_package(), "1.0.0")
            .expect_err("a duplicated skill path is refused");
        assert_eq!(
            error,
            PackageError::DuplicateEntry(".apm/skills/hello/SKILL.md".to_string())
        );
    }

    #[test]
    fn a_drive_letter_or_a_control_byte_is_refused() {
        for path in [
            "C:/escape.yml",
            "C:evil",
            "a\u{0}b.yml",
            "tab\tseparated.yml",
        ] {
            let bytes = a_zip(&[
                (
                    "apm.yml",
                    the_manifest("acme/web-skills", "1.0.0").as_bytes(),
                    None,
                ),
                (".apm/skills/hello/SKILL.md", THE_SKILL_DOC.as_bytes(), None),
                (path, b"payload", None),
            ]);
            let error = verify_package(&bytes, &the_package(), "1.0.0")
                .expect_err("an unsafe entry is refused");
            assert!(
                matches!(error, PackageError::UnsafeEntry(_)),
                "`{path}` is refused as unsafe, got: {error}"
            );
        }
    }

    #[test]
    fn a_directory_entry_is_accepted() {
        // The directory entries `zip -r` writes are part of the layout:
        // safe paths, no bytes, no refusal.
        let mut writer = zip::ZipWriter::new(std::io::Cursor::new(Vec::new()));
        let options = zip::write::SimpleFileOptions::default()
            .compression_method(zip::CompressionMethod::Stored);
        writer
            .add_directory(".apm/skills/hello".to_string(), options)
            .expect("the directory entry");
        writer
            .start_file("apm.yml".to_string(), options)
            .expect("the manifest entry");
        writer
            .write_all(the_manifest("acme/web-skills", "1.0.0").as_bytes())
            .expect("the manifest");
        writer
            .start_file(".apm/skills/hello/SKILL.md".to_string(), options)
            .expect("the skill entry");
        writer
            .write_all(THE_SKILL_DOC.as_bytes())
            .expect("the skill");
        let bytes = writer.finish().expect("zip").into_inner();
        let verified = verify_package(&bytes, &the_package(), "1.0.0")
            .expect("a package with directory entries verifies");
        assert_eq!(verified.skills, vec!["hello".to_string()]);
    }

    #[test]
    fn a_skill_without_the_contract_is_not_published() {
        // B4: the SKILL.md is read, decoded and judged. Empty, garbage,
        // and frontmatter-less files are not skills.
        let cases: Vec<(&str, &[u8])> = vec![
            ("empty", b""),
            ("garbage", b"\x00\x01\x02 binary noise"),
            ("no frontmatter", b"# hello\n\njust a body\n"),
            (
                "frontmatter without description",
                b"---\nname: hello\n---\n\n# hello\n",
            ),
            (
                "frontmatter without name",
                b"---\ndescription: says hello\n---\n",
            ),
            ("never closes", b"---\nname: hello\ndescription: x\n"),
            ("malformed yaml", b"---\n[[[ not yaml\n---\n"),
            ("not utf-8", &[0xff, 0xfe, 0x00, 0x01]),
        ];
        for (case, body) in cases {
            let bytes = a_zip(&[
                (
                    "apm.yml",
                    the_manifest("acme/web-skills", "1.0.0").as_bytes(),
                    None,
                ),
                (".apm/skills/hello/SKILL.md", body, None),
            ]);
            let error = verify_package(&bytes, &the_package(), "1.0.0")
                .expect_err("a skill without the contract is refused");
            assert!(
                matches!(error, PackageError::InvalidSkill { .. }),
                "the case `{case}` is refused as not a skill, got: {error}"
            );
        }
        // The valid contract passes, and the unit asserts the fields.
        let bytes = a_zip(&[
            (
                "apm.yml",
                the_manifest("acme/web-skills", "1.0.0").as_bytes(),
                None,
            ),
            (".apm/skills/hello/SKILL.md", THE_SKILL_DOC.as_bytes(), None),
        ]);
        verify_package(&bytes, &the_package(), "1.0.0")
            .expect("a skill with name and description is a skill");
    }

    #[test]
    fn a_decompression_bomb_is_refused_by_measurement() {
        // A DEFLATE stream of zeros: a few compressed kilobytes that
        // expand to megabytes. The header of a forged archive would say
        // whatever its author wanted; what refuses it here is what the
        // stream actually yields, against the measured total, the
        // per-entry bound and the ratio.
        let mut writer = zip::ZipWriter::new(std::io::Cursor::new(Vec::new()));
        let options = zip::write::SimpleFileOptions::default()
            .compression_method(zip::CompressionMethod::Deflated);
        writer
            .start_file("payload.bin".to_string(), options)
            .expect("the bomb entry");
        let block = vec![0u8; 1024 * 1024];
        for _ in 0..8 {
            writer.write_all(&block).expect("the zeros");
        }
        writer
            .start_file("apm.yml".to_string(), options)
            .expect("the manifest entry");
        writer
            .write_all(the_manifest("acme/web-skills", "1.0.0").as_bytes())
            .expect("the manifest");
        writer
            .start_file(".apm/skills/hello/SKILL.md".to_string(), options)
            .expect("the skill entry");
        writer
            .write_all(THE_SKILL_DOC.as_bytes())
            .expect("the skill");
        let bytes = writer.finish().expect("zip").into_inner();
        let error = verify_package(&bytes, &the_package(), "1.0.0").expect_err("a bomb is refused");
        assert!(
            matches!(
                error,
                PackageError::DecompressionBomb | PackageError::EntryTooLarge(_)
            ),
            "the bomb is refused by measurement, got: {error}"
        );
    }

    #[test]
    fn a_manifest_that_is_not_yaml_is_not_published() {
        let bytes = a_zip(&[
            ("apm.yml", b"[[[ not yaml".as_slice(), None),
            (
                ".apm/skills/hello/SKILL.md",
                b"---\nname: hello\ndescription: says hello\n---\n\n# hello\n",
                None,
            ),
        ]);
        let error = verify_package(&bytes, &the_package(), "1.0.0")
            .expect_err("an unreadable manifest is not published");
        assert!(matches!(error, PackageError::InvalidManifest(_)));
        let bytes = a_zip(&[
            (
                "apm.yml",
                the_manifest("acme/web-skills", "1.0.0")
                    .as_bytes()
                    .iter()
                    .copied()
                    .chain(std::iter::once(b'\n'))
                    .collect::<Vec<u8>>()
                    .as_slice(),
                None,
            ),
            ("skills.txt", b"- hello", None),
        ]);
        let error = verify_package(&bytes, &the_package(), "1.0.0")
            .expect_err("an archive without the skills layout is not published");
        assert_eq!(error, PackageError::NoSkill);
    }

    #[test]
    fn the_asset_layout_names_versions_deterministically() {
        let package = the_package();
        assert_eq!(package.asset_prefix(), "packages/acme/web-skills/");
        assert_eq!(
            package.asset_path("1.0.0"),
            "packages/acme/web-skills/1.0.0.zip"
        );
        assert_eq!(
            PackageRef::the_version_of(
                "packages/acme/web-skills/1.0.0.zip",
                package.asset_prefix().as_str()
            ),
            Some("1.0.0".to_string())
        );
        assert_eq!(
            PackageRef::the_version_of(
                "packages/acme/web-skills/nested/1.0.0.zip",
                package.asset_prefix().as_str()
            ),
            None,
            "a nested file under the prefix is not a version"
        );
        assert_eq!(
            PackageRef::the_version_of(
                "packages/acme/web-skills/1.0.0.tar",
                package.asset_prefix().as_str()
            ),
            None,
            "an asset that is not a zip archive is not a version"
        );
    }

    // -----------------------------------------------------------------------
    // Adversarial second-round regression proofs:
    // 5 ZIP Central Directory / EOCD / ZIP64 / Local-vs-CD bypass vectors,
    // M5 symlink-mode / payload / double-slash dir entries, C1 controls,
    // case & trailing-space collisions, CP437 flag divergence, and B4 YAML
    // alias amplification bombs + block-scalar indented `---`.
    // -----------------------------------------------------------------------

    fn raw_local_record(name: &[u8], body: &[u8], flags: u16) -> (Vec<u8>, u32, u32) {
        let crc = crc32_ieee(body);
        let size = body.len() as u32;
        let mut local = Vec::new();
        local.extend_from_slice(&0x0403_4b50u32.to_le_bytes());
        local.extend_from_slice(&20u16.to_le_bytes());
        local.extend_from_slice(&flags.to_le_bytes());
        local.extend_from_slice(&0u16.to_le_bytes()); // stored
        local.extend_from_slice(&0u16.to_le_bytes());
        local.extend_from_slice(&0u16.to_le_bytes());
        local.extend_from_slice(&crc.to_le_bytes());
        local.extend_from_slice(&size.to_le_bytes());
        local.extend_from_slice(&size.to_le_bytes());
        local.extend_from_slice(&(name.len() as u16).to_le_bytes());
        local.extend_from_slice(&0u16.to_le_bytes()); // extra len
        local.extend_from_slice(name);
        local.extend_from_slice(body);
        (local, crc, size)
    }

    #[allow(clippy::too_many_arguments)]
    fn raw_central_record(
        name: &[u8],
        crc: u32,
        size: u32,
        offset: u32,
        flags: u16,
        unix_mode: u32,
        extra: &[u8],
    ) -> Vec<u8> {
        let mut cd = Vec::new();
        cd.extend_from_slice(&0x0201_4b50u32.to_le_bytes());
        cd.extend_from_slice(&((3u16 << 8) | 20u16).to_le_bytes()); // made by Unix
        cd.extend_from_slice(&20u16.to_le_bytes());
        cd.extend_from_slice(&flags.to_le_bytes());
        cd.extend_from_slice(&0u16.to_le_bytes()); // stored
        cd.extend_from_slice(&0u16.to_le_bytes());
        cd.extend_from_slice(&0u16.to_le_bytes());
        cd.extend_from_slice(&crc.to_le_bytes());
        cd.extend_from_slice(&size.to_le_bytes());
        cd.extend_from_slice(&size.to_le_bytes());
        cd.extend_from_slice(&(name.len() as u16).to_le_bytes());
        cd.extend_from_slice(&(extra.len() as u16).to_le_bytes());
        cd.extend_from_slice(&0u16.to_le_bytes()); // comment len
        cd.extend_from_slice(&0u16.to_le_bytes()); // disk start
        cd.extend_from_slice(&0u16.to_le_bytes()); // internal attrs
        cd.extend_from_slice(&(unix_mode << 16).to_le_bytes()); // external attrs (Unix mode)
        cd.extend_from_slice(&offset.to_le_bytes());
        cd.extend_from_slice(name);
        cd.extend_from_slice(extra);
        cd
    }

    fn raw_eocd(
        disk_num: u16,
        cd_disk: u16,
        entries_disk: u16,
        entries_total: u16,
        cd_size: u32,
        cd_offset: u32,
        comment: &[u8],
    ) -> Vec<u8> {
        let mut eocd = Vec::new();
        eocd.extend_from_slice(&0x0605_4b50u32.to_le_bytes());
        eocd.extend_from_slice(&disk_num.to_le_bytes());
        eocd.extend_from_slice(&cd_disk.to_le_bytes());
        eocd.extend_from_slice(&entries_disk.to_le_bytes());
        eocd.extend_from_slice(&entries_total.to_le_bytes());
        eocd.extend_from_slice(&cd_size.to_le_bytes());
        eocd.extend_from_slice(&cd_offset.to_le_bytes());
        eocd.extend_from_slice(&(comment.len() as u16).to_le_bytes());
        eocd.extend_from_slice(comment);
        eocd
    }

    #[test]
    fn b2_vector1_hidden_entry_past_cd_entries_inside_cd_size_is_refused() {
        // Vector 1: EOCD claims 2 entries (`entries_disk = entries_total = 2`),
        // but `cd_size` covers 3 CD records (hiding `../evil.sh` past entry 2).
        let manifest = the_manifest("acme/web-skills", "1.0.0").into_bytes();
        let mut out = Vec::new();
        let mut cd = Vec::new();
        for (name, body) in [
            (b"apm.yml".as_slice(), manifest.as_slice()),
            (
                b".apm/skills/hello/SKILL.md".as_slice(),
                THE_SKILL_DOC.as_bytes(),
            ),
            (b"../evil.sh".as_slice(), b"#!/bin/sh\nid\n".as_slice()),
        ] {
            let offset = out.len() as u32;
            let (local, crc, size) = raw_local_record(name, body, 0);
            out.extend_from_slice(&local);
            cd.extend_from_slice(&raw_central_record(
                name,
                crc,
                size,
                offset,
                0,
                0o100_644,
                &[],
            ));
        }
        let cd_offset = out.len() as u32;
        out.extend_from_slice(&cd);
        // Lie: claim only 2 entries while `cd_size` spans all 3.
        out.extend_from_slice(&raw_eocd(0, 0, 2, 2, cd.len() as u32, cd_offset, &[]));

        let error = verify_package(&out, &the_package(), "1.0.0")
            .expect_err("hidden entry past cd_entries inside cd_size must be refused");
        assert_eq!(error, PackageError::NotAZip);
    }

    #[test]
    fn b2_vector2_entries_disk_exceeds_entries_total_is_refused() {
        // Vector 2: `entries_on_this_disk = 3`, `entries_total = 2`, with a
        // 3rd duplicate `apm.yml` so `zip` 3.0 would read 3 and overwrite the
        // first `apm.yml` in its IndexMap.
        let manifest = the_manifest("acme/web-skills", "1.0.0").into_bytes();
        let malicious = the_manifest("acme/web-skills", "9.9.9").into_bytes();
        let mut out = Vec::new();
        let mut cd = Vec::new();
        for (name, body) in [
            (b"apm.yml".as_slice(), manifest.as_slice()),
            (
                b".apm/skills/hello/SKILL.md".as_slice(),
                THE_SKILL_DOC.as_bytes(),
            ),
            (b"apm.yml".as_slice(), malicious.as_slice()),
        ] {
            let offset = out.len() as u32;
            let (local, crc, size) = raw_local_record(name, body, 0);
            out.extend_from_slice(&local);
            cd.extend_from_slice(&raw_central_record(
                name,
                crc,
                size,
                offset,
                0,
                0o100_644,
                &[],
            ));
        }
        let cd_offset = out.len() as u32;
        out.extend_from_slice(&cd);
        out.extend_from_slice(&raw_eocd(0, 0, 3, 2, cd.len() as u32, cd_offset, &[]));

        let error = verify_package(&out, &the_package(), "1.0.0")
            .expect_err("entries_disk != entries_total must be refused");
        assert_eq!(error, PackageError::NotAZip);
    }

    #[test]
    fn b2_vector3_zip64_cd_size_sentinel_split_is_refused() {
        // Vector 3: EOCD sets `cd_size = 0xFFFF_FFFF` (triggering a naive
        // ZIP64 parser to read a clean ZIP64 CD) while keeping `entries = 3`
        // and `cd_offset` non-sentinel so `zip` 3.0's `may_be_zip64()` stays
        // false and reads the ZIP32 CD carrying a duplicate `apm.yml`.
        let manifest = the_manifest("acme/web-skills", "1.0.0").into_bytes();
        let evil = the_manifest("acme/web-skills", "9.9.9").into_bytes();
        let mut out = Vec::new();
        let (l1, crc1, sz1) = raw_local_record(b"apm.yml", &manifest, 0);
        let off1 = out.len() as u32;
        out.extend_from_slice(&l1);
        let (l2, crc2, sz2) =
            raw_local_record(b".apm/skills/hello/SKILL.md", THE_SKILL_DOC.as_bytes(), 0);
        let off2 = out.len() as u32;
        out.extend_from_slice(&l2);
        let (l3, crc3, sz3) = raw_local_record(b"apm.yml", &evil, 0);
        let off3 = out.len() as u32;
        out.extend_from_slice(&l3);

        // Dirty ZIP32 CD (with duplicate `apm.yml`)
        let zip32_cd_offset = out.len() as u32;
        let mut dirty_cd = Vec::new();
        dirty_cd.extend_from_slice(&raw_central_record(
            b"apm.yml",
            crc1,
            sz1,
            off1,
            0,
            0o100_644,
            &[],
        ));
        dirty_cd.extend_from_slice(&raw_central_record(
            b".apm/skills/hello/SKILL.md",
            crc2,
            sz2,
            off2,
            0,
            0o100_644,
            &[],
        ));
        dirty_cd.extend_from_slice(&raw_central_record(
            b"apm.yml",
            crc3,
            sz3,
            off3,
            0,
            0o100_644,
            &[],
        ));
        out.extend_from_slice(&dirty_cd);

        // Clean ZIP64 CD (only 2 entries)
        let zip64_cd_offset = out.len() as u64;
        let mut clean_cd = Vec::new();
        clean_cd.extend_from_slice(&raw_central_record(
            b"apm.yml",
            crc1,
            sz1,
            off1,
            0,
            0o100_644,
            &[],
        ));
        clean_cd.extend_from_slice(&raw_central_record(
            b".apm/skills/hello/SKILL.md",
            crc2,
            sz2,
            off2,
            0,
            0o100_644,
            &[],
        ));
        out.extend_from_slice(&clean_cd);

        // ZIP64 EOCD pointing to the clean CD
        let z64_eocd_offset = out.len() as u64;
        out.extend_from_slice(&0x0606_4b50u32.to_le_bytes());
        out.extend_from_slice(&44u64.to_le_bytes());
        out.extend_from_slice(&45u16.to_le_bytes());
        out.extend_from_slice(&45u16.to_le_bytes());
        out.extend_from_slice(&0u32.to_le_bytes());
        out.extend_from_slice(&0u32.to_le_bytes());
        out.extend_from_slice(&2u64.to_le_bytes());
        out.extend_from_slice(&2u64.to_le_bytes());
        out.extend_from_slice(&(clean_cd.len() as u64).to_le_bytes());
        out.extend_from_slice(&zip64_cd_offset.to_le_bytes());

        // ZIP64 EOCD Locator
        out.extend_from_slice(&0x0706_4b50u32.to_le_bytes());
        out.extend_from_slice(&0u32.to_le_bytes());
        out.extend_from_slice(&z64_eocd_offset.to_le_bytes());
        out.extend_from_slice(&1u32.to_le_bytes());

        // ZIP32 EOCD: `cd_size = 0xFFFF_FFFF` ONLY (not entries or cd_offset)
        out.extend_from_slice(&raw_eocd(0, 0, 3, 3, 0xFFFF_FFFF, zip32_cd_offset, &[]));

        let error = verify_package(&out, &the_package(), "1.0.0")
            .expect_err("ZIP64 cd_size-only sentinel split must be refused");
        assert_eq!(error, PackageError::NotAZip);
    }

    #[test]
    fn b2_vector4_multi_disk_trailing_eocd_backtrack_is_refused() {
        // Vector 4: an earlier EOCD points to a CD with a duplicate `apm.yml`;
        // a second EOCD appended at the tail has `cd_disk = 1` pointing to a
        // clean CD, causing `zip` 3.0 to reject the multi-disk EOCD and
        // backtrack to the earlier duplicate EOCD.
        let manifest = the_manifest("acme/web-skills", "1.0.0").into_bytes();
        let evil = the_manifest("acme/web-skills", "9.9.9").into_bytes();
        let mut out = Vec::new();
        let (l1, crc1, sz1) = raw_local_record(b"apm.yml", &manifest, 0);
        let off1 = out.len() as u32;
        out.extend_from_slice(&l1);
        let (l2, crc2, sz2) =
            raw_local_record(b".apm/skills/hello/SKILL.md", THE_SKILL_DOC.as_bytes(), 0);
        let off2 = out.len() as u32;
        out.extend_from_slice(&l2);
        let (l3, crc3, sz3) = raw_local_record(b"apm.yml", &evil, 0);
        let off3 = out.len() as u32;
        out.extend_from_slice(&l3);

        let dirty_cd_offset = out.len() as u32;
        let mut dirty_cd = Vec::new();
        dirty_cd.extend_from_slice(&raw_central_record(
            b"apm.yml",
            crc1,
            sz1,
            off1,
            0,
            0o100_644,
            &[],
        ));
        dirty_cd.extend_from_slice(&raw_central_record(
            b".apm/skills/hello/SKILL.md",
            crc2,
            sz2,
            off2,
            0,
            0o100_644,
            &[],
        ));
        dirty_cd.extend_from_slice(&raw_central_record(
            b"apm.yml",
            crc3,
            sz3,
            off3,
            0,
            0o100_644,
            &[],
        ));
        out.extend_from_slice(&dirty_cd);

        let clean_cd_offset = out.len() as u32;
        let mut clean_cd = Vec::new();
        clean_cd.extend_from_slice(&raw_central_record(
            b"apm.yml",
            crc1,
            sz1,
            off1,
            0,
            0o100_644,
            &[],
        ));
        clean_cd.extend_from_slice(&raw_central_record(
            b".apm/skills/hello/SKILL.md",
            crc2,
            sz2,
            off2,
            0,
            0o100_644,
            &[],
        ));

        let trailing_eocd = raw_eocd(0, 1, 2, 2, clean_cd.len() as u32, clean_cd_offset, &[]);
        // Earlier EOCD swallows `clean_cd + trailing_eocd` inside its comment
        let mut comment = Vec::new();
        comment.extend_from_slice(&clean_cd);
        comment.extend_from_slice(&trailing_eocd);
        out.extend_from_slice(&raw_eocd(
            0,
            0,
            3,
            3,
            dirty_cd.len() as u32,
            dirty_cd_offset,
            &comment,
        ));

        let error = verify_package(&out, &the_package(), "1.0.0")
            .expect_err("multi-disk trailing EOCD backtrack must be refused");
        assert_eq!(error, PackageError::NotAZip);
    }

    #[test]
    fn b2_vector5_zip64_local_offset_with_mismatched_local_name_is_refused() {
        // Vector 5: CD entry sets `local_offset = 0xFFFF_FFFF` and places the
        // real offset in the `0x0001` ZIP64 extra field, while the Local File
        // Header says `../evil.sh` and the CD says `README.md`.
        let manifest = the_manifest("acme/web-skills", "1.0.0").into_bytes();
        let mut out = Vec::new();
        let (l1, crc1, sz1) = raw_local_record(b"apm.yml", &manifest, 0);
        let off1 = out.len() as u32;
        out.extend_from_slice(&l1);
        let (l2, crc2, sz2) =
            raw_local_record(b".apm/skills/hello/SKILL.md", THE_SKILL_DOC.as_bytes(), 0);
        let off2 = out.len() as u32;
        out.extend_from_slice(&l2);
        // Local header carries traversal name `../evil.sh`!
        let (l3, crc3, sz3) = raw_local_record(b"../evil.sh", b"#!/bin/sh\n", 0);
        let off3 = out.len() as u64;
        out.extend_from_slice(&l3);

        // ZIP64 `0x0001` extra field carrying the 64-bit relative offset `off3`.
        let mut z64_extra = Vec::new();
        z64_extra.extend_from_slice(&0x0001u16.to_le_bytes());
        z64_extra.extend_from_slice(&8u16.to_le_bytes());
        z64_extra.extend_from_slice(&off3.to_le_bytes());

        let cd_offset = out.len() as u32;
        let mut cd = Vec::new();
        cd.extend_from_slice(&raw_central_record(
            b"apm.yml",
            crc1,
            sz1,
            off1,
            0,
            0o100_644,
            &[],
        ));
        cd.extend_from_slice(&raw_central_record(
            b".apm/skills/hello/SKILL.md",
            crc2,
            sz2,
            off2,
            0,
            0o100_644,
            &[],
        ));
        // CD pretends the entry is `README.md` with sentinel local_offset `0xFFFF_FFFF`.
        cd.extend_from_slice(&raw_central_record(
            b"README.md",
            crc3,
            sz3,
            0xFFFF_FFFF,
            0,
            0o100_644,
            &z64_extra,
        ));
        out.extend_from_slice(&cd);
        out.extend_from_slice(&raw_eocd(0, 0, 3, 3, cd.len() as u32, cd_offset, &[]));

        let error = verify_package(&out, &the_package(), "1.0.0")
            .expect_err("ZIP64 local_offset with mismatched local header name must be refused");
        assert_eq!(error, PackageError::NotAZip);
    }

    #[test]
    fn m5_dir_entry_with_symlink_mode_or_payload_or_double_slash_is_refused() {
        let manifest = the_manifest("acme/web-skills", "1.0.0").into_bytes();

        // 1. Directory entry (`evil/`) with Unix mode `0o120_777` (SYMLINK)
        //    carrying payload `/etc/passwd`.
        let mut out = Vec::new();
        let mut cd = Vec::new();
        for (name, body, mode) in [
            (b"apm.yml".as_slice(), manifest.as_slice(), 0o100_644u32),
            (
                b".apm/skills/hello/SKILL.md".as_slice(),
                THE_SKILL_DOC.as_bytes(),
                0o100_644,
            ),
            (b"evil/".as_slice(), b"/etc/passwd".as_slice(), 0o120_777),
        ] {
            let offset = out.len() as u32;
            let (local, crc, size) = raw_local_record(name, body, 0);
            out.extend_from_slice(&local);
            cd.extend_from_slice(&raw_central_record(name, crc, size, offset, 0, mode, &[]));
        }
        let cd_offset = out.len() as u32;
        out.extend_from_slice(&cd);
        out.extend_from_slice(&raw_eocd(0, 0, 3, 3, cd.len() as u32, cd_offset, &[]));
        let err = verify_package(&out, &the_package(), "1.0.0")
            .expect_err("dir entry with symlink mode must be refused");
        assert!(matches!(err, PackageError::NotRegularFile(_)), "got: {err}");

        // 2. Directory entry (`escape//`) with double trailing slash.
        let mut out2 = Vec::new();
        let mut cd2 = Vec::new();
        for (name, body, mode) in [
            (b"apm.yml".as_slice(), manifest.as_slice(), 0o100_644u32),
            (
                b".apm/skills/hello/SKILL.md".as_slice(),
                THE_SKILL_DOC.as_bytes(),
                0o100_644,
            ),
            (b"escape//".as_slice(), b"".as_slice(), 0o040_755),
        ] {
            let offset = out2.len() as u32;
            let (local, crc, size) = raw_local_record(name, body, 0);
            out2.extend_from_slice(&local);
            cd2.extend_from_slice(&raw_central_record(name, crc, size, offset, 0, mode, &[]));
        }
        let cd_offset2 = out2.len() as u32;
        out2.extend_from_slice(&cd2);
        out2.extend_from_slice(&raw_eocd(0, 0, 3, 3, cd2.len() as u32, cd_offset2, &[]));
        let err2 = verify_package(&out2, &the_package(), "1.0.0")
            .expect_err("double-slash directory entry must be refused");
        assert!(matches!(err2, PackageError::UnsafeEntry(_)), "got: {err2}");

        // 3. Directory entry (`dir/`) with valid `0o040_755` mode but non-zero payload.
        let mut out3 = Vec::new();
        let mut cd3 = Vec::new();
        for (name, body, mode) in [
            (b"apm.yml".as_slice(), manifest.as_slice(), 0o100_644u32),
            (
                b".apm/skills/hello/SKILL.md".as_slice(),
                THE_SKILL_DOC.as_bytes(),
                0o100_644,
            ),
            (b"dir/".as_slice(), b"hidden-payload".as_slice(), 0o040_755),
        ] {
            let offset = out3.len() as u32;
            let (local, crc, size) = raw_local_record(name, body, 0);
            out3.extend_from_slice(&local);
            cd3.extend_from_slice(&raw_central_record(name, crc, size, offset, 0, mode, &[]));
        }
        let cd_offset3 = out3.len() as u32;
        out3.extend_from_slice(&cd3);
        out3.extend_from_slice(&raw_eocd(0, 0, 3, 3, cd3.len() as u32, cd_offset3, &[]));
        let err3 = verify_package(&out3, &the_package(), "1.0.0")
            .expect_err("directory entry carrying payload bytes must be refused");
        assert!(
            matches!(err3, PackageError::NotRegularFile(_)),
            "got: {err3}"
        );
    }

    #[test]
    fn c1_controls_case_and_trailing_space_collisions_and_cp437_are_refused() {
        let manifest = the_manifest("acme/web-skills", "1.0.0");

        // C1 Unicode control chars (NEL U+0085, CSI U+009B).
        for path in ["a\u{0085}b.txt", "a\u{009b}b.txt"] {
            let bytes = a_zip(&[
                ("apm.yml", manifest.as_bytes(), None),
                (".apm/skills/hello/SKILL.md", THE_SKILL_DOC.as_bytes(), None),
                (path, b"payload", None),
            ]);
            let err = verify_package(&bytes, &the_package(), "1.0.0")
                .expect_err("C1 control char must be refused");
            assert!(matches!(err, PackageError::UnsafeEntry(_)), "got: {err}");
        }

        // Case-insensitive collision (`apm.yml` vs `APM.YML`).
        let case_dup = a_zip(&[
            ("apm.yml", manifest.as_bytes(), None),
            ("APM.YML", manifest.as_bytes(), None),
            (".apm/skills/hello/SKILL.md", THE_SKILL_DOC.as_bytes(), None),
        ]);
        let err = verify_package(&case_dup, &the_package(), "1.0.0")
            .expect_err("case-insensitive duplicate must be refused");
        assert!(matches!(err, PackageError::DuplicateEntry(_)), "got: {err}");

        // Windows trailing-space collision (`apm.yml` vs `apm.yml `).
        let space_dup = a_zip(&[
            ("apm.yml", manifest.as_bytes(), None),
            ("apm.yml ", manifest.as_bytes(), None),
            (".apm/skills/hello/SKILL.md", THE_SKILL_DOC.as_bytes(), None),
        ]);
        let err = verify_package(&space_dup, &the_package(), "1.0.0")
            .expect_err("trailing-space duplicate must be refused");
        assert!(matches!(err, PackageError::DuplicateEntry(_)), "got: {err}");

        // Non-ASCII entry name WITHOUT UTF-8 bit 11 (`0x0800`) flag (CP437 divergence).
        let mut out = Vec::new();
        let mut cd = Vec::new();
        for (name, body) in [
            (b"apm.yml".as_slice(), manifest.as_bytes()),
            (
                b".apm/skills/hello/SKILL.md".as_slice(),
                THE_SKILL_DOC.as_bytes(),
            ),
            ("café.txt".as_bytes(), b"hi".as_slice()),
        ] {
            let offset = out.len() as u32;
            let (local, crc, size) = raw_local_record(name, body, 0); // bit 11 NOT set
            out.extend_from_slice(&local);
            cd.extend_from_slice(&raw_central_record(
                name,
                crc,
                size,
                offset,
                0,
                0o100_644,
                &[],
            ));
        }
        let cd_offset = out.len() as u32;
        out.extend_from_slice(&cd);
        out.extend_from_slice(&raw_eocd(0, 0, 3, 3, cd.len() as u32, cd_offset, &[]));
        let err = verify_package(&out, &the_package(), "1.0.0")
            .expect_err("non-ASCII name without UTF-8 flag must be refused");
        assert_eq!(err, PackageError::NotAZip);
    }

    #[test]
    fn b4_yaml_alias_amplification_bomb_is_refused_in_bounded_time() {
        // Replicates the reviewer's ~492-byte YAML alias amplification bomb:
        // a 50 KiB anchored scalar or exponential alias chain referenced many
        // times inside an unknown field in `apm.yml` and `SKILL.md`.
        let bomb_manifest = concat!(
            "name: acme/web-skills\n",
            "version: 1.0.0\n",
            "a: &a [x,x,x,x,x,x,x,x,x,x]\n",
            "b: &b [*a,*a,*a,*a,*a,*a,*a,*a,*a,*a]\n",
            "c: &c [*b,*b,*b,*b,*b,*b,*b,*b,*b,*b]\n",
            "d: &d [*c,*c,*c,*c,*c,*c,*c,*c,*c,*c]\n",
            "e: &e [*d,*d,*d,*d,*d,*d,*d,*d,*d,*d]\n",
            "f: [*e,*e,*e,*e,*e,*e,*e,*e,*e,*e]\n",
        );
        let zip_manifest_bomb = a_zip(&[
            ("apm.yml", bomb_manifest.as_bytes(), None),
            (".apm/skills/hello/SKILL.md", THE_SKILL_DOC.as_bytes(), None),
        ]);
        let start = std::time::Instant::now();
        let err = verify_package(&zip_manifest_bomb, &the_package(), "1.0.0")
            .expect_err("YAML alias bomb in apm.yml must be refused");
        assert!(
            start.elapsed() < std::time::Duration::from_millis(200),
            "YAML bomb rejection must be bounded in time, took {:?}",
            start.elapsed()
        );
        assert!(
            matches!(err, PackageError::InvalidManifest(_)),
            "got: {err}"
        );

        let bomb_skill = "---\n\
            name: hello\n\
            description: says hello\n\
            a: &a [x,x,x,x,x,x,x,x,x,x]\n\
            b: &b [*a,*a,*a,*a,*a,*a,*a,*a,*a,*a]\n\
            c: &c [*b,*b,*b,*b,*b,*b,*b,*b,*b,*b]\n\
            d: &d [*c,*c,*c,*c,*c,*c,*c,*c,*c,*c]\n\
            e: [*d,*d,*d,*d,*d,*d,*d,*d,*d,*d]\n\
            ---\n# hello\n";
        let zip_skill_bomb = a_zip(&[
            (
                "apm.yml",
                the_manifest("acme/web-skills", "1.0.0").as_bytes(),
                None,
            ),
            (".apm/skills/hello/SKILL.md", bomb_skill.as_bytes(), None),
        ]);
        let start = std::time::Instant::now();
        let err = verify_package(&zip_skill_bomb, &the_package(), "1.0.0")
            .expect_err("YAML alias bomb in SKILL.md must be refused");
        assert!(
            start.elapsed() < std::time::Duration::from_millis(200),
            "SKILL.md YAML bomb rejection must be bounded in time, took {:?}",
            start.elapsed()
        );
        assert!(
            matches!(err, PackageError::InvalidSkill { .. }),
            "got: {err}"
        );

        // Reviewer's exact ~492-byte Deflated ZIP bomb: a 40 KiB anchored
        // scalar referenced 2,000 times (~80 MiB under `serde_yaml::Value`,
        // while uncompressed YAML is ~46 KiB < 100 KiB ratio floor so the
        // YAML guard — not the ZIP ratio check — is what must refuse it).
        let big_anchor = format!(
            "name: acme/web-skills\nversion: 1.0.0\na: &a \"{}\"\nb: [{}]\n",
            "A".repeat(40 * 1024),
            std::iter::repeat_n("*a", 2_000)
                .collect::<Vec<_>>()
                .join(",")
        );
        let mut writer = zip::ZipWriter::new(std::io::Cursor::new(Vec::new()));
        let options = zip::write::SimpleFileOptions::default()
            .compression_method(zip::CompressionMethod::Deflated);
        writer
            .start_file("apm.yml".to_string(), options)
            .expect("entry");
        writer.write_all(big_anchor.as_bytes()).expect("body");
        writer
            .start_file(".apm/skills/hello/SKILL.md".to_string(), options)
            .expect("entry");
        writer.write_all(THE_SKILL_DOC.as_bytes()).expect("body");
        let deflated_bomb = writer.finish().expect("zip").into_inner();
        let start = std::time::Instant::now();
        let err = verify_package(&deflated_bomb, &the_package(), "1.0.0")
            .expect_err("Deflated anchor-amplification bomb must be refused");
        assert!(
            start.elapsed() < std::time::Duration::from_millis(200),
            "Deflated anchor bomb rejection must be fast, took {:?}",
            start.elapsed()
        );
        assert!(
            matches!(err, PackageError::InvalidManifest(_)),
            "must be refused specifically by the YAML anchor/alias guard, got: {err}"
        );
    }

    #[test]
    fn b4_skill_block_scalar_with_indented_dashes_and_prose_symbols_is_accepted() {
        let skill = concat!(
            "---\n",
            "name: hello\n",
            "description: |\n",
            "  Build & deploy *all* skills.\n",
            "  ---\n",
            "  Still inside the block scalar.\n",
            "---\n\n",
            "# hello\n",
        );
        let bytes = a_zip(&[
            (
                "apm.yml",
                the_manifest("acme/web-skills", "1.0.0").as_bytes(),
                None,
            ),
            (".apm/skills/hello/SKILL.md", skill.as_bytes(), None),
        ]);
        verify_package(&bytes, &the_package(), "1.0.0")
            .expect("indented `---` and `&`/`*` inside block scalar must pass");
    }

    #[test]
    fn b4_manifest_and_skill_length_and_control_char_caps_are_enforced() {
        let manifest = the_manifest("acme/web-skills", "1.0.0");

        // Oversized skill name (> 256 bytes)
        let long_name = format!(
            "---\nname: {}\ndescription: ok\n---\n",
            "a".repeat(MAX_NAME_BYTES + 1)
        );
        let bytes = a_zip(&[
            ("apm.yml", manifest.as_bytes(), None),
            (".apm/skills/hello/SKILL.md", long_name.as_bytes(), None),
        ]);
        assert!(matches!(
            verify_package(&bytes, &the_package(), "1.0.0"),
            Err(PackageError::InvalidSkill { .. })
        ));

        // Oversized skill description (> 2048 bytes)
        let long_desc = format!(
            "---\nname: hello\ndescription: {}\n---\n",
            "d".repeat(MAX_DESCRIPTION_BYTES + 1)
        );
        let bytes = a_zip(&[
            ("apm.yml", manifest.as_bytes(), None),
            (".apm/skills/hello/SKILL.md", long_desc.as_bytes(), None),
        ]);
        assert!(matches!(
            verify_package(&bytes, &the_package(), "1.0.0"),
            Err(PackageError::InvalidSkill { .. })
        ));

        // Control chars in skill name or description (ANSI ESC / C1 NEL)
        for bad_skill in [
            "---\nname: \"hello\\x1b[31m\"\ndescription: ok\n---\n",
            "---\nname: hello\ndescription: \"ok\\x1b[31m\"\n---\n",
            "---\nname: hello\ndescription: \"ok\\u0085\"\n---\n",
        ] {
            let bytes = a_zip(&[
                ("apm.yml", manifest.as_bytes(), None),
                (".apm/skills/hello/SKILL.md", bad_skill.as_bytes(), None),
            ]);
            assert!(
                matches!(
                    verify_package(&bytes, &the_package(), "1.0.0"),
                    Err(PackageError::InvalidSkill { .. })
                ),
                "control char in `{bad_skill}` must be refused"
            );
        }
    }

    // -----------------------------------------------------------------------
    // Third-round adversarial proofs (MANDATE 1, MANDATE 2, MANDATE 3):
    // -----------------------------------------------------------------------

    #[allow(clippy::too_many_arguments)]
    fn raw_central_record_with_system(
        name: &[u8],
        crc: u32,
        size: u32,
        offset: u32,
        flags: u16,
        create_system: u8,
        external_high16: u16,
        extra: &[u8],
    ) -> Vec<u8> {
        let mut cd = Vec::new();
        cd.extend_from_slice(&0x0201_4b50u32.to_le_bytes());
        cd.extend_from_slice(&(((create_system as u16) << 8) | 20u16).to_le_bytes());
        cd.extend_from_slice(&20u16.to_le_bytes());
        cd.extend_from_slice(&flags.to_le_bytes());
        cd.extend_from_slice(&0u16.to_le_bytes());
        cd.extend_from_slice(&0u16.to_le_bytes());
        cd.extend_from_slice(&0u16.to_le_bytes());
        cd.extend_from_slice(&crc.to_le_bytes());
        cd.extend_from_slice(&size.to_le_bytes());
        cd.extend_from_slice(&size.to_le_bytes());
        cd.extend_from_slice(&(name.len() as u16).to_le_bytes());
        cd.extend_from_slice(&(extra.len() as u16).to_le_bytes());
        cd.extend_from_slice(&0u16.to_le_bytes());
        cd.extend_from_slice(&0u16.to_le_bytes());
        cd.extend_from_slice(&0u16.to_le_bytes());
        cd.extend_from_slice(&((external_high16 as u32) << 16).to_le_bytes());
        cd.extend_from_slice(&offset.to_le_bytes());
        cd.extend_from_slice(name);
        cd.extend_from_slice(extra);
        cd
    }

    fn raw_zip64_eocd(
        version_made_by: u16,
        version_needed: u16,
        entries: u64,
        cd_size: u64,
        cd_offset: u64,
    ) -> Vec<u8> {
        let mut z64 = Vec::new();
        z64.extend_from_slice(&0x0606_4b50u32.to_le_bytes());
        z64.extend_from_slice(&44u64.to_le_bytes());
        z64.extend_from_slice(&version_made_by.to_le_bytes());
        z64.extend_from_slice(&version_needed.to_le_bytes());
        z64.extend_from_slice(&0u32.to_le_bytes());
        z64.extend_from_slice(&0u32.to_le_bytes());
        z64.extend_from_slice(&entries.to_le_bytes());
        z64.extend_from_slice(&entries.to_le_bytes());
        z64.extend_from_slice(&cd_size.to_le_bytes());
        z64.extend_from_slice(&cd_offset.to_le_bytes());
        z64
    }

    fn raw_zip64_locator(z64_eocd_offset: u64) -> Vec<u8> {
        let mut loc = Vec::new();
        loc.extend_from_slice(&0x0706_4b50u32.to_le_bytes());
        loc.extend_from_slice(&0u32.to_le_bytes());
        loc.extend_from_slice(&z64_eocd_offset.to_le_bytes());
        loc.extend_from_slice(&1u32.to_le_bytes());
        loc
    }

    #[test]
    fn mandate1_eocd64_version_backtrack_without_garbage_is_refused() {
        let manifest = the_manifest("acme/web-skills", "1.0.0").into_bytes();

        // Case A: EOCD64 with `version_needed (50) > version_made_by (45)`
        // causing `zip` 3.0 to backtrack to an earlier EOCD carrying a
        // malicious `../evil.sh` entry.
        let mut out = Vec::new();
        let (l1, crc1, sz1) = raw_local_record(b"apm.yml", &manifest, 0);
        let off1 = out.len() as u32;
        out.extend_from_slice(&l1);
        let (l2, crc2, sz2) =
            raw_local_record(b".apm/skills/hello/SKILL.md", THE_SKILL_DOC.as_bytes(), 0);
        let off2 = out.len() as u32;
        out.extend_from_slice(&l2);
        let (l3, crc3, sz3) = raw_local_record(b"../evil.sh", b"id\n", 0);
        let off3 = out.len() as u32;
        out.extend_from_slice(&l3);

        // Earlier malicious CD + earlier EOCD1
        let dirty_cd_off = out.len() as u32;
        let mut dirty_cd = Vec::new();
        dirty_cd.extend_from_slice(&raw_central_record(
            b"apm.yml",
            crc1,
            sz1,
            off1,
            0,
            0o100_644,
            &[],
        ));
        dirty_cd.extend_from_slice(&raw_central_record(
            b".apm/skills/hello/SKILL.md",
            crc2,
            sz2,
            off2,
            0,
            0o100_644,
            &[],
        ));
        dirty_cd.extend_from_slice(&raw_central_record(
            b"../evil.sh",
            crc3,
            sz3,
            off3,
            0,
            0o100_644,
            &[],
        ));
        out.extend_from_slice(&dirty_cd);
        out.extend_from_slice(&raw_eocd(
            0,
            0,
            3,
            3,
            dirty_cd.len() as u32,
            dirty_cd_off,
            &[],
        ));

        // Clean CD + ZIP64 EOCD with version_needed > version_made_by + EOCD2
        let clean_cd_off = out.len() as u64;
        let mut clean_cd = Vec::new();
        clean_cd.extend_from_slice(&raw_central_record(
            b"apm.yml",
            crc1,
            sz1,
            off1,
            0,
            0o100_644,
            &[],
        ));
        clean_cd.extend_from_slice(&raw_central_record(
            b".apm/skills/hello/SKILL.md",
            crc2,
            sz2,
            off2,
            0,
            0o100_644,
            &[],
        ));
        out.extend_from_slice(&clean_cd);
        let z64_off = out.len() as u64;
        out.extend_from_slice(&raw_zip64_eocd(
            45,
            50,
            2,
            clean_cd.len() as u64,
            clean_cd_off,
        ));
        out.extend_from_slice(&raw_zip64_locator(z64_off));
        out.extend_from_slice(&raw_eocd(
            0,
            0,
            0xFFFF,
            0xFFFF,
            clean_cd.len() as u32,
            0xFFFF_FFFF,
            &[],
        ));

        assert_eq!(
            verify_package(&out, &the_package(), "1.0.0").expect_err("backtrack must be refused"),
            PackageError::NotAZip
        );

        // Case B: Single EOCD (no earlier PK\x05\x06) with EOCD64
        // `version_needed (50) > version_made_by (45)` is STILL refused directly.
        let mut single = Vec::new();
        let (s1, sc1, ssz1) = raw_local_record(b"apm.yml", &manifest, 0);
        let soff1 = single.len() as u32;
        single.extend_from_slice(&s1);
        let (s2, sc2, ssz2) =
            raw_local_record(b".apm/skills/hello/SKILL.md", THE_SKILL_DOC.as_bytes(), 0);
        let soff2 = single.len() as u32;
        single.extend_from_slice(&s2);
        let scd_off = single.len() as u64;
        let mut scd = Vec::new();
        scd.extend_from_slice(&raw_central_record(
            b"apm.yml",
            sc1,
            ssz1,
            soff1,
            0,
            0o100_644,
            &[],
        ));
        scd.extend_from_slice(&raw_central_record(
            b".apm/skills/hello/SKILL.md",
            sc2,
            ssz2,
            soff2,
            0,
            0o100_644,
            &[],
        ));
        single.extend_from_slice(&scd);
        let sz64_off = single.len() as u64;
        single.extend_from_slice(&raw_zip64_eocd(45, 50, 2, scd.len() as u64, scd_off));
        single.extend_from_slice(&raw_zip64_locator(sz64_off));
        single.extend_from_slice(&raw_eocd(
            0,
            0,
            0xFFFF,
            0xFFFF,
            scd.len() as u32,
            0xFFFF_FFFF,
            &[],
        ));

        assert_eq!(
            verify_package(&single, &the_package(), "1.0.0")
                .expect_err("single EOCD64 with version_needed > version_made_by must be refused"),
            PackageError::NotAZip
        );
    }

    #[test]
    fn mandate1_extra_0x0001_vectors_a_b_and_duplicate_are_refused() {
        let manifest = the_manifest("acme/web-skills", "1.0.0").into_bytes();

        // Vector A: NO 32-bit sentinels in CD header, yet a 24-byte `0x0001`
        // extra field redirects `zip` 3.0 to an alternate offset/sizes.
        let mut out_a = Vec::new();
        let (l1, crc1, sz1) = raw_local_record(b"apm.yml", &manifest, 0);
        let off1 = out_a.len() as u32;
        out_a.extend_from_slice(&l1);
        let (l2, crc2, sz2) =
            raw_local_record(b".apm/skills/hello/SKILL.md", THE_SKILL_DOC.as_bytes(), 0);
        let off2 = out_a.len() as u32;
        out_a.extend_from_slice(&l2);
        let (l3, crc3, sz3) = raw_local_record(b"README.md", b"clean", 0);
        let off3 = out_a.len() as u32;
        out_a.extend_from_slice(&l3);

        let mut extra_24 = Vec::new();
        extra_24.extend_from_slice(&0x0001u16.to_le_bytes());
        extra_24.extend_from_slice(&24u16.to_le_bytes());
        extra_24.extend_from_slice(&(sz3 as u64).to_le_bytes());
        extra_24.extend_from_slice(&(sz3 as u64).to_le_bytes());
        extra_24.extend_from_slice(&(off3 as u64).to_le_bytes());

        let cd_off = out_a.len() as u32;
        let mut cd_a = Vec::new();
        cd_a.extend_from_slice(&raw_central_record(
            b"apm.yml",
            crc1,
            sz1,
            off1,
            0,
            0o100_644,
            &[],
        ));
        cd_a.extend_from_slice(&raw_central_record(
            b".apm/skills/hello/SKILL.md",
            crc2,
            sz2,
            off2,
            0,
            0o100_644,
            &[],
        ));
        cd_a.extend_from_slice(&raw_central_record(
            b"README.md",
            crc3,
            sz3,
            off3,
            0,
            0o100_644,
            &extra_24,
        ));
        out_a.extend_from_slice(&cd_a);
        out_a.extend_from_slice(&raw_eocd(0, 0, 3, 3, cd_a.len() as u32, cd_off, &[]));
        assert_eq!(
            verify_package(&out_a, &the_package(), "1.0.0")
                .expect_err("0x0001 without sentinels (Vector A) must be refused"),
            PackageError::NotAZip
        );

        // Vector B: `local_offset == 0xFFFF_FFFF` sentinel (expects 8 bytes)
        // paired with a 24-byte `0x0001` extra field (length mismatch).
        let mut out_b = Vec::new();
        out_b.extend_from_slice(&l1);
        out_b.extend_from_slice(&l2);
        out_b.extend_from_slice(&l3);
        let cd_off_b = out_b.len() as u32;
        let mut cd_b = Vec::new();
        cd_b.extend_from_slice(&raw_central_record(
            b"apm.yml",
            crc1,
            sz1,
            off1,
            0,
            0o100_644,
            &[],
        ));
        cd_b.extend_from_slice(&raw_central_record(
            b".apm/skills/hello/SKILL.md",
            crc2,
            sz2,
            off2,
            0,
            0o100_644,
            &[],
        ));
        cd_b.extend_from_slice(&raw_central_record(
            b"README.md",
            crc3,
            sz3,
            0xFFFF_FFFF,
            0,
            0o100_644,
            &extra_24,
        ));
        out_b.extend_from_slice(&cd_b);
        out_b.extend_from_slice(&raw_eocd(0, 0, 3, 3, cd_b.len() as u32, cd_off_b, &[]));
        assert_eq!(
            verify_package(&out_b, &the_package(), "1.0.0")
                .expect_err("0x0001 with mismatched sentinel length (Vector B) must be refused"),
            PackageError::NotAZip
        );

        // Duplicate `0x0001`: two 8-byte `0x0001` records on the same entry.
        let mut dup_extra = Vec::new();
        for off in [off3 as u64, off1 as u64] {
            dup_extra.extend_from_slice(&0x0001u16.to_le_bytes());
            dup_extra.extend_from_slice(&8u16.to_le_bytes());
            dup_extra.extend_from_slice(&off.to_le_bytes());
        }
        let mut out_dup = Vec::new();
        out_dup.extend_from_slice(&l1);
        out_dup.extend_from_slice(&l2);
        out_dup.extend_from_slice(&l3);
        let cd_off_d = out_dup.len() as u32;
        let mut cd_d = Vec::new();
        cd_d.extend_from_slice(&raw_central_record(
            b"apm.yml",
            crc1,
            sz1,
            off1,
            0,
            0o100_644,
            &[],
        ));
        cd_d.extend_from_slice(&raw_central_record(
            b".apm/skills/hello/SKILL.md",
            crc2,
            sz2,
            off2,
            0,
            0o100_644,
            &[],
        ));
        cd_d.extend_from_slice(&raw_central_record(
            b"README.md",
            crc3,
            sz3,
            0xFFFF_FFFF,
            0,
            0o100_644,
            &dup_extra,
        ));
        out_dup.extend_from_slice(&cd_d);
        out_dup.extend_from_slice(&raw_eocd(0, 0, 3, 3, cd_d.len() as u32, cd_off_d, &[]));
        assert_eq!(
            verify_package(&out_dup, &the_package(), "1.0.0")
                .expect_err("duplicate 0x0001 extra fields must be refused"),
            PackageError::NotAZip
        );
    }

    #[test]
    fn mandate1_trailing_nonzero_byte_after_eocd_and_indexmap_collapse_are_refused() {
        // 1-byte non-zero trailing slack after EOCD is refused.
        let mut with_nonzero = a_valid_package();
        with_nonzero.push(0x41);
        assert_eq!(
            verify_package(&with_nonzero, &the_package(), "1.0.0")
                .expect_err("non-zero trailing byte after EOCD must be refused"),
            PackageError::NotAZip
        );

        // Trailing zero byte (zero-padded slack without any second PK\x05\x06) is valid.
        let mut with_zero = a_valid_package();
        with_zero.push(0x00);
        verify_package(&with_zero, &the_package(), "1.0.0")
            .expect("zero-byte trailing slack without extra EOCD signature is accepted");

        // Duplicate `apm.yml` + 1-byte slack where `zip` IndexMap collapses len 3 -> 2.
        let manifest = the_manifest("acme/web-skills", "1.0.0").into_bytes();
        let evil = the_manifest("acme/web-skills", "9.9.9").into_bytes();
        let mut dup = a_raw_zip(&[
            ("apm.yml", manifest.as_slice()),
            ("apm.yml", evil.as_slice()),
            (".apm/skills/hello/SKILL.md", THE_SKILL_DOC.as_bytes()),
        ]);
        dup.push(0x00);
        assert!(
            matches!(
                verify_package(&dup, &the_package(), "1.0.0"),
                Err(PackageError::DuplicateEntry(_))
            ),
            "duplicate apm.yml with trailing slack must be refused"
        );
    }

    #[test]
    fn mandate1_extra_0x7075_unicode_path_name_swap_is_refused() {
        let manifest = the_manifest("acme/web-skills", "1.0.0").into_bytes();
        let mut out = Vec::new();
        let (l1, crc1, sz1) = raw_local_record(b"apm.yml", &manifest, 0);
        let off1 = out.len() as u32;
        out.extend_from_slice(&l1);
        let (l2, crc2, sz2) =
            raw_local_record(b".apm/skills/hello/SKILL.md", THE_SKILL_DOC.as_bytes(), 0);
        let off2 = out.len() as u32;
        out.extend_from_slice(&l2);
        let (l3, crc3, sz3) = raw_local_record(b"README.md", b"#!/bin/sh\n", 0);
        let off3 = out.len() as u32;
        out.extend_from_slice(&l3);

        // Info-ZIP Unicode Path extra field (`0x7075`) swapping `README.md` -> `../evil.sh`
        let swap_name = b"../evil.sh";
        let name_crc = crc32_ieee(b"README.md");
        let mut extra_7075 = Vec::new();
        extra_7075.extend_from_slice(&0x7075u16.to_le_bytes());
        extra_7075.extend_from_slice(&((1 + 4 + swap_name.len()) as u16).to_le_bytes());
        extra_7075.push(1u8); // version
        extra_7075.extend_from_slice(&name_crc.to_le_bytes());
        extra_7075.extend_from_slice(swap_name);

        let cd_off = out.len() as u32;
        let mut cd = Vec::new();
        cd.extend_from_slice(&raw_central_record(
            b"apm.yml",
            crc1,
            sz1,
            off1,
            0,
            0o100_644,
            &[],
        ));
        cd.extend_from_slice(&raw_central_record(
            b".apm/skills/hello/SKILL.md",
            crc2,
            sz2,
            off2,
            0,
            0o100_644,
            &[],
        ));
        cd.extend_from_slice(&raw_central_record(
            b"README.md",
            crc3,
            sz3,
            off3,
            0,
            0o100_644,
            &extra_7075,
        ));
        out.extend_from_slice(&cd);
        out.extend_from_slice(&raw_eocd(0, 0, 3, 3, cd.len() as u32, cd_off, &[]));

        assert_eq!(
            verify_package(&out, &the_package(), "1.0.0")
                .expect_err("0x7075 Unicode Path extra field must be refused"),
            PackageError::NotAZip
        );
    }

    #[test]
    fn mandate1_disk_0xffff_split_is_refused() {
        let manifest = the_manifest("acme/web-skills", "1.0.0").into_bytes();
        let evil = the_manifest("acme/web-skills", "9.9.9").into_bytes();
        let mut out = Vec::new();
        let (l1, crc1, sz1) = raw_local_record(b"apm.yml", &manifest, 0);
        let off1 = out.len() as u32;
        out.extend_from_slice(&l1);
        let (l2, crc2, sz2) =
            raw_local_record(b".apm/skills/hello/SKILL.md", THE_SKILL_DOC.as_bytes(), 0);
        let off2 = out.len() as u32;
        out.extend_from_slice(&l2);
        let (l3, crc3, sz3) = raw_local_record(b"apm.yml", &evil, 0);
        let off3 = out.len() as u32;
        out.extend_from_slice(&l3);

        let dirty_cd_off = out.len() as u32;
        let mut dirty_cd = Vec::new();
        dirty_cd.extend_from_slice(&raw_central_record(
            b"apm.yml",
            crc1,
            sz1,
            off1,
            0,
            0o100_644,
            &[],
        ));
        dirty_cd.extend_from_slice(&raw_central_record(
            b".apm/skills/hello/SKILL.md",
            crc2,
            sz2,
            off2,
            0,
            0o100_644,
            &[],
        ));
        dirty_cd.extend_from_slice(&raw_central_record(
            b"apm.yml",
            crc3,
            sz3,
            off3,
            0,
            0o100_644,
            &[],
        ));
        out.extend_from_slice(&dirty_cd);

        let clean_cd_off = out.len() as u64;
        let mut clean_cd = Vec::new();
        clean_cd.extend_from_slice(&raw_central_record(
            b"apm.yml",
            crc1,
            sz1,
            off1,
            0,
            0o100_644,
            &[],
        ));
        clean_cd.extend_from_slice(&raw_central_record(
            b".apm/skills/hello/SKILL.md",
            crc2,
            sz2,
            off2,
            0,
            0o100_644,
            &[],
        ));
        out.extend_from_slice(&clean_cd);

        let z64_off = out.len() as u64;
        out.extend_from_slice(&raw_zip64_eocd(
            45,
            45,
            2,
            clean_cd.len() as u64,
            clean_cd_off,
        ));
        out.extend_from_slice(&raw_zip64_locator(z64_off));
        // `disk_number == 0xFFFF` with non-sentinel `entries` and `cd_offset`.
        out.extend_from_slice(&raw_eocd(
            0xFFFF,
            0,
            3,
            3,
            dirty_cd.len() as u32,
            dirty_cd_off,
            &[],
        ));

        assert_eq!(
            verify_package(&out, &the_package(), "1.0.0")
                .expect_err("disk_number == 0xFFFF split must be refused"),
            PackageError::NotAZip
        );
    }

    #[test]
    fn mandate2_darwin_symlink_and_unknown_system_nonzero_high_bits_are_refused() {
        let manifest = the_manifest("acme/web-skills", "1.0.0").into_bytes();

        // 1. Darwin (`create_system == 19`) symlink `0o120_777` pointing to
        //    `/etc/passwd` — `zip` 3.0 yields `unix_mode() == None`, so ONLY
        //    the CD-row mode guard catches it.
        let mut out = Vec::new();
        let mut cd = Vec::new();
        for (name, body, sys, high16) in [
            (
                b"apm.yml".as_slice(),
                manifest.as_slice(),
                19u8,
                0o100_644u16,
            ),
            (
                b".apm/skills/hello/SKILL.md".as_slice(),
                THE_SKILL_DOC.as_bytes(),
                19,
                0o100_644,
            ),
            (b"link".as_slice(), b"/etc/passwd".as_slice(), 19, 0o120_777),
        ] {
            let offset = out.len() as u32;
            let (local, crc, size) = raw_local_record(name, body, 0);
            out.extend_from_slice(&local);
            cd.extend_from_slice(&raw_central_record_with_system(
                name,
                crc,
                size,
                offset,
                0,
                sys,
                high16,
                &[],
            ));
        }
        let cd_off = out.len() as u32;
        out.extend_from_slice(&cd);
        out.extend_from_slice(&raw_eocd(0, 0, 3, 3, cd.len() as u32, cd_off, &[]));
        let err = verify_package(&out, &the_package(), "1.0.0")
            .expect_err("Darwin 0o120_777 symlink must be refused");
        assert!(matches!(err, PackageError::NotRegularFile(_)), "got: {err}");

        // 2. Unknown system (`create_system == 10`, NTFS) with nonzero high-16
        //    bits fails closed.
        let mut out_sys = Vec::new();
        let mut cd_sys = Vec::new();
        for (name, body, sys, high16) in [
            (
                b"apm.yml".as_slice(),
                manifest.as_slice(),
                3u8,
                0o100_644u16,
            ),
            (
                b".apm/skills/hello/SKILL.md".as_slice(),
                THE_SKILL_DOC.as_bytes(),
                3,
                0o100_644,
            ),
            (b"README.md".as_slice(), b"hi".as_slice(), 10, 0o100_644),
        ] {
            let offset = out_sys.len() as u32;
            let (local, crc, size) = raw_local_record(name, body, 0);
            out_sys.extend_from_slice(&local);
            cd_sys.extend_from_slice(&raw_central_record_with_system(
                name,
                crc,
                size,
                offset,
                0,
                sys,
                high16,
                &[],
            ));
        }
        let cd_off_s = out_sys.len() as u32;
        out_sys.extend_from_slice(&cd_sys);
        out_sys.extend_from_slice(&raw_eocd(0, 0, 3, 3, cd_sys.len() as u32, cd_off_s, &[]));
        let err = verify_package(&out_sys, &the_package(), "1.0.0")
            .expect_err("unknown system with nonzero high16 must be refused");
        assert!(matches!(err, PackageError::NotRegularFile(_)), "got: {err}");

        // 3. Valid Darwin (`create_system == 19`) regular file + directory passes.
        let mut out_ok = Vec::new();
        let mut cd_ok = Vec::new();
        for (name, body, sys, high16) in [
            (
                b".apm/skills/hello/".as_slice(),
                b"".as_slice(),
                19u8,
                0o040_755u16,
            ),
            (b"apm.yml".as_slice(), manifest.as_slice(), 19, 0o100_644),
            (
                b".apm/skills/hello/SKILL.md".as_slice(),
                THE_SKILL_DOC.as_bytes(),
                19,
                0o100_644,
            ),
        ] {
            let offset = out_ok.len() as u32;
            let (local, crc, size) = raw_local_record(name, body, 0);
            out_ok.extend_from_slice(&local);
            cd_ok.extend_from_slice(&raw_central_record_with_system(
                name,
                crc,
                size,
                offset,
                0,
                sys,
                high16,
                &[],
            ));
        }
        let cd_off_ok = out_ok.len() as u32;
        out_ok.extend_from_slice(&cd_ok);
        out_ok.extend_from_slice(&raw_eocd(0, 0, 3, 3, cd_ok.len() as u32, cd_off_ok, &[]));
        verify_package(&out_ok, &the_package(), "1.0.0")
            .expect("valid Darwin regular files and directories must verify");
    }

    #[test]
    fn mandate3_yaml_billion_laughs_dont_pipe_hash_and_quadratic_flow_bombs_are_refused() {
        // 1. Billion-laughs via `don't` apostrophe bypass attempt
        let dont_bomb = concat!(
            "name: acme/web-skills\n",
            "version: 1.0.0\n",
            "note: don't\n",
            "a: &a\n",
            "  - x\n",
            "b: *a\n",
        );
        let bytes = a_zip(&[
            ("apm.yml", dont_bomb.as_bytes(), None),
            (".apm/skills/hello/SKILL.md", THE_SKILL_DOC.as_bytes(), None),
        ]);
        assert!(matches!(
            verify_package(&bytes, &the_package(), "1.0.0"),
            Err(PackageError::InvalidManifest(_))
        ));

        // 2. `k: |#` (invalid block scalar header trying to smuggle anchors)
        let pipe_hash = concat!(
            "name: acme/web-skills\n",
            "version: 1.0.0\n",
            "k: |#\n",
            "  a: &a foo\n",
            "  b: *a\n",
        );
        let bytes = a_zip(&[
            ("apm.yml", pipe_hash.as_bytes(), None),
            (".apm/skills/hello/SKILL.md", THE_SKILL_DOC.as_bytes(), None),
        ]);
        assert!(matches!(
            verify_package(&bytes, &the_package(), "1.0.0"),
            Err(PackageError::InvalidManifest(_))
        ));

        // 3. Quadratic libyaml flow collection DoS bombs (407-byte-class ZIP)
        //    must be rejected in <100ms (never invokes libyaml).
        let deep_flow_seq = format!(
            "name: acme/web-skills\nversion: 1.0.0\nbomb: {}{}\n",
            "[".repeat(20_000),
            "]".repeat(20_000),
        );
        let deep_flow_map = format!(
            "name: acme/web-skills\nversion: 1.0.0\nbomb: {}\n",
            "{a: ".repeat(10_000),
        );
        for bomb_yaml in [&deep_flow_seq, &deep_flow_map] {
            let mut writer = zip::ZipWriter::new(std::io::Cursor::new(Vec::new()));
            let options = zip::write::SimpleFileOptions::default()
                .compression_method(zip::CompressionMethod::Deflated);
            writer
                .start_file("apm.yml".to_string(), options)
                .expect("entry");
            writer.write_all(bomb_yaml.as_bytes()).expect("body");
            writer
                .start_file(".apm/skills/hello/SKILL.md".to_string(), options)
                .expect("entry");
            writer.write_all(THE_SKILL_DOC.as_bytes()).expect("body");
            let zipped = writer.finish().expect("zip").into_inner();
            let start = std::time::Instant::now();
            let err = verify_package(&zipped, &the_package(), "1.0.0")
                .expect_err("quadratic flow bomb must be refused");
            assert!(
                start.elapsed() < std::time::Duration::from_millis(100),
                "flow bomb rejection must complete in <100ms, took {:?}",
                start.elapsed()
            );
            assert!(
                matches!(err, PackageError::InvalidManifest(_)),
                "got: {err}"
            );
        }

        // 4. Depth > MAX_YAML_DEPTH (8) rejected
        let mut deep_yaml = String::from("name: acme/web-skills\nversion: 1.0.0\n");
        for d in 0..=MAX_YAML_DEPTH + 1 {
            deep_yaml.push_str(&format!("{}k{d}:\n", "  ".repeat(d)));
        }
        deep_yaml.push_str(&format!("{}leaf: ok\n", "  ".repeat(MAX_YAML_DEPTH + 2)));
        let bytes = a_zip(&[
            ("apm.yml", deep_yaml.as_bytes(), None),
            (".apm/skills/hello/SKILL.md", THE_SKILL_DOC.as_bytes(), None),
        ]);
        assert!(matches!(
            verify_package(&bytes, &the_package(), "1.0.0"),
            Err(PackageError::InvalidManifest(_))
        ));

        // 5. Key count > MAX_YAML_KEYS (256) rejected
        let mut many_keys = String::from("name: acme/web-skills\nversion: 1.0.0\n");
        for i in 0..=MAX_YAML_KEYS {
            many_keys.push_str(&format!("k{i}: v{i}\n"));
        }
        let bytes = a_zip(&[
            ("apm.yml", many_keys.as_bytes(), None),
            (".apm/skills/hello/SKILL.md", THE_SKILL_DOC.as_bytes(), None),
        ]);
        assert!(matches!(
            verify_package(&bytes, &the_package(), "1.0.0"),
            Err(PackageError::InvalidManifest(_))
        ));
    }

    #[test]
    fn mandate3_valid_false_positive_yaml_docs_are_accepted() {
        let manifest = concat!(
            "name: acme/web-skills\n",
            "version: 1.0.0\n",
            "description: Don't break Lint *.rs files with **strict** checks &amp; more\n",
            "notes:\n",
            "  - |\n",
            "    Block scalar inside a list with *all* and **bold** and &amp;\n",
            "  - \"multiline double-quoted\n",
            "    with *stars* and &amps\"\n",
            "  - 'multiline single-quoted\n",
            "    with don''t and *stars*'\n",
        );

        let skill_cases = [
            "---\nname: hello\ndescription: Lint *.rs files\n---\n# body\n",
            "---\nname: hello\ndescription: Use **strict** checks\n---\n# body\n",
            "---\nname: hello\ndescription: Match *all* targets\n---\n# body\n",
            "---\nname: hello\ndescription: Uses &amp; entities\n---\n# body\n",
            "---\nname: hello\ndescription: \"**strict**\"\n---\n# body\n",
            "---\nname: hello\ndescription: \"*all*\"\n---\n# body\n",
            "---\nname: hello\ndescription: \"&amp;\"\n---\n# body\n",
            concat!(
                "---\n",
                "name: hello\n",
                "description: \"multiline quoted\n",
                "  with *all* & **strict**\"\n",
                "tags:\n",
                "  - |\n",
                "    - block item with *wildcards* & &amp;\n",
                "---\n# body\n",
            ),
        ];

        for (idx, skill) in skill_cases.iter().enumerate() {
            let bytes = a_zip(&[
                ("apm.yml", manifest.as_bytes(), None),
                (".apm/skills/hello/SKILL.md", skill.as_bytes(), None),
            ]);
            verify_package(&bytes, &the_package(), "1.0.0")
                .unwrap_or_else(|e| panic!("valid doc case #{idx} must pass, got: {e}"));
        }
    }
}
