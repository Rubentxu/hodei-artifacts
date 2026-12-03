//! The **conan** grammar of the Conan 2 remote protocol.
//!
//! The **pure** part lives here: the route table that the Conan 2 client speaks
//! against a remote with revisions, and the map between those routes and the
//! catalog's asset paths. The dialect is fixed by the client
//! (`conan/internal/rest/rest_routes.py` of Conan 2.20.1) and was verified by the
//! spike against a reference remote: `conan/internal/rest/client_routes.py`
//! assembles the URLs on `{remote}/v2/`, and the ping lives at `/v1/ping`.
//!
//! The versioned identity is that of the protocol itself: the **recipe revision**
//! (`rrev`) and the **package revision** (`prev`) are opaque path segments
//! that the server keeps as is. The `package_id` travels in its own
//! position and the binaries of a `package_id` live under a prefix that is only
//! its own: nothing mixes the bytes of two `package_id`s of the same recipe.

use chrono::{DateTime, SecondsFormat, Utc};
use serde_json::{Value, json};

/// The versioned identifier of a recipe: `name/version@user/channel`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RecipeRef {
    /// The name of the conan package.
    pub name: String,
    /// The version.
    pub version: String,
    /// The user, `_` when the client carries none.
    pub user: String,
    /// The channel, `_` when the client carries none.
    pub channel: String,
}

impl RecipeRef {
    /// The reference exactly as the client prints it in listings.
    ///
    /// `_` means "no user" and "no channel": the client strips them
    /// again when reading.
    pub fn render(&self) -> String {
        format!(
            "{}/{}@{}/{}",
            self.name, self.version, self.user, self.channel
        )
    }

    /// The asset prefix of a recipe (without revision or file).
    pub fn recipe_prefix(&self) -> String {
        format!(
            "recipes/{}/{}/{}/{}",
            self.name, self.version, self.user, self.channel
        )
    }

    /// The asset prefix of a recipe revision.
    pub fn revision_prefix(&self, revision: &str) -> String {
        format!("{}/{revision}", self.recipe_prefix())
    }

    /// The asset path of a recipe file.
    pub fn recipe_file_path(&self, revision: &str, file: &str) -> String {
        format!("{}/{file}", self.revision_prefix(revision))
    }

    /// The asset prefix of the packages of a recipe revision.
    ///
    /// The binaries live in their own tree, next to the one of the recipes:
    /// `packages/{n}/{v}/{u}/{c}/{rrev}/{pid}/{prev}/{file}`. A
    /// `package_id` does not share a prefix with another, and none shares a
    /// prefix with the recipe files.
    pub fn packages_prefix(&self, revision: &str) -> String {
        format!(
            "packages/{}/{}/{}/{}/{}",
            self.name, self.version, self.user, self.channel, revision
        )
    }

    /// The asset prefix of a package_id of a revision.
    pub fn package_prefix(&self, revision: &str, package_id: &str) -> String {
        format!("{}/{package_id}", self.packages_prefix(revision))
    }

    /// The asset prefix of a package revision.
    pub fn package_revision_prefix(
        &self,
        revision: &str,
        package_id: &str,
        package_revision: &str,
    ) -> String {
        format!(
            "{}/{package_revision}",
            self.package_prefix(revision, package_id)
        )
    }

    /// The asset path of a file of a package.
    pub fn package_file_path(
        &self,
        revision: &str,
        package_id: &str,
        package_revision: &str,
        file: &str,
    ) -> String {
        format!(
            "{}/{file}",
            self.package_revision_prefix(revision, package_id, package_revision)
        )
    }

    /// The reference without the head of the dialect: its four names.
    ///
    /// The pieces are the ones the grammar validated: a name is not a `..`
    /// nor carries a slash, so the path that is built with them cannot
    /// escape the upstream it is addressed to.
    pub fn the_identity(&self) -> String {
        format!(
            "{}/{}/{}/{}",
            self.name, self.version, self.user, self.channel
        )
    }

    /// The reference in the dialect's own space: the head of every route
    /// that names it.
    pub fn the_route(&self) -> String {
        format!("v2/conans/{}", self.the_identity())
    }
}

/// The timestamp that the remote returns in the revision
/// documents, in the format the client reads (`datetime.fromisoformat`
/// accepts the trailing `Z`).
pub fn the_timestamp(at: DateTime<Utc>) -> String {
    at.to_rfc3339_opts(SecondsFormat::Secs, true)
}

/// The prefix of the assets that hold the **bytes** of a recipe or of a
/// package.
///
/// The hosted surface writes them there and the proxy writes them in the
/// same place: the identity of a file is the recipe revision, the
/// `package_id` and the package revision that own it, and that identity
/// does not depend on the modality of the repository that holds it.
pub const RECIPES_PREFIX: &str = "recipes/";

/// The prefix of the assets that hold the **bytes** of a package.
pub const PACKAGES_PREFIX: &str = "packages/";

/// The prefix of the assets that hold the **documents** of the dialect.
///
/// The documents are the listings of the dialect (the latest revision, the
/// revisions of a recipe, the snapshot of the files of a revision): the
/// upstream republishes them, so they are metadata and not content.
pub const DOCUMENTS_PREFIX: &str = "documents/conan/";

/// Whether the asset path holds the bytes of a file or a document.
///
/// The answer is by construction and not by shape: the bytes of a recipe
/// and of a package live under their own prefixes and the documents live
/// under another one. A path is never both, and a file whose name is
/// `files` does not turn a document into content.
pub fn is_content_path(asset_path: &str) -> bool {
    asset_path.starts_with(RECIPES_PREFIX) || asset_path.starts_with(PACKAGES_PREFIX)
}

/// What can be requested on the conan surface.
///
/// The table is that of the client's `rest_routes.py`: the oracle of the
/// dialect. A recipe name is repeated in every route because the
/// client does not use short routes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Route {
    /// `GET /v1/ping`: the client reads the capabilities from the header.
    Ping,
    /// `GET /v2/users/authenticate`: Basic in, token out.
    Authenticate,
    /// `GET /v2/users/check_credentials`: checks the token.
    CheckCredentials,
    /// `GET /v2/conans/search`: the recipe search, with its `q` pattern.
    Search,
    /// `GET /v2/conans/{n}/{v}/{u}/{c}/latest`: the latest recipe revision.
    RecipeLatest(RecipeRef),
    /// `GET /v2/conans/{n}/{v}/{u}/{c}/revisions`: the recipe revisions.
    RecipeRevisions(RecipeRef),
    /// `GET /v2/conans/{n}/{v}/{u}/{c}/revisions/{rrev}/files`: the
    /// recipe snapshot.
    RecipeSnapshot(RecipeRef, String),
    /// `GET|PUT /v2/conans/{n}/{v}/{u}/{c}/revisions/{rrev}/files/{path}`:
    /// a recipe file, with its relative path as is.
    RecipeFile(RecipeRef, String, String),
    /// `GET /v2/conans/{n}/{v}/{u}/{c}/revisions/{rrev}/packages`: the
    /// package ids of a recipe revision.
    PackageIds(RecipeRef, String),
    /// `GET /v2/conans/{n}/{v}/{u}/{c}/revisions/{rrev}/packages/search`:
    /// the package id search (the client's).
    PackageSearch(RecipeRef, String),
    /// `GET /v2/conans/{n}/{v}/{u}/{c}/revisions/{rrev}/packages/{pid}/latest`:
    /// the latest package revision of that package id.
    PackageLatest(RecipeRef, String, String),
    /// `GET /v2/conans/{n}/{v}/{u}/{c}/revisions/{rrev}/packages/{pid}/revisions`:
    /// the package revisions of that package id.
    PackageRevisions(RecipeRef, String, String),
    /// `GET /v2/conans/{n}/{v}/{u}/{c}/revisions/{rrev}/packages/{pid}/revisions/{prev}/files`:
    /// the package snapshot.
    PackageSnapshot(RecipeRef, String, String, String),
    /// `GET|PUT /v2/conans/{n}/{v}/{u}/{c}/revisions/{rrev}/packages/{pid}/revisions/{prev}/files/{path}`:
    /// a package file.
    PackageFile(RecipeRef, String, String, String, String),
}

impl Route {
    /// The path of the route in the dialect's own space.
    ///
    /// This is the path the client asks for **and** the path the upstream
    /// is asked for: a proxy does not invent a URL of its own, it asks
    /// the upstream for the very route the client asked for. The pieces
    /// are the ones the grammar validated, so the path cannot leave the
    /// upstream it is addressed to.
    ///
    /// The search carries its pattern in the query, not in the path: the
    /// path alone does not name what was searched.
    pub fn the_upstream_path(&self) -> Option<String> {
        match self {
            Route::Ping => Some("v1/ping".to_string()),
            Route::Authenticate => Some("v2/users/authenticate".to_string()),
            Route::CheckCredentials => Some("v2/users/check_credentials".to_string()),
            Route::Search => Some("v2/conans/search".to_string()),
            Route::RecipeLatest(reference) => Some(format!("{}/latest", reference.the_route())),
            Route::RecipeRevisions(reference) => {
                Some(format!("{}/revisions", reference.the_route()))
            }
            Route::RecipeSnapshot(reference, revision) => Some(format!(
                "{}/revisions/{revision}/files",
                reference.the_route()
            )),
            Route::RecipeFile(reference, revision, file) => Some(format!(
                "{}/revisions/{revision}/files/{file}",
                reference.the_route()
            )),
            Route::PackageIds(reference, revision) => Some(format!(
                "{}/revisions/{revision}/packages",
                reference.the_route()
            )),
            Route::PackageSearch(reference, revision) => Some(format!(
                "{}/revisions/{revision}/packages/search",
                reference.the_route()
            )),
            Route::PackageLatest(reference, revision, package_id) => Some(format!(
                "{}/revisions/{revision}/packages/{package_id}/latest",
                reference.the_route()
            )),
            Route::PackageRevisions(reference, revision, package_id) => Some(format!(
                "{}/revisions/{revision}/packages/{package_id}/revisions",
                reference.the_route()
            )),
            Route::PackageSnapshot(reference, revision, package_id, package_revision) => {
                Some(format!(
                    "{}/revisions/{revision}/packages/{package_id}/revisions/{package_revision}/files",
                    reference.the_route()
                ))
            }
            Route::PackageFile(reference, revision, package_id, package_revision, file) => {
                Some(format!(
                    "{}/revisions/{revision}/packages/{package_id}/revisions/{package_revision}/files/{file}",
                    reference.the_route()
                ))
            }
        }
    }

    /// The reference and the tail of a route that names a document: what
    /// follows the reference in the path of the dialect.
    fn the_document(&self) -> Option<(&RecipeRef, String)> {
        match self {
            Route::RecipeLatest(reference) => Some((reference, "latest".to_string())),
            Route::RecipeRevisions(reference) => Some((reference, "revisions".to_string())),
            Route::RecipeSnapshot(reference, revision) => {
                Some((reference, format!("revisions/{revision}/files")))
            }
            Route::PackageIds(reference, revision) => {
                Some((reference, format!("revisions/{revision}/packages")))
            }
            Route::PackageSearch(reference, revision) => {
                Some((reference, format!("revisions/{revision}/packages/search")))
            }
            Route::PackageLatest(reference, revision, package_id) => Some((
                reference,
                format!("revisions/{revision}/packages/{package_id}/latest"),
            )),
            Route::PackageRevisions(reference, revision, package_id) => Some((
                reference,
                format!("revisions/{revision}/packages/{package_id}/revisions"),
            )),
            Route::PackageSnapshot(reference, revision, package_id, package_revision) => Some((
                reference,
                format!(
                    "revisions/{revision}/packages/{package_id}/revisions/{package_revision}/files"
                ),
            )),
            _ => None,
        }
    }

    /// The asset path of the route: where the proxy keeps what it
    /// downloaded from the upstream.
    ///
    /// The bytes of a recipe and of a package live where the hosted
    /// surface puts them: the identity of a file is the revision, the
    /// `package_id` and the package revision that own it, and that
    /// identity does not depend on the modality that holds it. The
    /// documents live under their own prefix, because the upstream
    /// republishes them and they are metadata.
    ///
    /// The search has no asset path of its own: the pattern is in the
    /// query, and the caller says which pattern it is about.
    pub fn the_asset_path(&self) -> Option<String> {
        match self {
            Route::RecipeFile(reference, revision, file) => {
                Some(reference.recipe_file_path(revision, file))
            }
            Route::PackageFile(reference, revision, package_id, package_revision, file) => {
                Some(reference.package_file_path(revision, package_id, package_revision, file))
            }
            _ => {
                let (reference, tail) = self.the_document()?;
                Some(format!(
                    "{DOCUMENTS_PREFIX}{}/{tail}",
                    reference.the_identity()
                ))
            }
        }
    }
}

impl Route {
    /// The reference that the route names, when it names one.
    ///
    /// The routes that do not name a reference —the ping, the
    /// authentication and the search— answer `None`: a group composes
    /// references, and a route without one has nothing to compose.
    pub fn the_reference(&self) -> Option<&RecipeRef> {
        match self {
            Route::RecipeLatest(reference)
            | Route::RecipeRevisions(reference)
            | Route::RecipeSnapshot(reference, _)
            | Route::RecipeFile(reference, _, _)
            | Route::PackageIds(reference, _)
            | Route::PackageSearch(reference, _)
            | Route::PackageLatest(reference, _, _)
            | Route::PackageRevisions(reference, _, _)
            | Route::PackageSnapshot(reference, _, _, _)
            | Route::PackageFile(reference, _, _, _, _) => Some(reference),
            Route::Ping | Route::Authenticate | Route::CheckCredentials | Route::Search => None,
        }
    }

    /// The recipe revision that the route names, when it names one.
    ///
    /// The routes that answer with the latest revision do not name it:
    /// the client asks for it and the group is the one that decides.
    pub fn the_revision(&self) -> Option<&str> {
        match self {
            Route::RecipeSnapshot(_, revision)
            | Route::RecipeFile(_, revision, _)
            | Route::PackageIds(_, revision)
            | Route::PackageSearch(_, revision)
            | Route::PackageLatest(_, revision, _)
            | Route::PackageRevisions(_, revision, _)
            | Route::PackageSnapshot(_, revision, _, _)
            | Route::PackageFile(_, revision, _, _, _) => Some(revision),
            Route::Ping
            | Route::Authenticate
            | Route::CheckCredentials
            | Route::Search
            | Route::RecipeLatest(_)
            | Route::RecipeRevisions(_) => None,
        }
    }
}

/// The composition of the recipe revisions that the members of a group declare.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Revisions {
    /// The revisions of the group, ordered by the time of their first upload.
    pub revisions: Vec<(String, DateTime<Utc>)>,
    /// The member that owns each revision: the revision and the key of its
    /// member.
    pub owners: Vec<(String, String)>,
    /// The revisions that more than one member declares.
    pub contested: Vec<String>,
}

impl Revisions {
    /// The member that owns a revision, if the group has it.
    pub fn the_owner(&self, revision: &str) -> Option<&str> {
        self.owners
            .iter()
            .find(|(known, _)| known == revision)
            .map(|(_, owner)| owner.as_str())
    }

    /// Whether a revision is declared by more than one member.
    pub fn the_contested(&self, revision: &str) -> bool {
        self.contested.iter().any(|known| known == revision)
    }
}

/// The revisions that a member of a group declares for a reference: the
/// revision and the time of its first upload.
pub type DeclaredRevisions = (String, DateTime<Utc>);

/// What a member declares of a reference: its key and its revisions.
pub type RevisionsOfMember<'a> = (&'a str, &'a [DeclaredRevisions]);

/// Composes the revisions that the members of a group declare.
///
/// The members come in the order of precedence and **a revision belongs
/// to the first member that declares it**: the recipe, its `package_id`s,
/// its package revisions and their bytes are served by that member and by
/// no other. A recipe revision of one member is never composed with the
/// package revision of another.
///
/// A revision that two members declare is **contested**: its identity has
/// to be checked before it is served, because two members that declare
/// the same revision with different content are a collision of identity
/// and not a revision.
pub fn compose_revisions(contributions: &[RevisionsOfMember<'_>]) -> Revisions {
    let mut composed = Revisions {
        revisions: Vec::new(),
        owners: Vec::new(),
        contested: Vec::new(),
    };
    for (member, declared) in contributions {
        for (revision, time) in declared.iter() {
            match composed
                .owners
                .iter()
                .find(|(known, _)| known == revision)
                .map(|(_, owner)| owner.clone())
            {
                Some(owner) => {
                    if owner != *member && !composed.contested.iter().any(|known| known == revision)
                    {
                        composed.contested.push(revision.clone());
                    }
                }
                None => {
                    composed
                        .owners
                        .push((revision.clone(), (*member).to_string()));
                    composed.revisions.push((revision.clone(), *time));
                }
            }
        }
    }
    composed.revisions.sort_by_key(|(_, time)| *time);
    composed
}

/// The revisions that a document of the dialect declares.
///
/// A document that is not the one the dialect fixes is not read as one:
/// the answer of a member that does not speak the dialect is a miss, not
/// a revision.
pub fn the_revisions_declared(document: &Value) -> Option<Vec<(String, DateTime<Utc>)>> {
    let revisions = document.get("revisions")?.as_array()?;
    let mut declared = Vec::with_capacity(revisions.len());
    for revision in revisions {
        let name = revision.get("revision")?.as_str()?;
        let time = revision.get("time")?.as_str()?;
        let time = DateTime::parse_from_rfc3339(time).ok()?.with_timezone(&Utc);
        declared.push((name.to_string(), time));
    }
    Some(declared)
}

/// The files that a snapshot document declares.
pub fn the_files_declared(document: &Value) -> Option<Vec<(String, u64)>> {
    let files = document.get("files")?.as_object()?;
    let mut declared = Vec::with_capacity(files.len());
    for (name, file) in files {
        let size = file.get("size")?.as_u64()?;
        declared.push((name.clone(), size));
    }
    declared.sort();
    Some(declared)
}

/// The reference that a rendered reference names.
///
/// The rendering is the one the client prints: `name/version@user/channel`.
pub fn the_reference_of(text: &str) -> Option<RecipeRef> {
    let (name_and_version, user_and_channel) = text.split_once('@')?;
    let (name, version) = name_and_version.split_once('/')?;
    let (user, channel) = user_and_channel.split_once('/')?;
    the_ref(name, version, user, channel)
}

/// A component name of the conan protocol: recipe name, version,
/// user, channel, revision, package id.
///
/// Conan writes them in the path without encoding, and a `..` or an empty
/// segment is not a name: it is a disguised path. Revisions and
/// package ids are hexadecimal in practice, but any token without a
/// slash is what the server accepts: whoever invents the value is the
/// client, not the server.
pub fn valid_component(text: &str) -> bool {
    !text.is_empty()
        && text.len() <= 128
        && text != "."
        && text != ".."
        && text
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b'+'))
}

/// A file of the recipe or of the package.
///
/// Files can nest (`metadata/sign`), but each segment is a
/// literal name: no slash, no hidden escape, no empty segment.
pub fn valid_file_path(text: &str) -> bool {
    !text.is_empty() && text.len() <= 255 && text.split('/').all(valid_component)
}

fn the_ref(name: &str, version: &str, user: &str, channel: &str) -> Option<RecipeRef> {
    for part in [name, version, user, channel] {
        if !valid_component(part) {
            return None;
        }
    }
    Some(RecipeRef {
        name: name.to_string(),
        version: version.to_string(),
        user: user.to_string(),
        channel: channel.to_string(),
    })
}

/// The requested path, already interpreted.
///
/// The input is what remains of `/conan/{repositorio}/` in the URI, without
/// decoding: the protocol grammar is the only one that may look at
/// a `%2f`. The query does not come here.
pub fn parse(rest: &str) -> Option<Route> {
    let segments: Vec<&str> = rest.trim_start_matches('/').split('/').collect();
    match segments.as_slice() {
        ["v1", "ping"] => Some(Route::Ping),
        ["v2", "users", "authenticate"] => Some(Route::Authenticate),
        ["v2", "users", "check_credentials"] => Some(Route::CheckCredentials),
        ["v2", "conans", "search"] => Some(Route::Search),
        ["v2", "conans", name, version, user, channel, "latest"] => {
            Some(Route::RecipeLatest(the_ref(name, version, user, channel)?))
        }
        ["v2", "conans", name, version, user, channel, "revisions"] => Some(
            Route::RecipeRevisions(the_ref(name, version, user, channel)?),
        ),
        [
            "v2",
            "conans",
            name,
            version,
            user,
            channel,
            "revisions",
            revision,
            "files",
        ] if valid_component(revision) => Some(Route::RecipeSnapshot(
            the_ref(name, version, user, channel)?,
            revision.to_string(),
        )),
        [
            "v2",
            "conans",
            name,
            version,
            user,
            channel,
            "revisions",
            revision,
            "files",
            rest @ ..,
        ] if valid_component(revision) && !rest.is_empty() => {
            let file = rest.join("/");
            if !valid_file_path(&file) {
                return None;
            }
            Some(Route::RecipeFile(
                the_ref(name, version, user, channel)?,
                revision.to_string(),
                file,
            ))
        }
        [
            "v2",
            "conans",
            name,
            version,
            user,
            channel,
            "revisions",
            revision,
            "packages",
        ] if valid_component(revision) => Some(Route::PackageIds(
            the_ref(name, version, user, channel)?,
            revision.to_string(),
        )),
        [
            "v2",
            "conans",
            name,
            version,
            user,
            channel,
            "revisions",
            revision,
            "packages",
            "search",
        ] if valid_component(revision) => Some(Route::PackageSearch(
            the_ref(name, version, user, channel)?,
            revision.to_string(),
        )),
        [
            "v2",
            "conans",
            name,
            version,
            user,
            channel,
            "revisions",
            revision,
            "packages",
            package_id,
            "latest",
        ] if valid_component(revision) && valid_component(package_id) => {
            Some(Route::PackageLatest(
                the_ref(name, version, user, channel)?,
                revision.to_string(),
                package_id.to_string(),
            ))
        }
        [
            "v2",
            "conans",
            name,
            version,
            user,
            channel,
            "revisions",
            revision,
            "packages",
            package_id,
            "revisions",
        ] if valid_component(revision) && valid_component(package_id) => {
            Some(Route::PackageRevisions(
                the_ref(name, version, user, channel)?,
                revision.to_string(),
                package_id.to_string(),
            ))
        }
        [
            "v2",
            "conans",
            name,
            version,
            user,
            channel,
            "revisions",
            revision,
            "packages",
            package_id,
            "revisions",
            package_revision,
            "files",
        ] if valid_component(revision)
            && valid_component(package_id)
            && valid_component(package_revision) =>
        {
            Some(Route::PackageSnapshot(
                the_ref(name, version, user, channel)?,
                revision.to_string(),
                package_id.to_string(),
                package_revision.to_string(),
            ))
        }
        [
            "v2",
            "conans",
            name,
            version,
            user,
            channel,
            "revisions",
            revision,
            "packages",
            package_id,
            "revisions",
            package_revision,
            "files",
            rest @ ..,
        ] if valid_component(revision)
            && valid_component(package_id)
            && valid_component(package_revision)
            && !rest.is_empty() =>
        {
            let file = rest.join("/");
            if !valid_file_path(&file) {
                return None;
            }
            Some(Route::PackageFile(
                the_ref(name, version, user, channel)?,
                revision.to_string(),
                package_id.to_string(),
                package_revision.to_string(),
                file,
            ))
        }
        _ => None,
    }
}

/// The response of a recipe or package snapshot.
///
/// The client reads `files` and discards the rest; the relative `url`s are the
/// ones it assembles from the routes of the table, and the server does not need to
/// tell it anything that the dialect already fixes.
pub fn snapshot_document(files: &[(String, u64)]) -> Value {
    let files: Value = files
        .iter()
        .map(|(name, size)| (name.clone(), json!({ "size": size })))
        .collect::<serde_json::Map<_, _>>()
        .into();
    json!({ "files": files, "download_urls": {} })
}

/// The document of a revision list (recipe or package).
pub fn revisions_document(revisions: &[(String, DateTime<Utc>)]) -> Value {
    json!({
        "revisions": revisions
            .iter()
            .map(|(revision, time)| {
                json!({ "revision": revision, "time": the_timestamp(*time) })
            })
            .collect::<Vec<_>>(),
    })
}

/// The document of the latest revision: just one, with its time.
pub fn revision_document(revision: &str, time: DateTime<Utc>) -> Value {
    json!({ "revision": revision, "time": the_timestamp(time) })
}

/// The response of the recipe search.
pub fn search_document(results: &[RecipeRef]) -> Value {
    json!({ "results": results.iter().map(RecipeRef::render).collect::<Vec<_>>() })
}

/// The `q` pattern of the search query.
///
/// The query arrives in wire form (`q=hello%2F%2A`); the value is
/// decoded **once** and without interpreting anything else: the pattern is glob
/// text, not an expression that the server invents.
pub fn the_query_of(query: &str) -> Option<String> {
    query.split('&').find_map(|pair| {
        let (name, value) = pair.split_once('=')?;
        if name != "q" {
            return None;
        }
        Some(percent_decode(value))
    })
}

/// A query value decoded, once.
pub fn percent_decode(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'%'
            && index + 2 < bytes.len()
            && let (Some(high), Some(low)) = (
                (bytes[index + 1] as char).to_digit(16),
                (bytes[index + 2] as char).to_digit(16),
            )
        {
            out.push((high * 16 + low) as u8);
            index += 3;
        } else {
            out.push(bytes[index]);
            index += 1;
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// The client's recipe search, applied to the known recipes.
///
/// The pattern is what the client sends in `q`: a reference with
/// wildcards (`hello/*`, `*/1.0.0@hodei/stable`). The match is a glob
/// over the printed reference; without a pattern, everything.
pub fn the_search_matches(pattern: &str, reference: &RecipeRef) -> bool {
    if pattern.is_empty() {
        return true;
    }
    let rendered = reference.render();
    // The client asks for the comparison without distinguishing case (the reference
    // remote applies it in its search engine); here we apply it
    // the same way: a listing is a read, not an identity.
    the_glob(
        &rendered.to_ascii_lowercase(),
        &pattern.to_ascii_lowercase(),
    )
}

fn the_glob(text: &str, pattern: &str) -> bool {
    match pattern.split_once('*') {
        None => text == pattern,
        Some((before, after)) => {
            let (Some(start), Some(end)) = (text.find(before), text.rfind(after)) else {
                return false;
            };
            before == &text[start..start + before.len()]
                && after == &text[end..]
                && start + before.len() <= end
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A moment of the timeline of the revisions.
    fn the_time(seconds: i64) -> DateTime<Utc> {
        DateTime::from_timestamp(1_767_225_600 + seconds, 0).expect("a moment")
    }

    fn the_ref() -> RecipeRef {
        RecipeRef {
            name: "hello".into(),
            version: "1.0.0".into(),
            user: "hodei".into(),
            channel: "stable".into(),
        }
    }

    #[test]
    fn every_route_of_the_client_dialect_parses() {
        for (path, expected) in [
            ("v1/ping", Route::Ping),
            ("v2/users/authenticate", Route::Authenticate),
            ("v2/users/check_credentials", Route::CheckCredentials),
            ("v2/conans/search", Route::Search),
            (
                "v2/conans/hello/1.0.0/hodei/stable/latest",
                Route::RecipeLatest(the_ref()),
            ),
            (
                "v2/conans/hello/1.0.0/hodei/stable/revisions",
                Route::RecipeRevisions(the_ref()),
            ),
            (
                "v2/conans/hello/1.0.0/hodei/stable/revisions/abc123/files",
                Route::RecipeSnapshot(the_ref(), "abc123".into()),
            ),
            (
                "v2/conans/hello/1.0.0/hodei/stable/revisions/abc123/files/conanfile.py",
                Route::RecipeFile(the_ref(), "abc123".into(), "conanfile.py".into()),
            ),
            (
                "v2/conans/hello/1.0.0/hodei/stable/revisions/abc123/packages",
                Route::PackageIds(the_ref(), "abc123".into()),
            ),
            (
                "v2/conans/hello/1.0.0/hodei/stable/revisions/abc123/packages/search",
                Route::PackageSearch(the_ref(), "abc123".into()),
            ),
            (
                "v2/conans/hello/1.0.0/hodei/stable/revisions/abc123/packages/pid1/latest",
                Route::PackageLatest(the_ref(), "abc123".into(), "pid1".into()),
            ),
            (
                "v2/conans/hello/1.0.0/hodei/stable/revisions/abc123/packages/pid1/revisions",
                Route::PackageRevisions(the_ref(), "abc123".into(), "pid1".into()),
            ),
            (
                "v2/conans/hello/1.0.0/hodei/stable/revisions/abc123/packages/pid1/revisions/prev1/files",
                Route::PackageSnapshot(the_ref(), "abc123".into(), "pid1".into(), "prev1".into()),
            ),
            (
                "v2/conans/hello/1.0.0/hodei/stable/revisions/abc123/packages/pid1/revisions/prev1/files/conan_package.tgz",
                Route::PackageFile(
                    the_ref(),
                    "abc123".into(),
                    "pid1".into(),
                    "prev1".into(),
                    "conan_package.tgz".into(),
                ),
            ),
        ] {
            assert_eq!(parse(path), Some(expected), "{path} does not parse");
        }
    }

    #[test]
    fn a_nested_file_of_a_package_parses_whole() {
        let route = parse(
            "v2/conans/hello/1.0.0/hodei/stable/revisions/r1/packages/pid1/revisions/prev1/files/metadata/sign",
        )
        .expect("the nested file parses");
        assert_eq!(
            route,
            Route::PackageFile(
                the_ref(),
                "r1".into(),
                "pid1".into(),
                "prev1".into(),
                "metadata/sign".into()
            )
        );
    }

    #[test]
    fn a_path_that_hides_a_traversal_is_not_a_route() {
        assert_eq!(parse("v2/conans/../1.0.0/hodei/stable/latest"), None);
        assert_eq!(
            parse("v2/conans/hello/1.0.0/hodei/stable/revisions/r1/files/..%2fx"),
            None
        );
        assert_eq!(parse("v2/conans/hello//hodei/stable/latest"), None);
    }

    #[test]
    fn the_asset_paths_keep_every_package_id_apart() {
        let reference = the_ref();
        let left = reference.package_file_path("r1", "pid1", "prev1", "conan_package.tgz");
        let right = reference.package_file_path("r1", "pid2", "prev2", "conan_package.tgz");
        assert_ne!(left, right);
        assert!(left.starts_with("packages/hello/1.0.0/hodei/stable/r1/pid1/prev1/"));
        assert_eq!(
            reference.recipe_file_path("r1", "conanfile.py"),
            "recipes/hello/1.0.0/hodei/stable/r1/conanfile.py"
        );
    }

    #[test]
    fn the_upstream_path_of_a_route_is_the_path_the_client_asks_for() {
        for (path, expected) in [
            (
                "v2/conans/hello/1.0.0/hodei/stable/latest",
                "v2/conans/hello/1.0.0/hodei/stable/latest",
            ),
            (
                "v2/conans/hello/1.0.0/hodei/stable/revisions",
                "v2/conans/hello/1.0.0/hodei/stable/revisions",
            ),
            (
                "v2/conans/hello/1.0.0/hodei/stable/revisions/r1/files",
                "v2/conans/hello/1.0.0/hodei/stable/revisions/r1/files",
            ),
            (
                "v2/conans/hello/1.0.0/hodei/stable/revisions/r1/files/conanfile.py",
                "v2/conans/hello/1.0.0/hodei/stable/revisions/r1/files/conanfile.py",
            ),
            (
                "v2/conans/hello/1.0.0/hodei/stable/revisions/r1/packages/pid1/latest",
                "v2/conans/hello/1.0.0/hodei/stable/revisions/r1/packages/pid1/latest",
            ),
            (
                "v2/conans/hello/1.0.0/hodei/stable/revisions/r1/packages/pid1/revisions/prev1/files",
                "v2/conans/hello/1.0.0/hodei/stable/revisions/r1/packages/pid1/revisions/prev1/files",
            ),
            (
                "v2/conans/hello/1.0.0/hodei/stable/revisions/r1/packages/pid1/revisions/prev1/files/conan_package.tgz",
                "v2/conans/hello/1.0.0/hodei/stable/revisions/r1/packages/pid1/revisions/prev1/files/conan_package.tgz",
            ),
            ("v2/conans/search", "v2/conans/search"),
        ] {
            let route = parse(path).expect("the route parses");
            assert_eq!(
                route.the_upstream_path().as_deref(),
                Some(expected),
                "{path} does not name the upstream path"
            );
        }
    }

    #[test]
    fn the_asset_path_keeps_every_revision_apart() {
        let recipe = parse("v2/conans/hello/1.0.0/hodei/stable/revisions/r1/files/conanfile.py")
            .expect("the route parses");
        assert_eq!(
            recipe.the_asset_path().as_deref(),
            Some("recipes/hello/1.0.0/hodei/stable/r1/conanfile.py"),
            "the bytes of a recipe live where the hosted surface puts them"
        );
        let package = parse(
            "v2/conans/hello/1.0.0/hodei/stable/revisions/r1/packages/pid1/revisions/prev1/files/conan_package.tgz",
        )
        .expect("the route parses");
        assert_eq!(
            package.the_asset_path().as_deref(),
            Some("packages/hello/1.0.0/hodei/stable/r1/pid1/prev1/conan_package.tgz"),
            "the bytes of a package live where the hosted surface puts them"
        );
        let document =
            parse("v2/conans/hello/1.0.0/hodei/stable/latest").expect("the route parses");
        assert_eq!(
            document.the_asset_path().as_deref(),
            Some("documents/conan/hello/1.0.0/hodei/stable/latest"),
            "the documents live under their own prefix"
        );
        let snapshot = parse("v2/conans/hello/1.0.0/hodei/stable/revisions/r1/files")
            .expect("the route parses");
        assert_eq!(
            snapshot.the_asset_path().as_deref(),
            Some("documents/conan/hello/1.0.0/hodei/stable/revisions/r1/files"),
            "the snapshot of the files is a document and not a file"
        );
        // The search has no asset of its own: the pattern is in the query.
        assert_eq!(
            parse("v2/conans/search")
                .expect("the route parses")
                .the_asset_path(),
            None
        );
    }

    #[test]
    fn the_documents_are_metadata_and_the_files_are_content() {
        assert!(is_content_path(
            "recipes/hello/1.0.0/hodei/stable/r1/conanfile.py"
        ));
        assert!(is_content_path(
            "packages/hello/1.0.0/hodei/stable/r1/pid1/prev1/conan_package.tgz"
        ));
        // A file whose name is `files` is still a file.
        assert!(is_content_path("recipes/hello/1.0.0/hodei/stable/r1/files"));
        assert!(!is_content_path(
            "documents/conan/hello/1.0.0/hodei/stable/latest"
        ));
        assert!(!is_content_path(
            "documents/conan/hello/1.0.0/hodei/stable/revisions/r1/files"
        ));
    }

    #[test]
    fn the_query_of_the_wire_decodes_once() {
        assert_eq!(the_query_of("q=hello%2F%2A").as_deref(), Some("hello/*"));
        assert_eq!(the_query_of("q=%2A"), Some("*".to_string()));
        assert_eq!(the_query_of("ignorecase=False"), None);
        assert_eq!(the_query_of(""), None);
    }

    #[test]
    fn a_revision_belongs_to_the_first_member_that_declares_it() {
        let earlier = vec![
            ("r1".to_string(), the_time(1)),
            ("r2".to_string(), the_time(2)),
        ];
        let later = vec![
            ("r2".to_string(), the_time(3)),
            ("r3".to_string(), the_time(4)),
        ];
        let composed =
            compose_revisions(&[("hosted", earlier.as_slice()), ("proxy", later.as_slice())]);
        assert_eq!(
            composed.the_owner("r2"),
            Some("hosted"),
            "the first member that declares a revision owns it"
        );
        assert_eq!(composed.the_owner("r3"), Some("proxy"));
        assert_eq!(composed.the_owner("r4"), None);
        // The listing is the union, ordered by the time of the revision.
        assert_eq!(
            composed
                .revisions
                .iter()
                .map(|(revision, _)| revision.as_str())
                .collect::<Vec<_>>(),
            vec!["r1", "r2", "r3"]
        );
        // The revision that two members declare is contested: its identity
        // has to be checked before it is served.
        assert!(composed.the_contested("r2"));
        assert!(!composed.the_contested("r1"));
    }

    #[test]
    fn a_document_that_is_not_the_dialect_declares_nothing() {
        let document = serde_json::json!({
            "revisions": [{ "revision": "r1", "time": "2026-01-01T00:00:00Z" }],
        });
        assert_eq!(
            the_revisions_declared(&document),
            Some(vec![("r1".to_string(), the_time(0))])
        );
        assert_eq!(the_revisions_declared(&serde_json::json!({})), None);
        assert_eq!(
            the_revisions_declared(&serde_json::json!({ "revisions": [] })),
            Some(Vec::new())
        );
        assert_eq!(
            the_revisions_declared(&serde_json::json!({
                "revisions": [{ "revision": "r1" }],
            })),
            None,
            "a revision without a time is not a revision of the dialect"
        );
        let snapshot = serde_json::json!({
            "files": { "conanfile.py": { "size": 12 } },
        });
        assert_eq!(
            the_files_declared(&snapshot),
            Some(vec![("conanfile.py".to_string(), 12)])
        );
        assert_eq!(the_files_declared(&serde_json::json!({})), None);
    }

    #[test]
    fn a_rendered_reference_names_the_reference() {
        assert_eq!(
            the_reference_of("hello/1.0.0@hodei/stable"),
            Some(the_ref())
        );
        assert_eq!(the_reference_of("hello/1.0.0"), None);
        assert_eq!(the_reference_of(""), None);
    }

    #[test]
    fn the_search_matches_the_patterns_the_client_sends() {
        assert!(the_search_matches("hello/*", &the_ref()));
        assert!(the_search_matches("hello/1.0.0@hodei/stable", &the_ref()));
        assert!(the_search_matches("*", &the_ref()));
        assert!(
            the_search_matches("HELLO/*", &the_ref()),
            "the match is not case sensitive"
        );
        assert!(!the_search_matches("goodbye/*", &the_ref()));
        assert!(!the_search_matches("hello/1.0.1", &the_ref()));
    }
}
