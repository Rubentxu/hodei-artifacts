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

/// The requested route, already interpreted.
///
/// The input is what remains of `/apm/{repository}/` in the URI, **not**
/// decoded: the protocol grammar is the only one that may look at a
/// `%2f`. A trailing slash is not part of the client grammar.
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
            if !valid_version(version) {
                return None;
            }
            Some(Route::Download(
                the_package(owner, name)?,
                version.to_string(),
            ))
        }
        ["v1", "packages", owner, name, "versions", version] => {
            if !valid_version(version) {
                return None;
            }
            Some(Route::Publish(
                the_package(owner, name)?,
                version.to_string(),
            ))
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
/// URL names; the layout is not one of Agent Skills; an entry is unsafe.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PackageError {
    /// The archive is bigger than the declared limit.
    TooLarge,
    /// The bytes do not parse as a ZIP archive.
    NotAZip,
    /// The archive carries too many entries.
    TooManyEntries,
    /// The archive decompresses to more than the declared limit: a bomb,
    /// whatever its compressed size says.
    DecompressionBomb,
    /// The archive does not carry `apm.yml` at its root.
    MissingManifest,
    /// `apm.yml` is not a YAML mapping, or `name`/`version` are missing
    /// or not strings.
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
    /// An entry path is not safe: absolute, backslash-separated, or with
    /// a `.`/`..` segment.
    UnsafeEntry(String),
    /// An entry is a symlink (or any non-regular file): the layout of a
    /// package carries files, and a link is a promise about elsewhere.
    SymlinkEntry(String),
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
                "the archive decompresses beyond the limit of {} bytes",
                MAX_UNCOMPRESSED_BYTES
            ),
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
            PackageError::UnsafeEntry(path) => write!(f, "the entry `{path}` is not a safe path"),
            PackageError::SymlinkEntry(path) => {
                write!(f, "the entry `{path}` is a symlink, not a file")
            }
        }
    }
}

impl std::error::Error for PackageError {}

/// Whether an entry path inside an archive is a safe one.
///
/// No absolute path, no backslash, no empty or `.`/`..` segment: the
/// paths a package carries are relative, forward-separated and within
/// the archive, or the package is not published.
fn safe_entry_path(path: &str) -> Result<(), PackageError> {
    if path.is_empty()
        || path.starts_with('/')
        || path.contains('\\')
        || path
            .split('/')
            .any(|segment| segment.is_empty() || segment == "." || segment == "..")
    {
        return Err(PackageError::UnsafeEntry(path.to_string()));
    }
    Ok(())
}

/// The verdict on one archive entry: safe relative path, regular file.
///
/// The guard lives alone because the archives that carry symlinks and
/// traversal paths are not built by this workspace's fixtures — they are
/// built by whoever wants the server to follow a link out of the
/// archive — and the guard is what refuses them.
fn the_entry_guard(path: &str, mode: Option<u32>) -> Result<(), PackageError> {
    safe_entry_path(path)?;
    if is_symlink(mode) {
        return Err(PackageError::SymlinkEntry(path.to_string()));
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

/// A package whose bytes passed the fail-closed validation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VerifiedPackage {
    /// The manifest the archive carries, already checked.
    pub manifest: Manifest,
    /// The Agent Skills the archive hosts, in the order of the listing.
    pub skills: Vec<String>,
}

/// Whether the ZIP entry is a symlink (any non-regular Unix file).
///
/// The external attributes carry the Unix mode; `S_IFLNK` in the high
/// bits is a link, and a link is a promise about a path outside the
/// archive that the server will not keep.
fn is_symlink(mode: Option<u32>) -> bool {
    mode.is_some_and(|mode| mode & 0o170_000 == 0o120_000)
}

/// The fail-closed validation of a package ZIP.
///
/// A package is published only when the bytes parse as a ZIP within the
/// size limits, every entry is a safe relative path and a regular file,
/// the archive carries `apm.yml` at its root naming exactly the identity
/// and the version being published, and at least one Agent Skill is laid
/// out as `.apm/skills/{skill}/SKILL.md`. Nothing is extracted to disk
/// and nothing is executed: the archive is only read, in memory.
pub fn verify_package(
    bytes: &[u8],
    package: &PackageRef,
    version: &str,
) -> Result<VerifiedPackage, PackageError> {
    if bytes.len() > MAX_ARCHIVE_BYTES {
        return Err(PackageError::TooLarge);
    }
    let mut archive =
        zip::ZipArchive::new(std::io::Cursor::new(bytes)).map_err(|_| PackageError::NotAZip)?;
    if archive.len() > MAX_ENTRIES {
        return Err(PackageError::TooManyEntries);
    }
    let mut manifest_bytes: Option<Vec<u8>> = None;
    let mut skills: Vec<String> = Vec::new();
    let mut uncompressed: u64 = 0;
    for index in 0..archive.len() {
        let mut entry = archive.by_index(index).map_err(|_| PackageError::NotAZip)?;
        let path = entry.name().to_string();
        the_entry_guard(&path, entry.unix_mode())?;
        uncompressed += entry.size();
        if uncompressed > MAX_UNCOMPRESSED_BYTES {
            return Err(PackageError::DecompressionBomb);
        }
        if path == MANIFEST_NAME {
            let mut bytes = Vec::new();
            entry
                .read_to_end(&mut bytes)
                .map_err(|_| PackageError::NotAZip)?;
            manifest_bytes = Some(bytes);
            continue;
        }
        if let Some(skill) = path
            .strip_prefix(SKILLS_PREFIX)
            .and_then(|rest| rest.strip_suffix(&format!("/{SKILL_MANIFEST}")))
        {
            // One `SKILL.md` per skill directory: the segment between the
            // prefix and the manifest is the skill name, and it must be a
            // single safe segment.
            if skill.contains('/') || !valid_segment(skill) {
                return Err(PackageError::UnsafeEntry(path));
            }
            if !skills.iter().any(|known| known == skill) {
                skills.push(skill.to_string());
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
        let bytes = a_zip(&[(".apm/skills/hello/SKILL.md", b"# hello\n", None)]);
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
            (".apm/skills/hello/SKILL.md", b"# hello\n", None),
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
            (".apm/skills/hello/SKILL.md", b"# hello\n", None),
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
                (".apm/skills/hello/SKILL.md", b"# hello\n", None),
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
    fn a_symlink_entry_is_refused() {
        // The guard is judged at its own seam: the writer of this crate
        // cannot even produce a symlink-marked entry (it normalizes the
        // Unix mode to a regular file), so the archives that carry one
        // are foreign-built, and the guard is what refuses them.
        let error = the_entry_guard(".apm/skills/link", Some(0o120_777))
            .expect_err("a symlink entry is refused");
        assert!(matches!(error, PackageError::SymlinkEntry(_)));
        assert!(the_entry_guard("README.md", Some(0o100_644)).is_ok());
    }

    #[test]
    fn a_manifest_that_is_not_yaml_is_not_published() {
        let bytes = a_zip(&[
            ("apm.yml", b"[[[ not yaml".as_slice(), None),
            (".apm/skills/hello/SKILL.md", b"# hello\n", None),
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
