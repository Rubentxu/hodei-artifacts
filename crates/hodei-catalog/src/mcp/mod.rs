//! The MCP descriptor registry: the domain of the `server.json` documents.
//!
//! A **descriptor registry** is not a package format. It is a registry of
//! *descriptors*: documents that say which server exists, which version of
//! it exists, and where the package that carries it can be fetched from.
//! The descriptors live in the catalog as ordinary assets of a repository
//! of the account, and the **capability** of serving them is a profile of
//! the deployment, declared apart from the physical formats.
//!
//! # The contract is the upstream one
//!
//! The documents are the `server.json` of the MCP Registry contract v0.1,
//! and they are validated against the **fixed** schema of that contract
//! ([`schema`]). The read surface speaks the v0.1 dialect: the paths, the
//! filters, the cursor and the shape of the answers are the ones of the
//! contract, so that a client written for the contract finds here what it
//! expects to find.
//!
//! # The namespace belongs to the account
//!
//! The contract names a server `namespace/name`. The upstream registry
//! binds a namespace to a domain, and proves the ownership with DNS or
//! with GitHub. A private registry does not need to copy that identity
//! flow to have namespaces: it has **accounts**, and an account owns
//! **one** namespace, derived from its own identifier
//! ([`namespace_of_account`]). A descriptor whose namespace is not the
//! namespace of the account that publishes it is refused: the namespace of
//! one account is not publishable by another.
//!
//! # What the registry does not do
//!
//! It does not run a server, does not install a package, does not rewrite
//! a signature and does not keep a credential. It publishes a document,
//! checks that the packages it points at are really there, and serves the
//! document.
//!
//! # The publication profile is closed
//!
//! What a publisher may write is **declared and enumerated** in
//! [`profile`]: a set of controlled values and a set of reference slots.
//! Everything else is refused before anything is written, and the reason
//! is not a heuristic about what a text looks like: it is that there is
//! no slot where free text could be written at all.

pub mod group;
pub mod mirror;
pub mod profile;
pub mod schema;

use std::cmp::Ordering;
use std::collections::BTreeMap;

use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::conformance::Accreditation;
use crate::model::RepositoryFormat;

/// The version of the contract this registry speaks.
pub const API_VERSION: &str = "v0.1";

/// The key of the catalog repository that holds the descriptors of an account.
///
/// The descriptors of an account live in a repository of that account, so
/// that the catalog, the audit trail and the garbage collector know about
/// them without knowing about MCP. It is a repository of the `raw` format:
/// a descriptor is a document at a path, and the MCPB bundles it points at
/// are raw artifacts served by the raw surface.
pub const REGISTRY_REPOSITORY_KEY: &str = "mcp-registry";

/// The maximum length of the name of a server.
pub const MAX_NAME_LEN: usize = 200;

/// The maximum length of a version.
pub const MAX_VERSION_LEN: usize = 255;

/// The maximum length of the namespace of an account.
pub const MAX_NAMESPACE_LEN: usize = 128;

/// The default number of records a listing brings.
pub const DEFAULT_LIMIT: usize = 30;

/// The maximum number of records a listing brings.
pub const MAX_LIMIT: usize = 100;

/// The minimum length of a search, in characters.
///
/// The upstream registry refuses a shorter search with a `422` before it
/// looks at anything: a search of one or two characters is not a search,
/// and answering it with everything is not what was asked.
pub const MIN_SEARCH_LEN: usize = 3;

/// The name of a server: a namespace and a name inside it.
///
/// The shape is the one of the contract: exactly one slash, and the two
/// halves are written with the characters the contract allows. A name
/// that walks up the tree (`../admin`) is not a name, and it is refused
/// before it is used to build a path.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct ServerName {
    namespace: String,
    name: String,
    full: String,
}

impl ServerName {
    /// The name of a server, if it is one.
    pub fn parse(text: &str) -> Result<Self, NameError> {
        if text.is_empty() || text.len() > MAX_NAME_LEN {
            return Err(NameError::Shape);
        }
        let Some((namespace, name)) = text.split_once('/') else {
            return Err(NameError::Shape);
        };
        if name.contains('/') {
            return Err(NameError::Shape);
        }
        if !namespace_is_sane(namespace) {
            return Err(NameError::Namespace);
        }
        if !name_is_sane(name) {
            return Err(NameError::Name);
        }
        Ok(Self {
            namespace: namespace.to_string(),
            name: name.to_string(),
            full: text.to_string(),
        })
    }

    /// The namespace of the server.
    pub fn namespace(&self) -> &str {
        &self.namespace
    }

    /// The name of the server inside its namespace.
    pub fn name(&self) -> &str {
        &self.name
    }

    /// The name as it is written: `namespace/name`.
    pub fn as_str(&self) -> &str {
        &self.full
    }
}

impl std::fmt::Display for ServerName {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}/{}", self.namespace, self.name)
    }
}

/// Why a name is not the name of a server.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum NameError {
    /// The name does not have the shape of the contract.
    #[error("the name is not a namespace and a name")]
    Shape,
    /// The namespace is not usable.
    #[error("the namespace is not valid")]
    Namespace,
    /// The name inside the namespace is not usable.
    #[error("the name of the server is not valid")]
    Name,
}

fn namespace_is_sane(namespace: &str) -> bool {
    !namespace.is_empty()
        && namespace.len() <= MAX_NAMESPACE_LEN
        && namespace != "."
        && namespace != ".."
        && namespace.chars().all(|character| {
            character.is_ascii_alphanumeric() || character == '.' || character == '-'
        })
}

const MAX_SERVER_COMPONENT_LEN: usize = 100;

fn name_is_sane(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= MAX_SERVER_COMPONENT_LEN
        && name != "."
        && name != ".."
        && !name.contains("..")
        && name.chars().all(|character| {
            character.is_ascii_alphanumeric()
                || character == '.'
                || character == '_'
                || character == '-'
        })
}

/// The namespace of an account.
///
/// Valid account identifiers preserve case and `-`; `_` maps to `.`, which
/// cannot occur in an account identifier. This is reversible and keeps the
/// namespace within the MCP character and length limits. Invalid account
/// identifiers return `None`.
pub fn namespace_of_account(account: &str) -> Option<String> {
    if account.is_empty()
        || account.len() > MAX_NAMESPACE_LEN
        || !account.as_bytes()[0].is_ascii_alphanumeric()
        || !account
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || c == b'_' || c == b'-')
    {
        return None;
    }
    Some(account.replace('_', "."))
}

/// Whether a version is a version and not a range.
///
/// The contract rejects ranges: a version is a version, and `^1.2.3` is a
/// range that names several versions at once. A registry that stored a
/// range would publish a version that does not exist.
pub fn version_is_sane(version: &str) -> bool {
    if version.is_empty() || version.len() > MAX_VERSION_LEN {
        return false;
    }
    if version == "latest" {
        return false;
    }
    if version
        .chars()
        .any(|character| character.is_whitespace() || character.is_control())
    {
        return false;
    }
    if version.contains(['^', '~', '>', '<', '*', '/', '\\', ':']) {
        return false;
    }
    let segments: Vec<&str> = version.split('.').collect();
    if segments.len() > 1
        && segments[1..]
            .iter()
            .any(|segment| segment.eq_ignore_ascii_case("x"))
    {
        return false;
    }
    true
}

/// The rank of a version for the choice of the latest one.
///
/// The rank is decided **per version**, not per pair of versions: a
/// version is categorized once (semantic or not) and the comparison never
/// parses a version again. A comparator that parses inside the
/// comparison is the one that panicked in a `sort_by` with twenty-one
/// elements in this repository (HSP-378): the panic does not belong to a
/// rule, it belongs to a shape.
#[derive(Debug, Clone)]
pub enum VersionRank {
    /// A semantic version: it always beats a version that is not one.
    Semantic {
        /// The version, parsed.
        version: semver::Version,
        /// When it was published: it settles a tie between two versions
        /// with the same semantic version, and it settles it **towards
        /// the older one**.
        published_at: DateTime<Utc>,
    },
    /// A version that is not a semantic version: the moment of the
    /// publication decides between two of them, and it decides it
    /// **towards the newer one**.
    Other {
        /// When it was published.
        published_at: DateTime<Utc>,
        /// The version as it is written: it settles a tie between two
        /// versions published in the same instant.
        version: String,
    },
}

impl VersionRank {
    /// The rank of a version, with the rule of the upstream.
    pub fn of(version: &str, published_at: DateTime<Utc>) -> Self {
        match parse_a_semantic_version(version) {
            Some(parsed) => Self::Semantic {
                version: parsed,
                published_at,
            },
            None => Self::Other {
                published_at,
                version: version.to_string(),
            },
        }
    }
}

impl Ord for VersionRank {
    /// The comparison of two ranks, with the rule of the upstream.
    ///
    /// The two branches of the comparison settle a tie of the same
    /// precedence in **opposite** directions, and that is the rule of the
    /// upstream, not a quirk of this port:
    ///
    /// - between two **semantic** versions the upstream compares the
    ///   precedence and nothing more: `CompareVersions` does not look at
    ///   the date when both are semantic. A tie of precedence (two
    ///   versions that differ only in the build metadata, or only in the
    ///   `v` prefix) is `0`, and the **publication** path of the upstream
    ///   only unmarks the incumbent when the comparison is **strictly**
    ///   greater (`isNewLatest = CompareVersions(...) > 0`): on a tie the
    ///   incumbent keeps the mark. The incumbent is the **first
    ///   published** of the group, so the tie is settled towards the
    ///   oldest one.
    /// - between two versions that are **not** semantic the comparison of
    ///   the upstream does look at the date, and the most recent one is
    ///   the greater.
    fn cmp(&self, other: &Self) -> Ordering {
        match (self, other) {
            (
                Self::Semantic {
                    version: one,
                    published_at: one_at,
                },
                Self::Semantic {
                    version: two,
                    published_at: two_at,
                },
            ) => precedence(one, two).then_with(|| two_at.cmp(one_at)),
            (Self::Semantic { .. }, Self::Other { .. }) => Ordering::Greater,
            (Self::Other { .. }, Self::Semantic { .. }) => Ordering::Less,
            (
                Self::Other {
                    published_at: one_at,
                    version: one,
                },
                Self::Other {
                    published_at: two_at,
                    version: two,
                },
            ) => one_at.cmp(two_at).then_with(|| one.cmp(two)),
        }
    }
}

impl PartialOrd for VersionRank {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

/// The equality of a rank is the equality of its comparison.
///
/// `Ord` says that two ranks are the same when their comparison says
/// `Equal`, and `PartialEq` has to say the same thing: a `PartialEq`
/// that compares the build metadata of a version while the comparison
/// ignores it would break the contract of `Ord`, and with it every map
/// whose key is a rank.
impl PartialEq for VersionRank {
    fn eq(&self, other: &Self) -> bool {
        self.cmp(other) == Ordering::Equal
    }
}

impl Eq for VersionRank {}

/// The precedence of two semantic versions, the way the upstream compares.
///
/// The upstream compares with `golang.org/x/mod/semver`, and that
/// comparison **does not look at the build metadata**: `Compare` walks
/// the major, the minor, the patch and the prerelease, and the build is
/// not one of them. Two versions that differ only in the build have the
/// same precedence.
///
/// The `Ord` that the `semver` crate derives is a different thing: it
/// walks the build metadata too, so `1.0.0+build.7` would beat
/// `1.0.0`. That is not the rule of the upstream, and it is observable:
/// the upstream's own OpenAPI documents a version with build metadata
/// (`1.0.0+20130313144700`) and the schema of the upstream does not
/// put a pattern on `version`, so a version with a build reaches the
/// registry.
fn precedence(one: &semver::Version, two: &semver::Version) -> Ordering {
    one.cmp_precedence(two)
}

/// Whether a version is a semantic version, with the rule of the upstream.
///
/// The upstream accepts an optional `v` prefix and demands exactly three
/// parts (`major.minor.patch`), with an optional prerelease and an
/// optional build. A version with two parts (`1.2`) or with four (`1.2.3.4`)
/// is not a semantic version.
pub fn is_a_semantic_version(version: &str) -> bool {
    parse_a_semantic_version(version).is_some()
}

/// The version, parsed, when it is a semantic version.
///
/// The `v` prefix that the upstream accepts is removed before the parse,
/// because the parser of this workspace does not take it.
fn parse_a_semantic_version(version: &str) -> Option<semver::Version> {
    let without_prefix = version.strip_prefix('v').unwrap_or(version);
    semver::Version::parse(without_prefix).ok()
}

/// The latest version of every server, with the rule of the upstream.
///
/// The rule is the one of the upstream registry **as it is observed after
/// publishing**, which is the stable state:
///
/// 1. two semantic versions are compared as semantic versions, and **the
///    build metadata does not count**: the upstream compares with
///    `golang.org/x/mod/semver`, whose `Compare` walks the major, the
///    minor, the patch and the prerelease, and whose `Canonical`
///    discards the build. `1.0.0+build.7` and `1.0.0` have the same
///    precedence;
/// 2. a semantic version always beats one that is not;
/// 3. two versions that are not semantic are ordered by the moment of
///    their publication, and **the most recent one wins**;
/// 4. **a tie of precedence goes to the oldest publication of the
///    group**. Between two semantic versions the upstream's comparison
///    does not look at the date at all, so a tie is a tie, and the
///    **publication** path of the upstream only takes the mark away from
///    the incumbent when the new version beats it *strictly*
///    (`isNewLatest = CompareVersions(...) > 0`): in a tie the incumbent
///    keeps it, and the incumbent is the first published of the group.
///
/// The **order of the listing** is a different thing and does not follow
/// this rule: the listing of the versions of a server is ordered by the
/// moment of the publication, and the latest version may well not be the
/// first of that list.
pub fn the_latest_versions<'a, I>(versions: I) -> BTreeMap<String, String>
where
    I: IntoIterator<Item = (&'a str, &'a str, DateTime<Utc>)>,
{
    let mut latest: BTreeMap<String, (&'a str, VersionRank)> = BTreeMap::new();
    for (name, version, published_at) in versions {
        let rank = VersionRank::of(version, published_at);
        match latest.get(name) {
            Some((_, best)) if *best >= rank => {}
            _ => {
                latest.insert(name.to_string(), (version, rank));
            }
        }
    }
    latest
        .into_iter()
        .map(|(name, (version, _))| (name, version.to_string()))
        .collect()
}

/// The path of the asset that holds a descriptor.
pub fn asset_path(namespace: &str, name: &str, version: &str) -> String {
    format!("servers/{namespace}/{name}/{version}/server.json")
}

/// The name and the version that the path of a descriptor carries.
///
/// The path of a descriptor is `servers/{namespace}/{name}/{version}/server.json`
/// and the coordinates of the asset that holds it are the name of the
/// server and its version. **Both** at the same time is the mark of a
/// descriptor that this registry published: the raw surface names an
/// asset after its own path and its own digest, so a file that another
/// surface wrote cannot carry that mark, whatever its bytes say.
///
/// It is the reason the reading surface can serve a set of descriptors
/// without trusting the bytes of the files it finds: it serves the ones
/// this registry composed, and nothing else.
pub fn the_descriptor_at(path: &str) -> Option<(String, String)> {
    let rest = path.strip_prefix("servers/")?;
    let mut segments = rest.split('/');
    let namespace = segments.next()?;
    let name = segments.next()?;
    let version = segments.next()?;
    if segments.next()? != "server.json" || segments.next().is_some() {
        return None;
    }
    if !namespace_is_sane(namespace) || !name_is_sane(name) || !version_is_sane(version) {
        return None;
    }
    Some((format!("{namespace}/{name}"), version.to_string()))
}

/// The kinds of registry a package may come from.
///
/// It is the enumeration of the deployment: a package that names another
/// kind of registry is refused before it is stored, because the registry
/// does not know how to resolve it and would have to answer "external"
/// about a thing it does not even understand.
pub const REGISTRY_TYPES: &[&str] = &["npm", "pypi", "cargo", "nuget", "oci", "mcpb"];

/// The format of the deployment that serves a kind of package.
///
/// The MCPB bundle is served as **raw**: it is an archive at a path, and
/// the raw surface is what serves it.
pub fn the_format_of(registry_type: &str) -> Option<RepositoryFormat> {
    match registry_type.to_ascii_lowercase().as_str() {
        "npm" => Some(RepositoryFormat::Npm),
        "pypi" => Some(RepositoryFormat::PyPi),
        "cargo" => Some(RepositoryFormat::Cargo),
        "nuget" => Some(RepositoryFormat::NuGet),
        "oci" => Some(RepositoryFormat::Oci),
        "mcpb" => Some(RepositoryFormat::Raw),
        _ => None,
    }
}

/// The grammar of the key of a repository of this deployment.
///
/// A key is a **name**: it carries no slash, no escaping, no whitespace
/// and no symbol that another system could read as a separator. It is the
/// one grammar every surface of the deployment reads a repository key
/// with, and it lives here so that there is one truth about it.
pub fn repository_key_is_sane(key: &str) -> bool {
    !key.is_empty()
        && key.len() <= 128
        && key != "."
        && key != ".."
        && key.chars().all(|character| {
            character.is_ascii_alphanumeric() || matches!(character, '-' | '_' | '.')
        })
}

/// Whether an identifier is the identifier of a package of a registry.
///
/// The identifier is a **reference slot**: it names a package that exists
/// somewhere, and the name of a package has a grammar per ecosystem. The
/// grammar is the one the deployment **itself** reads that name with when
/// it resolves the package, so a package that is named the way this
/// deployment would name it is accepted and anything else is refused:
/// there is no second grammar that could disagree with the first.
///
/// - npm, PyPI, Cargo and NuGet name a package, and the grammar is the
///   one of the ecosystem as the deployment reads it;
/// - an image **is** the repository that holds it, so the identifier is
///   the key of a repository of the account ([`repository_key_is_sane`]);
/// - the MCPB bundle is not a name but an address. It is checked as an
///   address by the profile, and this function says `false` for it.
///
/// The rule is not there to be strict with the ecosystem: it is there
/// because a name is a **name** and a free text is not. A credential
/// written in this slot has characters that no name of any ecosystem
/// admits, and it is refused before it is stored.
pub fn the_identifier_is_sane(registry_type: &str, identifier: &str) -> bool {
    // A name is stored as it is read. Some grammars read around the
    // whitespace (PyPI trims); the profile does not, because an identifier
    // that arrives padded is stored padded and served padded.
    if identifier.trim() != identifier || identifier.chars().any(char::is_control) {
        return false;
    }
    match registry_type.to_ascii_lowercase().as_str() {
        // The names that already exist are accepted as they are: a proxy
        // serves what the upstream published, and the upstream published
        // names with capital letters before the rule of the new packages
        // was written.
        "npm" => crate::npm::PackageName::parse(identifier, false).is_ok(),
        "pypi" => crate::pypi::ProjectName::parse(identifier).is_ok(),
        "cargo" => crate::cargo::normalize(identifier).is_ok(),
        "nuget" => crate::nuget::valid_id(identifier).is_ok(),
        "oci" => repository_key_is_sane(identifier),
        _ => false,
    }
}

/// The canonical bytes of a descriptor.
///
/// The bytes are the ones the digest is computed over: the document
/// written back with its keys **in order**. Two publications of the same
/// document have the same digest, whatever the order the keys arrived in,
/// and a publication that changes the document has another digest.
///
/// The order is imposed here and not taken from the serializer: the
/// workspace builds `serde_json` with `preserve_order`, so a plain
/// serialization would keep the order the keys arrived in and the digest
/// would depend on how the client wrote the document.
pub fn canonical_bytes(document: &Value) -> Vec<u8> {
    let mut out = Vec::new();
    write_canonical(document, &mut out);
    out
}

fn write_canonical(value: &Value, out: &mut Vec<u8>) {
    match value {
        Value::Object(fields) => {
            let mut names: Vec<&String> = fields.keys().collect();
            names.sort();
            out.push(b'{');
            for (index, name) in names.into_iter().enumerate() {
                if index > 0 {
                    out.push(b',');
                }
                out.extend_from_slice(
                    serde_json::to_string(name)
                        .unwrap_or_else(|_| "\"\"".to_string())
                        .as_bytes(),
                );
                out.push(b':');
                write_canonical(&fields[name], out);
            }
            out.push(b'}');
        }
        Value::Array(items) => {
            out.push(b'[');
            for (index, item) in items.iter().enumerate() {
                if index > 0 {
                    out.push(b',');
                }
                write_canonical(item, out);
            }
            out.push(b']');
        }
        other => out.extend_from_slice(&serde_json::to_vec(other).unwrap_or_default()),
    }
}

/// A cursor of the listing.
///
/// The cursor is the name and the version of the last record of the page
/// before. It is opaque for the client: it is read back as it was given
/// and it is never built by hand.
///
/// A walk of a **group** of catalogs reads more than one member at a
/// time, and the position of that walk belongs to the group: the cursor
/// carries the key of the group that produced it, so the continuation
/// of a walk of one group is never read as the continuation of a walk of
/// another one. The key travels **encoded**, so the cursor keeps the
/// shape of an opaque token and the separator of the scope cannot be
/// confused with the separator of the identity.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Cursor {
    /// The server the record belongs to.
    pub name: String,
    /// The version of the record.
    pub version: String,
    /// The scope the cursor belongs to: the key of the group whose walk
    /// produced it. `None` is a cursor of the private registry or of the
    /// mirror, which read one catalog at a time.
    pub scope: Option<String>,
}

/// The separator between the encoded scope of a cursor and its identity:
/// a character that a name and a version never carry.
const THE_SCOPE_SEPARATOR: char = '@';

impl Cursor {
    /// The cursor of a record.
    pub fn of(name: &str, version: &str) -> Self {
        Self {
            name: name.to_string(),
            version: version.to_string(),
            scope: None,
        }
    }

    /// The cursor of a record of a scope: the group whose walk produced
    /// it.
    pub fn of_scope(scope: &str, name: &str, version: &str) -> Self {
        Self {
            name: name.to_string(),
            version: version.to_string(),
            scope: Some(scope.to_string()),
        }
    }

    /// The cursor, as it goes on the wire.
    pub fn as_str(&self) -> String {
        match &self.scope {
            None => format!("{}:{}", self.name, self.version),
            Some(scope) => {
                let scope = URL_SAFE_NO_PAD.encode(scope.as_bytes());
                format!(
                    "{scope}{separator}{name}:{version}",
                    separator = THE_SCOPE_SEPARATOR,
                    name = self.name,
                    version = self.version
                )
            }
        }
    }

    /// The cursor that arrives on the wire.
    pub fn parse(text: &str) -> Option<Self> {
        let (scope, identity) = match text.split_once(THE_SCOPE_SEPARATOR) {
            None => (None, text),
            Some((scope, identity)) => {
                let scope = URL_SAFE_NO_PAD.decode(scope.as_bytes()).ok()?;
                let scope = String::from_utf8(scope).ok()?;
                (Some(scope), identity)
            }
        };
        let (name, version) = identity.split_once(':')?;
        if name.is_empty() || version.is_empty() {
            return None;
        }
        Some(Self {
            name: name.to_string(),
            version: version.to_string(),
            scope,
        })
    }
}

/// The query of a listing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ListQuery {
    /// Where the page starts.
    pub cursor: Option<Cursor>,
    /// How many records the page brings.
    pub limit: usize,
    /// The text the names are searched with.
    pub search: Option<String>,
    /// The version the records are filtered by: `latest` or an exact one.
    pub version: Option<String>,
    /// The moment the records are filtered from.
    pub updated_since: Option<DateTime<Utc>>,
    /// Whether the deleted records are in the answer.
    ///
    /// The registry does not delete: a descriptor that is published is
    /// published for good, and the raw surface cannot delete it either
    /// because the repository of the descriptors is reserved. The flag
    /// is parsed so that a client of the contract that sends it is not
    /// refused, and it does not change the answer.
    pub include_deleted: bool,
}

impl Default for ListQuery {
    fn default() -> Self {
        Self {
            cursor: None,
            limit: DEFAULT_LIMIT,
            search: None,
            version: None,
            updated_since: None,
            include_deleted: false,
        }
    }
}

/// Why a query is not a query of the contract.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum QueryError {
    /// The query says something that cannot be answered.
    #[error("the query is not valid: {0}")]
    Invalid(String),
    /// The search is too short to be a search.
    #[error("the search must have at least {MIN_SEARCH_LEN} characters")]
    ShortSearch,
}

/// The query of a listing, as it arrives on the wire.
impl ListQuery {
    /// The query, with the parameters that arrived.
    ///
    /// The values arrive already decoded: the router hands them over
    /// decoded, and a value that cannot be decoded never arrives here.
    pub fn from_parameters(
        cursor: Option<&str>,
        limit: Option<&str>,
        search: Option<&str>,
        version: Option<&str>,
        updated_since: Option<&str>,
        include_deleted: Option<&str>,
    ) -> Result<Self, QueryError> {
        let limit = match limit {
            None => DEFAULT_LIMIT,
            Some(text) => {
                let parsed: usize = text
                    .trim()
                    .parse()
                    .map_err(|_| QueryError::Invalid("the limit is not a number".to_string()))?;
                if !(1..=MAX_LIMIT).contains(&parsed) {
                    return Err(QueryError::Invalid(format!(
                        "the limit must be between 1 and {MAX_LIMIT}"
                    )));
                }
                parsed
            }
        };
        let cursor = match cursor {
            None => None,
            Some("") => None,
            Some(text) => Some(Cursor::parse(text).ok_or_else(|| {
                QueryError::Invalid("the cursor is not a cursor of this registry".to_string())
            })?),
        };
        let search = match search {
            None => None,
            Some(text) => {
                let trimmed = text.trim();
                if trimmed.is_empty() {
                    None
                } else {
                    if trimmed.chars().count() < MIN_SEARCH_LEN {
                        return Err(QueryError::ShortSearch);
                    }
                    Some(trimmed.to_string())
                }
            }
        };
        let version = match version {
            None => None,
            Some(text) if text.trim().is_empty() => None,
            Some(text) => Some(text.trim().to_string()),
        };
        let updated_since = match updated_since {
            None => None,
            Some(text) if text.trim().is_empty() => None,
            Some(text) => Some(
                DateTime::parse_from_rfc3339(text.trim())
                    .map_err(|_| {
                        QueryError::Invalid("the moment is not an RFC3339 timestamp".to_string())
                    })?
                    .with_timezone(&Utc),
            ),
        };
        let include_deleted = match include_deleted {
            None => false,
            Some(text) => match text.trim().to_ascii_lowercase().as_str() {
                "true" | "1" => true,
                "false" | "0" => false,
                _ => {
                    return Err(QueryError::Invalid(
                        "the flag of the deleted records is not a boolean".to_string(),
                    ));
                }
            },
        };
        Ok(Self {
            cursor,
            limit,
            search,
            version,
            updated_since,
            include_deleted,
        })
    }

    /// Whether the query asks for the latest version of every server.
    pub fn asks_for_latest(&self) -> bool {
        self.version.as_deref() == Some("latest")
    }
}

/// The profile of the descriptor registry.
///
/// It is a **profile** and not a format: a format is what a repository
/// holds, and the descriptor registry is a capability that serves
/// documents about other formats. Declaring it here, apart from the
/// matrix of the formats, is what keeps the two apart.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Profile {
    /// The name of the profile.
    pub name: &'static str,
    /// What the profile is.
    pub kind: &'static str,
    /// The dialect the profile speaks.
    pub dialect: &'static str,
    /// How the profile is accredited.
    pub accreditation: Accreditation,
    /// What the profile does not do.
    pub note: &'static str,
}

/// The profile of the descriptor registry of this release.
pub const PROFILE: Profile = Profile {
    name: "mcp-descriptor-registry",
    kind: "descriptor_registry",
    dialect: "mcp-registry-v0.1",
    // The registry speaks the contract of the upstream registry and is
    // verified with a client that speaks it. It is **not** accredited with
    // a native client of the upstream project: the publication of this
    // registry is administrative and under Cedar, and it does not borrow
    // the identity flow of the public registry.
    accreditation: Accreditation::ProtocolOnly,
    note: "the descriptors are published administratively under Cedar; the packages they point at are verified by digest, and the servers are never run; the group of the catalogs is a read-only view of this same dialect over the private registry and the mirror, and is not a repository format",
};

/// A package of a descriptor.
///
/// It is the **view** of the package that the registry needs: what kind of
/// registry it comes from, which artifact it names, which version and
/// which digest. The document keeps the whole thing; this keeps what the
/// registry has to judge.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Package {
    /// The kind of registry the package comes from (`npm`, `pypi`, `oci`,
    /// `mcpb`, ...).
    pub registry_type: String,
    /// The name of the package, or the address of the file.
    pub identifier: String,
    /// The exact version of the package.
    pub version: Option<String>,
    /// The SHA-256 of the file of the package.
    pub file_sha256: Option<String>,
    /// The address of the registry the package comes from.
    pub registry_base_url: Option<String>,
}

impl Package {
    /// The package of a document, if it is one.
    pub fn of(value: &Value) -> Option<Self> {
        let object = value.as_object()?;
        let registry_type = object.get("registryType")?.as_str()?.to_string();
        let identifier = object.get("identifier")?.as_str()?.to_string();
        Some(Self {
            registry_type,
            identifier,
            version: object
                .get("version")
                .and_then(Value::as_str)
                .map(str::to_string),
            file_sha256: object
                .get("fileSha256")
                .and_then(Value::as_str)
                .map(str::to_string),
            registry_base_url: object
                .get("registryBaseUrl")
                .and_then(Value::as_str)
                .map(str::to_string),
        })
    }
}

/// A descriptor, as it is published.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Descriptor {
    /// The name of the server.
    pub name: String,
    /// What the server does.
    pub description: String,
    /// The version of the server.
    pub version: String,
    /// The human-readable name of the server.
    pub title: Option<String>,
    /// The address of the server.
    pub website_url: Option<String>,
    /// The packages the server can be installed from.
    pub packages: Vec<Package>,
    /// The document as it was published.
    pub document: Value,
}

impl Descriptor {
    /// The descriptor of a document, if the document is one.
    pub fn of(document: &Value) -> Option<Self> {
        let object = document.as_object()?;
        let name = object.get("name")?.as_str()?.to_string();
        let description = object.get("description")?.as_str()?.to_string();
        let version = object.get("version")?.as_str()?.to_string();
        let packages = object
            .get("packages")
            .and_then(Value::as_array)
            .map(|packages| packages.iter().filter_map(Package::of).collect())
            .unwrap_or_default();
        Some(Self {
            name,
            description,
            version,
            title: object
                .get("title")
                .and_then(Value::as_str)
                .map(str::to_string),
            website_url: object
                .get("websiteUrl")
                .and_then(Value::as_str)
                .map(str::to_string),
            packages,
            document: document.clone(),
        })
    }
}

/// Where a package of a descriptor really lives.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Hosting {
    /// The package is hosted by this deployment.
    ///
    /// The address it declares is the address of this deployment, and the
    /// registry has found the artifact in the catalog of the account.
    Hosted {
        /// The repository of the account that holds it.
        repository: String,
        /// The digest of the artifact.
        digest: String,
    },
    /// The package is referenced in a registry that is not this one.
    ///
    /// The registry does not have it and does not pretend to have
    /// verified it: the digest the publisher declares is recorded and
    /// checked by whoever downloads it.
    External,
}

/// The verdict of the registry about one package of a descriptor.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PackageResolution {
    /// The kind of registry the package comes from.
    pub registry_type: String,
    /// The name of the package.
    pub identifier: String,
    /// The version the descriptor declares.
    pub version: Option<String>,
    /// The digest the descriptor declares.
    pub file_sha256: Option<String>,
    /// Where the package lives.
    pub hosting: Hosting,
    /// Whether the digest of the artifact of this deployment was checked
    /// against the digest the descriptor declares.
    pub digest_verified: bool,
}

/// The verdict of the registry about the remote of a descriptor.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RemoteResolution {
    /// The address of the remote.
    pub url: String,
    /// The transport the remote speaks.
    pub transport: Option<String>,
    /// What it is: an HTTP endpoint that somebody else serves.
    ///
    /// A remote is never an artifact of this deployment: the registry
    /// publishes the address and does not pretend to host it.
    pub kind: String,
}

/// The verdict of the registry about a whole descriptor.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Resolution {
    /// The packages, one by one.
    pub packages: Vec<PackageResolution>,
    /// The remotes, one by one.
    pub remotes: Vec<RemoteResolution>,
}

/// Whether an address belongs to this deployment.
///
/// The comparison is on the **origin**: the scheme, the host and the
/// port. The path is not compared, because the path is where the
/// repository of the deployment goes, and the registry does not decide
/// which shape the address has.
pub fn address_is_ours(address: &str, public_base_url: Option<&str>) -> bool {
    let Some(public_base_url) = public_base_url else {
        return false;
    };
    let (Ok(address), Ok(public_base_url)) =
        (url::Url::parse(address), url::Url::parse(public_base_url))
    else {
        return false;
    };
    address.scheme() == public_base_url.scheme()
        && address.host_str() == public_base_url.host_str()
        && address.port_or_known_default() == public_base_url.port_or_known_default()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn a_name_of_the_contract_is_a_name() {
        let name = ServerName::parse("io.github.user/weather").expect("the name");
        assert_eq!(name.namespace(), "io.github.user");
        assert_eq!(name.name(), "weather");
        assert_eq!(name.as_str(), "io.github.user/weather");
    }

    #[test]
    fn a_name_that_walks_up_the_tree_is_not_a_name() {
        for candidate in [
            "../admin",
            "..%2Fadmin",
            "ns/../../etc",
            "ns/..",
            "/leading",
            "no-slash",
        ] {
            assert!(
                ServerName::parse(candidate).is_err(),
                "{candidate} is not a name of a server"
            );
        }
    }

    #[test]
    fn a_name_with_two_slashes_is_not_a_name() {
        assert!(ServerName::parse("ns/name/extra").is_err());
    }

    #[test]
    fn the_namespace_of_an_account_is_derived_and_sane() {
        assert_eq!(namespace_of_account("acme").as_deref(), Some("acme"));
        assert_eq!(namespace_of_account("Acme").as_deref(), Some("Acme"));
        assert_eq!(
            namespace_of_account("acme__team").as_deref(),
            Some("acme..team")
        );
        assert!(ServerName::parse("acme..team/server").is_ok());
        assert_eq!(namespace_of_account("Acme Corp"), None);
        assert_eq!(namespace_of_account("com.acme"), None);
        assert_eq!(
            namespace_of_account(&format!("a{}", "_".repeat(127)))
                .unwrap()
                .len(),
            128
        );
        assert_eq!(namespace_of_account(""), None);
        assert_eq!(namespace_of_account("///"), None);
    }

    #[test]
    fn a_range_is_not_a_version() {
        assert!(version_is_sane("1.0.0"));
        assert!(version_is_sane("1.0.0-alpha.1"));
        assert!(!version_is_sane("^1.2.3"));
        assert!(!version_is_sane("~1.2.3"));
        assert!(!version_is_sane(">=1.2.3"));
        assert!(!version_is_sane("1.x"));
        assert!(!version_is_sane("1.*"));
        assert!(!version_is_sane("latest"));
        assert!(!version_is_sane(""));
        assert!(!version_is_sane("1.0/../2"));
    }

    #[test]
    fn the_canonical_bytes_of_a_document_do_not_depend_on_the_order_of_the_keys() {
        let one = json!({ "name": "ns/server", "version": "1.0.0" });
        let other = json!({ "version": "1.0.0", "name": "ns/server" });
        assert_eq!(canonical_bytes(&one), canonical_bytes(&other));
    }

    #[test]
    fn a_short_search_is_refused_and_an_empty_one_is_not_a_search() {
        assert_eq!(
            ListQuery::from_parameters(None, None, Some("ab"), None, None, None),
            Err(QueryError::ShortSearch)
        );
        assert!(ListQuery::from_parameters(None, None, Some("  "), None, None, None).is_ok());
        assert!(ListQuery::from_parameters(None, None, Some("abc"), None, None, None).is_ok());
    }

    #[test]
    fn the_limit_is_bounded() {
        assert!(ListQuery::from_parameters(None, Some("0"), None, None, None, None).is_err());
        assert!(ListQuery::from_parameters(None, Some("101"), None, None, None, None).is_err());
        assert!(ListQuery::from_parameters(None, Some("100"), None, None, None, None).is_ok());
        assert!(ListQuery::from_parameters(None, Some("many"), None, None, None, None).is_err());
    }

    #[test]
    fn a_cursor_goes_back_and_forth() {
        let cursor = Cursor::of("ns/server", "1.0.0");
        assert_eq!(cursor.as_str(), "ns/server:1.0.0");
        assert_eq!(Cursor::parse("ns/server:1.0.0"), Some(cursor));
        assert_eq!(Cursor::parse("nonsense"), None);
    }

    #[test]
    fn the_cursor_of_a_scope_carries_the_scope() {
        let cursor = Cursor::of_scope("mcp-group", "ns/server", "1.0.0");
        assert_eq!(cursor.scope.as_deref(), Some("mcp-group"));
        assert_eq!(Cursor::parse(&cursor.as_str()), Some(cursor.clone()));
        // The scope is encoded: the text of the cursor does not carry the
        // key of the group in the clear.
        assert!(!cursor.as_str().contains("mcp-group"));
        // A cursor without a scope is not the cursor of a group.
        assert_eq!(Cursor::parse("ns/server:1.0.0").unwrap().scope, None);
    }

    #[test]
    fn the_address_of_the_deployment_is_recognized() {
        assert!(address_is_ours(
            "https://artifacts.example.com/npm/libs",
            Some("https://artifacts.example.com")
        ));
        assert!(!address_is_ours(
            "https://registry.npmjs.org",
            Some("https://artifacts.example.com")
        ));
        assert!(!address_is_ours(
            "https://artifacts.example.com/npm/libs",
            None
        ));
        assert!(!address_is_ours(
            "http://artifacts.example.com/npm/libs",
            Some("https://artifacts.example.com")
        ));
    }

    #[test]
    fn the_path_of_a_descriptor_carries_its_name_and_its_version() {
        assert_eq!(
            the_descriptor_at("servers/acme/weather/1.0.0/server.json"),
            Some(("acme/weather".to_string(), "1.0.0".to_string()))
        );
    }

    #[test]
    fn a_path_that_is_not_the_path_of_a_descriptor_carries_nothing() {
        // The shape of a file another surface wrote: its own path.
        for path in [
            "bundle.mcpb",
            "servers/acme/weather/1.0.0/other.json",
            "servers/acme/weather/1.0.0/server.json/extra",
            "servers/acme/weather/1.0.0",
            "servers/acme/a/b/1.0.0/server.json",
            // A version that is not a version, and the reserved word.
            "servers/acme/weather/^1.0.0/server.json",
            "servers/acme/weather/latest/server.json",
            // A name that walks up the tree, and one with a space.
            "servers/../weather/1.0.0/server.json",
            "servers/acme/bad name/1.0.0/server.json",
        ] {
            assert_eq!(the_descriptor_at(path), None, "{path} is not a descriptor");
        }
    }

    #[test]
    fn a_repository_key_is_a_name_and_not_a_path() {
        for key in ["npm-hosted", "My_Image", "mcp-registry", "a", "x.y-z_w"] {
            assert!(repository_key_is_sane(key), "{key} is a key");
        }
        for key in [
            "", ".", "..", "a/b", "a b", "a:b", "a@b", "a?b", "a#b", "a\nb",
        ] {
            assert!(!repository_key_is_sane(key), "{key:?} is not a key");
        }
        assert!(!repository_key_is_sane(&"a".repeat(129)));
        assert!(repository_key_is_sane(&"a".repeat(128)));
    }

    #[test]
    fn an_identifier_is_a_name_of_its_ecosystem() {
        for (registry_type, identifier) in [
            ("npm", "weather-mcp"),
            ("npm", "@modelcontextprotocol/server-brave-search"),
            ("pypi", "demo"),
            ("pypi", "Flask_Login"),
            ("cargo", "demo"),
            ("cargo", "my__crate"),
            ("nuget", "Demo"),
            ("oci", "private-image"),
            // An image is the repository that holds it, and a key of this
            // deployment may carry capitals and underscores.
            ("oci", "My_Image"),
        ] {
            assert!(
                the_identifier_is_sane(registry_type, identifier),
                "{identifier} is a name of {registry_type}"
            );
        }
    }

    #[test]
    fn an_identifier_with_a_credential_in_it_is_not_a_name_of_any_ecosystem() {
        for (registry_type, identifier) in [
            ("npm", "weather-mcp?token=hunter2-secret"),
            ("npm", "https://user:hunter2-secret@example.com/x"),
            ("npm", "weather mcp"),
            ("pypi", "demo?token=hunter2-secret"),
            ("pypi", "demo:hunter2-secret"),
            ("cargo", "demo?token=hunter2-secret"),
            ("cargo", "demo:hunter2-secret"),
            ("nuget", "Demo.Token=hunter2-secret"),
            ("nuget", "demo:hunter2-secret"),
            ("oci", "image?token=hunter2-secret"),
            ("oci", "image:hunter2-secret"),
            ("oci", "registry:5000/image"),
            ("oci", "user@sha256:abc"),
            ("oci", "a/b"),
            // A registry type the deployment does not know has no grammar
            // to be a name of.
            ("npm:hunter2-secret", "weather-mcp"),
            ("mcpb", "https://example.com/bundle.mcpb"),
        ] {
            assert!(
                !the_identifier_is_sane(registry_type, identifier),
                "{identifier:?} is not a name of {registry_type}"
            );
        }
    }

    /// A name that arrives padded is not stored padded: some grammars
    /// read around the whitespace, and the profile does not.
    #[test]
    fn an_identifier_that_arrives_padded_is_not_a_name() {
        for (registry_type, identifier) in [
            ("pypi", " demo"),
            ("pypi", "demo "),
            ("pypi", "demo\n"),
            ("oci", " image"),
        ] {
            assert!(
                !the_identifier_is_sane(registry_type, identifier),
                "{identifier:?} is not a name of {registry_type}"
            );
        }
    }

    /// A semantic version is the one the upstream calls semantic: exactly
    /// three parts, with an optional `v` prefix and an optional
    /// prerelease and build.
    #[test]
    fn a_semantic_version_is_the_one_of_the_upstream() {
        for version in [
            "1.2.3",
            "v1.2.3",
            "1.2.3-alpha.1",
            "v1.2.3-alpha.1+build.7",
            "0.0.0",
            "10.20.30",
        ] {
            assert!(
                is_a_semantic_version(version),
                "{version} is a semantic version"
            );
        }
        for version in [
            "1.2",
            "1",
            "1.2.3.4",
            "2026-12-04",
            "latest",
            "V1.2.3",
            "1.2.x",
            "01.2.3",
        ] {
            assert!(
                !is_a_semantic_version(version),
                "{version} is not a semantic version"
            );
        }
    }

    /// The latest of two semantic versions is the greater one, even when
    /// it was published before.
    #[test]
    fn the_latest_of_two_semantic_versions_is_the_greater_one() {
        let older = DateTime::parse_from_rfc3339("2026-01-01T00:00:00Z")
            .expect("the moment")
            .with_timezone(&Utc);
        let newer = DateTime::parse_from_rfc3339("2026-06-01T00:00:00Z")
            .expect("the moment")
            .with_timezone(&Utc);
        let latest = the_latest_versions([
            ("acme/weather", "1.0.0", newer),
            ("acme/weather", "2.0.0", older),
        ]);
        assert_eq!(
            latest.get("acme/weather").map(String::as_str),
            Some("2.0.0"),
            "the greater semantic version is the latest, even when it was published first"
        );
    }

    /// A semantic version beats a version that is not one, even when the
    /// other one was published later.
    #[test]
    fn the_latest_of_a_semantic_and_a_plain_version_is_the_semantic_one() {
        let older = DateTime::parse_from_rfc3339("2026-01-01T00:00:00Z")
            .expect("the moment")
            .with_timezone(&Utc);
        let newer = DateTime::parse_from_rfc3339("2026-06-01T00:00:00Z")
            .expect("the moment")
            .with_timezone(&Utc);
        let latest = the_latest_versions([
            ("acme/weather", "1.0.0", older),
            ("acme/weather", "2026-12-04", newer),
        ]);
        assert_eq!(
            latest.get("acme/weather").map(String::as_str),
            Some("1.0.0"),
            "the semantic version is the latest, even when the other one is newer"
        );
    }

    /// Two versions that are not semantic are ordered by the moment of
    /// their publication.
    #[test]
    fn the_latest_of_two_plain_versions_is_the_most_recent_one() {
        let older = DateTime::parse_from_rfc3339("2026-01-01T00:00:00Z")
            .expect("the moment")
            .with_timezone(&Utc);
        let newer = DateTime::parse_from_rfc3339("2026-06-01T00:00:00Z")
            .expect("the moment")
            .with_timezone(&Utc);
        let latest = the_latest_versions([
            ("acme/weather", "2026-01-01", older),
            ("acme/weather", "2026-12-04", newer),
        ]);
        assert_eq!(
            latest.get("acme/weather").map(String::as_str),
            Some("2026-12-04"),
            "the most recent publication is the latest"
        );
    }

    /// The rank is a total order: it does not depend on the order in
    /// which the versions arrive, and it never parses a version twice.
    #[test]
    fn the_rank_is_a_total_order() {
        let older = DateTime::parse_from_rfc3339("2026-01-01T00:00:00Z")
            .expect("the moment")
            .with_timezone(&Utc);
        let newer = DateTime::parse_from_rfc3339("2026-06-01T00:00:00Z")
            .expect("the moment")
            .with_timezone(&Utc);
        let versions = [
            ("acme/weather", "1.0.0", newer),
            ("acme/weather", "2.0.0", older),
            ("acme/weather", "2026-12-04", newer),
            ("acme/weather", "0.9.0", older),
        ];
        let forward = the_latest_versions(versions);
        let backward = the_latest_versions(versions.into_iter().rev());
        assert_eq!(forward, backward, "the order of arrival does not decide");
        assert_eq!(
            forward.get("acme/weather").map(String::as_str),
            Some("2.0.0"),
            "the greatest semantic version is the latest"
        );
    }

    /// Two versions that differ only in the build metadata have the same
    /// precedence, and the tie goes to the oldest publication.
    ///
    /// The upstream compares with `golang.org/x/mod/semver`, whose
    /// `Compare` does not look at the build metadata. The `Ord` that the
    /// `semver` crate derives does look at it, and that difference is
    /// observable: the schema of the upstream puts no pattern on the
    /// version, so a version with a build reaches the registry.
    ///
    /// The tie goes to the **oldest** publication because that is the
    /// state the upstream leaves after publishing: its publication path
    /// only takes the mark away from the incumbent when the new version
    /// beats it strictly, and in a tie the incumbent (the first published
    /// of the group) keeps it.
    #[test]
    fn two_versions_that_differ_only_in_the_build_have_the_same_precedence() {
        let older = DateTime::parse_from_rfc3339("2026-01-01T00:00:00Z")
            .expect("the moment")
            .with_timezone(&Utc);
        let newer = DateTime::parse_from_rfc3339("2026-06-01T00:00:00Z")
            .expect("the moment")
            .with_timezone(&Utc);

        let with_build = VersionRank::of("1.0.0+build.7", older);
        let without_build = VersionRank::of("1.0.0", newer);
        assert_eq!(
            with_build.cmp(&without_build),
            Ordering::Greater,
            "the version published first wins the tie"
        );
        assert_eq!(
            without_build.cmp(&with_build),
            Ordering::Less,
            "the comparison is the mirror of itself"
        );

        let latest = the_latest_versions([
            ("acme/weather", "1.0.0+build.7", older),
            ("acme/weather", "1.0.0", newer),
        ]);
        assert_eq!(
            latest.get("acme/weather").map(String::as_str),
            Some("1.0.0+build.7"),
            "the tie goes to the oldest publication of the group"
        );

        let latest = the_latest_versions([
            ("acme/weather", "1.0.0", older),
            ("acme/weather", "1.0.0+build.7", newer),
        ]);
        assert_eq!(
            latest.get("acme/weather").map(String::as_str),
            Some("1.0.0"),
            "the tie goes to the oldest publication of the group, the other way round"
        );
    }

    /// The equality of a rank is the equality of its comparison.
    ///
    /// `Ord` says that two versions that differ only in the build are the
    /// same version; a `PartialEq` that says otherwise would break the
    /// contract of `Ord`, and with it every map whose key is a rank.
    #[test]
    fn the_equality_of_a_rank_is_the_equality_of_its_comparison() {
        let moment = DateTime::parse_from_rfc3339("2026-01-01T00:00:00Z")
            .expect("the moment")
            .with_timezone(&Utc);
        let with_build = VersionRank::of("1.0.0+build.7", moment);
        let without_build = VersionRank::of("1.0.0", moment);
        assert_eq!(
            with_build.cmp(&without_build),
            Ordering::Equal,
            "the build metadata does not count"
        );
        assert!(
            with_build == without_build,
            "the equality agrees with the comparison"
        );
        assert!(
            with_build <= without_build,
            "the equality agrees with the comparison, the other way round"
        );
        assert!(
            without_build <= with_build,
            "the comparison is the mirror of itself"
        );

        let later = DateTime::parse_from_rfc3339("2026-06-01T00:00:00Z")
            .expect("the moment")
            .with_timezone(&Utc);
        let published_later = VersionRank::of("1.0.0", later);
        assert_ne!(
            with_build, published_later,
            "the moment of the publication still decides"
        );
    }

    /// The vectors of the upstream, with their provenance.
    ///
    /// The fixture is the test file of the upstream, copied: the names are
    /// the names of its table and the expectations are its expectations.
    /// The rule of this registry is the rule of the upstream, and a rule
    /// that only lives in prose drifts: these vectors are the bound that
    /// catches it.
    #[derive(Debug, Deserialize)]
    struct TheVectors {
        /// The vectors of `IsSemanticVersion`.
        semantic: Vec<SemanticVector>,
        /// The vectors of `CompareVersions` with two semantic versions.
        semantic_comparison: Vec<ComparisonVector>,
        /// The vectors of `CompareVersions` with the moment of the
        /// publication.
        comparison: Vec<PublishedComparisonVector>,
        /// The vectors that the upstream's test file does not have.
        derived: Vec<ComparisonVector>,
        /// The cases of a tie of precedence, and the version that the
        /// upstream leaves marked after the two publications.
        ties: Vec<TieVector>,
    }

    /// A case of a tie of precedence.
    #[derive(Debug, Deserialize)]
    struct TieVector {
        /// The name of the case.
        name: String,
        /// The version published first.
        one: String,
        /// The version published later.
        two: String,
        /// The version that the upstream leaves marked.
        winner: String,
    }

    /// A vector of the classification of a version.
    #[derive(Debug, Deserialize)]
    struct SemanticVector {
        /// The name of the vector in the upstream.
        name: String,
        /// The version.
        version: String,
        /// Whether the upstream calls it a semantic version.
        semantic: bool,
    }

    /// A vector of the comparison of two versions.
    #[derive(Debug, Deserialize)]
    struct ComparisonVector {
        /// The name of the vector in the upstream.
        name: String,
        /// The first version.
        one: String,
        /// The second version.
        two: String,
        /// The sign of the comparison of the upstream.
        want: i8,
    }

    /// A vector of the comparison of two versions with the moment of their
    /// publication.
    #[derive(Debug, Deserialize)]
    struct PublishedComparisonVector {
        /// The name of the vector in the upstream.
        name: String,
        /// The first version.
        one: String,
        /// The second version.
        two: String,
        /// When the first version was published.
        one_published: String,
        /// When the second version was published.
        two_published: String,
        /// The sign of the comparison of the upstream.
        want: i8,
        /// Whether the upstream leaves the answer to the order of the
        /// listing, which it does not fix.
        #[serde(default)]
        ambiguous: bool,
    }

    /// The fixture of the vectors of the upstream.
    const THE_VECTORS: &str = include_str!("upstream_versioning_vectors.yaml");

    /// The moment of the publication of a vector.
    fn the_moment_of(vector: &str) -> DateTime<Utc> {
        let moment = DateTime::parse_from_rfc3339("2026-01-01T00:00:00Z")
            .expect("the moment")
            .with_timezone(&Utc);
        match vector {
            "now" => moment,
            "earlier" => moment - chrono::Duration::hours(1),
            "later" => moment + chrono::Duration::hours(1),
            other => panic!("the fixture does not know the moment {other}"),
        }
    }

    /// The sign of a comparison, the way the upstream writes it.
    fn the_sign(ordering: Ordering) -> i8 {
        match ordering {
            Ordering::Less => -1,
            Ordering::Equal => 0,
            Ordering::Greater => 1,
        }
    }

    /// The vectors of the upstream, read from the fixture.
    fn the_vectors() -> TheVectors {
        serde_yaml::from_str(THE_VECTORS).expect("the vectors of the upstream")
    }

    /// The classification of a version is the one of the upstream, vector
    /// by vector.
    #[test]
    fn the_classification_of_a_version_is_the_one_of_the_upstream() {
        let vectors = the_vectors();
        assert!(
            !vectors.semantic.is_empty(),
            "the fixture carries the vectors of the upstream"
        );
        for vector in &vectors.semantic {
            assert_eq!(
                is_a_semantic_version(&vector.version),
                vector.semantic,
                "{}: the upstream calls {:?} {}semantic",
                vector.name,
                vector.version,
                if vector.semantic { "" } else { "not " }
            );
        }
    }

    /// The comparison of two semantic versions is the one of the upstream,
    /// vector by vector, and the build metadata does not count.
    #[test]
    fn the_comparison_of_two_semantic_versions_is_the_one_of_the_upstream() {
        let vectors = the_vectors();
        let moment = the_moment_of("now");
        let comparisons = vectors
            .semantic_comparison
            .iter()
            .chain(vectors.derived.iter());
        let mut checked = 0;
        for vector in comparisons {
            let one = VersionRank::of(&vector.one, moment);
            let two = VersionRank::of(&vector.two, moment);
            assert_eq!(
                the_sign(one.cmp(&two)),
                vector.want,
                "{}: the upstream compares {:?} and {:?} as {}",
                vector.name,
                vector.one,
                vector.two,
                vector.want
            );
            checked += 1;
        }
        assert!(
            checked > 0,
            "the fixture carries the vectors of the upstream"
        );
    }

    /// The tie of the precedence keeps the mark on the first published
    /// one, as the upstream does.
    ///
    /// The vectors carry the **expectation of the upstream** (the version
    /// that its publication path leaves marked), not the rule of this
    /// registry: what is checked is that the two of them say the same
    /// thing.
    #[test]
    fn the_tie_of_the_precedence_keeps_the_mark_on_the_first_published_one() {
        let vectors = the_vectors();
        assert!(
            !vectors.ties.is_empty(),
            "the fixture carries the cases of a tie"
        );
        let older = the_moment_of("earlier");
        let newer = the_moment_of("later");
        for vector in &vectors.ties {
            let latest = the_latest_versions([
                ("acme/weather", vector.one.as_str(), older),
                ("acme/weather", vector.two.as_str(), newer),
            ]);
            assert_eq!(
                latest.get("acme/weather").map(String::as_str),
                Some(vector.winner.as_str()),
                "{}: the upstream leaves the mark on {:?}",
                vector.name,
                vector.winner
            );
            // The order of the listing does not decide.
            let latest = the_latest_versions([
                ("acme/weather", vector.two.as_str(), newer),
                ("acme/weather", vector.one.as_str(), older),
            ]);
            assert_eq!(
                latest.get("acme/weather").map(String::as_str),
                Some(vector.winner.as_str()),
                "{}: the order of the listing does not decide",
                vector.name
            );
        }
    }

    /// The latest of two versions is the one the upstream picks, vector by
    /// vector.
    #[test]
    fn the_latest_of_two_versions_is_the_one_the_upstream_picks() {
        let vectors = the_vectors();
        assert!(
            !vectors.comparison.is_empty(),
            "the fixture carries the vectors of the upstream"
        );
        for vector in &vectors.comparison {
            let one_at = the_moment_of(&vector.one_published);
            let two_at = the_moment_of(&vector.two_published);
            let latest = the_latest_versions([
                ("acme/weather", vector.one.as_str(), one_at),
                ("acme/weather", vector.two.as_str(), two_at),
            ]);
            let ours = latest
                .get("acme/weather")
                .expect("the latest of the server")
                .as_str();
            match vector.want {
                1 => assert_eq!(ours, vector.one, "{}: the first version wins", vector.name),
                -1 => assert_eq!(ours, vector.two, "{}: the second version wins", vector.name),
                _ => {
                    if vector.ambiguous {
                        assert!(
                            ours == vector.one || ours == vector.two,
                            "{}: the upstream leaves the tie to the order of \
                             the listing, and either one is right",
                            vector.name
                        );
                    } else {
                        // The upstream's tie: the incumbent keeps the mark,
                        // and the incumbent is the first published of the
                        // group.
                        let oldest = if one_at < two_at {
                            vector.one.as_str()
                        } else if two_at < one_at {
                            vector.two.as_str()
                        } else {
                            vector.one.as_str()
                        };
                        assert_eq!(
                            ours, oldest,
                            "{}: the tie goes to the oldest publication of the group",
                            vector.name
                        );
                    }
                }
            }
        }
    }
}
