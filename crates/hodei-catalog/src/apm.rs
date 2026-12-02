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
/// Windows drive letter (`C:`, `C:evil`), no control byte: the paths a
/// package carries are relative, forward-separated, printable and within
/// the archive, or the package is not published.
fn safe_entry_path(path: &str) -> Result<(), PackageError> {
    let is_drive_letter = |segment: &str| {
        let bytes = segment.as_bytes();
        bytes.len() >= 2 && bytes[1] == b':' && bytes[0].is_ascii_alphabetic()
    };
    if path.is_empty()
        || path.bytes().any(|byte| byte < 0x20 || byte == 0x7f)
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

/// The verdict on one regular-file entry: a safe relative path, and a
/// Unix mode that says **regular file** or says nothing.
///
/// The guard lives alone because the archives that carry symlinks, FIFOs,
/// devices and traversal paths are not built by this workspace's fixtures
/// — they are built by whoever wants the server to follow a link out of
/// the archive or to treat a device as a file — and the guard is what
/// refuses them. Directory entries (the trailing-slash names `zip -r`
/// writes) are judged by [`safe_entry_path`] at the call site, without
/// the mode.
fn the_entry_guard(path: &str, mode: Option<u32>) -> Result<(), PackageError> {
    safe_entry_path(path)?;
    if let Some(mode) = mode {
        let kind = mode & 0o170_000;
        // `0` is what writers that only record permission bits leave: a
        // regular file by default. Every other kind — symlink, FIFO,
        // character device, block device, socket — is refused.
        if kind != 0 && kind != 0o100_000 {
            return Err(PackageError::NotRegularFile(path.to_string()));
        }
    }
    Ok(())
}

/// The `apm.yml` manifest, read and checked as a document.
///
/// Required fields `name` and `version`, both non-empty strings: the two
/// the v1 reference fixes. Anything else the manifest carries is
/// tolerated and ignored — the server reads identity, not intent.
fn parse_manifest(yaml: &str) -> Result<Manifest, PackageError> {
    let value: serde_yaml::Value = serde_yaml::from_str(yaml)
        .map_err(|error| PackageError::InvalidManifest(error.to_string()))?;
    let map = value.as_mapping().ok_or_else(|| {
        PackageError::InvalidManifest("the manifest is not a mapping".to_string())
    })?;
    let field = |key: &str| -> Result<String, PackageError> {
        let wanted = serde_yaml::Value::String(key.to_string());
        map.get(&wanted)
            .and_then(|value| value.as_str())
            .filter(|text| !text.is_empty())
            .map(str::to_string)
            .ok_or_else(|| {
                PackageError::InvalidManifest(format!("`{key}` is missing or not a string"))
            })
    };
    Ok(Manifest {
        name: field("name")?,
        version: field("version")?,
    })
}

/// The contract an Agent Skill manifest carries.
///
/// A `SKILL.md` is a skill when it opens a valid YAML frontmatter (`---`,
/// a YAML mapping, `---`) that names the skill (`name`) and says what it is
/// for (`description`), both non-empty strings. The body that follows is
/// the skill itself: the server reads identity, never executes or follows it.
fn validate_skill_doc(path: &str, bytes: &[u8]) -> Result<(), PackageError> {
    let invalid = |reason: &str| PackageError::InvalidSkill {
        path: path.to_string(),
        reason: reason.to_string(),
    };
    let text = std::str::from_utf8(bytes).map_err(|_| invalid("the file is not UTF-8 text"))?;
    let text = text.trim_start_matches('\u{feff}');
    let mut lines = text.lines();
    if lines.next().map(str::trim) != Some("---") {
        return Err(invalid(
            "the file does not open a YAML frontmatter with `---`",
        ));
    }
    let mut frontmatter = String::new();
    let mut closed = false;
    for line in lines {
        if line.trim() == "---" {
            closed = true;
            break;
        }
        frontmatter.push_str(line);
        frontmatter.push('\n');
    }
    if !closed {
        return Err(invalid("the frontmatter never closes with `---`"));
    }
    let value: serde_yaml::Value = serde_yaml::from_str(&frontmatter)
        .map_err(|_| invalid("the frontmatter is not valid YAML"))?;
    let map = value
        .as_mapping()
        .ok_or_else(|| invalid("the frontmatter is not a YAML mapping"))?;
    for key in ["name", "description"] {
        let wanted = serde_yaml::Value::String(key.to_string());
        let ok = map
            .get(&wanted)
            .and_then(|v| v.as_str())
            .is_some_and(|s| !s.trim().is_empty());
        if !ok {
            return Err(PackageError::InvalidSkill {
                path: path.to_string(),
                reason: format!("the frontmatter carries no non-empty `{key}`"),
            });
        }
    }
    Ok(())
}

/// Scans the ZIP Central Directory directly from the End of Central
/// Directory (EOCD) record to reject duplicate entry names before handing
/// bytes to `zip::ZipArchive`.
///
/// `zip` 3.x silently deduplicates identical filenames inside its internal
/// index map, which would allow a second `apm.yml` or `SKILL.md` entry to
/// shadow the first without surfacing an error. Walking the Central
/// Directory directly also enforces `MAX_ENTRIES` before allocation and
/// verifies that each entry's local header filename matches its Central
/// Directory filename.
fn reject_duplicate_central_directory_entries(bytes: &[u8]) -> Result<(), PackageError> {
    const EOCD_SIG: [u8; 4] = [0x50, 0x4b, 0x05, 0x06];
    const CD_SIG: [u8; 4] = [0x50, 0x4b, 0x01, 0x02];
    const LOCAL_SIG: [u8; 4] = [0x50, 0x4b, 0x03, 0x04];
    const ZIP64_LOCATOR_SIG: [u8; 4] = [0x50, 0x4b, 0x06, 0x07];
    const ZIP64_EOCD_SIG: [u8; 4] = [0x50, 0x4b, 0x06, 0x06];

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
    let mut eocd_pos = None;
    for pos in (min_eocd..=bytes.len() - 22).rev() {
        if bytes[pos..pos + 4] == EOCD_SIG {
            let comment_len = read_u16(pos + 20)? as usize;
            if pos + 22 + comment_len == bytes.len() {
                eocd_pos = Some(pos);
                break;
            }
        }
    }
    let eocd_pos = eocd_pos.ok_or(PackageError::NotAZip)?;

    let mut cd_entries = read_u16(eocd_pos + 10)? as u64;
    let mut cd_size = read_u32(eocd_pos + 12)? as u64;
    let mut cd_offset = read_u32(eocd_pos + 16)? as u64;

    // ZIP64 EOCD locator sits immediately before EOCD when any 16/32-bit
    // field holds its sentinel value.
    if cd_entries == 0xFFFF || cd_size == 0xFFFF_FFFF || cd_offset == 0xFFFF_FFFF {
        let loc_pos = eocd_pos.checked_sub(20).ok_or(PackageError::NotAZip)?;
        if bytes.get(loc_pos..loc_pos + 4) != Some(&ZIP64_LOCATOR_SIG) {
            return Err(PackageError::NotAZip);
        }
        let z64_offset =
            usize::try_from(read_u64(loc_pos + 8)?).map_err(|_| PackageError::NotAZip)?;
        if bytes.get(z64_offset..z64_offset + 4) != Some(&ZIP64_EOCD_SIG) {
            return Err(PackageError::NotAZip);
        }
        cd_entries = read_u64(z64_offset + 32)?;
        cd_size = read_u64(z64_offset + 40)?;
        cd_offset = read_u64(z64_offset + 48)?;
    }

    if cd_entries > MAX_ENTRIES as u64 {
        return Err(PackageError::TooManyEntries);
    }

    let cd_start = usize::try_from(cd_offset).map_err(|_| PackageError::NotAZip)?;
    let cd_len = usize::try_from(cd_size).map_err(|_| PackageError::NotAZip)?;
    let cd_end = cd_start.checked_add(cd_len).ok_or(PackageError::NotAZip)?;
    if cd_end > bytes.len() {
        return Err(PackageError::NotAZip);
    }

    let mut seen: std::collections::BTreeSet<String> = std::collections::BTreeSet::new();
    let mut cursor = cd_start;
    for _ in 0..cd_entries {
        if cursor.checked_add(46).is_none_or(|end| end > cd_end) {
            return Err(PackageError::NotAZip);
        }
        if bytes[cursor..cursor + 4] != CD_SIG {
            return Err(PackageError::NotAZip);
        }
        let name_len = read_u16(cursor + 28)? as usize;
        let extra_len = read_u16(cursor + 30)? as usize;
        let comment_len = read_u16(cursor + 32)? as usize;
        let local_offset = read_u32(cursor + 42)?;
        let name_start = cursor + 46;
        let name_end = name_start
            .checked_add(name_len)
            .ok_or(PackageError::NotAZip)?;
        let next = name_end
            .checked_add(extra_len)
            .and_then(|v| v.checked_add(comment_len))
            .ok_or(PackageError::NotAZip)?;
        if next > cd_end {
            return Err(PackageError::NotAZip);
        }
        let name_bytes = &bytes[name_start..name_end];
        let name = std::str::from_utf8(name_bytes).map_err(|_| PackageError::NotAZip)?;

        // Reject both exact duplicate names and file/directory collisions
        // (`foo` vs `foo/`).
        let canonical = name.trim_end_matches('/').to_string();
        if !seen.insert(canonical) {
            return Err(PackageError::DuplicateEntry(name.to_string()));
        }

        // Verify the local file header carries the exact same filename so
        // CD-vs-local header divergence cannot bypass validation.
        if local_offset != 0xFFFF_FFFF {
            let local_pos = local_offset as usize;
            if local_pos
                .checked_add(30)
                .is_none_or(|end| end > bytes.len())
                || bytes[local_pos..local_pos + 4] != LOCAL_SIG
            {
                return Err(PackageError::NotAZip);
            }
            let local_name_len = read_u16(local_pos + 26)? as usize;
            let local_name_end = (local_pos + 30)
                .checked_add(local_name_len)
                .ok_or(PackageError::NotAZip)?;
            if local_name_end > bytes.len() || &bytes[local_pos + 30..local_name_end] != name_bytes
            {
                return Err(PackageError::NotAZip);
            }
        }

        cursor = next;
    }

    Ok(())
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
/// A package is published only when the bytes parse as a ZIP within the
/// size limits, every entry is a safe relative path — no duplicates, no
/// traversal, no drive letters, no control bytes, no non-regular files —
/// the archive carries `apm.yml` at its root naming exactly the identity
/// and the version being published, and at least one Agent Skill is laid
/// out as `.apm/skills/{skill}/SKILL.md` with the frontmatter the skill
/// contract fixes.
///
/// Nothing is trusted from the headers: every entry is **decompressed and
/// measured** (`read_to_end` bounded by [`Read::take`] plus a counting
/// loop), the total and the per-entry limits are enforced against what
/// actually came out, and an expansion ratio no legitimate package
/// reaches is refused as the bomb it is. Nothing is extracted to disk and
/// nothing is executed: the archive is only read, in memory.
pub fn verify_package(
    bytes: &[u8],
    package: &PackageRef,
    version: &str,
) -> Result<VerifiedPackage, PackageError> {
    if bytes.len() > MAX_ARCHIVE_BYTES {
        return Err(PackageError::TooLarge);
    }
    // Check Central Directory duplicates and entry count directly before
    // `ZipArchive::new`, because `zip` 3.x silently deduplicates identical
    // entry names in its internal lookup map.
    reject_duplicate_central_directory_entries(bytes)?;
    let mut archive = zip::ZipArchive::new(std::io::Cursor::new(bytes)).map_err(|error| {
        let text = error.to_string();
        match text.strip_prefix("Duplicate filename: ") {
            Some(name) => PackageError::DuplicateEntry(name.to_string()),
            None => PackageError::NotAZip,
        }
    })?;
    if archive.len() > MAX_ENTRIES {
        return Err(PackageError::TooManyEntries);
    }
    let mut seen: std::collections::BTreeSet<String> = std::collections::BTreeSet::new();
    let mut manifest_bytes: Option<Vec<u8>> = None;
    let mut skills: Vec<String> = Vec::new();
    let mut uncompressed: u64 = 0;
    let archive_len = bytes.len() as u64;
    for index in 0..archive.len() {
        let entry = archive.by_index(index).map_err(|_| PackageError::NotAZip)?;
        let path = entry.name().to_string();
        // A directory entry (the trailing-slash name `zip -r` writes) is
        // part of the layout: its path must be safe and unique, and it
        // carries no bytes to measure.
        if entry.is_dir() {
            safe_entry_path(path.trim_end_matches('/'))?;
            if !seen.insert(path.clone()) {
                return Err(PackageError::DuplicateEntry(path));
            }
            continue;
        }
        the_entry_guard(&path, entry.unix_mode())?;
        if !seen.insert(path.clone()) {
            return Err(PackageError::DuplicateEntry(path));
        }
        // Cap the compressed-size claim at the total archive length so a
        // forged header claiming a huge compressed size cannot hide an
        // excessive expansion ratio.
        let compressed_bound = entry.compressed_size().min(archive_len);
        let skill = path
            .strip_prefix(SKILLS_PREFIX)
            .and_then(|rest| rest.strip_suffix(&format!("/{SKILL_MANIFEST}")))
            .map(str::to_string);
        if let Some(skill) = &skill {
            // One `SKILL.md` per skill directory: the segment between the
            // prefix and the manifest is the skill name, and it must be a
            // single safe segment.
            if skill.contains('/') || !valid_segment(skill) {
                return Err(PackageError::UnsafeEntry(path));
            }
        }
        // The entry is decompressed and **measured**: what counts is what
        // comes out of the stream, never what the header claims. The
        // `take` bounds the read, the counter bounds the accounting, and
        // both bounds fail closed.
        let mut reader = entry.take(MAX_ENTRY_BYTES.saturating_add(1));
        let mut measured: u64 = 0;
        let mut captured: Option<Vec<u8>> =
            (path == MANIFEST_NAME || skill.is_some()).then(Vec::new);
        let mut buffer = [0u8; 16 * 1024];
        loop {
            let read = reader
                .read(&mut buffer)
                .map_err(|_| PackageError::NotAZip)?;
            if read == 0 {
                break;
            }
            measured = measured
                .checked_add(read as u64)
                .ok_or(PackageError::DecompressionBomb)?;
            if measured > MAX_ENTRY_BYTES {
                return Err(PackageError::EntryTooLarge(path));
            }
            if let Some(document) = captured.as_mut() {
                document.extend_from_slice(&buffer[..read]);
                if document.len() as u64 > MAX_DOCUMENT_BYTES {
                    return Err(PackageError::EntryTooLarge(path));
                }
            }
        }
        // The ratio no legitimate package reaches: a few compressed bytes
        // that expand to megabytes are a bomb, not content. Flooring the
        // divisor at `RATIO_FLOOR_BYTES` avoids false positives on tiny
        // compressible text files while still catching forged headers that
        // claim compressed_size == 0.
        if measured
            > compressed_bound
                .max(RATIO_FLOOR_BYTES)
                .saturating_mul(MAX_COMPRESSION_RATIO)
        {
            return Err(PackageError::DecompressionBomb);
        }
        uncompressed = uncompressed
            .checked_add(measured)
            .ok_or(PackageError::DecompressionBomb)?;
        if uncompressed > MAX_UNCOMPRESSED_BYTES
            || uncompressed
                > archive_len
                    .max(RATIO_FLOOR_BYTES)
                    .saturating_mul(MAX_COMPRESSION_RATIO)
        {
            return Err(PackageError::DecompressionBomb);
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
}
