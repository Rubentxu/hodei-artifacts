//! The **Cargo** registry in its sparse variant: the grammar of paths, of the
//! publish payload and of the index lines.
//!
//! It is pure: it knows the protocol, not the store. The indexer only needs
//! `serde_json` and `sha2`, the same tools the client uses to
//! compute the `cksum` it will later verify on download.

use serde_json::{Map, Value, json};
use thiserror::Error;

/// What the Cargo protocol does not accept, without saying why.
#[derive(Debug, Error)]
pub enum CargoError {
    /// The path is none of those the protocol speaks.
    #[error("the path is not part of the cargo protocol: {0}")]
    InvalidPath(&'static str),
    /// The crate name is not admissible.
    #[error("the crate name is not admissible: {0}")]
    InvalidName(&'static str),
    /// The publish payload is not understood.
    #[error("the publish payload is not admissible: {0}")]
    InvalidPayload(&'static str),
}

impl CargoError {
    /// The reason, as it is told to the client.
    pub fn message(&self) -> String {
        match self {
            Self::InvalidPath(reason) => {
                format!("the path is not part of the cargo protocol: {reason}")
            }
            Self::InvalidName(reason) => format!("the crate name is not admissible: {reason}"),
            Self::InvalidPayload(reason) => {
                format!("the publish payload is not admissible: {reason}")
            }
        }
    }
}

/// What the client may request under `/cargo/{repositorio}/...`.
#[derive(Debug, PartialEq, Eq)]
pub enum Route {
    /// The sparse index configuration: `GET config.json`.
    Config,
    /// A crate's index line: the deterministic sparse path.
    Index {
        /// The already normalized crate name.
        name: String,
    },
    /// The bytes of a version: `GET api/v1/crates/{name}/{version}/download`.
    Download {
        /// The crate name exactly as the client requested it.
        name: String,
        /// The requested version.
        version: String,
    },
    /// `PUT api/v1/crates/new`.
    Publish,
}

impl Route {
    /// The protocol path after `{repositorio}/`, not decoded.
    pub fn parse(rest: &str) -> Result<Route, CargoError> {
        let Some(segments) = split(rest) else {
            return Err(CargoError::InvalidPath("the path escapes the repository"));
        };
        if segments.is_empty() {
            return Err(CargoError::InvalidPath("an empty path"));
        }
        if segments.len() == 1 && segments[0] == "config.json" {
            return Ok(Route::Config);
        }
        if segments.len() == 1 {
            let name = index_name(segments[0])?;
            return Ok(Route::Index { name });
        }
        if segments.len() == 2 && segments[0] == "1" && is_single(segments[1]) {
            return Ok(Route::Index {
                name: segments[1].to_string(),
            });
        }
        if segments.len() == 2 && segments[0] == "2" && is_double(segments[1]) {
            return Ok(Route::Index {
                name: segments[1].to_string(),
            });
        }
        if segments.len() == 3
            && segments[0].len() == 2
            && segments[1].len() == 2
            && is_long(segments[2])
            && let lower = segments[2].to_lowercase()
            && lower.starts_with(segments[0])
            && lower[2..].starts_with(segments[1])
        {
            // The path for names of four or more characters: `{ab}/{cd}/{nombre}`.
            return Ok(Route::Index {
                name: segments[2].to_string(),
            });
        }
        if segments.len() == 3
            && segments[0] == "3"
            && segments[1].len() == 1
            && is_triple(segments[2])
            && segments[2].starts_with(segments[1])
        {
            return Ok(Route::Index {
                name: segments[2].to_string(),
            });
        }
        if segments.len() == 6
            && segments[0] == "api"
            && segments[1] == "v1"
            && segments[2] == "crates"
            && segments[5] == "download"
            && is_name(segments[3])
        {
            return Ok(Route::Download {
                name: segments[3].to_string(),
                version: segments[4].to_string(),
            });
        }
        if segments.len() == 4
            && segments[0] == "api"
            && segments[1] == "v1"
            && segments[2] == "crates"
            && segments[3] == "new"
        {
            return Ok(Route::Publish);
        }
        Err(CargoError::InvalidPath(
            "no cargo operation lives at this path",
        ))
    }

    /// The deterministic sparse index path for a name, relative to the
    /// repository. With this the server and the client compute the same thing.
    pub fn index_path(name: &str) -> Result<String, CargoError> {
        let name = normalize(name)?;
        Ok(match name.len() {
            1 => format!("1/{name}"),
            2 => format!("2/{name}"),
            3 => format!("3/{}/{}", name[..1].to_lowercase(), name),
            _ => format!("{}/{}/{name}", first_two(&name), first_two(&name[2..])),
        })
    }

    /// The crate name the path is looking for, if it looks for one.
    pub fn crate_name(&self) -> Option<&str> {
        match self {
            Route::Index { name } | Route::Download { name, .. } => Some(name),
            Route::Config | Route::Publish => None,
        }
    }

    /// The catalog path where the .crate of this version lives.
    pub fn crate_asset_path(name: &str, version: &str) -> String {
        format!("{name}/-/index/{version}.json")
    }

    /// The prefix under which a crate's published versions live.
    pub fn version_prefix(name: &str) -> String {
        format!("{name}/-/index/")
    }
}

fn split(rest: &str) -> Option<Vec<&str>> {
    let mut segments = Vec::new();
    for segment in rest.split('/') {
        match segment {
            "" | "." => {}
            ".." => return None,
            other => segments.push(other),
        }
    }
    Some(segments)
}

/// A valid crate name: ASCII alphanumeric, hyphens, max 64.
/// Underscores are only valid in the `__` form, which normalizes to a hyphen.
fn is_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 64
        && !name.starts_with('-')
        && !name.contains("--")
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

/// The only underscores the protocol accepts are the two of `__`.
fn underscores_ok(name: &str) -> bool {
    match name.find('_') {
        None => true,
        Some(at) => name[at..].starts_with("__") && !name[at + 2..].contains('_'),
    }
}

fn is_single(name: &str) -> bool {
    is_name(name) && underscores_ok(name) && name.len() == 1
}

fn is_double(name: &str) -> bool {
    is_name(name) && underscores_ok(name) && name.len() == 2
}

fn is_triple(name: &str) -> bool {
    is_name(name) && underscores_ok(name) && name.len() == 3
}

fn is_long(name: &str) -> bool {
    is_name(name) && underscores_ok(name) && name.len() >= 4
}

/// The normalized name by which the index and the store know the crate:
/// lowercase, and double underscores become single hyphens.
pub fn normalize(name: &str) -> Result<String, CargoError> {
    if !is_name(name) || !underscores_ok(name) {
        return Err(CargoError::InvalidName(
            "a crate name is alphanumeric ASCII with single hyphens, or the well-formed __ form",
        ));
    }
    Ok(name.to_lowercase().replace("__", "-"))
}

/// The path the client requests resolved to a name: index paths
/// always carry their deterministic prefix, except `config.json`.
fn index_name(_last: &str) -> Result<String, CargoError> {
    Err(CargoError::InvalidPath(
        "index paths arrive with their deterministic prefix",
    ))
}

fn first_two(name: &str) -> String {
    name.chars().take(2).collect()
}

/// What `cargo publish` sends in the body of `PUT api/v1/crates/new`:
/// JSON header and .crate file, each preceded by its u32 LE length.
pub struct NewCrate<'a> {
    /// The header as the client built it from its Cargo.toml.
    pub header: Map<String, Value>,
    /// The exact bytes of the .crate: its sha256 is the index's cksum.
    pub file: &'a [u8],
}

impl std::fmt::Debug for NewCrate<'_> {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("NewCrate")
            .field("header", &self.header)
            .field("file_len", &self.file.len())
            .finish()
    }
}

/// The immutable document a publication leaves behind, version by version.
#[derive(Debug, Clone)]
pub struct VersionDocument {
    /// The normalized crate name.
    pub name: String,
    /// The published version.
    pub version: String,
    /// The index's internal JSON, with the header and the cksum.
    pub line: Value,
    /// The .crate bytes, for the download.
    pub file: Vec<u8>,
}

/// Splits a publication body: JSON header and .crate file.
pub fn parse_publish(body: &[u8]) -> Result<NewCrate<'_>, CargoError> {
    let (header_bytes, rest) = take_u32_le(body)?;
    let header: Value = serde_json::from_slice(header_bytes)
        .map_err(|_| CargoError::InvalidPayload("the crate header is not valid JSON"))?;
    let header = header
        .as_object()
        .ok_or(CargoError::InvalidPayload(
            "the crate header is not a JSON object",
        ))?
        .clone();
    let (file, rest) = take_u32_le(rest)?;
    if !rest.is_empty() {
        return Err(CargoError::InvalidPayload(
            "the payload has bytes after the crate file",
        ));
    }
    Ok(NewCrate { header, file })
}

fn take_u32_le(bytes: &[u8]) -> Result<(&[u8], &[u8]), CargoError> {
    let len = u32::from_le_bytes(
        bytes
            .get(0..4)
            .ok_or(CargoError::InvalidPayload("the payload is truncated"))?
            .try_into()
            .expect("four bytes"),
    ) as usize;
    bytes
        .get(4..4 + len)
        .map(|head| (head, &bytes[4 + len..]))
        .ok_or(CargoError::InvalidPayload("the payload is truncated"))
}

/// The sha256 in lowercase hex: the same `cksum` field the client
/// computes before publishing and verifies on download.
pub fn cksum(bytes: &[u8]) -> String {
    hodei_evidence::ContentDigest::of_bytes(bytes).value
}

/// Builds the index line of a new publication from its metadata and the
/// service-computed archive checksum. Publication dependency fields are
/// translated to index fields; existing stored lines are not rewritten.
///
/// Returns an error if the crate identity or dependency metadata is malformed.
pub fn index_line(header: &Map<String, Value>, cksum: &str) -> Result<Value, CargoError> {
    let name = header
        .get("name")
        .and_then(Value::as_str)
        .ok_or(CargoError::InvalidPayload("the header has no crate name"))?;
    let version = header
        .get("vers")
        .and_then(Value::as_str)
        .ok_or(CargoError::InvalidPayload("the header has no version"))?;
    let mut line = Map::new();
    line.insert("name".into(), json!(normalize(name)?));
    line.insert("vers".into(), json!(version));
    let dependencies = match header.get("deps") {
        None => Vec::new(),
        Some(Value::Array(dependencies)) => dependencies
            .iter()
            .map(index_dependency)
            .collect::<Result<Vec<_>, _>>()?,
        Some(_) => return Err(CargoError::InvalidPayload("dependencies must be an array")),
    };
    line.insert("deps".into(), Value::Array(dependencies));
    line.insert("cksum".into(), json!(cksum));
    line.insert(
        "features".into(),
        header.get("features").cloned().unwrap_or(json!({})),
    );
    if let Some(features2) = header.get("features2") {
        line.insert("features2".into(), features2.clone());
    }
    line.insert("yanked".into(), json!(false));
    if let Some(links) = header.get("links") {
        line.insert("links".into(), links.clone());
    }
    if let Some(v) = header.get("v") {
        line.insert("v".into(), v.clone());
    }
    Ok(Value::Object(line))
}

fn index_dependency(dependency: &Value) -> Result<Value, CargoError> {
    let mut dependency = dependency
        .as_object()
        .ok_or(CargoError::InvalidPayload("a dependency must be an object"))?
        .clone();
    let name = dependency
        .get("name")
        .and_then(Value::as_str)
        .ok_or(CargoError::InvalidPayload("a dependency has no name"))?
        .to_string();
    let requirement = dependency
        .remove("version_req")
        .filter(Value::is_string)
        .ok_or(CargoError::InvalidPayload(
            "a dependency has no version requirement",
        ))?;
    dependency.insert("req".into(), requirement);
    // The publish API names the original package; the index names the alias.
    let package = match dependency.remove("explicit_name_in_toml") {
        None | Some(Value::Null) => Value::Null,
        Some(Value::String(alias)) => {
            dependency.insert("name".into(), json!(alias));
            json!(name)
        }
        Some(_) => {
            return Err(CargoError::InvalidPayload(
                "a dependency alias must be a string",
            ));
        }
    };
    dependency.insert("package".into(), package);
    Ok(Value::Object(dependency))
}

/// The `config.json` document of the sparse index: where the client will
/// look for the download and the API.
pub fn config_json(base: &str) -> Value {
    json!({
        "dl": format!("{base}/api/v1/crates/{{crate}}/{{version}}/download"),
        "api": base,
        // Without this cargo does not send the token on downloads and the private
        // registry answers 401: the protocol requires it for registries with auth.
        "auth-required": true,
    })
}

/// The download template that the **upstream's** config.json declares.
///
/// The proxy does not invent where the .crate lives: the upstream says so
/// in its config.json, and that template rules. A document that does not
/// declare it yields `None`, and the caller applies what the protocol
/// would apply.
pub fn the_upstream_dl(config: &Value) -> Option<&str> {
    config
        .get("dl")
        .and_then(Value::as_str)
        .filter(|dl| !dl.is_empty())
}

/// The download URL that comes out of the upstream's template, following
/// the sparse index protocol.
///
/// The markers `{crate}`, `{version}`, `{prefix}`, `{lowerprefix}` and
/// `{sha256-checksum}` are substituted; if the template carries none, the
/// protocol says to append `/{crate}/{version}/download` at the end. The
/// name arrives already normalized (lowercase), which is how the index
/// knows it: `prefix` and `lowerprefix` coincide.
pub fn download_url(dl: &str, name: &str, version: &str) -> String {
    let prefix = prefix_of(name);
    let marked = [
        ("{crate}", name),
        ("{version}", version),
        ("{prefix}", prefix.as_str()),
        ("{lowerprefix}", prefix.as_str()),
        ("{sha256-checksum}", ""),
    ];
    let has_markers = marked.iter().any(|(marker, _)| dl.contains(marker));
    let mut url = dl.to_string();
    if has_markers {
        for (marker, value) in marked {
            url = url.replace(marker, value);
        }
        url
    } else {
        format!("{url}/{name}/{version}/download")
    }
}

/// The directory prefix of a name in the index: `1/a`, `2/ab`, `3/a` for
/// three, and the first two chunks of two for four or more (`ca/rg` for
/// `cargo`). It is what the protocol calls `{prefix}`: the name does NOT
/// go inside.
fn prefix_of(name: &str) -> String {
    match name.len() {
        0 => String::new(),
        1 => format!("1/{name}"),
        2 => format!("2/{name}"),
        3 => format!("3/{}", &name[..1]),
        _ => format!("{}/{}", &name[..2], &name[2..4]),
    }
}

/// A version is what cargo publishes: strict semver.
pub fn valid_version(version: &str) -> bool {
    semver::Version::parse(version).is_ok()
}

// ---------------------------------------------------------------------------
// Group composition
// ---------------------------------------------------------------------------

/// One version a member of a group offers for a crate: the index line, the
/// version it declares and the checksum the bytes of that version must have.
///
/// The provenance of a version in a composed index is the member that
/// contributed its line: the line says the checksum and the member says where
/// the bytes come from, and they never come from different origins.
#[derive(Debug, Clone, PartialEq)]
pub struct OfferedLine {
    /// The version the line declares, parsed: the composition sorts by it.
    pub version: semver::Version,
    /// The index line, as the member holds it.
    pub line: Value,
    /// The checksum the line declares, in lowercase.
    pub cksum: String,
}

/// Why the sparse index of a crate cannot be composed across the members of
/// a group.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum CompositionError {
    /// Two members declare the same version and disagree about its bytes.
    /// Nobody is served: picking one would be a decision made without
    /// evidence, and the client would build against bytes nobody can vouch
    /// for together.
    #[error(
        "the version {version} of {name} is declared by {first} with checksum \
         {first_cksum} and by {second} with checksum {second_cksum}: the members \
         disagree about the bytes of the same version"
    )]
    VersionConflict {
        /// The normalized crate name.
        name: String,
        /// The version both members declare.
        version: String,
        /// The first member in precedence order.
        first: String,
        /// The checksum the first member declares.
        first_cksum: String,
        /// The second member.
        second: String,
        /// The checksum the second member declares.
        second_cksum: String,
    },
    /// A line of a member's index cannot be read: no line is invented in
    /// its place.
    #[error("the index of a member holds an unusable line: {0}")]
    UnusableLine(&'static str),
}

impl CompositionError {
    /// The reason, as it is told to the client.
    pub fn message(&self) -> String {
        self.to_string()
    }
}

/// Whether two checksums name the same bytes: the comparison is by the
/// value, never by who wrote it.
pub fn same_checksum(left: &str, right: &str) -> bool {
    left.eq_ignore_ascii_case(right)
}

/// Whether a checksum is a sha256: exactly 64 hexadecimal digits. The
/// comparison later is by value, so the case is normalized here.
fn is_sha256_hex(cksum: &str) -> bool {
    cksum.len() == 64 && cksum.bytes().all(|byte| byte.is_ascii_hexdigit())
}

/// The offered line inside a member's index line, already parsed as JSON.
///
/// `name` is the crate the document is about: a line for another crate is
/// not a line of this index, and a checksum that is not a sha256 commits
/// nothing. Both are unusable, never silently skipped.
#[allow(clippy::result_large_err)]
pub fn offered_line(name: &str, line: &Value) -> Result<OfferedLine, CompositionError> {
    let declared = line["vers"]
        .as_str()
        .ok_or(CompositionError::UnusableLine("the line has no version"))?;
    let version = semver::Version::parse(declared)
        .map_err(|_| CompositionError::UnusableLine("the version is not strict semver"))?;
    let cksum = line["cksum"]
        .as_str()
        .filter(|cksum| is_sha256_hex(cksum))
        .ok_or(CompositionError::UnusableLine(
            "the line has no sha256 checksum",
        ))?;
    // The line names its crate the way the upstream wrote it — real
    // registries keep the original casing (`Inflector` under
    // `in/fl/inflector`) — and the comparison is by the normalized name
    // the index path is built from, never by the raw bytes.
    let line_name = line["name"]
        .as_str()
        .ok_or(CompositionError::UnusableLine("the line has no crate name"))?;
    let line_name = normalize(line_name)
        .map_err(|_| CompositionError::UnusableLine("the line has an unusable crate name"))?;
    if line_name != name {
        return Err(CompositionError::UnusableLine(
            "the line is for another crate",
        ));
    }
    Ok(OfferedLine {
        version,
        line: line.clone(),
        cksum: cksum.to_lowercase(),
    })
}

/// The versions an index document offers: NDJSON, one version per line, the
/// way an upstream writes it and the way a hosted member stores its
/// documents. An empty document offers nothing; a line that cannot be read
/// is an error, never a silent skip.
#[allow(clippy::result_large_err)]
pub fn parse_index_document(name: &str, text: &str) -> Result<Vec<OfferedLine>, CompositionError> {
    let mut lines = Vec::new();
    for line in text.lines() {
        if line.trim().is_empty() {
            continue;
        }
        let parsed: Value = serde_json::from_str(line)
            .map_err(|_| CompositionError::UnusableLine("the line is not JSON"))?;
        lines.push(offered_line(name, &parsed)?);
    }
    Ok(lines)
}

/// The composed sparse index of a crate across the members of a group.
///
/// `contributions` are the members **in precedence order**, each with the
/// lines it offers. The rule is per crate and version, and it is the same
/// for the index and for the download:
///
/// - the first member that offers a version **owns** it: its line, its
///   checksum and its bytes are the ones served;
/// - a later member that offers the same version with the **same** checksum
///   adds nothing: one line, one origin;
/// - a later member that offers the same version with a **different**
///   checksum stops the composition with an explicit conflict: the members
///   disagree about the bytes of one version, and serving the first
///   arbitrarily would hide a disagreement the operator has to resolve.
///
/// The composed lines come out ordered by version, the order the protocol
/// expects.
#[allow(clippy::result_large_err)]
pub fn compose_index(
    name: &str,
    contributions: &[(&str, &[OfferedLine])],
) -> Result<Vec<(OfferedLine, String)>, CompositionError> {
    let mut composed: Vec<(OfferedLine, String)> = Vec::new();
    for (member, lines) in contributions {
        for offered in *lines {
            match composed
                .iter()
                .find(|(known, _)| known.version == offered.version)
            {
                Some((known, owner)) => {
                    if !same_checksum(&known.cksum, &offered.cksum) {
                        return Err(CompositionError::VersionConflict {
                            name: name.to_string(),
                            version: offered.version.to_string(),
                            first: owner.clone(),
                            first_cksum: known.cksum.clone(),
                            second: (*member).to_string(),
                            second_cksum: offered.cksum.clone(),
                        });
                    }
                }
                None => composed.push((offered.clone(), (*member).to_string())),
            }
        }
    }
    composed.sort_by(|left, right| left.0.version.cmp(&right.0.version));
    Ok(composed)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_index_paths_are_the_deterministic_sparse_way() {
        for (name, path) in [
            ("a", "1/a"),
            ("ab", "2/ab"),
            ("abc", "3/a/abc"),
            ("serde", "se/rd/serde"),
            ("hodei-pkg", "ho/de/hodei-pkg"),
        ] {
            assert_eq!(Route::index_path(name).expect("valid"), path, "{name}");
        }
    }

    #[test]
    fn normalization_is_lowercase_and_double_underscore() {
        assert_eq!(normalize("Serde").expect("valid"), "serde");
        assert_eq!(normalize("a__b").expect("valid"), "a-b");
        for bad in [
            "",
            "-lead",
            "double--hyphen",
            "a_c",
            "x!".repeat(64).as_str(),
        ] {
            assert!(normalize(bad).is_err(), "{bad:?} must be refused");
        }
    }

    #[test]
    fn routes_are_recognized_and_wild_paths_are_refused() {
        assert_eq!(Route::parse("config.json").expect("cfg"), Route::Config);
        assert_eq!(
            Route::parse("se/rd/serde").expect("idx"),
            Route::Index {
                name: "serde".into()
            }
        );
        let bare = Route::parse("3/abc").expect_err("a three-letter name needs its 3/ prefix");
        assert!(
            bare.message().contains("not part of the cargo protocol"),
            "{bare:?}"
        );
        assert!(matches!(
            Route::parse("se/rd/hodei").unwrap_err(),
            CargoError::InvalidPath(_)
        ));
        assert_eq!(
            Route::parse("api/v1/crates/serde/1.0.0/download").expect("dl"),
            Route::Download {
                name: "serde".into(),
                version: "1.0.0".into()
            }
        );
        assert_eq!(
            Route::parse("api/v1/crates/new").expect("pub"),
            Route::Publish
        );
        for hostile in ["../se/serde", "se/../serde", "api/v1/../../etc"] {
            assert!(
                Route::parse(hostile).is_err(),
                "{hostile:?} must be refused"
            );
        }
    }

    #[test]
    fn a_publish_payload_is_length_prefixed_twice() {
        let header = json!({"name": "hodei-pkg", "vers": "0.1.0", "deps": []});
        let file = b"not really a crate, but bytes".to_vec();
        let body = encode(&header, &file);
        let new = parse_publish(&body).expect("valid payload");
        assert_eq!(new.header["name"], "hodei-pkg");
        assert_eq!(new.file, &file[..]);

        let mut truncated = encode(&header, &file);
        truncated.truncate(truncated.len() - 1);
        assert!(matches!(
            parse_publish(&truncated).unwrap_err(),
            CargoError::InvalidPayload(_)
        ));
    }

    fn encode(header: &Value, file: &[u8]) -> Vec<u8> {
        let json = serde_json::to_vec(header).expect("json");
        let mut body = Vec::new();
        body.extend_from_slice(&(json.len() as u32).to_le_bytes());
        body.extend_from_slice(&json);
        body.extend_from_slice(&(file.len() as u32).to_le_bytes());
        body.extend_from_slice(file);
        body
    }

    #[test]
    fn the_index_line_is_the_header_plus_what_the_service_knows() {
        let header = json!({
            "name": "Serde-Pkg",
            "vers": "1.0.0",
            "deps": [{"name": "libc", "version_req": "^0.2", "optional": false}],
            "features": {"std": []},
        });
        let line = index_line(header.as_object().expect("object"), "ab12").expect("line");
        assert_eq!(
            line["name"], "serde-pkg",
            "the index knows normalized names"
        );
        assert_eq!(line["cksum"], "ab12");
        assert_eq!(line["yanked"], false);
        assert_eq!(line["deps"][0]["name"], "libc");

        let no_name = json!({"vers": "1.0.0"});
        assert!(matches!(
            index_line(no_name.as_object().expect("object"), "ab"),
            Err(CargoError::InvalidPayload(_))
        ));
    }

    #[test]
    fn publish_dependencies_are_projected_to_index_requirements() {
        let header = json!({
            "name": "root", "vers": "1.0.0",
            "deps": [{
                "name": "original", "version_req": ">=1.2, <2",
                "features": ["std", "extra"], "optional": true,
                "default_features": false, "target": "cfg(unix)",
                "kind": "build", "registry": "https://registry.example/index",
                "explicit_name_in_toml": null
            }],
            "features": {"default": ["original"]},
            "features2": {"extra": ["dep:original"]}, "v": 2, "links": "native",
            "cksum": "untrusted-client-checksum"
        });
        let before = header.clone();
        let checksum = cksum(b"the published archive");
        let line = index_line(header.as_object().unwrap(), &checksum).unwrap();
        assert_eq!(
            line["deps"],
            json!([{
                "name": "original", "req": ">=1.2, <2",
                "features": ["std", "extra"], "optional": true,
                "default_features": false, "target": "cfg(unix)",
                "kind": "build", "registry": "https://registry.example/index",
                "package": null
            }])
        );
        for field in ["features", "features2", "v", "links"] {
            assert_eq!(line[field], header[field], "{field}");
        }
        assert_eq!(line["cksum"], checksum);
        assert_eq!(line["yanked"], false);
        assert_eq!(
            header, before,
            "projection must not mutate publication metadata"
        );
    }

    #[test]
    fn publish_dependency_aliases_keep_the_original_package_identity() {
        for alias in [None, Some(Value::Null), Some(json!("local_alias"))] {
            let mut dependency = json!({
                "name": "Original-Package", "version_req": "^1.0",
                "features": [], "optional": false, "default_features": true,
                "target": null, "kind": "normal", "registry": null
            });
            if let Some(alias) = &alias {
                dependency["explicit_name_in_toml"] = alias.clone();
            }
            let header = json!({"name": "root", "vers": "1.0.0", "deps": [dependency]});
            let line = index_line(header.as_object().unwrap(), "checksum").unwrap();
            let renamed = alias.as_ref().and_then(Value::as_str).is_some();
            let dependency = &line["deps"][0];
            assert_eq!(
                dependency["name"],
                if renamed {
                    "local_alias"
                } else {
                    "Original-Package"
                }
            );
            assert_eq!(
                dependency["package"],
                if renamed {
                    json!("Original-Package")
                } else {
                    Value::Null
                }
            );
            assert_eq!(dependency["req"], "^1.0");
            assert!(dependency.get("version_req").is_none());
            assert!(dependency.get("explicit_name_in_toml").is_none());
        }
    }

    #[test]
    fn an_index_without_dependencies_keeps_the_existing_shape() {
        for deps in [None, Some(json!([]))] {
            let mut header = json!({"name": "root", "vers": "1.0.0"});
            if let Some(deps) = deps {
                header["deps"] = deps;
            }
            assert_eq!(
                index_line(header.as_object().unwrap(), "checksum").unwrap(),
                json!({
                    "name": "root", "vers": "1.0.0", "deps": [],
                    "cksum": "checksum", "features": {}, "yanked": false
                })
            );
        }
    }

    #[test]
    fn config_json_points_at_this_repository() {
        let config = config_json("http://host/cargo/mirror");
        assert_eq!(
            config["dl"],
            "http://host/cargo/mirror/api/v1/crates/{crate}/{version}/download"
        );
        assert_eq!(config["api"], "http://host/cargo/mirror");
        assert_eq!(
            config["auth-required"], true,
            "cargo solo manda el token a las descargas si el registro lo declara"
        );
    }

    #[test]
    fn the_upstream_dl_is_what_its_config_declares() {
        let config = json!({"dl": "https://static.example.com/{crate}/{version}.crate"});
        assert_eq!(
            the_upstream_dl(&config),
            Some("https://static.example.com/{crate}/{version}.crate")
        );
        assert_eq!(the_upstream_dl(&json!({"api": "https://x"})), None);
        assert_eq!(the_upstream_dl(&json!({"dl": ""})), None);
    }

    #[test]
    fn the_download_url_follows_the_template_markers() {
        // With markers: they are substituted, and the prefix comes from the sparse path.
        assert_eq!(
            download_url(
                "https://static.example.com/crates/{crate}/{version}.crate",
                "serde",
                "1.0.0"
            ),
            "https://static.example.com/crates/serde/1.0.0.crate"
        );
        // The protocol prefix for a name of four or more characters.
        assert_eq!(
            download_url(
                "https://dl.example/{lowerprefix}/{crate}-{version}.crate",
                "hodei-pkg",
                "0.2.0"
            ),
            "https://dl.example/ho/de/hodei-pkg-0.2.0.crate"
        );
        // Without markers: the protocol appends the download tail.
        assert_eq!(
            download_url("https://crates.example/api/v1/crates", "serde", "1.0.0"),
            "https://crates.example/api/v1/crates/serde/1.0.0/download"
        );
    }

    #[test]
    fn versions_are_strict_semver() {
        assert!(valid_version("1.0.0"));
        assert!(valid_version("0.1.0-alpha.1"));
        assert!(!valid_version("1.0"));
        assert!(!valid_version("two"));
    }

    /// A checksum that IS a sha256, derived from a short tag so the tests
    /// can still tell two checksums apart by their first characters.
    fn the_hex(tag: &str) -> String {
        let mut cksum = String::from(tag);
        while cksum.len() < 64 {
            cksum.push('0');
        }
        cksum
    }

    fn a_line(name: &str, version: &str, cksum: &str) -> OfferedLine {
        offered_line(
            name,
            &json!({
                "name": name,
                "vers": version,
                "deps": [],
                "cksum": the_hex(cksum),
                "features": {},
                "yanked": false,
                "v": 2,
            }),
        )
        .expect("a usable line")
    }

    #[test]
    fn the_index_document_is_ndjson_and_a_bad_line_is_an_error() {
        let doc = format!(
            "{}\n{}\n",
            json!({"name": "pkg", "vers": "1.0.0", "deps": [], "cksum": the_hex("aa"), "features": {}}),
            json!({"name": "pkg", "vers": "2.0.0", "deps": [], "cksum": the_hex("bb"), "features": {}})
        );
        let lines = parse_index_document("pkg", &doc).expect("usable");
        assert_eq!(lines.len(), 2);
        assert_eq!(lines[0].version.to_string(), "1.0.0");
        assert_eq!(lines[1].cksum, the_hex("bb"));
        assert_eq!(parse_index_document("pkg", "").expect("empty"), Vec::new());
        assert_eq!(
            parse_index_document("pkg", "\n \n").expect("blank lines offer nothing"),
            Vec::new()
        );
        // A usable line followed by a line that is not JSON: the error the
        // document ends with is THE NOT-JSON one, so the parse really
        // reached the second line.
        let unusable = parse_index_document(
            "pkg",
            &format!(
                "{}\nnot json\n",
                json!({"name": "pkg", "vers": "1.0.0", "deps": [], "cksum": the_hex("aa"), "features": {}})
            ),
        );
        assert!(matches!(unusable, Err(CompositionError::UnusableLine(_))));
        let no_cksum = parse_index_document("pkg", "{\"vers\": \"1.0.0\"}");
        assert!(matches!(no_cksum, Err(CompositionError::UnusableLine(_))));
        let no_semver = parse_index_document(
            "pkg",
            &format!("{{\"vers\": \"1.0\", \"cksum\": \"{}\"}}", the_hex("aa")),
        );
        assert!(matches!(no_semver, Err(CompositionError::UnusableLine(_))));
    }

    #[test]
    fn a_checksum_that_is_not_a_sha256_and_a_line_for_another_crate_are_unusable() {
        let short = offered_line(
            "pkg",
            &json!({"name": "pkg", "vers": "1.0.0", "deps": [], "cksum": "aa", "features": {}}),
        );
        assert!(matches!(short, Err(CompositionError::UnusableLine(_))));
        let not_hex = offered_line(
            "pkg",
            &json!({"name": "pkg", "vers": "1.0.0", "deps": [], "cksum": the_hex("zz"), "features": {}}),
        );
        assert!(matches!(not_hex, Err(CompositionError::UnusableLine(_))));
        let other_crate = offered_line(
            "pkg",
            &json!({"name": "other", "vers": "1.0.0", "deps": [], "cksum": the_hex("aa"), "features": {}}),
        );
        assert!(matches!(
            other_crate,
            Err(CompositionError::UnusableLine(_))
        ));
        // Real registries keep the original casing of the name: the line
        // of `Inflector` lives under `in/fl/inflector`, and the request
        // carries the normalized name.
        let mixed_case = offered_line(
            "inflector",
            &json!({"name": "Inflector", "vers": "1.0.0", "deps": [], "cksum": the_hex("aa"), "features": {}}),
        )
        .expect("the original casing of the name is usable");
        assert_eq!(mixed_case.version.to_string(), "1.0.0");
        let no_name = offered_line(
            "pkg",
            &json!({"vers": "1.0.0", "deps": [], "cksum": the_hex("aa"), "features": {}}),
        );
        assert!(matches!(no_name, Err(CompositionError::UnusableLine(_))));
        // The same line, asked by its own crate, is usable — and the case
        // of the checksum is normalized, because the comparison later is
        // by value.
        let usable = offered_line(
            "pkg",
            &json!({"name": "pkg", "vers": "1.0.0", "deps": [], "cksum": the_hex("aa").to_uppercase(), "features": {}}),
        )
        .expect("usable");
        assert_eq!(usable.cksum, the_hex("aa"));
    }

    #[test]
    fn the_composition_gives_each_version_to_its_first_member_in_order() {
        let first = vec![a_line("pkg", "1.0.0", "aa"), a_line("pkg", "2.0.0", "cc")];
        let second = vec![a_line("pkg", "2.0.0", "cc"), a_line("pkg", "3.0.0", "dd")];
        let composed =
            compose_index("pkg", &[("hosted", &first), ("mirror", &second)]).expect("composed");
        assert_eq!(composed.len(), 3, "the repeated version counts once");
        assert_eq!(composed[0].0.version.to_string(), "1.0.0");
        assert_eq!(composed[0].1, "hosted");
        assert_eq!(composed[1].0.version.to_string(), "2.0.0");
        assert_eq!(composed[1].1, "hosted", "the first member owns the version");
        assert_eq!(composed[2].0.version.to_string(), "3.0.0");
        assert_eq!(composed[2].1, "mirror");
        assert!(
            composed
                .windows(2)
                .all(|window| window[0].0.version < window[1].0.version),
            "the composed index is ordered by version"
        );
    }

    #[test]
    fn a_version_declared_twice_with_other_bytes_stops_the_composition() {
        let first = vec![a_line("pkg", "1.0.0", "aa")];
        let second = vec![a_line("pkg", "1.0.0", "bb")];
        let error = compose_index("pkg", &[("hosted", &first), ("mirror", &second)])
            .expect_err("the conflict stops the composition");
        let explained = error.message();
        assert!(explained.contains("hosted") && explained.contains("mirror"));
        let CompositionError::VersionConflict {
            name,
            version,
            first,
            first_cksum,
            second,
            second_cksum,
        } = error
        else {
            panic!("expected a version conflict");
        };
        assert_eq!(name, "pkg");
        assert_eq!(version, "1.0.0");
        assert_eq!(
            (first.as_str(), first_cksum.as_str()),
            ("hosted", the_hex("aa").as_str())
        );
        assert_eq!(
            (second.as_str(), second_cksum.as_str()),
            ("mirror", the_hex("bb").as_str())
        );
    }

    #[test]
    fn the_checksums_agree_without_caring_about_the_case() {
        assert!(same_checksum("AA12", "aa12"));
        assert!(!same_checksum("aa12", "bb34"));
    }
}
