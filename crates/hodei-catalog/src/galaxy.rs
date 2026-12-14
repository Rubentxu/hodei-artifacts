//! The **galaxy** grammar of the Ansible Galaxy collection API v3.
//!
//! Here lives the **pure** part of the protocol: the route table the
//! `ansible-galaxy` client speaks against a Galaxy server, the v3 JSON
//! documents, and the reading of the collection artifact identity. The
//! dialect is fixed by the client (`ansible/galaxy/api.py` of
//! ansible-core 2.19.6) and it was verified against that source: the
//! client discovers the API at `{server}/api/` (`available_versions`),
//! reads the collection and its DRF-paginated versions under
//! `{server}/api/v3/collections/{ns}/{name}/...`, downloads the artifact
//! from the `download_url` of the version document while checking the
//! sha256 the document declares, and publishes a multipart form with the
//! artifact and its sha256 to `api/v3/artifacts/collections/`, waiting on
//! an import task it polls at `api/v3/imports/collections/{task}/`.
//!
//! The versioned identity is the one the protocol itself names: the
//! fully qualified collection name `{namespace}.{name}` plus a version.
//! The artifact is a gzipped tarball whose `MANIFEST.json` at the root of
//! the archive carries the identity — the server reads it on publish and
//! keeps the artifact bytes immutable, so the sha256 the client verified
//! on install is the sha256 of what was published.
//!
//! # The proxy
//!
//! A **proxy** galaxy repository resolves against the Galaxy server that
//! its configuration declares, and it speaks the **collections** dialect
//! of the API v3: the legacy **roles** API is not served here, and a
//! client that asks for it gets nothing.
//!
//! Three things are rewritten on the way, and they are the three that
//! matter:
//!
//! - The **links** are the proxy's. The client follows `links.next` and
//!   the `href` of every version: it must follow them here, not in the
//!   upstream.
//! - The **`download_url`** is the proxy's. The URL the upstream declares
//!   may be a temporary signed URL, and a client that follows it leaves
//!   the egress policy of the service and shows the client a URL that
//!   was never meant for it.
//! - The **sha256** is the upstream's, and the bytes are checked against
//!   it before they are served: the client verifies the artifact against
//!   the very digest the upstream declared, and neither the checksum nor
//!   the signatures of the collection are degraded on the way.

use chrono::{DateTime, SecondsFormat, Utc};
use serde_json::{Value, json};
use std::io::Read;

/// The fully qualified identity of a collection: `namespace.name`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CollectionRef {
    /// The collection namespace.
    pub namespace: String,
    /// The collection name.
    pub name: String,
}

impl CollectionRef {
    /// How the client names the collection in a requirement.
    pub fn fqcn(&self) -> String {
        format!("{}.{}", self.namespace, self.name)
    }

    /// The prefix of the catalog asset of every version of the
    /// collection: `artifacts/{ns}/{name}/`.
    pub fn asset_prefix(&self) -> String {
        format!("artifacts/{}/{}", self.namespace, self.name)
    }

    /// The catalog asset of one version of the collection.
    pub fn asset_path(&self, version: &str) -> String {
        format!("{}/{version}.tar.gz", self.asset_prefix())
    }

    /// The name of the artifact file as the protocol writes it in the
    /// download URL and in the version document.
    pub fn artifact_file(&self, version: &str) -> String {
        format!("{}-{}-{version}.tar.gz", self.namespace, self.name)
    }

    /// The collection back from an artifact file name
    /// `{ns}-{name}-{version}.tar.gz`. Neither the namespace nor the name
    /// carry a dash in the grammar, so the first two segments are theirs
    /// and the whole rest is the version, dashes included.
    pub fn from_artifact_file(file: &str) -> Option<(Self, String)> {
        let rest = file.strip_suffix(".tar.gz")?;
        let (namespace, rest) = rest.split_once('-')?;
        let (name, version) = rest.split_once('-')?;
        let reference = Self {
            namespace: namespace.to_string(),
            name: name.to_string(),
        };
        if !valid_namespace_name(&reference.namespace)
            || !valid_namespace_name(&reference.name)
            || !valid_version(version)
        {
            return None;
        }
        if reference.artifact_file(version) != file {
            return None;
        }
        Some((reference, version.to_string()))
    }
}

/// The identity a published artifact declares about itself.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CollectionIdentity {
    /// The collection namespace.
    pub namespace: String,
    /// The collection name.
    pub name: String,
    /// The version the artifact was built as.
    pub version: String,
    /// The dependencies the collection declares: `{fqcn: requirement}`.
    pub dependencies: Value,
}

impl CollectionIdentity {
    /// The fully qualified collection name the identity names.
    pub fn fqcn(&self) -> String {
        format!("{}.{}", self.namespace, self.name)
    }
}

/// The timestamp the documents carry, in the format the client reads
/// (`datetime.strptime` with `%Y-%m-%dT%H:%M:%SZ`).
pub fn the_timestamp(at: DateTime<Utc>) -> String {
    at.to_rfc3339_opts(SecondsFormat::Secs, true)
}

/// A collection namespace or name.
///
/// The grammar of the client and of the reference server (`galaxy_ng`)
/// allows letters, digits and underscores; a dash would break the artifact
/// file name, so it is not in the grammar. A name that is empty or hides a
/// path is not a collection.
pub fn valid_namespace_name(text: &str) -> bool {
    !text.is_empty()
        && text.len() <= 64
        && text != "."
        && text != ".."
        && text
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_')
}

/// A collection version.
///
/// The client resolves versions with `packaging`, so the token is a
/// version string: letters, digits and the separators a version carries.
/// A version that hides a path is not a version.
pub fn valid_version(text: &str) -> bool {
    !text.is_empty()
        && text.len() <= 64
        && text != "."
        && text != ".."
        && text
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'+' | b'-' | b'_'))
}

/// A publish task identifier, as the server hands one back.
pub fn valid_task_id(text: &str) -> bool {
    !text.is_empty()
        && text.len() <= 64
        && text
            .bytes()
            .all(|byte| byte.is_ascii_hexdigit() || byte == b'-')
}

/// A sha256 digest, as the artifact URLs and the publish form carry it.
pub fn valid_sha256(text: &str) -> bool {
    text.len() == 64 && text.bytes().all(|byte| byte.is_ascii_hexdigit())
}

/// The page of the versions listing.
///
/// The client asks with `?limit={COLLECTION_PAGE_SIZE}` and follows
/// `links.next`; the pagination is the offset one the reference server
/// speaks.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Page {
    /// The page size the client asked for.
    pub limit: usize,
    /// The offset the client asked for.
    pub offset: usize,
}

/// The page size the client asks with (`COLLECTION_PAGE_SIZE` of the
/// client, 100), and the largest one this release answers.
pub const MAX_PAGE_SIZE: usize = 100;

/// The `limit` and `offset` of the query, with the defaults the protocol
/// has when the client sends none.
pub fn the_page_of(query: &str) -> Page {
    let mut page = Page {
        limit: MAX_PAGE_SIZE,
        offset: 0,
    };
    for pair in query.split('&') {
        if let Some((name, value)) = pair.split_once('=')
            && let Ok(number) = value.parse::<usize>()
        {
            match name {
                "limit" => page.limit = number.clamp(1, MAX_PAGE_SIZE),
                "offset" => page.offset = number,
                _ => {}
            }
        }
    }
    page
}

/// What can be asked on the galaxy surface.
///
/// The table is the one the client speaks: the API root it discovers, the
/// collection documents and the paginated versions, the artifact of a
/// version, the publish form and the import task it polls.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Route {
    /// `GET /api/`: the discovery document with `available_versions`.
    ApiRoot,
    /// `GET /api/v3/collections/{ns}/{name}/`: the collection document.
    CollectionDetail(CollectionRef),
    /// `GET /api/v3/collections/{ns}/{name}/versions/`: the paginated
    /// versions. The query carries `limit` and `offset`.
    CollectionVersions(CollectionRef),
    /// `GET /api/v3/collections/{ns}/{name}/versions/{version}/`: one
    /// version, with its `download_url` and its `artifact.sha256`.
    CollectionVersion(CollectionRef, String),
    /// `POST /api/v3/artifacts/collections/`: the publish form.
    Publish,
    /// `GET /api/v3/imports/collections/{task}/`: the import task the
    /// publish returned.
    ImportTask(String),
    /// `GET /artifact/{sha256}/{file}`: the artifact bytes. The digest is
    /// the one the version document declared for it.
    Artifact(String, CollectionRef, String),
}

impl Route {
    /// The path of the route in the upstream's space: the collections API
    /// v3 of the dialect.
    ///
    /// The path is the one the client asks for: a proxy does not invent a
    /// URL of its own, it asks the upstream for the very route the client
    /// asked for. The pieces are the ones the grammar validated, so the
    /// path cannot leave the upstream it is addressed to.
    ///
    /// The artifact is not one of them: the URL of an artifact is the one
    /// the upstream's version document declares, and that URL is
    /// temporary and signed.
    pub fn the_upstream_path(&self) -> Option<String> {
        match self {
            Route::CollectionDetail(reference) => Some(format!(
                "api/v3/collections/{}/{}/",
                reference.namespace, reference.name
            )),
            Route::CollectionVersions(reference) => Some(format!(
                "api/v3/collections/{}/{}/versions/",
                reference.namespace, reference.name
            )),
            Route::CollectionVersion(reference, version) => Some(format!(
                "api/v3/collections/{}/{}/versions/{version}/",
                reference.namespace, reference.name
            )),
            _ => None,
        }
    }

    /// The asset path of the route: where the proxy keeps what it
    /// downloaded from the upstream.
    ///
    /// The bytes of an artifact live where the hosted surface puts them;
    /// the documents live under their own prefix, because the upstream
    /// republishes them: they are metadata and not content.
    ///
    /// The listing of the versions is not one of them: which page it is
    /// depends on the query the client asked with, and
    /// [`the_versions_asset_path`] names the one.
    pub fn the_asset_path(&self) -> Option<String> {
        match self {
            Route::CollectionDetail(reference) => Some(format!(
                "{DOCUMENTS_PREFIX}collection/{}/{}",
                reference.namespace, reference.name
            )),
            Route::CollectionVersion(reference, version) => Some(format!(
                "{DOCUMENTS_PREFIX}version/{}/{}/{version}/",
                reference.namespace, reference.name
            )),
            Route::Artifact(_, reference, version) => Some(reference.asset_path(version)),
            _ => None,
        }
    }
}

/// The asset path of a page of versions.
///
/// Which page it is depends on the query the client asked with: two pages
/// are two documents, and one document cannot be the other.
pub fn the_versions_asset_path(reference: &CollectionRef, page: Page) -> String {
    format!(
        "{DOCUMENTS_PREFIX}versions/{}/{}/limit-{}-offset-{}",
        reference.namespace, reference.name, page.limit, page.offset
    )
}

/// The prefix of the assets that hold the **documents** of the dialect.
///
/// The documents are the collection, the listing of its versions and the
/// version itself: the upstream republishes them when it publishes a
/// version, so they are metadata and not content.
pub const DOCUMENTS_PREFIX: &str = "documents/galaxy/";

/// Whether the asset path holds the bytes of a collection artifact.
///
/// The artifact lives where the hosted surface puts it,
/// `artifacts/{ns}/{name}/{version}.tar.gz`: the identity of an artifact
/// is the collection and the version that own it, and that identity does
/// not depend on the modality of the repository that holds it.
pub fn is_content_path(asset_path: &str) -> bool {
    asset_path.starts_with("artifacts/") && asset_path.ends_with(".tar.gz")
}

/// The route asked, already interpreted.
///
/// The input is what remains of `/galaxy/{repository}/` in the URI, without
/// decoding: the grammar of the protocol is the only thing that may look
/// at a `%2f`. A trailing slash is part of the client's own URLs and is
/// not grammar; the query does not come here.
pub fn parse(rest: &str) -> Option<Route> {
    let rest = rest.trim_start_matches('/').trim_end_matches('/');
    if rest.is_empty() {
        return None;
    }
    let segments: Vec<&str> = rest.split('/').collect();
    match segments.as_slice() {
        ["api"] => Some(Route::ApiRoot),
        ["api", "v3", "artifacts", "collections"] => Some(Route::Publish),
        ["api", "v3", "imports", "collections", task] if valid_task_id(task) => {
            Some(Route::ImportTask(task.to_string()))
        }
        ["api", "v3", "collections", namespace, name] => {
            Some(Route::CollectionDetail(the_ref(namespace, name)?))
        }
        ["api", "v3", "collections", namespace, name, "versions"] => {
            Some(Route::CollectionVersions(the_ref(namespace, name)?))
        }
        [
            "api",
            "v3",
            "collections",
            namespace,
            name,
            "versions",
            version,
        ] if valid_version(version) => Some(Route::CollectionVersion(
            the_ref(namespace, name)?,
            version.to_string(),
        )),
        ["artifact", digest, file] if valid_sha256(digest) => {
            let (reference, version) = CollectionRef::from_artifact_file(file)?;
            Some(Route::Artifact(digest.to_string(), reference, version))
        }
        _ => None,
    }
}

fn the_ref(namespace: &str, name: &str) -> Option<CollectionRef> {
    if !valid_namespace_name(namespace) || !valid_namespace_name(name) {
        return None;
    }
    Some(CollectionRef {
        namespace: namespace.to_string(),
        name: name.to_string(),
    })
}

/// The download URL of one version: an absolute path from the server
/// root, the shape the client accepts (`urljoin` with the API root keeps
/// it), carrying the digest of the artifact so the URL names what it
/// serves.
pub fn the_download_url(
    base: &str,
    digest: &str,
    reference: &CollectionRef,
    version: &str,
) -> String {
    format!(
        "{base}/artifact/{digest}/{}",
        reference.artifact_file(version)
    )
}

/// The link of the next page of versions: an absolute path, because the
/// client refuses a pagination link without one.
pub fn the_next_link(base: &str, reference: &CollectionRef, page: Page) -> String {
    format!(
        "{base}/api/v3/collections/{}/{}/versions/?limit={}&offset={}",
        reference.namespace, reference.name, page.limit, page.offset
    )
}

/// The discovery document. The client reads `available_versions` and
/// speaks the largest version it shares with the server; this release
/// serves v3 and only v3.
pub fn api_root_document() -> Value {
    json!({ "available_versions": { "v3": "v3/" } })
}

/// The document of a collection. The client reads `updated_at` to decide
/// whether its cached version listing is stale; the identity names what
/// the document is about.
pub fn collection_document(
    base: &str,
    reference: &CollectionRef,
    created_at: DateTime<Utc>,
    updated_at: DateTime<Utc>,
) -> Value {
    json!({
        "href": format!("{base}/api/v3/collections/{}/{}/", reference.namespace, reference.name),
        "namespace": { "name": reference.namespace },
        "name": reference.name,
        "created_at": the_timestamp(created_at),
        "updated_at": the_timestamp(updated_at),
    })
}

/// One entry of the versions listing.
#[derive(Debug, Clone)]
pub struct VersionEntry {
    /// The version.
    pub version: String,
    /// When the version was published.
    pub created_at: DateTime<Utc>,
}

/// The identity a member of a group declares for one version of a
/// collection.
///
/// A version is an identity and not a name: the digest is the artifact
/// and the signatures are what the client verifies. Two members that
/// declare the same version have to declare the same identity.
#[derive(Debug, Clone, PartialEq)]
pub struct VersionIdentity {
    /// The sha256 of the artifact.
    pub digest: String,
    /// The size of the artifact.
    pub size: u64,
    /// The dependencies the version declares, when the member declares
    /// them without reading the artifact.
    pub dependencies: Option<Value>,
    /// The signatures the version carries.
    pub signatures: Value,
}

/// The versions a group composes: the union of what its members declare.
///
/// The members are given in the order of the precedence of the group,
/// and the **first member that declares a version owns it**: the date the
/// version was published is the one of that member, and the artifact,
/// the digest and the signatures of that version are its ones and of no
/// other.
///
/// The listing is sorted the way a listing presents it: newest first.
pub fn compose_versions(members: &[Vec<VersionEntry>]) -> Vec<VersionEntry> {
    let mut composed: Vec<VersionEntry> = Vec::new();
    for member in members {
        for entry in member {
            if !composed.iter().any(|known| known.version == entry.version) {
                composed.push(entry.clone());
            }
        }
    }
    the_sorted_versions(&mut composed);
    composed
}

/// Whether two members declare the same identity for a version.
///
/// The digest is the artifact and the signatures are what the client
/// verifies: two members that do not agree on them declare two different
/// versions under the same name, and the group does not compose one
/// identity out of two.
pub fn the_same_identity(left: &VersionIdentity, right: &VersionIdentity) -> bool {
    left.digest == right.digest && left.signatures == right.signatures
}

/// The versions ordered the way a listing presents them: newest first,
/// with semantic ordering when the version is a semantic one and the
/// string order when it is not.
pub fn the_sorted_versions(versions: &mut [VersionEntry]) {
    versions.sort_by(|a, b| {
        let (left, right) = (
            semver::Version::parse(&a.version),
            semver::Version::parse(&b.version),
        );
        match (left, right) {
            (Ok(left), Ok(right)) => right.cmp(&left),
            _ => b.version.cmp(&a.version),
        }
    });
}

/// The page of versions, in the DRF shape the client reads: `data` for
/// the entries and `links.next` for the page that follows. The client
/// refuses a `links.next` that is not an absolute URL or an absolute
/// path, so a page without more entries carries `null`.
pub fn versions_page_document(
    base: &str,
    reference: &CollectionRef,
    entries: &[VersionEntry],
    page: Page,
    next: Option<&str>,
) -> Value {
    let data: Vec<Value> = entries
        .iter()
        .map(|entry| {
            json!({
                "href": format!(
                    "{base}/api/v3/collections/{}/{}/versions/{}/",
                    reference.namespace, reference.name, entry.version
                ),
                "version": entry.version,
                "created_at": the_timestamp(entry.created_at),
            })
        })
        .collect();
    json!({
        "meta": { "count": entries.len() },
        "links": {
            "first": the_next_link(base, reference, Page { offset: 0, ..page }),
            "previous": Value::Null,
            "next": next.map(Value::from).unwrap_or(Value::Null),
        },
        "data": data,
    })
}

/// The document of one version. The client reads `namespace.name`,
/// `collection.name`, `version`, `download_url`, `artifact.sha256`,
/// `metadata.dependencies` and `href`; the download URL is an absolute
/// path and the sha256 is the digest of the artifact bytes in the store,
/// the very one the client verifies after downloading.
pub fn version_document(
    base: &str,
    reference: &CollectionRef,
    version: &str,
    digest: &str,
    size: u64,
    dependencies: &Value,
) -> Value {
    version_document_with_signatures(
        base,
        reference,
        version,
        digest,
        size,
        dependencies,
        &json!([]),
    )
}

/// The document of one version, with the signatures that the member that
/// owns it declares.
///
/// A group serves the document of the member that owns the version, and
/// the signatures are part of that identity: they are the ones the
/// client verifies, and they are never taken from another member.
pub fn version_document_with_signatures(
    base: &str,
    reference: &CollectionRef,
    version: &str,
    digest: &str,
    size: u64,
    dependencies: &Value,
    signatures: &Value,
) -> Value {
    json!({
        "href": format!(
            "{base}/api/v3/collections/{}/{}/versions/{version}/",
            reference.namespace, reference.name
        ),
        "namespace": { "name": reference.namespace },
        "collection": { "name": reference.name },
        "version": version,
        "download_url": the_download_url(base, digest, reference, version),
        "artifact": {
            "filename": reference.artifact_file(version),
            "sha256": digest,
            "size": size,
        },
        "metadata": { "dependencies": dependencies, "tags": [] },
        "signatures": signatures,
    })
}

/// The versions the upstream's page of a collection declares.
///
/// The page is read in the two shapes the protocol knows: the DRF one
/// (`results`) and the one of the collections API v3 (`data`). The client
/// reads both, and so does this release.
pub fn the_upstream_versions(document: &Value) -> Option<&[Value]> {
    document
        .get("data")
        .and_then(Value::as_array)
        .or_else(|| document.get("results").and_then(Value::as_array))
        .map(Vec::as_slice)
}

/// How many versions the upstream's page says there are in all.
pub fn the_upstream_count(document: &Value) -> Option<usize> {
    document
        .get("meta")
        .and_then(|meta| meta.get("count"))
        .or_else(|| document.get("count"))
        .and_then(Value::as_u64)
        .map(|count| count as usize)
}

/// The link to the page that follows, as the upstream states it.
pub fn the_upstream_next(document: &Value) -> Option<&str> {
    document
        .get("links")
        .and_then(|links| links.get("next"))
        .or_else(|| document.get("next"))
        .and_then(Value::as_str)
}

/// The page that the upstream's next link names.
///
/// The link is the upstream's: only the pagination it states is read
/// (`limit` and `offset`), and a link that states none is not a page of
/// this dialect.
pub fn the_next_page_of(link: &str) -> Option<Page> {
    let (_, query) = link.split_once('?')?;
    if !query.contains("limit=") && !query.contains("offset=") {
        return None;
    }
    Some(the_page_of(query))
}

/// The sha256 the upstream declares for the artifact of a version.
///
/// The digest is the identity of the artifact: without it there is
/// nothing to check the bytes against, and the proxy does not serve what
/// it cannot check.
pub fn the_upstream_digest(upstream: &Value) -> Option<String> {
    let digest = upstream
        .pointer("/artifact/sha256")
        .and_then(Value::as_str)?;
    valid_sha256(digest).then(|| digest.to_string())
}

/// The URL the upstream declares for the artifact of a version.
///
/// It may be a temporary signed URL: the proxy asks for it and never
/// hands it to the client.
pub fn the_upstream_download_url(upstream: &Value) -> Option<&str> {
    upstream
        .get("download_url")
        .and_then(Value::as_str)
        .filter(|url| !url.is_empty())
}

/// Which document of the dialect is being read.
///
/// The three documents do not carry the same fields, and what the proxy
/// keeps of each is the set the dialect is built from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DocumentKind {
    /// The collection itself.
    Collection,
    /// A page of the versions of a collection.
    Versions,
    /// One version of a collection.
    Version,
}

/// The document of the upstream, as the proxy keeps it.
///
/// The upstream's version document declares where the artifact is with a
/// `download_url` that is a **temporary signed URL**: a credential. The
/// proxy follows it under its own egress policy and never hands it to the
/// client, and it never keeps it either: what it keeps is this
/// document, which says the same thing without the credential.
///
/// What is kept is an **allowlist**: the fields the dialect is built
/// from, and nothing else. The three subtrees that are **opaque** --
/// the dependencies, the tags and the signatures-- are what the
/// collection declares and what the client reads as they are: what is
/// kept of them is their text, and a subtree that is not text is not
/// kept. Their text, on the other hand, is the upstream's, and this
/// release does not vouch for what it says.
///
/// The result is a function of the upstream's document alone, and it is
/// the same function applied twice: what the proxy keeps is a
/// representation of its own, and it is recognized as one.
///
/// The representation has an **identity of its own**: its digest is not
/// the digest of the upstream's document. A concession of the trusted
/// channel that named the upstream's document does not match it
/// anymore, and it has to be issued again for the digest of the
/// representation.
pub fn the_sanitized_document(kind: DocumentKind, document: &Value) -> Value {
    match kind {
        DocumentKind::Collection => the_sanitized_collection(document),
        DocumentKind::Versions => the_sanitized_versions(document),
        DocumentKind::Version => the_sanitized_version(document),
    }
}

/// The collection, without anything but its history.
///
/// The client reads the `updated_at` to decide whether its cached
/// listing is stale: that and the `created_at` are what the proxy
/// keeps.
fn the_sanitized_collection(document: &Value) -> Value {
    let mut kept = serde_json::Map::new();
    for field in ["created_at", "updated_at"] {
        if let Some(value) = document.get(field) {
            kept.insert(field.to_string(), value.clone());
        }
    }
    Value::Object(kept)
}

/// A page of versions, without anything but the versions and the page.
///
/// The entries keep their version and their date. The count and the
/// pagination are kept in the **two shapes the protocol knows**: the one
/// of the collections API v3 (`meta.count` and `links.next`) and the DRF
/// one (`count` and `next`), because the readers accept both and a
/// listing that lost one of them would be truncated or without its page.
///
/// The pagination keeps the page and nothing else of the upstream's
/// link, which names the upstream's own origin.
fn the_sanitized_versions(document: &Value) -> Value {
    let mut kept = serde_json::Map::new();
    if let Some(count) = document.get("meta").and_then(|meta| meta.get("count")) {
        let mut meta = serde_json::Map::new();
        meta.insert("count".to_string(), count.clone());
        kept.insert("meta".to_string(), Value::Object(meta));
    }
    if let Some(count) = document.get("count") {
        kept.insert("count".to_string(), count.clone());
    }
    if let Some(entries) = the_upstream_versions(document) {
        let versions: Vec<Value> = entries
            .iter()
            .filter_map(|entry| {
                let version = entry.get("version").and_then(Value::as_str)?;
                let mut fields = serde_json::Map::new();
                fields.insert("version".to_string(), Value::from(version));
                if let Some(created_at) = entry.get("created_at") {
                    fields.insert("created_at".to_string(), created_at.clone());
                }
                Some(Value::Object(fields))
            })
            .collect();
        kept.insert("data".to_string(), Value::Array(versions));
    }
    if let Some(links) = document.get("links") {
        let mut kept_links = serde_json::Map::new();
        if let Some(next) = links.get("next") {
            kept_links.insert("next".to_string(), the_pagination(next));
        }
        kept.insert("links".to_string(), Value::Object(kept_links));
    }
    if let Some(next) = document.get("next") {
        kept.insert("next".to_string(), the_pagination(next));
    }
    Value::Object(kept)
}

/// The pagination of a link of the upstream, and nothing else of it.
///
/// The link of the upstream names its origin and carries its query: what
/// is kept is the page it states. A link that states no page is kept as
/// what the reader sees of it anyway: a link without a page.
fn the_pagination(link: &Value) -> Value {
    match link.as_str() {
        Some(link) => match the_next_page_of(link) {
            Some(page) => Value::from(format!("?limit={}&offset={}", page.limit, page.offset)),
            None => Value::from("?"),
        },
        // A link that is not text is not a link: the reader sees no page
        // in it, and what is kept says the same.
        None => Value::Null,
    }
}

/// One version, without anything but what the dialect is built from.
///
/// The `download_url` is not among them: it is the credential the
/// upstream declares, and the proxy follows it without keeping it.
fn the_sanitized_version(document: &Value) -> Value {
    let mut kept = serde_json::Map::new();
    if let Some(artifact) = document.get("artifact") {
        let mut fields = serde_json::Map::new();
        for field in ["sha256", "size"] {
            if let Some(value) = artifact.get(field) {
                fields.insert(field.to_string(), value.clone());
            }
        }
        if !fields.is_empty() {
            kept.insert("artifact".to_string(), Value::Object(fields));
        }
    }
    if let Some(metadata) = document.get("metadata") {
        let mut fields = serde_json::Map::new();
        if let Some(dependencies) = metadata.get("dependencies")
            && let Some(text) = the_dependencies(dependencies)
        {
            fields.insert("dependencies".to_string(), text);
        }
        if let Some(tags) = metadata.get("tags")
            && let Some(text) = the_tags(tags)
        {
            fields.insert("tags".to_string(), text);
        }
        if !fields.is_empty() {
            kept.insert("metadata".to_string(), Value::Object(fields));
        }
    }
    if let Some(signatures) = document.get("signatures")
        && let Some(text) = the_signatures(signatures)
    {
        kept.insert("signatures".to_string(), text);
    }
    Value::Object(kept)
}

/// The dependencies of the collection, as their text.
///
/// What the client reads of a dependency is the version it declares, and
/// that is text: a dependency that declares something else is not kept.
fn the_dependencies(value: &Value) -> Option<Value> {
    let Value::Object(fields) = value else {
        return None;
    };
    let mut kept = serde_json::Map::new();
    for (name, spec) in fields {
        if let Some(spec) = spec.as_str() {
            kept.insert(name.clone(), Value::from(spec));
        }
    }
    Some(Value::Object(kept))
}

/// The tags of the collection, as their text.
fn the_tags(value: &Value) -> Option<Value> {
    let Value::Array(items) = value else {
        return None;
    };
    Some(Value::Array(
        items
            .iter()
            .filter_map(Value::as_str)
            .map(Value::from)
            .collect(),
    ))
}

/// The signatures of the collection, as their text.
///
/// A signature is a signature and a signing key, and both are text: what
/// of a signature is not text is not kept.
fn the_signatures(value: &Value) -> Option<Value> {
    let Value::Array(items) = value else {
        return None;
    };
    Some(Value::Array(
        items
            .iter()
            .filter_map(|item| {
                let Value::Object(fields) = item else {
                    return None;
                };
                let mut kept = serde_json::Map::new();
                for (name, leaf) in fields {
                    if let Some(text) = leaf.as_str() {
                        kept.insert(name.clone(), Value::from(text));
                    }
                }
                (!kept.is_empty()).then_some(Value::Object(kept))
            })
            .collect(),
    ))
}

/// The document of a collection, as the proxy serves it.
///
/// The identity and the history are the upstream's: the client reads the
/// `updated_at` to decide whether its cached listing is stale, and the
/// upstream is the one that publishes versions. The `href` is the
/// proxy's: the client must not leave the proxy to follow a link.
pub fn the_proxy_collection_document(
    base: &str,
    reference: &CollectionRef,
    upstream: &Value,
) -> Value {
    json!({
        "href": format!("{base}/api/v3/collections/{}/{}/", reference.namespace, reference.name),
        "namespace": { "name": reference.namespace },
        "name": reference.name,
        "created_at": upstream.get("created_at").cloned().unwrap_or(Value::Null),
        "updated_at": upstream.get("updated_at").cloned().unwrap_or(Value::Null),
    })
}

/// The page of versions, as the proxy serves it.
///
/// The versions are the upstream's and their order is the upstream's: the
/// proxy does not sort what it did not read. The links are the proxy's:
/// the client follows `links.next`, and it must follow it **here**, not
/// in the upstream.
pub fn the_proxy_versions_document(
    base: &str,
    reference: &CollectionRef,
    upstream: &Value,
    page: Page,
) -> Value {
    let entries = the_upstream_versions(upstream).unwrap_or(&[]);
    let data: Vec<Value> = entries
        .iter()
        .filter_map(|entry| {
            let version = entry.get("version").and_then(Value::as_str)?;
            Some(json!({
                "href": format!(
                    "{base}/api/v3/collections/{}/{}/versions/{version}/",
                    reference.namespace, reference.name
                ),
                "version": version,
                "created_at": entry.get("created_at").cloned().unwrap_or(Value::Null),
            }))
        })
        .collect();
    let count = the_upstream_count(upstream).unwrap_or(data.len());
    let next = the_next_page(base, reference, upstream, page, data.len());
    json!({
        "meta": { "count": count },
        "links": {
            "first": the_next_link(base, reference, Page { limit: page.limit, offset: 0 }),
            "previous": Value::Null,
            "next": next.map(Value::from).unwrap_or(Value::Null),
        },
        "data": data,
    })
}

/// The page that follows, if one follows.
///
/// The upstream says which one when it says it (`links.next`): its
/// pagination is read and the page is named with the proxy's own URL.
/// When the upstream does not say it, the count it declares says whether
/// there is more.
fn the_next_page(
    base: &str,
    reference: &CollectionRef,
    upstream: &Value,
    page: Page,
    served: usize,
) -> Option<String> {
    if let Some(link) = the_upstream_next(upstream) {
        let next = the_next_page_of(link).unwrap_or(Page {
            limit: page.limit,
            offset: page.offset + served,
        });
        return Some(the_next_link(base, reference, next));
    }
    let count = the_upstream_count(upstream)?;
    if count > page.offset + served {
        return Some(the_next_link(
            base,
            reference,
            Page {
                limit: page.limit,
                offset: page.offset + served,
            },
        ));
    }
    None
}

/// The document of one version, as the proxy serves it.
///
/// The `download_url` is the **proxy's**: the upstream's may be a
/// temporary signed URL, and the client has no business seeing it -- the
/// proxy follows it under its own egress policy and serves the bytes it
/// finds. The sha256 is the upstream's, and the proxy checks the bytes
/// against it before it serves them: the client verifies the artifact
/// against the very digest the upstream declared, and neither the
/// checksum nor the signatures of the collection are degraded on the way.
pub fn the_proxy_version_document(
    base: &str,
    reference: &CollectionRef,
    version: &str,
    upstream: &Value,
) -> Option<Value> {
    let digest = the_upstream_digest(upstream)?;
    let file = reference.artifact_file(version);
    let size = upstream
        .pointer("/artifact/size")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    Some(json!({
        "href": format!(
            "{base}/api/v3/collections/{}/{}/versions/{version}/",
            reference.namespace, reference.name
        ),
        "namespace": { "name": reference.namespace },
        "collection": { "name": reference.name },
        "version": version,
        "download_url": the_download_url(base, &digest, reference, version),
        "artifact": {
            "filename": file,
            "sha256": digest,
            "size": size,
        },
        "metadata": {
            "dependencies": upstream
                .pointer("/metadata/dependencies")
                .cloned()
                .unwrap_or_else(|| json!({})),
            "tags": upstream
                .pointer("/metadata/tags")
                .cloned()
                .unwrap_or_else(|| json!([])),
        },
        "signatures": upstream.get("signatures").cloned().unwrap_or_else(|| json!([])),
    }))
}

/// The answer of a publish: the import task the client will poll.
pub fn publish_document(task: &str) -> Value {
    json!({ "task": task })
}

/// The document of a completed synchronous publication receipt.
///
/// The caller must establish the publication before rendering this document.
/// `task` is the published content's existing opaque SHA-256 token, and
/// `finished_at` is its immutable catalog publication time, not the query time.
/// This serializer neither schedules work nor establishes that a task exists.
pub fn import_task_document(task: &str, finished_at: DateTime<Utc>) -> Value {
    json!({
        "id": task,
        "state": "completed",
        "finished_at": the_timestamp(finished_at),
        "messages": [],
        "error": Value::Null,
    })
}

/// The error document of the v3 dialect, the shape the client turns into
/// its error message (`errors[].detail`).
pub fn error_document(code: &str, detail: &str) -> Value {
    json!({ "errors": [{ "code": code, "detail": detail }] })
}

/// The identity a collection artifact declares, read from its bytes.
///
/// The artifact is a tarball, gzipped when the client built it
/// (`ansible-galaxy collection build` writes a `.tar.gz`), whose members
/// sit at the root of the archive. The `MANIFEST.json` at the root
/// carries `collection_info` with the namespace, the name, the version
/// and the dependencies. An artifact that is not a readable tarball of
/// this shape is not a collection artifact: the caller answers for it.
pub fn the_collection_identity(artifact: &[u8]) -> Option<CollectionIdentity> {
    the_collection_identity_checked(artifact).ok()
}

/// The most a gzipped artifact may expand to when its identity is read.
///
/// The reader inflates the whole tarball to find `MANIFEST.json`, so a
/// gzip of zeros could turn a small upload into gigabytes of memory. The
/// limit is generous for a collection (they are source and docs) and finite.
pub const MAX_EXPANDED_BYTES: usize = 256 * 1024 * 1024;

/// Why the identity of an artifact could not be read.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IdentityError {
    /// The artifact expands past [`MAX_EXPANDED_BYTES`]: a decompression
    /// bomb, or a collection no one should publish here.
    TooLarge,
    /// The artifact is not a readable collection tarball of the shape the
    /// dialect names.
    Unreadable,
}

/// [`the_collection_identity`], with the reason it failed.
pub fn the_collection_identity_checked(
    artifact: &[u8],
) -> Result<CollectionIdentity, IdentityError> {
    the_collection_identity_within(artifact, MAX_EXPANDED_BYTES)
}

/// [`the_collection_identity_checked`] with an explicit expansion limit.
pub fn the_collection_identity_within(
    artifact: &[u8],
    limit: usize,
) -> Result<CollectionIdentity, IdentityError> {
    let tar = the_tar_of(artifact, limit)?;
    let unreadable = IdentityError::Unreadable;
    let manifest = the_member(&tar, "MANIFEST.json").ok_or(unreadable)?;
    let value: Value = serde_json::from_slice(manifest).map_err(|_| unreadable)?;
    let info = value.get("collection_info").ok_or(unreadable)?;
    let text = |key: &str| info.get(key).and_then(Value::as_str).ok_or(unreadable);
    let namespace = text("namespace")?;
    let name = text("name")?;
    let version = text("version")?;
    if !valid_namespace_name(namespace) || !valid_namespace_name(name) || !valid_version(version) {
        return Err(unreadable);
    }
    Ok(CollectionIdentity {
        namespace: namespace.to_string(),
        name: name.to_string(),
        version: version.to_string(),
        dependencies: info.get("dependencies").cloned().unwrap_or(json!({})),
    })
}

/// The tarball inside an artifact: gunzipped when the magic says gzip,
/// the bytes as they are when it does not. The inflation is bounded by
/// `limit`: one byte past it is already too much.
fn the_tar_of(artifact: &[u8], limit: usize) -> Result<Vec<u8>, IdentityError> {
    if artifact.len() >= 2 && artifact[0] == 0x1f && artifact[1] == 0x8b {
        let mut tar = Vec::new();
        flate2::read::GzDecoder::new(artifact)
            .take(limit as u64 + 1)
            .read_to_end(&mut tar)
            .map_err(|_| IdentityError::Unreadable)?;
        if tar.len() > limit {
            return Err(IdentityError::TooLarge);
        }
        Ok(tar)
    } else {
        Ok(artifact.to_vec())
    }
}

/// The content of the member `wanted` of a tar archive, read off the
/// ustar records the format is made of: a 512-byte header with the name
/// and the size, the bytes that follow it, and the padding that rounds
/// the record up. A header of all zeros ends the archive.
fn the_member<'a>(tar: &'a [u8], wanted: &str) -> Option<&'a [u8]> {
    let mut offset = 0usize;
    while offset + 512 <= tar.len() {
        let header = &tar[offset..offset + 512];
        if header.iter().all(|byte| *byte == 0) {
            return None;
        }
        let name = the_member_name(header)?;
        let size = the_member_size(header)?;
        let data_start = offset + 512;
        let data_end = data_start.checked_add(size)?;
        if data_end > tar.len() {
            return None;
        }
        let typeflag = header[156];
        if name == wanted && (typeflag == b'0' || typeflag == 0) {
            return Some(&tar[data_start..data_end]);
        }
        offset = data_end + the_padding_of(size);
    }
    None
}

/// The name of a member: the 100-byte field, prefixed by the prefix
/// field when the archive is a ustar one and the name did not fit.
fn the_member_name(header: &[u8]) -> Option<String> {
    let name = the_text_field(&header[0..100])?;
    let prefix = the_text_field(&header[345..500]).unwrap_or_default();
    if prefix.is_empty() {
        Some(name)
    } else {
        Some(format!("{prefix}/{name}"))
    }
}

/// The size of a member, from the octal field.
fn the_member_size(header: &[u8]) -> Option<usize> {
    let field = the_text_field(&header[124..136])?;
    usize::from_str_radix(field.trim_matches([' ', '\0']), 8).ok()
}

/// The bytes that pad a member of that size up to a whole record.
fn the_padding_of(size: usize) -> usize {
    (512 - (size % 512)) % 512
}

/// A text field of a header: the bytes up to the first NUL, read as
/// UTF-8 when they are one.
fn the_text_field(field: &[u8]) -> Option<String> {
    let end = field
        .iter()
        .position(|byte| *byte == 0)
        .unwrap_or(field.len());
    std::str::from_utf8(&field[..end]).ok().map(str::to_string)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    #[test]
    fn receipt_documents_preserve_content_identity_and_publication_time() {
        let task = "ab".repeat(32);
        let published_at = "2020-01-02T03:04:05Z".parse::<DateTime<Utc>>().unwrap();
        assert!(valid_task_id(&task));
        assert_eq!(publish_document(&task), json!({"task": task}));
        assert_eq!(
            import_task_document(&task, published_at),
            json!({
                "id": task,
                "state": "completed",
                "finished_at": "2020-01-02T03:04:05Z",
                "messages": [],
                "error": null
            })
        );
    }

    /// The digest of a version of the laboratory.
    fn the_digest() -> String {
        "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef".to_string()
    }

    /// An identity of a version, as a member declares it.
    fn the_identity(size: u64, signatures: Value) -> VersionIdentity {
        VersionIdentity {
            digest: the_digest(),
            size,
            dependencies: Some(json!({})),
            signatures,
        }
    }

    /// The identity of a version is its digest and its signatures: two
    /// members that declare the same bytes with the same signatures
    /// declare the same version.
    #[test]
    fn the_identity_of_a_version_is_its_digest_and_its_signatures() {
        assert!(
            the_same_identity(&the_identity(10, json!([])), &the_identity(10, json!([]))),
            "the same digest and the same signatures are the same identity"
        );
        let other = VersionIdentity {
            digest: "fedcba9876543210fedcba9876543210fedcba9876543210fedcba9876543210".to_string(),
            ..the_identity(10, json!([]))
        };
        assert!(
            !the_same_identity(&the_identity(10, json!([])), &other),
            "a different digest is a different identity"
        );
        assert!(
            !the_same_identity(
                &the_identity(10, json!([])),
                &the_identity(10, json!([{ "signature": "a-signature" }]))
            ),
            "different signatures are a different identity"
        );
    }

    /// The size of the artifact is **not** part of the identity: two
    /// members that declare the same digest with different sizes are the
    /// same version, and the group does not refuse them.
    ///
    /// The limit is declared in the guide of the group: the size is not
    /// contrasted between members, and the digest is what says which
    /// bytes the version is.
    #[test]
    fn the_identity_does_not_contrast_the_size_of_the_artifact() {
        assert!(
            the_same_identity(&the_identity(10, json!([])), &the_identity(4096, json!([]))),
            "the size is not part of the identity: the digest says which bytes the version is"
        );
    }

    /// The versions of a group are the union of what its members declare,
    /// and each version belongs to the first member that declares it.
    #[test]
    fn the_composed_versions_keep_the_first_member_that_declares_them() {
        // The two members declare the same version with a different date:
        // the date of the member that owns it is the one that composes.
        let owned = Utc::now() - chrono::Duration::days(2);
        let other = Utc::now() - chrono::Duration::days(1);
        let composed = compose_versions(&[
            vec![VersionEntry {
                version: "1.0.0".into(),
                created_at: owned,
            }],
            vec![
                VersionEntry {
                    version: "1.0.0".into(),
                    created_at: other,
                },
                VersionEntry {
                    version: "2.0.0".into(),
                    created_at: other,
                },
            ],
        ]);
        let versions: Vec<&str> = composed
            .iter()
            .map(|entry| entry.version.as_str())
            .collect();
        assert_eq!(
            versions,
            vec!["2.0.0", "1.0.0"],
            "each version is declared once, and the listing is newest first"
        );
        let kept = composed
            .iter()
            .find(|entry| entry.version == "1.0.0")
            .expect("the version is composed");
        assert_eq!(
            kept.created_at, owned,
            "the version keeps the date of the member that owns it, not the one of the member that also declares it"
        );
    }

    fn the_ref() -> CollectionRef {
        CollectionRef {
            namespace: "hodei".into(),
            name: "demo".into(),
        }
    }

    #[test]
    fn every_route_of_the_client_dialect_parses() {
        for (path, expected) in [
            ("api", Route::ApiRoot),
            ("api/", Route::ApiRoot),
            (
                "api/v3/collections/hodei/demo/",
                Route::CollectionDetail(the_ref()),
            ),
            (
                "api/v3/collections/hodei/demo/versions/",
                Route::CollectionVersions(the_ref()),
            ),
            (
                "api/v3/collections/hodei/demo/versions/1.0.0/",
                Route::CollectionVersion(the_ref(), "1.0.0".into()),
            ),
            ("api/v3/artifacts/collections/", Route::Publish),
            (
                "api/v3/imports/collections/838d1308-a8f4-402c-95cb-7823f3806cd8/",
                Route::ImportTask("838d1308-a8f4-402c-95cb-7823f3806cd8".into()),
            ),
            (
                "artifact/0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef/hodei-demo-1.0.0.tar.gz",
                Route::Artifact(
                    "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef".into(),
                    the_ref(),
                    "1.0.0".into(),
                ),
            ),
        ] {
            assert_eq!(parse(path), Some(expected), "{path} does not parse");
        }
    }

    #[test]
    fn a_version_with_a_prerelease_parses_whole() {
        let route = parse("api/v3/collections/hodei/demo/versions/1.0.0-beta.1+build/");
        assert_eq!(
            route,
            Some(Route::CollectionVersion(
                the_ref(),
                "1.0.0-beta.1+build".into()
            ))
        );
    }

    #[test]
    fn a_path_that_hides_a_traversal_is_not_a_route() {
        assert_eq!(parse("api/v3/collections/../demo"), None);
        assert_eq!(parse("api/v3/collections/hodei//versions/"), None);
        assert_eq!(parse("api/v3/imports/collections/../.."), None);
        assert_eq!(parse("artifact/short/hodei-demo-1.0.0.tar.gz"), None);
        assert_eq!(parse("artifact/../hodei/demo/1.0.0.tar.gz"), None);
    }

    #[test]
    fn a_name_that_the_artifact_file_cannot_carry_is_not_a_route() {
        // The dash is not in the namespace or name grammar, and that is
        // what keeps the artifact file name unambiguous: the first two
        // segments are theirs, and everything after is the version.
        assert_eq!(parse("api/v3/collections/hodei-two/demo"), None);
        assert_eq!(parse("api/v3/collections/hodei/demo-two"), None);
        let route = parse(
            "artifact/0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef/hodei-demo-two-1.0.0.tar.gz",
        );
        assert_eq!(
            route,
            Some(Route::Artifact(
                "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef".into(),
                the_ref(),
                "two-1.0.0".into(),
            )),
            "the parse is deterministic: the rest after the name is the version"
        );
    }

    #[test]
    fn the_page_of_the_query_defaults_like_the_client_asks() {
        assert_eq!(
            the_page_of("limit=100"),
            Page {
                limit: 100,
                offset: 0
            }
        );
        assert_eq!(
            the_page_of("limit=10&offset=10"),
            Page {
                limit: 10,
                offset: 10
            }
        );
        assert_eq!(
            the_page_of(""),
            Page {
                limit: 100,
                offset: 0
            }
        );
        // A limit above the one the client asks with is clamped, not
        // honored: the page the server builds must stay one the client
        // can follow.
        assert_eq!(
            the_page_of("limit=1000").limit,
            100,
            "the limit is clamped to the page size of the protocol"
        );
    }

    #[test]
    fn the_documents_carry_the_fields_the_client_reads() {
        let base = "/galaxy/repo";
        let root = api_root_document();
        assert_eq!(root["available_versions"]["v3"], "v3/");

        let document = collection_document(
            base,
            &the_ref(),
            DateTime::parse_from_rfc3339("2026-11-20T10:00:00Z")
                .unwrap()
                .with_timezone(&Utc),
            DateTime::parse_from_rfc3339("2026-11-20T11:00:00Z")
                .unwrap()
                .with_timezone(&Utc),
        );
        assert_eq!(document["namespace"]["name"], "hodei");
        assert_eq!(document["name"], "demo");
        assert_eq!(document["created_at"], "2026-11-20T10:00:00Z");
        assert_eq!(document["updated_at"], "2026-11-20T11:00:00Z");

        let version =
            version_document(base, &the_ref(), "1.0.0", &"a".repeat(64), 1234, &json!({}));
        assert_eq!(version["namespace"]["name"], "hodei");
        assert_eq!(version["collection"]["name"], "demo");
        assert_eq!(version["version"], "1.0.0");
        assert_eq!(
            version["download_url"],
            format!(
                "/galaxy/repo/artifact/{}/hodei-demo-1.0.0.tar.gz",
                "a".repeat(64)
            )
        );
        assert_eq!(version["artifact"]["sha256"], "a".repeat(64));
        assert_eq!(version["artifact"]["size"], 1234);
        // The download URL is an absolute path: the one shape the client
        // accepts next to an absolute URL.
        assert!(version["download_url"].as_str().unwrap().starts_with('/'));
    }

    #[test]
    fn the_versions_page_follows_the_drf_shape() {
        let base = "/galaxy/repo";
        let entries = vec![
            VersionEntry {
                version: "1.1.0".into(),
                created_at: Utc::now(),
            },
            VersionEntry {
                version: "1.0.0".into(),
                created_at: Utc::now(),
            },
        ];
        let page = versions_page_document(
            base,
            &the_ref(),
            &entries,
            Page {
                limit: 1,
                offset: 1,
            },
            Some(&the_next_link(
                base,
                &the_ref(),
                Page {
                    limit: 1,
                    offset: 2,
                },
            )),
        );
        assert_eq!(page["meta"]["count"], 2);
        assert_eq!(page["data"].as_array().unwrap().len(), 2);
        assert_eq!(page["data"][0]["version"], "1.1.0");
        let next = page["links"]["next"].as_str().unwrap();
        assert!(
            next.starts_with('/'),
            "the pagination link is an absolute path, the shape the client accepts"
        );
        assert!(next.contains("limit=1&offset=2"));
        let last = versions_page_document(
            base,
            &the_ref(),
            &entries,
            Page {
                limit: 100,
                offset: 0,
            },
            None,
        );
        assert!(last["links"]["next"].is_null());
    }

    #[test]
    fn the_versions_order_newest_first_by_semantics() {
        let mut entries = vec![
            VersionEntry {
                version: "1.10.0".into(),
                created_at: Utc::now(),
            },
            VersionEntry {
                version: "1.9.0".into(),
                created_at: Utc::now(),
            },
            VersionEntry {
                version: "2.0.0".into(),
                created_at: Utc::now(),
            },
        ];
        the_sorted_versions(&mut entries);
        let names: Vec<&str> = entries.iter().map(|entry| entry.version.as_str()).collect();
        assert_eq!(names, vec!["2.0.0", "1.10.0", "1.9.0"]);
    }

    /// A ustar member written the way the format is read back: header,
    /// content and the padding that rounds the record up.
    fn the_member_bytes(name: &str, content: &[u8]) -> Vec<u8> {
        let mut bytes = vec![0u8; 512];
        bytes[..name.len()].copy_from_slice(name.as_bytes());
        let size = format!("{:011o}", content.len());
        bytes[124..124 + size.len()].copy_from_slice(size.as_bytes());
        bytes[148..156].copy_from_slice(b"        ");
        bytes[156] = b'0';
        bytes[257..262].copy_from_slice(b"ustar");
        let checksum: u32 = bytes.iter().map(|byte| *byte as u32).sum();
        let checksum = format!("{:06o}\0 ", checksum);
        bytes[148..156].copy_from_slice(checksum.as_bytes());
        let mut member = bytes;
        member.extend_from_slice(content);
        let padding = the_padding_of(content.len());
        member.extend(std::iter::repeat_n(0u8, padding));
        member
    }

    /// G6: a gzip of zeros that expands past the limit is refused as too
    /// large, and what stays under it still reads.
    #[test]
    fn a_gzip_that_expands_past_the_limit_is_refused() {
        let mut bomb = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::best());
        bomb.write_all(&vec![0u8; 8 * 1024 * 1024])
            .expect("the zeros");
        let bomb = bomb.finish().expect("the gzip finish");
        assert!(bomb.len() < 64 * 1024, "the bomb is small on the wire");
        assert_eq!(
            the_collection_identity_within(&bomb, 1024 * 1024),
            Err(IdentityError::TooLarge)
        );
        // Under the limit it is only an unreadable tarball, not a bomb.
        assert_eq!(
            the_collection_identity_within(&bomb, 16 * 1024 * 1024),
            Err(IdentityError::Unreadable)
        );
    }

    #[test]
    fn the_identity_of_a_gzipped_artifact_is_the_manifest_one() {
        let manifest = json!({
            "collection_info": {
                "namespace": "hodei",
                "name": "demo",
                "version": "1.0.0",
                "dependencies": { "hodei.base": ">=1.0.0,<2.0.0" },
            },
            "format": 1,
        });
        let mut tar = Vec::new();
        tar.extend_from_slice(&the_member_bytes(
            "MANIFEST.json",
            manifest.to_string().as_bytes(),
        ));
        tar.extend_from_slice(&the_member_bytes("README.md", b"# demo\n"));
        tar.extend_from_slice(&[0u8; 1024]);
        let mut gzipped = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
        gzipped.write_all(&tar).expect("the gzip write");
        let artifact = gzipped.finish().expect("the gzip finish");

        let identity = the_collection_identity(&artifact).expect("the identity");
        assert_eq!(identity.namespace, "hodei");
        assert_eq!(identity.name, "demo");
        assert_eq!(identity.version, "1.0.0");
        assert_eq!(identity.dependencies["hodei.base"], ">=1.0.0,<2.0.0");
    }

    #[test]
    fn the_identity_of_a_plain_tarball_is_read_the_same() {
        let manifest = json!({
            "collection_info": {
                "namespace": "hodei",
                "name": "demo",
                "version": "1.0.0",
                "dependencies": {},
            },
        });
        let mut tar = Vec::new();
        tar.extend_from_slice(&the_member_bytes(
            "MANIFEST.json",
            manifest.to_string().as_bytes(),
        ));
        tar.extend_from_slice(&[0u8; 512]);
        let identity = the_collection_identity(&tar).expect("the identity");
        assert_eq!(identity.fqcn(), "hodei.demo");
    }

    #[test]
    fn an_artifact_that_is_not_a_collection_is_not_an_identity() {
        assert_eq!(the_collection_identity(b"not a tarball"), None);
        assert_eq!(the_collection_identity(&[]), None);
        // A truncated gzip: the magic says gzip, the stream does not end.
        assert_eq!(the_collection_identity(&[0x1f, 0x8b, 0x08]), None);
        // A tarball whose manifest is not the document the format built.
        let mut tar = Vec::new();
        tar.extend_from_slice(&the_member_bytes("MANIFEST.json", b"{not json"));
        assert_eq!(the_collection_identity(&tar), None);
    }

    #[test]
    fn the_artifact_file_round_trips_with_its_version() {
        let (reference, version) =
            CollectionRef::from_artifact_file("hodei-demo-1.0.0.tar.gz").expect("the file");
        assert_eq!(reference, the_ref());
        assert_eq!(version, "1.0.0");
        assert_eq!(reference.artifact_file(&version), "hodei-demo-1.0.0.tar.gz");
        // A version that carries dashes keeps them: the first two
        // segments are the namespace and the name, the rest is the
        // version, whole.
        let (reference, version) =
            CollectionRef::from_artifact_file("hodei-demo-1.0.0-beta.1.tar.gz").expect("the file");
        assert_eq!(version, "1.0.0-beta.1");
        assert_eq!(
            reference.artifact_file(&version),
            "hodei-demo-1.0.0-beta.1.tar.gz"
        );
        assert_eq!(CollectionRef::from_artifact_file("hodei.tar.gz"), None);
        assert_eq!(CollectionRef::from_artifact_file("a-b-c/d.tar.gz"), None);
    }

    #[test]
    fn the_upstream_path_of_a_route_is_the_path_the_client_asks_for() {
        for (path, expected) in [
            (
                "api/v3/collections/hodei/demo/",
                "api/v3/collections/hodei/demo/",
            ),
            (
                "api/v3/collections/hodei/demo/versions/",
                "api/v3/collections/hodei/demo/versions/",
            ),
            (
                "api/v3/collections/hodei/demo/versions/1.0.0/",
                "api/v3/collections/hodei/demo/versions/1.0.0/",
            ),
        ] {
            let route = parse(path).expect("the route parses");
            assert_eq!(route.the_upstream_path(), Some(expected.to_string()));
        }
        // The artifact is not one of them: its URL is the one the
        // upstream's document declares, and that URL is temporary.
        let artifact = parse("artifact/0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef/hodei-demo-1.0.0.tar.gz")
            .expect("the route parses");
        assert_eq!(artifact.the_upstream_path(), None);
    }

    #[test]
    fn the_asset_paths_of_a_proxy_are_the_identity_of_what_they_hold() {
        let detail = parse("api/v3/collections/hodei/demo/").expect("the route");
        assert_eq!(
            detail.the_asset_path(),
            Some("documents/galaxy/collection/hodei/demo".to_string())
        );
        let version = parse("api/v3/collections/hodei/demo/versions/1.0.0/").expect("the route");
        assert_eq!(
            version.the_asset_path(),
            Some("documents/galaxy/version/hodei/demo/1.0.0/".to_string())
        );
        // The bytes of an artifact live where the hosted surface puts
        // them: the identity of an artifact does not depend on the
        // modality of the repository that holds it.
        let artifact = parse("artifact/0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef/hodei-demo-1.0.0.tar.gz")
            .expect("the route");
        assert_eq!(
            artifact.the_asset_path(),
            Some("artifacts/hodei/demo/1.0.0.tar.gz".to_string())
        );
        // Two pages of versions are two documents.
        let page = the_page_of("limit=100&offset=100");
        assert_eq!(
            the_versions_asset_path(&the_ref(), page),
            "documents/galaxy/versions/hodei/demo/limit-100-offset-100"
        );
        assert_ne!(
            the_versions_asset_path(&the_ref(), page),
            the_versions_asset_path(&the_ref(), the_page_of("limit=100")),
        );
    }

    #[test]
    fn the_content_of_a_proxy_is_the_artifact_and_not_the_documents() {
        assert!(is_content_path("artifacts/hodei/demo/1.0.0.tar.gz"));
        assert!(!is_content_path(
            "documents/galaxy/version/hodei/demo/1.0.0/"
        ));
        assert!(!is_content_path("documents/galaxy/collection/hodei/demo"));
    }

    #[test]
    fn the_proxy_serves_its_own_links_and_the_upstreams_digest() {
        let upstream = json!({
            "href": "https://galaxy.example/api/v3/collections/hodei/demo/versions/1.0.0/",
            "download_url": "https://galaxy.example/api/v3/artifacts/collections/hodei/demo/1.0.0/?signature=abc",
            "artifact": {
                "filename": "hodei-demo-1.0.0.tar.gz",
                "sha256": "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef",
                "size": 42,
            },
            "metadata": { "dependencies": { "other.thing": ">=1.0.0" }, "tags": ["a"] },
            "signatures": [{ "signature": "the signature of the collection" }],
        });
        let document =
            the_proxy_version_document("/galaxy/galaxy-proxy", &the_ref(), "1.0.0", &upstream)
                .expect("the document");
        // The link and the download URL are the proxy's: the client
        // never sees the upstream, and never sees a signed URL.
        assert_eq!(
            document["href"],
            json!("/galaxy/galaxy-proxy/api/v3/collections/hodei/demo/versions/1.0.0/")
        );
        assert_eq!(
            document["download_url"],
            json!(
                "/galaxy/galaxy-proxy/artifact/0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef/hodei-demo-1.0.0.tar.gz"
            )
        );
        // The digest, the dependencies and the signatures are the
        // upstream's: the client verifies the artifact against the very
        // digest the upstream declared.
        assert_eq!(
            document["artifact"]["sha256"],
            json!("0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef")
        );
        assert_eq!(
            document["metadata"]["dependencies"],
            json!({ "other.thing": ">=1.0.0" })
        );
        assert_eq!(
            document["signatures"],
            json!([{ "signature": "the signature of the collection" }])
        );
        // The upstream's URL is read, and it is not the one that is
        // served.
        assert_eq!(
            the_upstream_download_url(&upstream),
            Some(
                "https://galaxy.example/api/v3/artifacts/collections/hodei/demo/1.0.0/?signature=abc"
            )
        );
    }

    #[test]
    fn a_version_without_a_digest_is_not_served() {
        let upstream = json!({
            "download_url": "https://galaxy.example/artifact",
            "artifact": { "sha256": "not a digest" },
        });
        assert_eq!(the_upstream_digest(&upstream), None);
        assert!(
            the_proxy_version_document("/galaxy/galaxy-proxy", &the_ref(), "1.0.0", &upstream)
                .is_none()
        );
    }

    #[test]
    fn the_proxy_serves_the_page_of_the_upstream_with_its_own_links() {
        // The DRF shape of the upstream.
        let upstream = json!({
            "count": 2,
            "next": "https://galaxy.example/api/v3/collections/hodei/demo/versions/?limit=100&offset=1",
            "results": [
                { "version": "1.0.0", "created_at": "2024-01-01T00:00:00Z" },
                { "version": "0.9.0", "created_at": "2023-01-01T00:00:00Z" },
            ],
        });
        let page = the_page_of("limit=100");
        let document =
            the_proxy_versions_document("/galaxy/galaxy-proxy", &the_ref(), &upstream, page);
        let versions: Vec<&str> = document["data"]
            .as_array()
            .expect("the data")
            .iter()
            .map(|entry| entry["version"].as_str().expect("the version"))
            .collect();
        // The order is the upstream's: the proxy does not sort what it
        // did not read.
        assert_eq!(versions, vec!["1.0.0", "0.9.0"]);
        // The next link is the proxy's, with the pagination the upstream
        // stated.
        assert_eq!(
            document["links"]["next"],
            json!(
                "/galaxy/galaxy-proxy/api/v3/collections/hodei/demo/versions/?limit=100&offset=1"
            )
        );
        assert_eq!(document["meta"]["count"], json!(2));
        // The shape of the collections API v3 is read too.
        let v3 = json!({
            "meta": { "count": 1 },
            "links": { "next": Value::Null },
            "data": [ { "version": "2.0.0" } ],
        });
        let document = the_proxy_versions_document("/galaxy/galaxy-proxy", &the_ref(), &v3, page);
        assert_eq!(document["data"][0]["version"], json!("2.0.0"));
        assert_eq!(document["links"]["next"], Value::Null);
    }

    #[test]
    fn a_page_that_declares_more_versions_says_which_page_follows() {
        let upstream = json!({
            "meta": { "count": 3 },
            "data": [ { "version": "1.0.0" } ],
        });
        let page = the_page_of("limit=1");
        let document =
            the_proxy_versions_document("/galaxy/galaxy-proxy", &the_ref(), &upstream, page);
        assert_eq!(
            document["links"]["next"],
            json!("/galaxy/galaxy-proxy/api/v3/collections/hodei/demo/versions/?limit=1&offset=1")
        );
        // The last page says that nothing follows it.
        let last = the_page_of("limit=1&offset=2");
        let document =
            the_proxy_versions_document("/galaxy/galaxy-proxy", &the_ref(), &upstream, last);
        assert_eq!(document["links"]["next"], Value::Null);
    }

    #[test]
    fn the_representation_of_a_version_does_not_carry_the_signed_url() {
        let upstream = json!({
            "href": "http://galaxy.example/api/v3/collections/hodei/demo/versions/1.0.0/",
            "namespace": { "name": "hodei" },
            "collection": { "name": "demo" },
            "version": "1.0.0",
            "download_url": "http://storage.example/artifact/demo.tar.gz?signature=SECRET&expires=1",
            "artifact": {
                "filename": "hodei-demo-1.0.0.tar.gz",
                "sha256": "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef",
                "size": 42,
            },
            "metadata": { "dependencies": {}, "tags": [] },
            "signatures": [{ "signature": "the signature" }],
        });
        let kept = the_sanitized_document(DocumentKind::Version, &upstream);
        let text = kept.to_string();
        assert!(
            !text.contains("SECRET"),
            "the signed URL is not in what is kept: {text}"
        );
        assert!(!text.contains("storage.example"));
        // What the dialect is built from is kept.
        assert_eq!(
            kept["artifact"]["sha256"],
            json!("0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef")
        );
        assert_eq!(kept["artifact"]["size"], json!(42));
        assert_eq!(kept["signatures"][0]["signature"], json!("the signature"));
        assert!(kept["metadata"]["dependencies"].is_object());
    }

    #[test]
    fn the_representation_of_a_document_is_recognized_as_one() {
        // The representation is a function of the upstream's document,
        // and applying it again changes nothing: what the proxy keeps is
        // recognizable as what the proxy wrote.
        for (kind, upstream) in [
            (
                DocumentKind::Collection,
                json!({
                    "href": "http://galaxy.example/api/v3/collections/hodei/demo/",
                    "namespace": { "name": "hodei" },
                    "name": "demo",
                    "created_at": "2024-01-01T00:00:00Z",
                    "updated_at": "2024-01-02T00:00:00Z",
                }),
            ),
            (
                DocumentKind::Versions,
                json!({
                    "meta": { "count": 2 },
                    "links": { "next": "http://galaxy.example/api/v3/collections/hodei/demo/versions/?limit=100&offset=1" },
                    "data": [{
                        "href": "http://galaxy.example/api/v3/collections/hodei/demo/versions/1.0.0/",
                        "version": "1.0.0",
                        "created_at": "2024-01-02T00:00:00Z",
                    }],
                }),
            ),
            (
                DocumentKind::Version,
                json!({
                    "download_url": "http://storage.example/artifact/demo.tar.gz?signature=SECRET",
                    "artifact": { "sha256": "abc", "size": 42 },
                    "metadata": { "dependencies": {}, "tags": [] },
                    "signatures": [],
                }),
            ),
        ] {
            let kept = the_sanitized_document(kind, &upstream);
            assert_eq!(
                the_sanitized_document(kind, &kept),
                kept,
                "the representation of a {kind:?} is recognized as one"
            );
            assert_ne!(
                kept, upstream,
                "the upstream's own document is not a representation of this release"
            );
        }
    }

    #[test]
    fn the_representation_of_a_page_keeps_the_pagination_and_nothing_else() {
        let upstream = json!({
            "meta": { "count": 2 },
            "links": { "next": "http://galaxy.example/api/v3/collections/hodei/demo/versions/?limit=100&offset=1" },
            "data": [{
                "href": "http://galaxy.example/api/v3/collections/hodei/demo/versions/1.0.0/",
                "version": "1.0.0",
                "created_at": "2024-01-02T00:00:00Z",
            }],
        });
        let kept = the_sanitized_document(DocumentKind::Versions, &upstream);
        assert_eq!(kept["meta"]["count"], json!(2));
        assert_eq!(kept["data"][0]["version"], json!("1.0.0"));
        assert_eq!(kept["data"][0]["created_at"], json!("2024-01-02T00:00:00Z"));
        // The link of the upstream keeps its pagination and loses its
        // origin.
        assert_eq!(kept["links"]["next"], json!("?limit=100&offset=1"));
        assert!(!kept.to_string().contains("galaxy.example"));
    }

    #[test]
    fn the_representation_of_a_page_keeps_the_drf_shape_too() {
        // The readers accept the count and the link of the page in two
        // shapes: the one of the collections API v3 and the DRF one. A
        // representation that kept only one of them would serve a
        // listing that is truncated or without its page.
        let upstream = json!({
            "count": 2,
            "next": "http://galaxy.example/api/v3/collections/hodei/demo/versions/?limit=100&offset=1",
            "results": [{
                "href": "http://galaxy.example/api/v3/collections/hodei/demo/versions/1.0.0/",
                "version": "1.0.0",
                "created_at": "2024-01-02T00:00:00Z",
            }],
        });
        let kept = the_sanitized_document(DocumentKind::Versions, &upstream);
        assert_eq!(kept["count"], json!(2));
        assert_eq!(kept["data"][0]["version"], json!("1.0.0"));
        assert_eq!(kept["next"], json!("?limit=100&offset=1"));
        assert!(!kept.to_string().contains("galaxy.example"));
        // What the readers see of it is the same as what they saw of the
        // upstream's document.
        let page = the_page_of("limit=100");
        let reference = the_ref();
        let before =
            the_proxy_versions_document("/galaxy/galaxy-proxy", &reference, &upstream, page);
        let after = the_proxy_versions_document("/galaxy/galaxy-proxy", &reference, &kept, page);
        assert_eq!(
            before, after,
            "the listing the client reads does not change"
        );
        assert_eq!(after["meta"]["count"], json!(2));
        assert_eq!(
            after["links"]["next"],
            json!(
                "/galaxy/galaxy-proxy/api/v3/collections/hodei/demo/versions/?limit=100&offset=1"
            ),
            "the DRF pagination survives the representation"
        );
        // And the representation is recognized as one.
        assert_eq!(the_sanitized_document(DocumentKind::Versions, &kept), kept);
    }

    #[test]
    fn the_representation_keeps_both_shapes_at_once() {
        // An upstream that states the count in the two shapes keeps both
        // of them, and the reader reads the one it reads first.
        let upstream = json!({
            "meta": { "count": 3 },
            "count": 3,
            "links": { "next": "http://galaxy.example/api/v3/collections/hodei/demo/versions/?limit=100&offset=1" },
            "next": "http://galaxy.example/api/v3/collections/hodei/demo/versions/?limit=100&offset=1",
            "data": [{ "version": "1.0.0" }],
        });
        let kept = the_sanitized_document(DocumentKind::Versions, &upstream);
        assert_eq!(kept["meta"]["count"], json!(3));
        assert_eq!(kept["count"], json!(3));
        assert_eq!(kept["links"]["next"], json!("?limit=100&offset=1"));
        assert_eq!(kept["next"], json!("?limit=100&offset=1"));
        assert_eq!(the_sanitized_document(DocumentKind::Versions, &kept), kept);
    }

    #[test]
    fn the_opaque_subtrees_keep_their_text_and_nothing_else() {
        // The dependencies, the tags and the signatures are what the
        // collection declares: their text is kept, and what is not text
        // is not.
        let upstream = json!({
            "download_url": "http://storage.example/artifact/demo.tar.gz?signature=SECRET",
            "artifact": { "sha256": "abc", "size": 42 },
            "metadata": {
                "dependencies": { "acme.other": ">=1.0.0" },
                "tags": ["stable"],
            },
            "signatures": [{ "signature": "the signature", "signing_key": "the key" }],
        });
        let kept = the_sanitized_document(DocumentKind::Version, &upstream);
        assert_eq!(
            kept["metadata"]["dependencies"]["acme.other"],
            json!(">=1.0.0")
        );
        assert_eq!(kept["metadata"]["tags"][0], json!("stable"));
        assert_eq!(kept["signatures"][0]["signature"], json!("the signature"));
        assert_eq!(kept["signatures"][0]["signing_key"], json!("the key"));
        // What is not text is not kept: what is left is the text of the
        // collection.
        let nested = json!({
            "metadata": {
                "dependencies": { "acme.other": { "version": "1.0.0" } },
                "tags": ["stable", { "name": "not text" }],
            },
            "signatures": [{ "signature": "the signature", "key": { "nested": 1 } }],
        });
        let kept = the_sanitized_document(DocumentKind::Version, &nested);
        assert!(
            kept["metadata"]["dependencies"]
                .as_object()
                .expect("the dependencies")
                .is_empty(),
            "a dependency that is not text is not kept"
        );
        assert_eq!(
            kept["metadata"]["tags"].as_array().expect("the tags").len(),
            1
        );
        assert_eq!(kept["signatures"][0]["signature"], json!("the signature"));
        assert!(kept["signatures"][0]["key"].is_null());
        assert_eq!(the_sanitized_document(DocumentKind::Version, &kept), kept);
    }
}
