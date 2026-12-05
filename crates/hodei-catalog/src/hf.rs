//! The **hf** grammar of the Hugging Face Hub read dialect.
//!
//! This holds the **pure** part: the route table that the `hf` CLI
//! (`huggingface_hub` 1.x, which speaks httpx) builds against a hub, the
//! JSON revision documents and the resolve metadata headers.
//! The dialect is fixed by the client and was verified by the HSP-169 spike
//! against huggingface.co and against a local fixture (FMT-07 of
//! `uat/UAT-FORMATS.md`):
//!
//! 1. `GET /api/models/{repo_id}/revision/{rev}`: the revision
//!    document, with `id`, `sha` and `siblings[]` (`rfilename`). The `sha`
//!    is the commit that the client later uses in resolves.
//! 2. `HEAD /{repo_id}/resolve/{rev}/{rfilename}`: a `302` whose
//!    metadata travels in headers: `X-Repo-Commit` (the commit),
//!    `X-Linked-Etag` (the file's sha256, quoted),
//!    `X-Linked-Size` (its length) and `Location`, **relative** (a path
//!    without scheme or host, the classic hub form) towards the blob.
//! 3. `HEAD`/`GET {Location}`: the metadata is read from the final response
//!    of the redirect and the bytes are streamed; the response `ETag` is
//!    the sha256 of the content.
//!
//! The client does **not** emit `X-Xet-*` when the server does not announce it
//! (server decision): the dialect falls back to the classic HTTP route. And on
//! that route the client ONLY verifies the size (it does not check the declared
//! sha256): integrity is guaranteed by the server's CAS
//! (connection with HSP-105), which refuses to serve bytes that are not its
//! digest.
//!
//! A model in the catalog is the set of assets
//! `artifacts/{owner}/{name}/{rfilename}`; the revision commit is
//! the digest of the snapshot listing (`rfilename sha256`, sorted): it is
//! deterministic and only changes when the content it declares changes.
//!
//! # The proxy of models
//!
//! The same dialect is spoken against an **upstream hub** when the
//! repository is a `proxy`: the revision document is the one the upstream
//! declares, and the bytes are the ones the upstream serves. Two things
//! change with respect to the seeded hub, and both are about the
//! **revision**:
//!
//! - The upstream's revisions are **mutable**: `main` moves. The proxy
//!   does not serve a moving name as if it were a fixed one: the
//!   revision document it serves declares the **commit** the upstream
//!   resolved `main` to, and that commit is what names the bytes that
//!   are cached and served afterwards. A mutable name is pinned to a
//!   commit; what the client downloads is the commit.
//! - The upstream identifies its blobs by a **git id** (a sha1) when the
//!   file is small, and by a **sha256** when the file is in LFS. Only the
//!   second is a content digest that this catalog can check, so the
//!   dialect's etag is always the sha256 that the proxy computed over
//!   the bytes it stored, and the upstream's sha256 is used to **verify**
//!   them when the upstream declares one.
//!
//! What the proxy does not do is promise the whole hub: no datasets, no
//! spaces, no inference, no Git, no LFS and no Xet. It is the read of a
//! model's revision and of its files, and nothing else.

use base64::Engine as _;
use chrono::{DateTime, SecondsFormat, Utc};
use serde_json::{Value, json};
use sha1::{Digest as _, Sha1};
use sha2::Sha256;

/// The identity of a model: `owner/name`, the client's `repo_id`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModelRef {
    /// The model owner.
    pub owner: String,
    /// The model name.
    pub name: String,
}

impl ModelRef {
    /// The `repo_id` as the client names it.
    pub fn repo_id(&self) -> String {
        format!("{}/{}", self.owner, self.name)
    }

    /// The catalog prefix of all the model's files:
    /// `artifacts/{owner}/{name}/`.
    pub fn asset_prefix(&self) -> String {
        format!("artifacts/{}/{}", self.owner, self.name)
    }

    /// The catalog asset of a model file.
    pub fn asset_path(&self, filename: &str) -> String {
        format!("{}/{filename}", self.asset_prefix())
    }
}

/// A part of the `repo_id` (`owner` or `name`).
///
/// The hub grammar: letters, digits, hyphen, dot and underscore, and
/// starts with a letter or digit. A leading dot is a hidden repo in the
/// real hub, and `.` and `..` hide paths: none of that is a repo.
pub fn valid_repo_part(text: &str) -> bool {
    !text.is_empty()
        && text.len() <= 96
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

/// A sibling's `rfilename`: the file path inside the model.
///
/// It may contain subdirectories (the hub stores paths, not names), so
/// each segment must be a legitimate segment: not empty, not `..`,
/// not a Windows separator, and no URI reference delimiters. The list
/// is the one that makes the path an unambiguous reference, the
/// same as the one for raw content.
pub fn valid_filename(text: &str) -> bool {
    if text.is_empty() || text.len() > 1024 {
        return false;
    }
    let segments: Vec<&str> = text.split('/').collect();
    if segments.iter().any(|segment| segment.is_empty()) {
        return false;
    }
    segments.iter().all(|segment| valid_segment(segment))
}

/// A segment of an `rfilename`: the RFC 3986 `pchar`s, the same list
/// as the one for the hub's raw content.
fn valid_segment(segment: &str) -> bool {
    if segment.is_empty() || segment == "." || segment == ".." {
        return false;
    }
    segment.bytes().all(|byte| {
        byte.is_ascii_alphanumeric()
            || matches!(
                byte,
                b'-' | b'.'
                    | b'_'
                    | b'~'
                    | b'!'
                    | b'$'
                    | b'&'
                    | b'\''
                    | b'('
                    | b')'
                    | b'*'
                    | b'+'
                    | b','
                    | b';'
                    | b'='
                    | b':'
                    | b'@'
            )
    })
}

/// A sha256, as carried by the `X-Linked-Etag`, the `ETag` and the blob
/// path.
pub fn valid_sha256(text: &str) -> bool {
    text.len() == 64 && text.bytes().all(|byte| byte.is_ascii_hexdigit())
}

/// A commit of the upstream: the 40-hex git commit that the hub names a
/// revision with.
///
/// It is not a sha256 and it is not a content digest: it names a
/// **revision**, and the bytes of a revision are the ones that revision
/// declares.
pub fn valid_commit(text: &str) -> bool {
    text.len() == 40 && text.bytes().all(|byte| byte.is_ascii_hexdigit())
}

/// A revision that the read dialect names: the `main` branch, a
/// 40-hex commit of the upstream or a 64-hex sha256.
///
/// The hosted surface answers with the sha256 of its own listing; the
/// proxy answers with the commit of the upstream, and the two are told
/// apart by their length. Another branch does not exist in this
/// release's hosted, and a commit that is not the snapshot's sha256 is a
/// revision that the hub never served.
pub fn valid_revision(text: &str) -> bool {
    text == "main" || valid_sha256(text) || valid_commit(text)
}

/// What the CLI can request on the surface of an hf repository.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Route {
    /// `GET /api/models/{owner}/{name}/revision/{rev}`: the model's
    /// revision document.
    ApiRevision(ModelRef, String),
    /// `GET /api/models/{owner}/{name}`: the model at the head of its
    /// branch. The client asks it when it is not told which revision it
    /// wants.
    ApiModel(ModelRef),
    /// `GET /api/models/{owner}/{name}/tree/{rev}`: the tree of a
    /// revision, the listing the client asks for when the siblings of the
    /// revision document are not trustworthy.
    Tree(ModelRef, String),
    /// `HEAD`/`GET /{owner}/{name}/resolve/{rev}/{rfilename}`: the
    /// file metadata (the resolve's `302`) and, on `GET`, the
    /// bytes without redirect.
    Resolve(ModelRef, String, String),
    /// `HEAD`/`GET /cdn-lfs/{owner}/{name}/{sha256}/{rfilename}`: the
    /// final blob metadata and its streamed bytes. The path digest
    /// names the content: the blob's identity is its sha256, exact
    /// CAS.
    Blob(ModelRef, String, String),
    /// `HEAD`/`GET /cdn-lfs/{owner}/{name}/{commit}/{sha256}/{rfilename}`:
    /// the blob of a **pinned** revision.
    ///
    /// The commit says which revision the bytes belong to and the
    /// digest names the content: the two together are what makes the
    /// URL unambiguous, because the same file of two revisions has two
    /// contents and one name.
    PinnedBlob(ModelRef, String, String, String),
}

/// The requested route, already interpreted.
///
/// The input is what remains of `/hf/{repository}/` in the URI, **not**
/// decoded: the protocol grammar is the only one that may look at
/// a `%2f`. A trailing slash is not part of the client grammar; the query
/// does not get here either.
pub fn parse(rest: &str) -> Option<Route> {
    let rest = rest.trim_start_matches('/').trim_end_matches('/');
    if rest.is_empty() {
        return None;
    }
    let segments: Vec<&str> = rest.split('/').collect();
    match segments.as_slice() {
        ["api", "models", owner, name] => Some(Route::ApiModel(the_model(owner, name)?)),
        ["api", "models", owner, name, "revision", rev] if valid_revision(rev) => {
            Some(Route::ApiRevision(the_model(owner, name)?, rev.to_string()))
        }
        ["api", "models", owner, name, "tree", rev] if valid_revision(rev) => {
            Some(Route::Tree(the_model(owner, name)?, rev.to_string()))
        }
        [owner, name, "resolve", rev, rest @ ..] if valid_revision(rev) && !rest.is_empty() => {
            let filename = rest.join("/");
            if !valid_filename(&filename) {
                return None;
            }
            Some(Route::Resolve(
                the_model(owner, name)?,
                rev.to_string(),
                filename,
            ))
        }
        ["cdn-lfs", owner, name, digest, rest @ ..] if valid_sha256(digest) && !rest.is_empty() => {
            let filename = rest.join("/");
            if !valid_filename(&filename) {
                return None;
            }
            Some(Route::Blob(
                the_model(owner, name)?,
                digest.to_string(),
                filename,
            ))
        }
        // The pinned blob of a proxy: the commit comes before the
        // digest. The two shapes cannot be confused: the seeded one
        // starts with a sha256 (64 hex) and this one with a commit (40
        // hex).
        ["cdn-lfs", owner, name, commit, digest, rest @ ..]
            if valid_commit(commit) && valid_sha256(digest) && !rest.is_empty() =>
        {
            let filename = rest.join("/");
            if !valid_filename(&filename) {
                return None;
            }
            Some(Route::PinnedBlob(
                the_model(owner, name)?,
                commit.to_string(),
                digest.to_string(),
                filename,
            ))
        }
        _ => None,
    }
}

fn the_model(owner: &str, name: &str) -> Option<ModelRef> {
    if !valid_repo_part(owner) || !valid_repo_part(name) {
        return None;
    }
    Some(ModelRef {
        owner: owner.to_string(),
        name: name.to_string(),
    })
}

/// The commit of a model snapshot: the digest of the listing that
/// forms it, `rfilename sha256` in order. Two snapshots with the same
/// content are the same commit, and the commit only changes when
/// the content it declares changes: the revision is content-addressed like the
/// CAS that serves it.
pub fn snapshot_commit(entries: &[(&str, &str)]) -> String {
    let mut listing: Vec<String> = entries
        .iter()
        .map(|(filename, digest)| format!("{filename} {digest}"))
        .collect();
    listing.sort();
    let mut hasher = Sha256::new();
    for line in listing {
        hasher.update(line.as_bytes());
        hasher.update(b"\n");
    }
    format!("{:x}", hasher.finalize())
}

/// The timestamp carried by the documents, in the format the
/// client reads without inspecting (`ISO 8601` with seconds).
pub fn the_timestamp(at: DateTime<Utc>) -> String {
    at.to_rfc3339_opts(SecondsFormat::Secs, true)
}

/// The model revision document. The client reads `sha` (the commit
/// it will use in resolves) and `siblings[]` (`rfilename`): the rest is
/// courtesy of the real document.
pub fn revision_document(
    model: &ModelRef,
    commit: &str,
    last_modified: DateTime<Utc>,
    siblings: &[String],
) -> Value {
    json!({
        "id": model.repo_id(),
        "sha": commit,
        "lastModified": the_timestamp(last_modified),
        "siblings": siblings
            .iter()
            .map(|filename| json!({ "rfilename": filename }))
            .collect::<Vec<Value>>(),
    })
}

/// The metadata carried by the resolve and blob headers: the
/// commit, the file's sha256 and its length. The blob's identity is
/// its sha256: it is the etag the client uses to name its cache and the
/// digest the CAS guarantees.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BlobMeta {
    /// The commit of the snapshot that declares the file.
    pub commit: String,
    /// The sha256 of the content, without quotes.
    pub sha256: String,
    /// The length of the content, in bytes.
    pub size: u64,
}

impl BlobMeta {
    /// The dialect headers, in wire order: `X-Repo-Commit`,
    /// `X-Linked-Etag` (the sha256 in quotes, as the real hub
    /// writes it) and `X-Linked-Size`.
    pub fn the_linked_headers(&self) -> [(&'static str, String); 3] {
        [
            ("x-repo-commit", self.commit.clone()),
            ("x-linked-etag", format!("\"{}\"", self.sha256)),
            ("x-linked-size", self.size.to_string()),
        ]
    }
}

/// The resolve `Location`: a **path** from the server root,
/// without scheme or host, the form the classic hub delivers and the one the
/// client resolves against the host of the URL it requested. It carries the
/// model, the digest and the file because the URL has to name what it
/// serves.
pub fn the_download_location(
    base: &str,
    model: &ModelRef,
    meta: &BlobMeta,
    filename: &str,
) -> String {
    format!(
        "{base}/cdn-lfs/{}/{}/{}/{}",
        model.owner, model.name, meta.sha256, filename
    )
}

/// The `Location` of the blob of a **pinned** revision.
///
/// The commit comes with the digest: the same file of two revisions has
/// two contents and one name, and the URL has to say which one it
/// serves.
pub fn the_pinned_download_location(
    base: &str,
    model: &ModelRef,
    commit: &str,
    meta: &BlobMeta,
    filename: &str,
) -> String {
    format!(
        "{base}/cdn-lfs/{}/{}/{}/{}/{}",
        model.owner, model.name, commit, meta.sha256, filename
    )
}

// ---------------------------------------------------------------------------
// The proxy of models
// ---------------------------------------------------------------------------

/// A file of the upstream's revision, as the upstream declares it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UpstreamFile {
    /// The `rfilename` of the file: its path inside the model.
    pub filename: String,
    /// The length of the file, when the upstream declares it.
    pub size: Option<u64>,
    /// The sha256 of the content, when the upstream declares one.
    ///
    /// The hub declares it for the files it keeps in LFS. The small ones
    /// it keeps in git only carry the git id of the blob, which is a
    /// sha1 and not a content digest this catalog can check: there, the
    /// digest is the one the proxy computes.
    pub sha256: Option<String>,
}

/// The revision of a model, as the upstream declares it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UpstreamRevision {
    /// The commit that names the revision.
    pub commit: String,
    /// The moment the upstream says the revision moved, when it says it.
    pub last_modified: Option<String>,
    /// The files of the revision.
    pub files: Vec<UpstreamFile>,
}

impl UpstreamRevision {
    /// The file of the revision, if it declares one.
    pub fn the_file(&self, filename: &str) -> Option<&UpstreamFile> {
        self.files.iter().find(|file| file.filename == filename)
    }

    /// The names of the files of the revision, in the order the upstream
    /// declares them.
    pub fn the_filenames(&self) -> Vec<String> {
        self.files
            .iter()
            .map(|file| file.filename.clone())
            .collect()
    }
}

/// Reads the revision document that the upstream declares.
///
/// `None` when the document is not a revision: a document that does not
/// name a commit, or whose files are not named, is not a revision that
/// can be served, and a revision that is not one is not served as if it
/// were. Nothing is invented here: what the upstream does not declare
/// is not declared.
pub fn read_upstream_revision(value: &Value) -> Option<UpstreamRevision> {
    let commit = value.get("sha")?.as_str()?;
    if !valid_commit(commit) {
        return None;
    }
    let last_modified = value
        .get("lastModified")
        .and_then(Value::as_str)
        .map(str::to_string);
    let siblings = value.get("siblings")?.as_array()?;
    let mut files = Vec::with_capacity(siblings.len());
    for sibling in siblings {
        let filename = sibling.get("rfilename")?.as_str()?;
        if !valid_filename(filename) {
            return None;
        }
        let size = match sibling.get("size") {
            None | Some(Value::Null) => None,
            Some(value) => Some(value.as_u64()?),
        };
        // The sha256 is the one of the LFS entry: the hub declares the
        // git id of the blob in `blobId`, and that is not a sha256.
        let sha256 = match sibling.get("lfs").and_then(|lfs| lfs.get("sha256")) {
            None | Some(Value::Null) => None,
            Some(value) => {
                let declared = value.as_str()?;
                if !valid_sha256(declared) {
                    return None;
                }
                Some(declared.to_ascii_lowercase())
            }
        };
        files.push(UpstreamFile {
            filename: filename.to_string(),
            size,
            sha256,
        });
    }
    Some(UpstreamRevision {
        commit: commit.to_string(),
        last_modified,
        files,
    })
}

/// The catalog path of the revision document of a model.
///
/// The path starts with the **owner**, because that is the unit the
/// scopes of an upstream are written in: a scope of `acme/` says that
/// the models of the owner `acme` may be resolved and that the ones of
/// `acme-2` may not.
pub fn the_revision_asset_path(model: &ModelRef, rev: &str) -> String {
    format!("{}/{}/revision/{}", model.owner, model.name, rev)
}

/// The catalog path of the bytes of a file at a commit.
///
/// The commit is in the path because the bytes of a file **at a
/// commit** are immutable, and the same file at two commits is two
/// contents with one name.
pub fn the_file_asset_path(model: &ModelRef, commit: &str, filename: &str) -> String {
    format!(
        "{}/{}/file/{}/{}",
        model.owner, model.name, commit, filename
    )
}

/// Whether the path is the revision document of a model.
pub fn is_revision_path(asset_path: &str) -> bool {
    asset_path.split('/').nth(2) == Some("revision")
}

/// Whether the revision document names a commit, and not a branch.
///
/// The document of a branch is republished by the upstream when the
/// branch moves; the document of a commit does not move.
pub fn is_pinned_revision(asset_path: &str) -> bool {
    asset_path.rsplit('/').next().is_some_and(valid_commit)
}

/// The path of the revision document in the upstream.
pub fn the_upstream_revision_path(model: &ModelRef, rev: &str) -> String {
    format!("api/models/{}/{}/revision/{}", model.owner, model.name, rev)
}

/// The path of the bytes of a file in the upstream.
///
/// The commit is the one the revision resolved to: the upstream serves
/// a commit and only a commit is immutable.
pub fn the_upstream_file_path(model: &ModelRef, commit: &str, filename: &str) -> String {
    format!(
        "{}/{}/resolve/{}/{}",
        model.owner, model.name, commit, filename
    )
}

// ---------------------------------------------------------------------------
// The write dialect: the publication of a model
// ---------------------------------------------------------------------------

/// What the client asks on the write side of the hf dialect.
///
/// The routes are the ones the client walks when it publishes a model
/// (`hf upload` of `huggingface_hub` 1.x). They were **measured** against
/// the real client, not guessed: the transcript is in
/// `docs/community/hf-hosted-contract.md` and the harness that produced
/// it is in `uat/hf-contract/`.
///
/// The order is the one of the client:
///
/// 1. `POST /api/repos/create`: the model repository is created (or found).
/// 2. `POST /api/models/{owner}/{name}/preupload/{rev}`: the mode of every
///    file of the commit.
/// 3. `POST /{owner}/{name}.git/info/lfs/objects/batch`: the instructions of
///    the objects of the commit.
/// 4. `PUT` of every object, on the URL the batch declared. The bytes
///    travel **without** a credential: the URL is the credential.
/// 5. `POST` of the verification of every object.
/// 6. `POST /api/models/{owner}/{name}/commit/{rev}`: the commit, as ndjson.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WriteRoute {
    /// `POST /api/repos/create`: the creation of the model repository.
    CreateRepo,
    /// `POST /api/models/{owner}/{name}/preupload/{rev}`: the mode of every
    /// file of the commit.
    Preupload(ModelRef, String),
    /// `POST /{owner}/{name}.git/info/lfs/objects/batch`: the instructions of
    /// the objects of the commit.
    LfsBatch(ModelRef),
    /// `PUT /lfs/put/{owner}/{name}/{oid}/{size}`: the bytes of one object.
    ///
    /// The digest and the length are in the path because they are what the
    /// URL is bound to: the bytes that arrive have to be the ones the
    /// commit names.
    LfsPut(ModelRef, String, u64),
    /// `POST /lfs/verify/{owner}/{name}/{oid}`: the verification of one
    /// object.
    LfsVerify(ModelRef, String),
    /// `POST /api/models/{owner}/{name}/commit/{rev}`: the commit.
    Commit(ModelRef, String),
    /// `POST /api/models/{owner}/{name}/branch/{branch}`: the creation of a
    /// branch.
    CreateBranch(ModelRef, String),
}

/// The write side of the grammar, interpreted.
///
/// The input is what remains of `/hf/{repository}/` in the URI, **not**
/// decoded, exactly as in the read side: the protocol grammar is the only
/// one that may look at a `%2f`.
pub fn parse_write(rest: &str) -> Option<WriteRoute> {
    let rest = rest.trim_start_matches('/').trim_end_matches('/');
    if rest.is_empty() {
        return None;
    }
    let segments: Vec<&str> = rest.split('/').collect();
    match segments.as_slice() {
        ["api", "repos", "create"] => Some(WriteRoute::CreateRepo),
        ["api", "models", owner, name, "preupload", rev] if valid_revision(rev) => Some(
            WriteRoute::Preupload(the_model(owner, name)?, rev.to_string()),
        ),
        ["api", "models", owner, name, "commit", rev] if valid_revision(rev) => {
            Some(WriteRoute::Commit(the_model(owner, name)?, rev.to_string()))
        }
        ["api", "models", owner, name, "branch", branch] if valid_branch(branch) => Some(
            WriteRoute::CreateBranch(the_model(owner, name)?, branch.to_string()),
        ),
        // The batch is addressed by the **git** name of the repository: the
        // client appends `.git` to the name of the model.
        [owner, name, "info", "lfs", "objects", "batch"] if name.ends_with(".git") => {
            let name = &name[..name.len() - ".git".len()];
            Some(WriteRoute::LfsBatch(the_model(owner, name)?))
        }
        ["lfs", "put", owner, name, oid, size] if valid_sha256(oid) => {
            let size = size.parse::<u64>().ok()?;
            Some(WriteRoute::LfsPut(
                the_model(owner, name)?,
                oid.to_ascii_lowercase(),
                size,
            ))
        }
        ["lfs", "verify", owner, name, oid] if valid_sha256(oid) => Some(WriteRoute::LfsVerify(
            the_model(owner, name)?,
            oid.to_ascii_lowercase(),
        )),
        _ => None,
    }
}

/// A branch name: the name that moves.
///
/// It is the same shape as the parts of a repository name: letters, digits,
/// hyphen, dot and underscore. A name with a slash in it is not a branch
/// this dialect carries, and the client is told so instead of being given
/// a branch that is not the one it asked for.
pub fn valid_branch(text: &str) -> bool {
    !text.is_empty() && text.len() <= 96 && valid_repo_part(text)
}

/// The path of the upload of one object.
///
/// The path carries the model, the digest and the length: the URL of an
/// upload is the credential, and a credential that does not say what it
/// uploads is not a credential.
pub fn the_upload_path(base: &str, model: &ModelRef, oid: &str, size: u64) -> String {
    format!("{base}/lfs/put/{}/{}/{oid}/{size}", model.owner, model.name)
}

/// The path of the verification of one object.
pub fn the_verify_path(base: &str, model: &ModelRef, oid: &str) -> String {
    format!("{base}/lfs/verify/{}/{}/{oid}", model.owner, model.name)
}

/// The answer of the preupload: the mode of every file.
///
/// `lfs` is the mode of every file that has content: the bytes travel out
/// of the band, in the object the batch describes, and the commit only
/// names them. A file without content is `regular`, because an empty file
/// is not an object of a large file store.
///
/// The `shouldIgnore` is always false: this dialect has no `.gitignore`,
/// and what it does not ignore is not ignored.
pub fn the_preupload_response(files: &[(String, u64)]) -> Value {
    json!({
        "files": files
            .iter()
            .map(|(path, size)| json!({
                "path": path,
                "size": size,
                "uploadMode": if *size == 0 { "regular" } else { "lfs" },
                "shouldIgnore": false,
            }))
            .collect::<Vec<Value>>(),
    })
}

/// An object of the commit, as the batch answers it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BatchObject {
    /// The digest of the object (its sha256).
    pub oid: String,
    /// The length of the object, in bytes.
    pub size: u64,
    /// Where the bytes go, when they have to travel.
    pub upload: Option<String>,
    /// Where the bytes are checked, when they travel.
    pub verify: Option<String>,
}

/// The answer of the batch: the instructions of every object.
///
/// The transfer is `basic`: the client offers `basic`, `multipart` and
/// `xet`, and the **server** chooses. This one chooses the transfer of a
/// single `PUT`, and does not serve Xet (the limit is declared in
/// `docs/community/hf-hosted-contract.md`).
///
/// An object whose content the store already holds has no `actions` at
/// all: the client then does not upload it again, and the commit names
/// the content that is already there.
pub fn the_batch_response(objects: &[BatchObject]) -> Value {
    json!({
        "transfer": "basic",
        "objects": objects
            .iter()
            .map(|object| {
                let mut value = json!({ "oid": object.oid, "size": object.size });
                if let Some(href) = object.upload.as_ref() {
                    let mut actions = json!({ "upload": { "href": href } });
                    if let Some(verify) = object.verify.as_ref() {
                        actions["verify"] = json!({ "href": verify });
                    }
                    value["actions"] = actions;
                }
                value
            })
            .collect::<Vec<Value>>(),
    })
}

/// The answer of the commit: the commit that was made.
pub fn the_commit_response(commit_url: &str, commit: &str) -> Value {
    json!({ "commitUrl": commit_url, "commitOid": commit })
}

/// A file of an ingested revision: its name, its digest and its length.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IngestedFile {
    /// The `rfilename` of the file: its path inside the model.
    pub filename: String,
    /// The sha256 of the content.
    pub sha256: String,
    /// The length of the content, in bytes.
    pub size: u64,
}

/// The document of an ingested revision.
///
/// It is the document the client reads, with the fields it reads: `id`,
/// `sha` (the commit) and `siblings[]`. The digest of every file travels
/// in `hodeiDigest`, a field of this dialect: the client ignores it, and
/// this service needs it to know which bytes a file of a commit is.
pub fn the_ingested_document(
    model: &ModelRef,
    commit: &str,
    last_modified: DateTime<Utc>,
    files: &[IngestedFile],
) -> Value {
    json!({
        "id": model.repo_id(),
        "sha": commit,
        "lastModified": the_timestamp(last_modified),
        "siblings": files
            .iter()
            .map(|file| json!({
                "rfilename": file.filename,
                "size": file.size,
                "hodeiDigest": file.sha256,
            }))
            .collect::<Vec<Value>>(),
    })
}

/// The revision an ingested document declares.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IngestedRevision {
    /// The commit that names the revision.
    pub commit: String,
    /// The moment the revision was made, when the document carries one.
    pub last_modified: Option<String>,
    /// The files of the revision, in the order the document declares them.
    pub files: Vec<IngestedFile>,
}

/// Reads the document of an ingested revision.
///
/// `None` when the document is not a revision: a document that does not
/// name a commit, or whose files are not named, is not a revision that
/// can be served.
pub fn read_the_ingested_document(value: &Value) -> Option<IngestedRevision> {
    let commit = value.get("sha")?.as_str()?;
    if !valid_commit(commit) {
        return None;
    }
    let last_modified = value
        .get("lastModified")
        .and_then(Value::as_str)
        .map(str::to_string);
    let siblings = value.get("siblings")?.as_array()?;
    let mut files = Vec::with_capacity(siblings.len());
    for sibling in siblings {
        let filename = sibling.get("rfilename")?.as_str()?;
        if !valid_filename(filename) {
            return None;
        }
        let sha256 = sibling.get("hodeiDigest")?.as_str()?;
        if !valid_sha256(sha256) {
            return None;
        }
        let size = sibling.get("size").and_then(Value::as_u64).unwrap_or(0);
        files.push(IngestedFile {
            filename: filename.to_string(),
            sha256: sha256.to_ascii_lowercase(),
            size,
        });
    }
    Some(IngestedRevision {
        commit: commit.to_string(),
        last_modified,
        files,
    })
}

/// The tree of a revision: the listing the client asks for when the
/// siblings of the document are not trustworthy.
pub fn the_tree_response(files: &[IngestedFile]) -> Value {
    json!(
        files
            .iter()
            .map(|file| json!({
                "type": "file",
                "path": file.filename,
                "size": file.size,
                "oid": file.sha256,
            }))
            .collect::<Vec<Value>>()
    )
}

/// A file of a commit, as the client declares it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CommittedFile {
    /// The content travels inside the commit, in base64.
    Inline {
        /// The path of the file inside the model.
        filename: String,
        /// The content of the file.
        content: Vec<u8>,
    },
    /// The content was uploaded as an object: its digest and its length.
    Object {
        /// The path of the file inside the model.
        filename: String,
        /// The sha256 of the content.
        sha256: String,
        /// The length of the content, in bytes.
        size: u64,
    },
}

/// The operations of a commit.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct CommitOperations {
    /// The summary of the commit.
    pub summary: String,
    /// The description of the commit.
    pub description: String,
    /// The commit the client says it builds upon, when it says one.
    pub parent: Option<String>,
    /// The files of the commit.
    pub files: Vec<CommittedFile>,
    /// The files the commit deletes.
    pub deleted_files: Vec<String>,
    /// The folders the commit deletes.
    pub deleted_folders: Vec<String>,
}

/// Reads the ndjson of a commit.
///
/// The client sends one JSON object per line: the header first, and then
/// one object per operation. A line that is not one of those is a commit
/// that is not read: nothing is invented here, and a commit that cannot
/// be read is not committed.
///
/// A key that is not one of the four is ignored: the client may add
/// operations that this dialect does not know, and a commit that carries
/// one of them is still a commit.
pub fn read_the_commit(body: &[u8]) -> Option<CommitOperations> {
    let text = std::str::from_utf8(body).ok()?;
    let mut operations = CommitOperations::default();
    let mut header = false;
    for line in text.lines() {
        if line.trim().is_empty() {
            continue;
        }
        let value: Value = serde_json::from_str(line).ok()?;
        let key = value.get("key")?.as_str()?;
        let payload = value.get("value")?;
        match key {
            "header" => {
                if header {
                    return None;
                }
                header = true;
                operations.summary = payload
                    .get("summary")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_string();
                operations.description = payload
                    .get("description")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_string();
                operations.parent = payload
                    .get("parentCommit")
                    .and_then(Value::as_str)
                    .map(str::to_string);
            }
            "file" => {
                let filename = payload.get("path")?.as_str()?.to_string();
                if !valid_filename(&filename) {
                    return None;
                }
                let encoding = payload
                    .get("encoding")
                    .and_then(Value::as_str)
                    .unwrap_or("base64");
                if encoding != "base64" {
                    return None;
                }
                let content = payload.get("content")?.as_str()?;
                let bytes = base64::engine::general_purpose::STANDARD
                    .decode(content)
                    .ok()?;
                operations.files.push(CommittedFile::Inline {
                    filename,
                    content: bytes,
                });
            }
            "lfsFile" => {
                let filename = payload.get("path")?.as_str()?.to_string();
                if !valid_filename(&filename) {
                    return None;
                }
                let algo = payload
                    .get("algo")
                    .and_then(Value::as_str)
                    .unwrap_or("sha256");
                if algo != "sha256" {
                    return None;
                }
                let oid = payload.get("oid")?.as_str()?;
                if !valid_sha256(oid) {
                    return None;
                }
                let size = payload.get("size").and_then(Value::as_u64).unwrap_or(0);
                operations.files.push(CommittedFile::Object {
                    filename,
                    sha256: oid.to_ascii_lowercase(),
                    size,
                });
            }
            "deletedFile" => {
                let path = payload.get("path")?.as_str()?.to_string();
                if !valid_filename(&path) {
                    return None;
                }
                operations.deleted_files.push(path);
            }
            "deletedFolder" => {
                let path = payload.get("path")?.as_str()?.to_string();
                if !valid_filename(&path) {
                    return None;
                }
                operations.deleted_folders.push(path);
            }
            _ => {}
        }
    }
    if !header {
        return None;
    }
    Some(operations)
}

/// The tree of a revision: the sha1 of its sorted listing.
///
/// The listing is `digest filename`, one per line, in order: the tree of
/// two revisions with the same content is the same tree.
pub fn the_tree_of(files: &[(String, String)]) -> String {
    let mut listing: Vec<String> = files
        .iter()
        .map(|(filename, digest)| format!("{digest} {filename}\n"))
        .collect();
    listing.sort();
    let mut hasher = Sha1::new();
    for line in listing {
        hasher.update(line.as_bytes());
    }
    format!("{:x}", hasher.finalize())
}

/// The commit of an ingested revision.
///
/// It is a **40 hexadecimal** identifier, the shape of the git commit the
/// hub names its revisions with. The client only treats a revision as a
/// commit when it is 40 hexadecimal characters (`REGEX_COMMIT_HASH`), and
/// the parent of a commit is validated with a name of that shape
/// (`REGEX_COMMIT_OID`, five to forty hexadecimal characters): a name of
/// another length is a branch that the client has to resolve before it
/// can download it, and a parent it cannot name.
///
/// The identifier is a sha1 over the tree of the revision, its parent, the
/// summary of the commit and the moment it was made. It is **not** a git
/// object: there is no author, no committer and no signature, and nothing
/// of it can be checked with git. What it is, is the name of an immutable
/// revision: the same tree with the same parent, the same summary and the
/// same moment is the same commit, and a commit never moves.
pub fn the_commit_of(
    files: &[(String, String)],
    parent: Option<&str>,
    summary: &str,
    at: DateTime<Utc>,
) -> String {
    let tree = the_tree_of(files);
    let mut message = String::new();
    message.push_str("hodei-hf-commit-1\n");
    message.push_str(&format!("tree {tree}\n"));
    if let Some(parent) = parent {
        message.push_str(&format!("parent {parent}\n"));
    }
    message.push_str(&format!("summary {summary}\n"));
    message.push_str(&format!("moment {}\n", the_timestamp(at)));
    let mut listing: Vec<String> = files
        .iter()
        .map(|(filename, digest)| format!("{digest} {filename}\n"))
        .collect();
    listing.sort();
    for line in listing {
        message.push_str(&line);
    }
    format!("{:x}", Sha1::digest(message.as_bytes()))
}

/// The catalog path of the bytes of a file of an ingested revision.
///
/// The **digest** is in the path and not the commit: the bytes of a file
/// are named by their content, and the same content published in two
/// commits is one asset and one blob. The revision that holds them is
/// what says which commit they belong to.
pub fn the_ingested_file_asset_path(model: &ModelRef, digest: &str, filename: &str) -> String {
    format!(
        "{}/{}/file/{}/{}",
        model.owner, model.name, digest, filename
    )
}

/// The catalog path of the document of an ingested revision.
///
/// The document of a commit does not move, and the document of a branch
/// does: the branch is the name that moves, and the commit is the one
/// that does not.
pub fn the_ingested_revision_asset_path(model: &ModelRef, rev: &str) -> String {
    the_revision_asset_path(model, rev)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn the_model() -> ModelRef {
        ModelRef {
            owner: "hodei".into(),
            name: "demo-model".into(),
        }
    }

    #[test]
    fn every_route_of_the_client_dialect_parses() {
        for (path, expected) in [
            (
                "api/models/hodei/demo-model/revision/main",
                Route::ApiRevision(the_model(), "main".into()),
            ),
            (
                "api/models/hodei/demo-model/revision/9f215d1758e5893b6cb9cce25a044849dce7f0f0b80218f92b0a20ceec7a73c9",
                Route::ApiRevision(
                    the_model(),
                    "9f215d1758e5893b6cb9cce25a044849dce7f0f0b80218f92b0a20ceec7a73c9".into(),
                ),
            ),
            (
                "hodei/demo-model/resolve/main/model.safetensors",
                Route::Resolve(the_model(), "main".into(), "model.safetensors".into()),
            ),
            (
                "hodei/demo-model/resolve/9f215d1758e5893b6cb9cce25a044849dce7f0f0b80218f92b0a20ceec7a73c9/config.json",
                Route::Resolve(
                    the_model(),
                    "9f215d1758e5893b6cb9cce25a044849dce7f0f0b80218f92b0a20ceec7a73c9".into(),
                    "config.json".into(),
                ),
            ),
            (
                "hodei/demo-model/resolve/main/subdir/tokenizer.json",
                Route::Resolve(the_model(), "main".into(), "subdir/tokenizer.json".into()),
            ),
            (
                "cdn-lfs/hodei/demo-model/9f215d1758e5893b6cb9cce25a044849dce7f0f0b80218f92b0a20ceec7a73c9/model.safetensors",
                Route::Blob(
                    the_model(),
                    "9f215d1758e5893b6cb9cce25a044849dce7f0f0b80218f92b0a20ceec7a73c9".into(),
                    "model.safetensors".into(),
                ),
            ),
        ] {
            assert_eq!(parse(path), Some(expected), "{path} does not parse");
        }
    }

    #[test]
    fn a_path_that_hides_a_traversal_is_not_a_route() {
        assert_eq!(parse("api/models/../demo-model/revision/main"), None);
        assert_eq!(parse("hodei/demo-model/resolve/main/../config.json"), None);
        assert_eq!(parse("hodei/demo-model/resolve/main/sub//file"), None);
        assert_eq!(
            parse("cdn-lfs/hodei/demo-model/short/model.safetensors"),
            None
        );
        assert_eq!(parse("hodei/demo-model/resolve/dev/config.json"), None);
        assert_eq!(parse("hodei/demo-model/resolve/main/"), None);
        assert_eq!(
            parse(
                "cdn-lfs/hodei/demo-model/9f215d1758e5893b6cb9cce25a044849dce7f0f0b80218f92b0a20ceec7a73c9/"
            ),
            None
        );
    }

    #[test]
    fn a_filename_the_wire_cannot_carry_is_not_a_route() {
        // The backslash is a separator on some systems, and a space is the
        // same name written two ways: the hub grammar does not
        // carry them.
        assert_eq!(parse("hodei/demo-model/resolve/main/a\\b"), None);
        assert_eq!(parse("hodei/demo-model/resolve/main/a b"), None);
        // A `?` or a `#` changes the meaning of the reference.
        assert_eq!(parse("hodei/demo-model/resolve/main/a%3fb"), None);
        // And a segment encoded twice still carries encoding.
        assert_eq!(parse("hodei/demo-model/resolve/main/a%252fb"), None);
    }

    #[test]
    fn the_blob_route_carries_the_model_its_digest_and_the_file() {
        // The blob path carries the model, the digest and the file: whoever
        // serves it looks up the asset, checks that its content is the one
        // the path names and serves nothing that is not its digest.
        let route = parse(
            "cdn-lfs/hodei/demo-model/9f215d1758e5893b6cb9cce25a044849dce7f0f0b80218f92b0a20ceec7a73c9/subdir/model.safetensors",
        );
        assert_eq!(
            route,
            Some(Route::Blob(
                the_model(),
                "9f215d1758e5893b6cb9cce25a044849dce7f0f0b80218f92b0a20ceec7a73c9".into(),
                "subdir/model.safetensors".into()
            ))
        );
    }

    #[test]
    fn the_repo_parts_of_the_hub_grammar() {
        assert!(valid_repo_part("hodei"));
        assert!(valid_repo_part("demo-model_v2.1"));
        assert!(!valid_repo_part(""));
        assert!(!valid_repo_part("."));
        assert!(!valid_repo_part(".."));
        assert!(!valid_repo_part(".hidden"));
        assert!(!valid_repo_part("a/b"));
        assert!(!valid_repo_part("a b"));
    }

    #[test]
    fn the_document_of_a_revision_carries_the_fields_the_client_reads() {
        let commit = snapshot_commit(&[
            ("config.json", "e4d31dec"),
            ("model.safetensors", "9f215d17"),
        ]);
        let document = revision_document(
            &the_model(),
            &commit,
            DateTime::parse_from_rfc3339("2026-11-20T10:00:00Z")
                .unwrap()
                .with_timezone(&Utc),
            &["config.json".into(), "model.safetensors".into()],
        );
        assert_eq!(document["id"], "hodei/demo-model");
        assert_eq!(document["sha"], commit);
        assert_eq!(document["lastModified"], "2026-11-20T10:00:00Z");
        let siblings = document["siblings"].as_array().unwrap();
        assert_eq!(siblings.len(), 2);
        assert_eq!(siblings[0]["rfilename"], "config.json");
        assert_eq!(siblings[1]["rfilename"], "model.safetensors");
    }

    #[test]
    fn the_commit_of_a_snapshot_is_its_sorted_listing() {
        let one = snapshot_commit(&[
            ("config.json", "e4d31dec"),
            ("model.safetensors", "9f215d17"),
        ]);
        let two = snapshot_commit(&[
            ("model.safetensors", "9f215d17"),
            ("config.json", "e4d31dec"),
        ]);
        assert_eq!(one, two, "el orden del listado no cambia el commit");
        let other = snapshot_commit(&[("config.json", "e4d31dec")]);
        assert_ne!(one, other, "otro contenido es otro commit");
        assert_eq!(one.len(), 64, "el commit es un sha256");
    }

    #[test]
    fn the_linked_headers_are_the_ones_the_wire_carries() {
        let meta = BlobMeta {
            commit: "f1cee5eed1e02b6a5c7d2e1e17a0d8b13d5c3a91".into(),
            sha256: "9f215d1758e5893b6cb9cce25a044849dce7f0f0b80218f92b0a20ceec7a73c9".into(),
            size: 268435456,
        };
        let headers = meta.the_linked_headers();
        assert_eq!(headers[0].0, "x-repo-commit");
        assert_eq!(headers[0].1, "f1cee5eed1e02b6a5c7d2e1e17a0d8b13d5c3a91");
        assert_eq!(headers[1].0, "x-linked-etag");
        assert_eq!(
            headers[1].1, "\"9f215d1758e5893b6cb9cce25a044849dce7f0f0b80218f92b0a20ceec7a73c9\"",
            "el etag va entre comillas, como lo escribe el hub real"
        );
        assert_eq!(headers[2].0, "x-linked-size");
        assert_eq!(headers[2].1, "268435456");
    }

    #[test]
    fn the_download_location_is_a_relative_path_with_the_digest() {
        let meta = BlobMeta {
            commit: "f1cee5eed1e02b6a5c7d2e1e17a0d8b13d5c3a91".into(),
            sha256: "9f215d1758e5893b6cb9cce25a044849dce7f0f0b80218f92b0a20ceec7a73c9".into(),
            size: 268435456,
        };
        let location =
            the_download_location("/hf/hf-hosted", &the_model(), &meta, "model.safetensors");
        assert_eq!(
            location,
            "/hf/hf-hosted/cdn-lfs/hodei/demo-model/9f215d1758e5893b6cb9cce25a044849dce7f0f0b80218f92b0a20ceec7a73c9/model.safetensors"
        );
        assert!(
            location.starts_with('/'),
            "la Location es una ruta, no una URL"
        );
        assert!(
            !location.contains("://"),
            "la Location no anuncia un anfitrion"
        );
    }

    #[test]
    fn the_asset_path_of_a_file_sits_under_its_model_prefix() {
        let model = the_model();
        assert_eq!(model.asset_prefix(), "artifacts/hodei/demo-model");
        assert_eq!(
            model.asset_path("config.json"),
            "artifacts/hodei/demo-model/config.json"
        );
        assert_eq!(
            model.asset_path("subdir/tokenizer.json"),
            "artifacts/hodei/demo-model/subdir/tokenizer.json"
        );
    }

    // -----------------------------------------------------------------------
    // The proxy
    // -----------------------------------------------------------------------

    const THE_COMMIT: &str = "71034c5d8bde858ff824298bdedc65515b97d2b9";
    const THE_SHA256: &str = "8111d5afb0715dbf5a31396d31432cb56370ba23f6650a035ea0fc8a20b4e500";

    #[test]
    fn a_revision_is_the_main_branch_a_commit_or_a_sha256() {
        assert!(valid_revision("main"));
        assert!(valid_revision(THE_COMMIT));
        assert!(valid_revision(THE_SHA256));
        assert!(!valid_revision("dev"));
        assert!(!valid_revision(""));
        assert!(!valid_revision(&THE_COMMIT[..39]));
        assert!(!valid_commit(THE_SHA256));
        assert!(!valid_sha256(THE_COMMIT));
    }

    #[test]
    fn the_blob_of_a_pinned_revision_carries_the_commit_and_the_digest() {
        let route = parse(&format!(
            "cdn-lfs/hodei/demo-model/{THE_COMMIT}/{THE_SHA256}/subdir/model.safetensors"
        ));
        assert_eq!(
            route,
            Some(Route::PinnedBlob(
                the_model(),
                THE_COMMIT.into(),
                THE_SHA256.into(),
                "subdir/model.safetensors".into()
            ))
        );
        // The seeded shape and the pinned one are not confused: the
        // first segment of the path says which one it is.
        assert_eq!(
            parse(&format!(
                "cdn-lfs/hodei/demo-model/{THE_SHA256}/model.safetensors"
            )),
            Some(Route::Blob(
                the_model(),
                THE_SHA256.into(),
                "model.safetensors".into()
            ))
        );
        // A commit that is not one, or a digest that is not one, is not
        // a route.
        assert_eq!(
            parse("cdn-lfs/hodei/demo-model/71034c5d8bde858ff824298bdedc65515b97d2b9/short/file"),
            None
        );
    }

    #[test]
    fn the_upstream_revision_is_read_as_it_declares_it() {
        let document = serde_json::json!({
            "id": "hodei/demo-model",
            "sha": THE_COMMIT,
            "lastModified": "2024-04-08T18:00:37.000Z",
            "siblings": [
                {"rfilename": "config.json", "size": 807, "blobId": "4ff64fe5192d88c0b5dbfc578c775c0ce05dd7d0"},
                {"rfilename": "model.safetensors", "size": 453864,
                 "lfs": {"sha256": THE_SHA256, "size": 453864, "pointerSize": 131}},
            ],
        });
        let revision = read_upstream_revision(&document).expect("a revision");
        assert_eq!(revision.commit, THE_COMMIT);
        assert_eq!(
            revision.last_modified.as_deref(),
            Some("2024-04-08T18:00:37.000Z")
        );
        assert_eq!(
            revision.the_filenames(),
            vec!["config.json", "model.safetensors"]
        );
        let config = revision.the_file("config.json").expect("the config");
        assert_eq!(config.size, Some(807));
        assert_eq!(
            config.sha256, None,
            "the git id of a blob is not a sha256: there is nothing to check"
        );
        let weights = revision.the_file("model.safetensors").expect("the weights");
        assert_eq!(weights.size, Some(453864));
        assert_eq!(weights.sha256.as_deref(), Some(THE_SHA256));
        assert!(revision.the_file("missing.bin").is_none());
    }

    #[test]
    fn a_document_that_is_not_a_revision_is_not_read_as_one() {
        let cases = [
            serde_json::json!({}),
            // No commit.
            serde_json::json!({"siblings": []}),
            // A commit that is not one.
            serde_json::json!({"sha": "not-a-commit", "siblings": []}),
            // No siblings.
            serde_json::json!({"sha": THE_COMMIT}),
            // A file without a name.
            serde_json::json!({"sha": THE_COMMIT, "siblings": [{"size": 3}]}),
            // A file whose name is not one the grammar carries.
            serde_json::json!({"sha": THE_COMMIT, "siblings": [{"rfilename": "a b"}]}),
            // A declared sha256 that is not one.
            serde_json::json!({"sha": THE_COMMIT, "siblings": [
                {"rfilename": "w.bin", "lfs": {"sha256": "short"}}]}),
            // A size that is not one.
            serde_json::json!({"sha": THE_COMMIT, "siblings": [
                {"rfilename": "w.bin", "size": "big"}]}),
        ];
        for case in cases {
            assert!(read_upstream_revision(&case).is_none(), "{case}");
        }
    }

    #[test]
    fn the_paths_of_a_proxy_start_with_the_owner() {
        let model = the_model();
        assert_eq!(
            the_revision_asset_path(&model, "main"),
            "hodei/demo-model/revision/main"
        );
        assert_eq!(
            the_revision_asset_path(&model, THE_COMMIT),
            "hodei/demo-model/revision/71034c5d8bde858ff824298bdedc65515b97d2b9"
        );
        assert_eq!(
            the_file_asset_path(&model, THE_COMMIT, "subdir/model.safetensors"),
            "hodei/demo-model/file/71034c5d8bde858ff824298bdedc65515b97d2b9/subdir/model.safetensors"
        );
        // The scopes of an upstream are written in owners, and the
        // paths are what they are written against.
        assert!(
            the_revision_asset_path(&model, "main").starts_with("hodei/"),
            "the owner is the first segment of the path"
        );
    }

    #[test]
    fn the_revision_of_a_branch_moves_and_the_one_of_a_commit_does_not() {
        let model = the_model();
        let branch = the_revision_asset_path(&model, "main");
        let commit = the_revision_asset_path(&model, THE_COMMIT);
        assert!(is_revision_path(&branch));
        assert!(is_revision_path(&commit));
        assert!(!is_pinned_revision(&branch));
        assert!(is_pinned_revision(&commit));
        // A file of a model is not a revision, whatever it is called.
        let file = the_file_asset_path(&model, THE_COMMIT, "revision");
        assert!(!is_revision_path(&file));
    }

    #[test]
    fn the_upstream_paths_are_the_ones_the_hub_serves() {
        let model = the_model();
        assert_eq!(
            the_upstream_revision_path(&model, "main"),
            "api/models/hodei/demo-model/revision/main"
        );
        assert_eq!(
            the_upstream_file_path(&model, THE_COMMIT, "config.json"),
            "hodei/demo-model/resolve/71034c5d8bde858ff824298bdedc65515b97d2b9/config.json"
        );
    }

    #[test]
    fn the_location_of_a_pinned_blob_names_the_commit_and_the_digest() {
        let meta = BlobMeta {
            commit: THE_COMMIT.into(),
            sha256: THE_SHA256.into(),
            size: 453864,
        };
        let location = the_pinned_download_location(
            "/hf/hf-proxy",
            &the_model(),
            THE_COMMIT,
            &meta,
            "model.safetensors",
        );
        assert_eq!(
            location,
            format!(
                "/hf/hf-proxy/cdn-lfs/hodei/demo-model/{THE_COMMIT}/{THE_SHA256}/model.safetensors"
            )
        );
        assert!(
            location.starts_with('/'),
            "the Location is a path, not a URL"
        );
        assert!(!location.contains("://"), "the Location names no host");
    }

    // -----------------------------------------------------------------------
    // The write dialect
    // -----------------------------------------------------------------------

    #[test]
    fn every_write_route_of_the_client_parses() {
        let model = the_model();
        assert_eq!(
            parse_write("api/repos/create"),
            Some(WriteRoute::CreateRepo)
        );
        assert_eq!(
            parse_write("api/models/hodei/demo-model/preupload/main"),
            Some(WriteRoute::Preupload(model.clone(), "main".into()))
        );
        assert_eq!(
            parse_write("api/models/hodei/demo-model/commit/main"),
            Some(WriteRoute::Commit(model.clone(), "main".into()))
        );
        assert_eq!(
            parse_write("api/models/hodei/demo-model/branch/main"),
            Some(WriteRoute::CreateBranch(model.clone(), "main".into()))
        );
        assert_eq!(
            parse_write("hodei/demo-model.git/info/lfs/objects/batch"),
            Some(WriteRoute::LfsBatch(model.clone()))
        );
        assert_eq!(
            parse_write(&format!("lfs/put/hodei/demo-model/{THE_SHA256}/27")),
            Some(WriteRoute::LfsPut(model.clone(), THE_SHA256.into(), 27))
        );
        assert_eq!(
            parse_write(&format!("lfs/verify/hodei/demo-model/{THE_SHA256}")),
            Some(WriteRoute::LfsVerify(model.clone(), THE_SHA256.into()))
        );
    }

    #[test]
    fn a_write_path_that_is_not_one_is_not_a_route() {
        assert_eq!(parse_write(""), None);
        assert_eq!(parse_write("api/repos"), None);
        assert_eq!(
            parse_write("api/models/hodei/demo-model/preupload/dev"),
            None
        );
        assert_eq!(
            parse_write("hodei/demo-model/info/lfs/objects/batch"),
            None,
            "the batch is addressed by the git name of the repository"
        );
        assert_eq!(parse_write("lfs/put/hodei/demo-model/short/27"), None);
        assert_eq!(parse_write("lfs/put/hodei/demo-model/aaaa/27"), None);
        assert_eq!(
            parse_write("api/models/hodei/demo-model/branch/with space"),
            None
        );
    }

    #[test]
    fn the_upload_path_carries_the_model_the_digest_and_the_length() {
        let path = the_upload_path("/hf/hf-hosted", &the_model(), THE_SHA256, 27);
        assert_eq!(
            path,
            format!("/hf/hf-hosted/lfs/put/hodei/demo-model/{THE_SHA256}/27")
        );
        let verify = the_verify_path("/hf/hf-hosted", &the_model(), THE_SHA256);
        assert_eq!(
            verify,
            format!("/hf/hf-hosted/lfs/verify/hodei/demo-model/{THE_SHA256}")
        );
    }

    #[test]
    fn the_preupload_answers_a_mode_and_an_ignore_for_every_file() {
        let response = the_preupload_response(&[
            ("config.json".to_string(), 27),
            ("empty.bin".to_string(), 0),
        ]);
        let files = response["files"].as_array().expect("the files");
        assert_eq!(files.len(), 2);
        assert_eq!(files[0]["path"], "config.json");
        assert_eq!(files[0]["uploadMode"], "lfs");
        assert_eq!(files[0]["shouldIgnore"], false);
        assert_eq!(files[1]["uploadMode"], "regular");
    }

    #[test]
    fn the_batch_answers_the_transfer_and_the_instructions() {
        let response = the_batch_response(&[
            BatchObject {
                oid: THE_SHA256.into(),
                size: 27,
                upload: Some("http://hub/hf/hf-hosted/lfs/put/abc".into()),
                verify: Some("http://hub/hf/hf-hosted/lfs/verify/abc".into()),
            },
            // The content the store already holds: no instructions, and the
            // client does not upload it again.
            BatchObject {
                oid: "aa".repeat(32),
                size: 12,
                upload: None,
                verify: None,
            },
        ]);
        assert_eq!(response["transfer"], "basic");
        let objects = response["objects"].as_array().expect("the objects");
        assert_eq!(objects[0]["oid"], THE_SHA256);
        assert_eq!(objects[0]["size"], 27);
        assert_eq!(
            objects[0]["actions"]["upload"]["href"],
            "http://hub/hf/hf-hosted/lfs/put/abc"
        );
        assert_eq!(
            objects[0]["actions"]["verify"]["href"],
            "http://hub/hf/hf-hosted/lfs/verify/abc"
        );
        assert!(
            objects[1].get("actions").is_none(),
            "an object that is already there has no instructions"
        );
    }

    #[test]
    fn the_commit_of_the_client_is_read_as_it_is_sent() {
        let body = [
            format!(
                r#"{{"key":"header","value":{{"summary":"publicacion","description":"","parentCommit":"{THE_COMMIT}"}}}}"#
            ),
            format!(
                r#"{{"key":"lfsFile","value":{{"path":"config.json","algo":"sha256","oid":"{THE_SHA256}","size":27}}}}"#
            ),
            r#"{"key":"file","value":{"content":"aGVsbG8=","path":"README.md","encoding":"base64"}}"#.to_string(),
            r#"{"key":"deletedFile","value":{"path":"old.bin"}}"#.to_string(),
            r#"{"key":"deletedFolder","value":{"path":"sub"}}"#.to_string(),
        ]
        .join("\n");
        let operations = read_the_commit(body.as_bytes()).expect("a commit");
        assert_eq!(operations.summary, "publicacion");
        assert_eq!(operations.description, "");
        assert_eq!(operations.parent.as_deref(), Some(THE_COMMIT));
        assert_eq!(
            operations.files,
            vec![
                CommittedFile::Object {
                    filename: "config.json".into(),
                    sha256: THE_SHA256.into(),
                    size: 27,
                },
                CommittedFile::Inline {
                    filename: "README.md".into(),
                    content: b"hello".to_vec(),
                },
            ]
        );
        assert_eq!(operations.deleted_files, vec!["old.bin".to_string()]);
        assert_eq!(operations.deleted_folders, vec!["sub".to_string()]);
    }

    #[test]
    fn a_commit_that_cannot_be_read_is_not_read() {
        // No header.
        assert!(
            read_the_commit(
                br#"{"key":"lfsFile","value":{"path":"a","algo":"sha256","oid":"aa","size":1}}"#
            )
            .is_none()
        );
        // A digest that is not one.
        assert!(
            read_the_commit(
                br#"{"key":"header","value":{"summary":"s"}}
{"key":"lfsFile","value":{"path":"a","algo":"sha256","oid":"short","size":1}}"#
            )
            .is_none()
        );
        // A path that hides a traversal.
        assert!(
            read_the_commit(
                br#"{"key":"header","value":{"summary":"s"}}
{"key":"lfsFile","value":{"path":"../a","algo":"sha256","oid":"aa","size":1}}"#
            )
            .is_none()
        );
        // Content that is not base64.
        assert!(
            read_the_commit(
                br#"{"key":"header","value":{"summary":"s"}}
{"key":"file","value":{"content":"!!!","path":"a","encoding":"base64"}}"#
            )
            .is_none()
        );
        // Two headers.
        assert!(
            read_the_commit(
                br#"{"key":"header","value":{"summary":"s"}}
{"key":"header","value":{"summary":"t"}}"#
            )
            .is_none()
        );
    }

    #[test]
    fn the_commit_of_a_revision_is_forty_hexadecimal_and_it_does_not_move() {
        let files = vec![("config.json".to_string(), THE_SHA256.to_string())];
        let at = DateTime::parse_from_rfc3339("2026-12-05T10:00:00Z")
            .unwrap()
            .with_timezone(&Utc);
        let commit = the_commit_of(&files, None, "publicacion", at);
        assert_eq!(commit.len(), 40);
        assert!(commit.bytes().all(|byte| byte.is_ascii_hexdigit()));
        assert!(valid_commit(&commit));
        // The same tree, the same parent and the same moment are the same
        // commit.
        assert_eq!(commit, the_commit_of(&files, None, "publicacion", at));
        // Another parent, another summary or another moment are another
        // commit.
        assert_ne!(
            commit,
            the_commit_of(&files, Some(THE_COMMIT), "publicacion", at)
        );
        assert_ne!(commit, the_commit_of(&files, None, "otra", at));
        assert_ne!(
            commit,
            the_commit_of(
                &files,
                None,
                "publicacion",
                at + chrono::Duration::seconds(1)
            )
        );
        // And another tree is another commit.
        assert_ne!(
            commit,
            the_commit_of(
                &[("otro.json".to_string(), THE_SHA256.to_string())],
                None,
                "publicacion",
                at
            )
        );
    }

    #[test]
    fn the_document_of_an_ingested_revision_carries_the_digest_of_every_file() {
        let files = vec![IngestedFile {
            filename: "config.json".into(),
            sha256: THE_SHA256.into(),
            size: 27,
        }];
        let document = the_ingested_document(
            &the_model(),
            THE_COMMIT,
            DateTime::parse_from_rfc3339("2026-12-05T10:00:00Z")
                .unwrap()
                .with_timezone(&Utc),
            &files,
        );
        assert_eq!(document["id"], "hodei/demo-model");
        assert_eq!(document["sha"], THE_COMMIT);
        let revision = read_the_ingested_document(&document).expect("a revision");
        assert_eq!(revision.commit, THE_COMMIT);
        assert_eq!(revision.files, files);
        // The tree is the listing the client asks for.
        let tree = the_tree_response(&files);
        let entries = tree.as_array().expect("the tree");
        assert_eq!(entries[0]["type"], "file");
        assert_eq!(entries[0]["path"], "config.json");
        assert_eq!(entries[0]["size"], 27);
        assert_eq!(entries[0]["oid"], THE_SHA256);
    }

    #[test]
    fn a_document_that_is_not_an_ingested_revision_is_not_read_as_one() {
        for case in [
            serde_json::json!({}),
            serde_json::json!({"sha": THE_SHA256, "siblings": []}),
            serde_json::json!({"sha": THE_COMMIT}),
            serde_json::json!({"sha": THE_COMMIT, "siblings": [{"rfilename": "a"}]}),
            serde_json::json!({"sha": THE_COMMIT, "siblings": [
                {"rfilename": "a", "hodeiDigest": "short"}]}),
        ] {
            assert!(read_the_ingested_document(&case).is_none(), "{case}");
        }
    }

    #[test]
    fn the_bytes_of_an_ingested_file_are_named_by_their_content() {
        let model = the_model();
        assert_eq!(
            the_ingested_file_asset_path(&model, THE_SHA256, "config.json"),
            format!("hodei/demo-model/file/{THE_SHA256}/config.json")
        );
        // The document of a commit is at the path of a revision, and the
        // document of a branch is at the same shape with the name of the
        // branch.
        assert_eq!(
            the_ingested_revision_asset_path(&model, THE_COMMIT),
            format!("hodei/demo-model/revision/{THE_COMMIT}")
        );
        assert_eq!(
            the_ingested_revision_asset_path(&model, "main"),
            "hodei/demo-model/revision/main"
        );
    }
}
