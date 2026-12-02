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

use serde_json::{Value, json};
use std::io::Read as _;

/// The manifest every package must carry at the archive root.
pub const MANIFEST_NAME: &str = "apm.yml";

/// The prefix of the Agent Skills layout inside the archive.
pub const SKILLS_PREFIX: &str = ".apm/skills/";

/// The manifest of one Agent Skill.
pub const SKILL_MANIFEST: &str = "SKILL.md";

/// The archive size limit: the 50 MB default the v1 reference suggests.
pub const MAX_ARCHIVE_BYTES: usize = 50 * 1024 * 1024;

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

/// The verdict on one regular-file entry: a safe relative path, and a
/// Unix mode that says **regular file** or says nothing.
///
/// The guard lives alone because the archives that carry symlinks, FIFOs,
/// devices and traversal paths are not built by this workspace's fixtures
/// — they are built by whoever wants the server to follow a link out of
/// the archive or to treat a device as a file — and the guard is what
/// refuses them.
fn the_entry_guard(path: &str, mode: Option<u32>) -> Result<(), PackageError> {
    safe_entry_path(path)?;
    if let Some(mode) = mode {
        let kind = mode & 0o170_000;
        // `0` is what writers that only record permission bits leave: a
        // regular file by default. Every other kind — symlink, FIFO,
        // character device, block device, socket, directory — is refused.
        if kind != 0 && kind != 0o100_000 {
            return Err(PackageError::NotRegularFile(path.to_string()));
        }
    }
    Ok(())
}

/// The verdict on one directory entry (a trailing-slash name such as
/// `.apm/skills/` written by `zip -r`): strips AT MOST ONE trailing `/`,
/// validates the resulting path, and rejects any non-directory Unix file
/// type (for example a symlink disguised as a trailing-slash directory
/// entry with `0o120_777`).
fn the_dir_guard(path: &str, mode: Option<u32>) -> Result<(), PackageError> {
    let stripped = path
        .strip_suffix('/')
        .ok_or_else(|| PackageError::UnsafeEntry(path.to_string()))?;
    safe_entry_path(stripped)?;
    if let Some(mode) = mode {
        let kind = mode & 0o170_000;
        // Only permission-only (`0`) or `S_IFDIR` (`0o040_000`) is valid on
        // a directory entry; symlinks, FIFOs, devices, sockets and regular
        // files posing as directories are refused.
        if kind != 0 && kind != 0o040_000 {
            return Err(PackageError::NotRegularFile(path.to_string()));
        }
    }
    Ok(())
}

/// Detects YAML anchor (`&name`) or alias (`*name`) tokens outside quoted
/// strings, comments, and indented block scalars (`|` / `>`).
///
/// Combined with typed `serde::Deserialize` structs (which skip unknown
/// fields via `IgnoredAny` without expanding aliases into a `Value` tree),
/// this rejects YAML alias amplification bombs in microseconds and O(1)
/// memory while still permitting `&` and `*` inside prose strings and block
/// scalars.
fn contains_yaml_anchor_or_alias(yaml: &str) -> bool {
    let mut block_indent: Option<usize> = None;
    for raw_line in yaml.lines() {
        let line = raw_line.trim_end_matches('\r');
        let indent = line.bytes().take_while(|&b| b == b' ').count();
        if let Some(min_indent) = block_indent {
            if line.trim().is_empty() || indent > min_indent {
                continue;
            }
            block_indent = None;
        }
        let bytes = line.as_bytes();
        let mut i = 0;
        let mut in_single = false;
        let mut in_double = false;
        let mut escaped = false;
        while i < bytes.len() {
            let b = bytes[i];
            if in_single {
                if b == b'\'' {
                    if i + 1 < bytes.len() && bytes[i + 1] == b'\'' {
                        i += 2;
                        continue;
                    }
                    in_single = false;
                }
                i += 1;
                continue;
            }
            if in_double {
                if escaped {
                    escaped = false;
                } else if b == b'\\' {
                    escaped = true;
                } else if b == b'"' {
                    in_double = false;
                }
                i += 1;
                continue;
            }
            match b {
                b'\'' => in_single = true,
                b'"' => in_double = true,
                b'#' if i == 0 || bytes[i - 1].is_ascii_whitespace() => break,
                b'&' | b'*' => {
                    let prev_ok = i == 0
                        || matches!(
                            bytes[i - 1],
                            b' ' | b'\t' | b':' | b'-' | b'[' | b',' | b'{'
                        );
                    let next_ok = i + 1 < bytes.len()
                        && !bytes[i + 1].is_ascii_whitespace()
                        && !matches!(bytes[i + 1], b',' | b']' | b'}' | b'[' | b'{');
                    if prev_ok && next_ok {
                        return true;
                    }
                }
                _ => {}
            }
            i += 1;
        }
        // Detect block scalar indicator (`key: |`, `key: >`, `- |`, etc.)
        // on the unquoted portion of the line.
        let code_part = line.split('#').next().unwrap_or(line).trim_end();
        if let Some(after_colon) = code_part
            .rsplit_once(':')
            .map(|(_, v)| v.trim())
            .or_else(|| code_part.strip_prefix('-').map(str::trim))
            && matches!(after_colon.as_bytes().first(), Some(b'|' | b'>'))
            && after_colon
                .bytes()
                .skip(1)
                .all(|c| matches!(c, b'+' | b'-' | b'1'..=b'9'))
        {
            block_indent = Some(indent);
        }
    }
    false
}

/// Typed `apm.yml` view: deserializes only `name` and `version`, ignoring
/// unknown fields via `serde::de::IgnoredAny` (never building a
/// `serde_yaml::Value` tree).
#[derive(Debug, serde::Deserialize)]
struct RawManifest {
    name: String,
    version: String,
}

/// Typed `SKILL.md` frontmatter view: deserializes only `name` and
/// `description`, ignoring unknown fields without materializing a `Value`.
#[derive(Debug, serde::Deserialize)]
struct RawSkillFrontmatter {
    name: String,
    description: String,
}

/// The `apm.yml` manifest, read and checked as a typed YAML document.
///
/// Required fields `name` and `version`, both non-empty strings bounded in
/// length and free of control characters: the two the v1 reference fixes.
/// YAML anchors/aliases are rejected before parsing, and deserialization
/// targets a typed struct (never `serde_yaml::Value`).
fn parse_manifest(yaml: &str) -> Result<Manifest, PackageError> {
    if yaml.len() > MAX_YAML_BYTES {
        return Err(PackageError::InvalidManifest(
            "the manifest exceeds the YAML size limit".to_string(),
        ));
    }
    if contains_yaml_anchor_or_alias(yaml) {
        return Err(PackageError::InvalidManifest(
            "YAML anchors and aliases are not permitted in apm.yml".to_string(),
        ));
    }
    let raw: RawManifest = serde_yaml::from_str(yaml)
        .map_err(|error| PackageError::InvalidManifest(error.to_string()))?;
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
/// at column 0, a YAML mapping, `---` at column 0) that names the skill
/// (`name`) and says what it is for (`description`), both non-empty strings
/// within [`MAX_NAME_BYTES`] / [`MAX_DESCRIPTION_BYTES`] and free of
/// control characters. Indented `---` lines inside YAML block scalars do
/// not prematurely terminate the frontmatter. YAML anchors/aliases are
/// refused and deserialization uses a typed struct (never `serde_yaml::Value`).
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
    if contains_yaml_anchor_or_alias(&frontmatter) {
        return Err(invalid(
            "YAML anchors and aliases are not permitted in SKILL.md frontmatter",
        ));
    }
    let raw: RawSkillFrontmatter = serde_yaml::from_str(&frontmatter).map_err(|_| {
        invalid("the frontmatter is not valid YAML with string `name` and `description`")
    })?;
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

/// Summary produced by [`validate_central_directory`] for cross-checking
/// against `zip::ZipArchive`.
struct CentralDirectorySummary {
    entry_count: usize,
    exact_names: std::collections::BTreeSet<String>,
}

/// Resolves a ZIP64 local-header offset (`local_offset_u32 == 0xFFFF_FFFF`)
/// and optional ZIP64 disk start number (`disk_start_u16 == 0xFFFF`) from
/// the Central Directory entry's `0x0001` ZIP64 Extended Information Extra
/// Field (APPNOTE.TXT §4.5.3). Returns `Err(NotAZip)` if unresolvable.
fn resolve_zip64_extra_local_offset(
    extra: &[u8],
    uncompressed_u32: u32,
    compressed_u32: u32,
    local_offset_u32: u32,
    disk_start_u16: u16,
) -> Result<(u64, u32), PackageError> {
    let need_offset = local_offset_u32 == 0xFFFF_FFFF;
    let need_disk = disk_start_u16 == 0xFFFF;
    if !need_offset && !need_disk {
        return Ok((local_offset_u32 as u64, disk_start_u16 as u32));
    }
    let mut pos = 0usize;
    while pos + 4 <= extra.len() {
        let header_id = u16::from_le_bytes([extra[pos], extra[pos + 1]]);
        let data_size = u16::from_le_bytes([extra[pos + 2], extra[pos + 3]]) as usize;
        let data_start = pos + 4;
        let data_end = data_start
            .checked_add(data_size)
            .ok_or(PackageError::NotAZip)?;
        if data_end > extra.len() {
            return Err(PackageError::NotAZip);
        }
        if header_id == 0x0001 {
            let data = &extra[data_start..data_end];
            let mut field_pos = 0usize;
            if uncompressed_u32 == 0xFFFF_FFFF {
                field_pos = field_pos.checked_add(8).ok_or(PackageError::NotAZip)?;
                if field_pos > data.len() {
                    return Err(PackageError::NotAZip);
                }
            }
            if compressed_u32 == 0xFFFF_FFFF {
                field_pos = field_pos.checked_add(8).ok_or(PackageError::NotAZip)?;
                if field_pos > data.len() {
                    return Err(PackageError::NotAZip);
                }
            }
            let resolved_offset = if need_offset {
                let slice = data
                    .get(field_pos..field_pos + 8)
                    .ok_or(PackageError::NotAZip)?;
                field_pos += 8;
                u64::from_le_bytes([
                    slice[0], slice[1], slice[2], slice[3], slice[4], slice[5], slice[6], slice[7],
                ])
            } else {
                local_offset_u32 as u64
            };
            let resolved_disk = if need_disk {
                let slice = data
                    .get(field_pos..field_pos + 4)
                    .ok_or(PackageError::NotAZip)?;
                u32::from_le_bytes([slice[0], slice[1], slice[2], slice[3]])
            } else {
                disk_start_u16 as u32
            };
            return Ok((resolved_offset, resolved_disk));
        }
        pos = data_end;
    }
    Err(PackageError::NotAZip)
}

/// Strictly validates the ZIP End of Central Directory (EOCD), optional
/// ZIP64 EOCD, every Central Directory entry, and every Local File Header
/// BEFORE handing bytes to `zip::ZipArchive`.
///
/// Fails closed on ANY parser-divergence ambiguity:
/// 1. Exactly one valid EOCD in the archive tail, with `disk_number == 0`
///    and `cd_disk == 0` (multi-disk / backtracked-EOCD polyglots refused).
/// 2. `entries_on_this_disk == entries_total` (no split counts that cause
///    `zip` 3.0's `IndexMap` to read more entries than scanned).
/// 3. ZIP64 consistency: `cd_size == 0xFFFF_FFFF` without `zip` 3.0's own
///    ZIP64 trigger (`entries == 0xFFFF || cd_offset == 0xFFFF_FFFF`) is
///    refused, and any ZIP64 locator/EOCD must be contiguous and match all
///    non-sentinel ZIP32 fields.
/// 4. Walks `cd_size` completely from `cd_start` to `cd_end` (requiring
///    `cursor == cd_end` AND `scanned_count == cd_entries`, rejecting hidden
///    trailing entries inside `cd_size`).
/// 5. Resolves `local_offset == 0xFFFF_FFFF` via the ZIP64 `0x0001` extra
///    field (unresolvable -> refused) and verifies EVERY entry's Local File
///    Header signature, filename bytes, and UTF-8 flag match its CD entry.
/// 6. Rejects duplicate entries across exact, file/dir, case-insensitive,
///    and trailing-space/dot collisions, and refuses non-ASCII filenames
///    lacking the UTF-8 general-purpose flag (bit 11, preventing CP437 vs
///    UTF-8 divergence across extractors).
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
    let min_eocd = bytes.len().saturating_sub(22 + 65_535);
    let mut eocd_candidates = Vec::new();
    for pos in min_eocd..=bytes.len() - 22 {
        if bytes[pos..pos + 4] == EOCD_SIG {
            let comment_len = read_u16(pos + 20)? as usize;
            if pos + 22 + comment_len == bytes.len() {
                eocd_candidates.push(pos);
            }
        }
    }
    // Require a single unambiguous EOCD record in the tail window.
    if eocd_candidates.len() != 1 {
        return Err(PackageError::NotAZip);
    }
    let eocd_pos = eocd_candidates[0];

    let disk_number = read_u16(eocd_pos + 4)?;
    let cd_disk = read_u16(eocd_pos + 6)?;
    let entries_disk = read_u16(eocd_pos + 8)?;
    let entries_total = read_u16(eocd_pos + 10)?;
    let cd_size_32 = read_u32(eocd_pos + 12)?;
    let cd_offset_32 = read_u32(eocd_pos + 16)?;

    // Multi-disk archives (or multi-disk decoys causing `zip` to backtrack)
    // are always refused.
    if (disk_number != 0 && disk_number != 0xFFFF) || (cd_disk != 0 && cd_disk != 0xFFFF) {
        return Err(PackageError::NotAZip);
    }
    if entries_disk != entries_total {
        return Err(PackageError::NotAZip);
    }

    // `zip` 3.0's `may_be_zip64()` only activates ZIP64 when entries ==
    // 0xFFFF or cd_offset == 0xFFFF_FFFF (or disk fields == 0xFFFF).
    // Setting cd_size == 0xFFFF_FFFF alone causes a ZIP64/ZIP32 parser
    // split and must be rejected outright.
    let zip_triggers_z64 = entries_disk == 0xFFFF
        || entries_total == 0xFFFF
        || cd_offset_32 == 0xFFFF_FFFF
        || disk_number == 0xFFFF
        || cd_disk == 0xFFFF;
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
        let z64_disk_num = read_u32(z64_offset + 16)?;
        let z64_cd_disk = read_u32(z64_offset + 20)?;
        let z64_entries_disk = read_u64(z64_offset + 24)?;
        let z64_entries_total = read_u64(z64_offset + 32)?;
        let z64_cd_size = read_u64(z64_offset + 40)?;
        let z64_cd_offset = read_u64(z64_offset + 48)?;
        if z64_disk_num != 0 || z64_cd_disk != 0 || z64_entries_disk != z64_entries_total {
            return Err(PackageError::NotAZip);
        }
        // Any non-sentinel ZIP32 EOCD field must agree with its ZIP64 counterpart.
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
        if has_z64_locator || disk_number != 0 || cd_disk != 0 {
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
    let mut exact_names: std::collections::BTreeSet<String> = std::collections::BTreeSet::new();
    let mut cursor = cd_start;
    let mut scanned: u64 = 0;

    // Walk `cd_size` all the way to `cd_end`, never stopping early at
    // `cd_entries`: hidden entries past `cd_entries` inside `cd_size` will
    // increment `scanned` past `cd_entries` and be rejected.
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
        let cd_flags = read_u16(cursor + 8)?;
        let compressed_u32 = read_u32(cursor + 20)?;
        let uncompressed_u32 = read_u32(cursor + 24)?;
        let name_len = read_u16(cursor + 28)? as usize;
        let extra_len = read_u16(cursor + 30)? as usize;
        let comment_len = read_u16(cursor + 32)? as usize;
        let disk_start_u16 = read_u16(cursor + 34)?;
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

        // Prevent CP437-vs-UTF-8 filename divergence across extractors:
        // non-ASCII filenames MUST declare the UTF-8 flag (bit 11).
        let has_non_ascii = name_bytes.iter().any(|&b| b >= 0x80);
        if has_non_ascii && (cd_flags & UTF8_FLAG) == 0 {
            return Err(PackageError::NotAZip);
        }
        let name = std::str::from_utf8(name_bytes).map_err(|_| PackageError::NotAZip)?;

        let canonical = canonical_entry_key(name);
        if !seen_canonical.insert(canonical) {
            return Err(PackageError::DuplicateEntry(name.to_string()));
        }
        exact_names.insert(name.to_string());

        // Resolve local header offset (including ZIP64 0x0001 extra field)
        // and verify Local-vs-CD filename and UTF-8 flag equality for EVERY
        // entry, never skipping ZIP64 offsets.
        let (local_offset_u64, resolved_disk) = resolve_zip64_extra_local_offset(
            extra_bytes,
            uncompressed_u32,
            compressed_u32,
            local_offset_u32,
            disk_start_u16,
        )?;
        if resolved_disk != 0 {
            return Err(PackageError::NotAZip);
        }
        let local_pos = usize::try_from(local_offset_u64).map_err(|_| PackageError::NotAZip)?;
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
        let local_name_end = (local_pos + 30)
            .checked_add(local_name_len)
            .ok_or(PackageError::NotAZip)?;
        if local_name_end > cd_start || &bytes[local_pos + 30..local_name_end] != name_bytes {
            return Err(PackageError::NotAZip);
        }

        cursor = next;
    }

    if cursor != cd_end || scanned != cd_entries {
        return Err(PackageError::NotAZip);
    }

    Ok(CentralDirectorySummary {
        entry_count: scanned as usize,
        exact_names,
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
/// A package is published only when the bytes parse as a single-disk,
/// unambiguous ZIP within the size limits, every entry is a safe relative
/// path — no duplicates (exact, file/dir, case-insensitive, or
/// trailing-space/dot collisions), no traversal, no drive letters, no
/// C0/DEL/C1 control characters, no non-regular files (and no symlinks
/// masquerading as directories) — the archive carries `apm.yml` at its
/// root naming exactly the identity and the version being published, and at
/// least one Agent Skill is laid out as `.apm/skills/{skill}/SKILL.md` with
/// the typed YAML frontmatter the skill contract fixes (no anchors/aliases).
///
/// Nothing is trusted from the headers: every entry (including directory
/// entries, which must yield zero payload bytes) is **decompressed and
/// measured** in 16 KiB chunks bounded by [`Read::take`], enforcing
/// per-entry size, per-entry ratio, cumulative uncompressed size, and
/// global expansion ratio INSIDE the chunk loop so bombs abort on the
/// first violating chunk. Nothing is extracted to disk and nothing is
/// executed: the archive is only read, in memory.
pub fn verify_package(
    bytes: &[u8],
    package: &PackageRef,
    version: &str,
) -> Result<VerifiedPackage, PackageError> {
    if bytes.len() > MAX_ARCHIVE_BYTES {
        return Err(PackageError::TooLarge);
    }
    // Strictly validate EOCD, ZIP64 consistency, Central Directory entries,
    // duplicates, and Local-vs-CD names before `ZipArchive::new`.
    let cd = validate_central_directory(bytes)?;
    let mut archive = zip::ZipArchive::new(std::io::Cursor::new(bytes)).map_err(|error| {
        let text = error.to_string();
        match text.strip_prefix("Duplicate filename: ") {
            Some(name) => PackageError::DuplicateEntry(name.to_string()),
            None => PackageError::NotAZip,
        }
    })?;
    // Cross-check that `zip::ZipArchive` parsed the exact same number of
    // entries as our Central Directory walk: any divergence fails closed.
    if archive.len() != cd.entry_count {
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

    for index in 0..archive.len() {
        let entry = archive.by_index(index).map_err(|_| PackageError::NotAZip)?;
        let path = entry.name().to_string();
        if !cd.exact_names.contains(&path) {
            return Err(PackageError::NotAZip);
        }
        let is_dir = entry.is_dir();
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
        let compressed_bound = entry.compressed_size().min(archive_len);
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
    if seen.len() != cd.entry_count {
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
}
