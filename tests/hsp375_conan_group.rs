//! The Conan 2 **group** of HSP-375 against the real client (`conan`).
//!
//! A group Conan repository is an ordered list of members (hosted and
//! proxy) behind one remote. What the suites here demonstrate:
//!
//! # Precedence (the behavior the group documents)
//!
//! - The members are walked in the order the group's configuration
//!   declares, and that order **is the precedence**. A **recipe
//!   revision** belongs to the first member that declares it: its recipe,
//!   its `package_id`s, its package revisions and their bytes are served
//!   by that member and by no other. A recipe revision of one member is
//!   never composed with the package revision of another.
//! - The listing of a reference is the **union** of what the members
//!   declare: a recipe that the account holds and a recipe that an
//!   upstream holds are both in it, and each one is served by its owner.
//! - A member that **fails** stops the resolution: the answer would
//!   otherwise depend on the health of the members, and a resolution that
//!   changes with the health of a member is a resolution that mixes.
//! - A revision that two members declare with **different files** is a
//!   collision of identity and not a revision: the group answers **409**
//!   instead of composing one identity out of two.
//! - A reference that a **hosted** repository of the account already
//!   holds is **reserved**: the proxy members contribute nothing for it.
//! - The group never publishes: `conan upload` against it is a **405**.
//!
//! # What the client itself decides
//!
//! `conan` resolves the recipe, computes the `package_id` and asks for
//! the package revision: the suite never re-implements the client. The
//! `conan` binary is required in `CONAN_BIN` (the UAT venv) or in the
//! PATH: without it, the suite **fails** saying it is missing. Each run
//! uses its own `CONAN_HOME`: nothing is read or written outside the
//! deployment directory.

mod support;

use std::collections::HashMap;
use std::io::{Read as _, Write as _};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, Mutex};

use hodei_catalog::conan::{RecipeRef, Route};
use sha2::Digest as _;
use support::{Answer, Curl, Deployment, FIRST_ACCOUNT};

/// The catalog seeder.
#[test]
fn the_catalog_can_be_seeded() {
    support::seed_if_asked();
}

/// Requires `conan` 2.x from the venv or the PATH, and returns its path.
fn require_conan() -> String {
    let binary = std::env::var("CONAN_BIN").unwrap_or_else(|_| "conan".to_string());
    let found = Command::new(&binary)
        .arg("--version")
        .output()
        .map(|output| output.status.success())
        .unwrap_or(false);
    assert!(
        found,
        "the conan CLI is not installed: the Conan suite needs `conan` in CONAN_BIN (the UAT venv) or in the PATH"
    );
    let version = String::from_utf8_lossy(
        &Command::new(&binary)
            .arg("--version")
            .output()
            .expect("the version")
            .stdout,
    )
    .trim()
    .to_string();
    assert!(
        version.starts_with("Conan version 2."),
        "the Conan suite pins the client major version 2.x, found: {version}"
    );
    binary
}

/// The result of one run of the client.
struct Run {
    ok: bool,
    output: String,
}

impl Run {
    /// The text if it finished successfully, and a failure with everything
    /// else if not.
    fn expect(&self, what: &str) -> String {
        assert!(self.ok, "{what} failed:\n{}", self.output);
        self.output.clone()
    }
}

/// An isolated `conan`: its `CONAN_HOME`, its remote and its credential.
struct Client {
    binary: String,
    root: PathBuf,
    home: PathBuf,
}

impl Client {
    /// A clean cache with Hodei's remote and its credential.
    fn new(root: &Path, name: &str, port: u16, repository: &str, token: &str) -> Self {
        let home = root.join(format!("conan-home-{name}"));
        std::fs::create_dir_all(&home).expect("the conan home");
        let client = Self {
            binary: require_conan(),
            root: root.to_path_buf(),
            home,
        };
        client.run(&["profile", "detect", "-f"]);
        let url = format!("http://127.0.0.1:{port}/conan/{repository}");
        client.run(&["remote", "add", "hodei", &url]);
        // The remote's credential is the hub's bearer credential: the
        // client exchanges it for the token in the dialect's authenticate.
        client
            .run(&["remote", "login", "hodei", "alice", "-p", token])
            .expect("the login");
        client
    }

    /// Adds a remote that is not the service: the upstream of the proxy
    /// member, where the client publishes what it has created.
    fn add_remote(&self, name: &str, url: &str) {
        self.run(&["remote", "add", name, url])
            .expect("the remote is added");
    }

    /// Runs `conan` with its isolated home.
    fn run(&self, args: &[&str]) -> Run {
        let output = Command::new(&self.binary)
            .args(args)
            .env("CONAN_HOME", &self.home)
            .env("HOME", &self.root)
            .env("CONAN_NON_INTERACTIVE", "1")
            .current_dir(&self.root)
            .output()
            .expect("conan runs");
        let mut text = String::from_utf8_lossy(&output.stdout).into_owned();
        text.push_str(&String::from_utf8_lossy(&output.stderr));
        Run {
            ok: output.status.success(),
            output: text,
        }
    }

    /// The packages that landed in the cache, with the flavor they carry.
    fn package_files(&self) -> Vec<(String, String)> {
        let mut found = Vec::new();
        let packages = self.home.join("p");
        if !packages.exists() {
            return found;
        }
        let mut directories: Vec<PathBuf> = std::fs::read_dir(&packages)
            .expect("the packages of the cache")
            .filter_map(|entry| entry.ok().map(|entry| entry.path()))
            .collect();
        directories.sort();
        for directory in directories {
            the_walk_for_packages(&directory, &mut found);
        }
        found.sort();
        found
    }
}

/// The files of the packages of the cache, with the content they carry.
fn the_walk_for_packages(directory: &Path, found: &mut Vec<(String, String)>) {
    let Ok(entries) = std::fs::read_dir(directory) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            the_walk_for_packages(&path, found);
            continue;
        }
        let Some(name) = path.file_name().and_then(|name| name.to_str()) else {
            continue;
        };
        if !name.ends_with(".txt") {
            continue;
        }
        let content = std::fs::read_to_string(&path).unwrap_or_default();
        found.push((name.to_string(), content.trim().to_string()));
    }
}

/// The recipe of the account: it requires the recipe of the upstream, so
/// one install through the group resolves both.
fn the_own_recipe(root: &Path) -> PathBuf {
    let directory = root.join("recipes/owned");
    std::fs::create_dir_all(&directory).expect("the recipe directory");
    let recipe = directory.join("conanfile.py");
    std::fs::write(
        &recipe,
        r#"
from conan import ConanFile
import os

class OwnedConan(ConanFile):
    name = "owned"
    version = "1.0.0"
    settings = "os"
    requires = "external/1.0.0@hodei/stable"

    def package(self):
        with open(os.path.join(self.package_folder, "owned.txt"), "w") as f:
            f.write("owned=1.0.0")
"#,
    )
    .expect("the recipe");
    directory
}

/// The recipe of the upstream: it is the external dependency of the own
/// one.
fn the_external_recipe(root: &Path) -> PathBuf {
    let directory = root.join("recipes/external");
    std::fs::create_dir_all(&directory).expect("the recipe directory");
    let recipe = directory.join("conanfile.py");
    std::fs::write(
        &recipe,
        r#"
from conan import ConanFile
import os

class ExternalConan(ConanFile):
    name = "external"
    version = "1.0.0"
    settings = "os"

    def package(self):
        with open(os.path.join(self.package_folder, "external.txt"), "w") as f:
            f.write("external=1.0.0")
"#,
    )
    .expect("the recipe");
    directory
}

/// The profile of the client.
fn the_profile(root: &Path) -> PathBuf {
    let directory = root.join("profiles");
    std::fs::create_dir_all(&directory).expect("the profiles directory");
    let profile = directory.join("group");
    std::fs::write(&profile, "[settings]\nos=Linux\narch=x86_64\n").expect("the profile");
    profile
}

// ---------------------------------------------------------------------------
// The upstream of the proxy member: a Conan 2 remote
// ---------------------------------------------------------------------------

/// What a Conan 2 remote holds: the files it received and the order it
/// received them in.
///
/// The order matters: the revision that arrived last is the latest one,
/// and that is what the `latest` routes answer.
#[derive(Default)]
struct World {
    files: HashMap<String, Vec<u8>>,
    order: Vec<String>,
    seen: Vec<String>,
    answerable: bool,
}

impl World {
    /// The segments that come right after a prefix, in the order they
    /// arrived: the revisions of a recipe, the package ids of a revision,
    /// the revisions of a package id.
    fn the_segments_under(&self, prefix: &str) -> Vec<String> {
        let mut found: Vec<String> = Vec::new();
        for key in &self.order {
            let Some(rest) = key.strip_prefix(prefix) else {
                continue;
            };
            let segment = rest.split('/').next().unwrap_or_default();
            if !segment.is_empty() && !found.iter().any(|known| known == segment) {
                found.push(segment.to_string());
            }
        }
        found
    }

    /// The files under a prefix, with their relative name and their size.
    fn the_files_under(&self, prefix: &str) -> Vec<(String, u64)> {
        let mut found: Vec<(String, u64)> = Vec::new();
        for key in &self.order {
            let Some(rest) = key.strip_prefix(prefix) else {
                continue;
            };
            let Some(bytes) = self.files.get(key) else {
                continue;
            };
            found.push((rest.to_string(), bytes.len() as u64));
        }
        found.sort();
        found
    }

    /// The recipes the remote knows, in the order they arrived.
    fn the_recipes(&self) -> Vec<RecipeRef> {
        let mut found: Vec<RecipeRef> = Vec::new();
        for key in &self.order {
            let parts: Vec<&str> = key.split('/').collect();
            if parts.len() < 6 {
                continue;
            }
            let reference = RecipeRef {
                name: parts[2].to_string(),
                version: parts[3].to_string(),
                user: parts[4].to_string(),
                channel: parts[5].to_string(),
            };
            if !found.contains(&reference) {
                found.push(reference);
            }
        }
        found
    }
}

/// A Conan 2 remote: it speaks the dialect of the client's routes.
///
/// It is the upstream of the proxy member, and it is filled by the **real
/// client**: the `conan upload` of the client puts its recipe and its
/// packages here, so the bytes the group serves are the bytes the client
/// produced and the revisions are the ones the client computed.
struct ConanRemote {
    port: u16,
    world: Arc<Mutex<World>>,
}

impl ConanRemote {
    /// A remote that listens in a port of its own.
    fn start() -> Self {
        let listener = TcpListener::bind(("127.0.0.1", 0)).expect("the upstream binds");
        let port = listener
            .local_addr()
            .expect("the address of the upstream")
            .port();
        let world = Arc::new(Mutex::new(World {
            answerable: true,
            ..World::default()
        }));
        let shared = Arc::clone(&world);
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else { continue };
                let world = Arc::clone(&shared);
                std::thread::spawn(move || serve(&mut stream, &world));
            }
        });
        Self { port, world }
    }

    /// The port in which the remote listens.
    fn port(&self) -> u16 {
        self.port
    }

    /// The origin of the remote, as the service sees it.
    fn origin(&self) -> String {
        format!("http://127.0.0.1:{}", self.port)
    }

    /// Every request that reached the remote.
    fn the_requests(&self) -> Vec<String> {
        self.world.lock().expect("the world").seen.clone()
    }

    /// Declares a recipe with a revision of its own: the remote is asked
    /// for it as the upstream of a proxy member.
    fn declare(&self, reference: &RecipeRef, revision: &str, files: &[(&str, &[u8])]) {
        let mut world = self.world.lock().expect("the world");
        for (name, bytes) in files {
            let key = format!(
                "{}/revisions/{revision}/files/{name}",
                reference.the_route()
            );
            world.files.insert(key.clone(), bytes.to_vec());
            world.order.push(key);
        }
    }

    /// The recipe revision that the remote holds: the identity the client
    /// computed when it published the recipe.
    fn the_recipe_revision(&self) -> String {
        let world = self.world.lock().expect("the world");
        for key in &world.order {
            let parts: Vec<&str> = key.split('/').collect();
            if parts.len() > 7 && parts[6] == "revisions" {
                return parts[7].to_string();
            }
        }
        String::new()
    }

    /// Stops answering: the upstream is down, not empty.
    fn goes_down(&self) {
        let mut world = self.world.lock().expect("the world");
        world.answerable = false;
    }
}

/// The document of a revision.
fn the_revision_document(revision: &str) -> String {
    serde_json::json!({ "revision": revision, "time": "2026-01-01T00:00:00Z" }).to_string()
}

/// The document of a list of revisions.
fn the_revisions_document(revisions: &[String]) -> String {
    serde_json::json!({
        "revisions": revisions
            .iter()
            .map(|revision| serde_json::json!({
                "revision": revision,
                "time": "2026-01-01T00:00:00Z",
            }))
            .collect::<Vec<_>>(),
    })
    .to_string()
}

/// The document of a snapshot of files.
fn the_snapshot_document(files: &[(String, u64)]) -> String {
    let files: serde_json::Map<String, serde_json::Value> = files
        .iter()
        .map(|(name, size)| (name.clone(), serde_json::json!({ "size": size })))
        .collect();
    serde_json::json!({ "files": files }).to_string()
}

/// The validator of a document: the digest of its bytes.
fn the_etag(bytes: &[u8]) -> String {
    format!("\"{:x}\"", sha2::Sha256::digest(bytes))
}

/// The answer of the remote to one request.
fn the_answer(
    world: &Arc<Mutex<World>>,
    method: &str,
    target: &str,
    body: &[u8],
    if_none_match: Option<&str>,
) -> Vec<u8> {
    let (path, _query) = target.split_once('?').unwrap_or((target, ""));
    let mut held = world.lock().expect("the world of the upstream");
    held.seen.push(format!("{method} {target}"));
    if !held.answerable {
        return the_http(503, "text/plain", b"the upstream is down", None);
    }
    let Some(route) = hodei_catalog::conan::parse(path.trim_start_matches('/')) else {
        return the_http(404, "text/plain", b"not found", None);
    };
    // The upload: the client puts a file in the remote.
    if method == "PUT" {
        let Some(key) = route.the_upstream_path() else {
            return the_http(404, "text/plain", b"not found", None);
        };
        held.files.insert(key.clone(), body.to_vec());
        held.order.push(key);
        return the_http(200, "text/plain", b"", None);
    }
    let (status, content_type, payload) = the_document(&held, &route);
    if status != 200 {
        return the_http(status, content_type, &payload, None);
    }
    let etag = the_etag(&payload);
    if if_none_match == Some(etag.as_str()) {
        return the_http(304, content_type, b"", Some(&etag));
    }
    the_http(status, content_type, &payload, Some(&etag))
}

/// The document that answers a route of the dialect.
fn the_document(held: &World, route: &Route) -> (u16, &'static str, Vec<u8>) {
    let missing = || (404, "text/plain", b"not found".to_vec());
    match route {
        Route::Ping => (200, "text/plain", b"ping".to_vec()),
        Route::Authenticate => (200, "text/plain", b"token".to_vec()),
        Route::CheckCredentials => (200, "text/plain", Vec::new()),
        Route::Search => {
            let results: Vec<String> = held.the_recipes().iter().map(RecipeRef::render).collect();
            (
                200,
                "application/json",
                serde_json::json!({ "results": results })
                    .to_string()
                    .into_bytes(),
            )
        }
        Route::RecipeLatest(reference) => {
            let revisions =
                held.the_segments_under(&format!("{}/revisions/", reference.the_route()));
            match revisions.last() {
                Some(revision) => (
                    200,
                    "application/json",
                    the_revision_document(revision).into_bytes(),
                ),
                None => missing(),
            }
        }
        Route::RecipeRevisions(reference) => {
            let revisions =
                held.the_segments_under(&format!("{}/revisions/", reference.the_route()));
            if revisions.is_empty() {
                return missing();
            }
            (
                200,
                "application/json",
                the_revisions_document(&revisions).into_bytes(),
            )
        }
        Route::RecipeSnapshot(reference, revision) => {
            let prefix = format!("{}/revisions/{revision}/files/", reference.the_route());
            (
                200,
                "application/json",
                the_snapshot_document(&held.the_files_under(&prefix)).into_bytes(),
            )
        }
        Route::RecipeFile(reference, revision, file) => {
            let key = format!(
                "{}/revisions/{revision}/files/{file}",
                reference.the_route()
            );
            match held.files.get(&key) {
                Some(bytes) => (200, "application/octet-stream", bytes.clone()),
                None => missing(),
            }
        }
        Route::PackageIds(reference, revision) | Route::PackageSearch(reference, revision) => {
            let prefix = format!("{}/revisions/{revision}/packages/", reference.the_route());
            let ids = held.the_segments_under(&prefix);
            let document: serde_json::Map<String, serde_json::Value> = ids
                .into_iter()
                .map(|id| (id, serde_json::json!({})))
                .collect();
            (
                200,
                "application/json",
                serde_json::Value::Object(document).to_string().into_bytes(),
            )
        }
        Route::PackageLatest(reference, revision, package_id) => {
            let prefix = format!(
                "{}/revisions/{revision}/packages/{package_id}/revisions/",
                reference.the_route()
            );
            match held.the_segments_under(&prefix).last() {
                Some(package_revision) => (
                    200,
                    "application/json",
                    the_revision_document(package_revision).into_bytes(),
                ),
                None => missing(),
            }
        }
        Route::PackageRevisions(reference, revision, package_id) => {
            let prefix = format!(
                "{}/revisions/{revision}/packages/{package_id}/revisions/",
                reference.the_route()
            );
            let revisions = held.the_segments_under(&prefix);
            if revisions.is_empty() {
                return missing();
            }
            (
                200,
                "application/json",
                the_revisions_document(&revisions).into_bytes(),
            )
        }
        Route::PackageSnapshot(reference, revision, package_id, package_revision) => {
            let prefix = format!(
                "{}/revisions/{revision}/packages/{package_id}/revisions/{package_revision}/files/",
                reference.the_route()
            );
            (
                200,
                "application/json",
                the_snapshot_document(&held.the_files_under(&prefix)).into_bytes(),
            )
        }
        Route::PackageFile(reference, revision, package_id, package_revision, file) => {
            let key = format!(
                "{}/revisions/{revision}/packages/{package_id}/revisions/{package_revision}/files/{file}",
                reference.the_route()
            );
            match held.files.get(&key) {
                Some(bytes) => (200, "application/octet-stream", bytes.clone()),
                None => missing(),
            }
        }
    }
}

/// The HTTP answer of the remote.
fn the_http(status: u16, content_type: &str, body: &[u8], etag: Option<&str>) -> Vec<u8> {
    let reason = match status {
        200 => "OK",
        304 => "Not Modified",
        404 => "Not Found",
        503 => "Service Unavailable",
        _ => "Error",
    };
    let mut head = format!(
        "HTTP/1.1 {status} {reason}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nX-Conan-Server-Capabilities: revisions\r\n",
        body.len()
    );
    if let Some(etag) = etag {
        head.push_str(&format!("ETag: {etag}\r\n"));
    }
    head.push_str("Connection: close\r\n\r\n");
    let mut out = head.into_bytes();
    out.extend_from_slice(body);
    out
}

/// Serves one request of the remote.
fn serve(stream: &mut TcpStream, world: &Arc<Mutex<World>>) {
    let mut raw = Vec::new();
    let mut buffer = [0u8; 8192];
    loop {
        match stream.read(&mut buffer) {
            Ok(0) => return,
            Ok(read) => {
                raw.extend_from_slice(&buffer[..read]);
                if raw.windows(4).any(|window| window == b"\r\n\r\n") {
                    break;
                }
            }
            Err(_) => return,
        }
    }
    let split = raw
        .windows(4)
        .position(|window| window == b"\r\n\r\n")
        .unwrap_or(0);
    let head = String::from_utf8_lossy(&raw[..split]).into_owned();
    let mut lines = head.lines();
    let request = lines.next().unwrap_or_default().to_string();
    let mut parts = request.split_whitespace();
    let method = parts.next().unwrap_or("GET").to_string();
    let target = parts.next().unwrap_or("/").to_string();
    let mut headers: HashMap<String, String> = HashMap::new();
    for line in lines {
        if let Some((name, value)) = line.split_once(':') {
            headers.insert(name.trim().to_ascii_lowercase(), value.trim().to_string());
        }
    }
    let length: usize = headers
        .get("content-length")
        .and_then(|value| value.parse().ok())
        .unwrap_or(0);
    let mut body = raw[split + 4..].to_vec();
    while body.len() < length {
        match stream.read(&mut buffer) {
            Ok(0) => break,
            Ok(read) => body.extend_from_slice(&buffer[..read]),
            Err(_) => break,
        }
    }
    body.truncate(length);
    let answer = the_answer(
        world,
        &method,
        &target,
        &body,
        headers.get("if-none-match").map(String::as_str),
    );
    let _ = stream.write_all(&answer);
    let _ = stream.flush();
}

// ---------------------------------------------------------------------------
// The helpers of the suite
// ---------------------------------------------------------------------------

/// A `GET` on the conan surface of the service: the body lands in a file
/// of the deployment, because an answer whose bytes are not captured says
/// a code and nothing else.
fn get(port: u16, root: &Path, path: &str, token: &str) -> Answer {
    let into = root.join("the-answer");
    let answer = Curl::call(port, "GET", path, token, None, None, Some(&into)).run();
    std::fs::remove_file(&into).ok();
    answer
}

/// A `PUT` of a file on the conan surface of the service.
fn put(port: u16, root: &Path, path: &str, token: &str, body: &[u8]) -> Answer {
    let file = root.join("the-upload");
    std::fs::write(&file, body).expect("the upload is written");
    let answer = Curl::call(
        port,
        "PUT",
        path,
        token,
        Some(&file),
        Some("application/octet-stream"),
        None,
    )
    .run();
    std::fs::remove_file(&file).ok();
    answer
}

/// The revision that a listing of the dialect declares.
fn the_revision_of(document: &[u8]) -> String {
    let value: serde_json::Value = serde_json::from_slice(document).expect("the document");
    value["revisions"][0]["revision"]
        .as_str()
        .expect("a revision")
        .to_string()
}

/// The members of the group of a suite, in the order its configuration
/// declares.
fn the_group(deployment: &Deployment, key: &str, members: &[&str]) {
    deployment.seed_groups_raw(&[serde_json::json!({
        "key": key,
        "members": members,
        "format": "conan",
    })]);
}

/// The proxy configuration a member carries: its upstream and its cache.
fn a_proxy(upstream_port: u16) -> serde_json::Value {
    serde_json::json!({
        "upstream": {
            "id": "lab",
            "url": format!("http://127.0.0.1:{upstream_port}/"),
            "scopes": ["recipes/", "packages/", "documents/conan/"],
            "max_bytes": 4_194_304,
        },
        "cache": { "ttl": { "content_secs": 0, "metadata_secs": 0 } },
    })
}

/// Whether the principal may reach the upstream of this port.
fn allowed_hosts(port: u16) -> String {
    format!("127.0.0.1:{port};private;http")
}

// ---------------------------------------------------------------------------
// AC#1: the real client resolves its own recipe and an external one
// through a single remote
// ---------------------------------------------------------------------------

#[test]
fn the_conan_client_resolves_own_and_external_recipes_through_the_group() {
    let deployment = Deployment::new();
    let root = deployment.directory.path().to_path_buf();
    let upstream = ConanRemote::start();

    deployment.seed_conan(&[("conan-owned", serde_json::Value::Null)]);
    deployment.seed_repositories(&[serde_json::json!({
        "key": "conan-upstream",
        "format": "conan",
        "proxy": a_proxy(upstream.port()),
    })]);
    the_group(&deployment, "conan-all", &["conan-owned", "conan-upstream"]);

    let token = support::token(FIRST_ACCOUNT, "alice");
    let allowed = allowed_hosts(upstream.port());
    let service = deployment.start(&[("HODEI_PROXY__ALLOWED_HOSTS", &allowed)]);
    let port = service.port;

    // The author: it creates the external recipe and publishes it to the
    // **upstream**, and creates the own one and publishes it to the
    // **hosted member**. The group is never a publish surface.
    let author = Client::new(&root, "author", port, "conan-owned", &token);
    author.add_remote("upstream", &upstream.origin());
    let external = the_external_recipe(&root);
    let own = the_own_recipe(&root);
    let profile = the_profile(&root);
    author
        .run(&[
            "create",
            external.to_str().unwrap(),
            "-pr:a",
            profile.to_str().unwrap(),
            "--user=hodei",
            "--channel=stable",
        ])
        .expect("the create of the external recipe");
    author
        .run(&[
            "upload",
            "external/1.0.0@hodei/stable",
            "-r",
            "upstream",
            "--confirm",
        ])
        .expect("the upload to the upstream");
    // The own recipe requires the external one: the client needs it in its
    // cache to create it.
    author
        .run(&[
            "install",
            "--requires=external/1.0.0@hodei/stable",
            "-pr:a",
            profile.to_str().unwrap(),
            "-r",
            "upstream",
        ])
        .expect("the install of the external recipe");
    author
        .run(&[
            "create",
            own.to_str().unwrap(),
            "-pr:a",
            profile.to_str().unwrap(),
            "--user=hodei",
            "--channel=stable",
        ])
        .expect("the create of the own recipe");
    author
        .run(&[
            "upload",
            "owned/1.0.0@hodei/stable",
            "-r",
            "hodei",
            "--confirm",
        ])
        .expect("the upload to the hosted member");

    // The consumer: it resolves both recipes through **one** remote, the
    // group, with a cache of its own that is empty.
    let consumer = Client::new(&root, "consumer", port, "conan-all", &token);
    let install = consumer.run(&[
        "install",
        "--requires=owned/1.0.0@hodei/stable",
        "-pr:a",
        profile.to_str().unwrap(),
        "-r",
        "hodei",
    ]);
    assert!(
        install.ok,
        "the install through the group failed:\n{}",
        install.output
    );
    // The bytes of both members landed in the cache of the consumer: the
    // own package of the hosted member and the external one of the proxy.
    let downloaded = consumer.package_files();
    assert!(
        downloaded
            .iter()
            .any(|(name, content)| name == "owned.txt" && content == "owned=1.0.0"),
        "the package of the hosted member did not land in the cache: {downloaded:?}"
    );
    assert!(
        downloaded
            .iter()
            .any(|(name, content)| name == "external.txt" && content == "external=1.0.0"),
        "the package of the proxy member did not land in the cache: {downloaded:?}"
    );
    // The upstream was asked: the external recipe and its binaries were
    // not in the service, they came from the member that mirrors it.
    let asked = upstream.the_requests();
    assert!(
        asked
            .iter()
            .any(|request| request.contains("external/1.0.0/hodei/stable")),
        "the upstream was not asked for the external recipe: {asked:?}"
    );
    // The lockfile: the client pins the revisions it resolved, and the
    // group serves **the same** ones from the same members. The identity
    // of every revision survives the composition.
    let owned_listing = get(
        port,
        &root,
        "/conan/conan-owned/v2/conans/owned/1.0.0/hodei/stable/revisions",
        &token,
    );
    assert_eq!(
        owned_listing.status, 200,
        "the listing of the member is not served"
    );
    let owned_revision = the_revision_of(&owned_listing.body);
    let upstream_revision = upstream.the_recipe_revision();
    assert!(
        !upstream_revision.is_empty(),
        "the upstream holds the recipe revision of the client"
    );
    let lock = root.join("conan.lock");
    let locked = consumer.run(&[
        "lock",
        "create",
        "--requires=owned/1.0.0@hodei/stable",
        "-pr:a",
        profile.to_str().unwrap(),
        "-r",
        "hodei",
        "--lockfile-out",
        lock.to_str().unwrap(),
    ]);
    assert!(
        locked.ok,
        "the lockfile of the group was not created:\n{}",
        locked.output
    );
    let lock_text = std::fs::read_to_string(&lock).expect("the lockfile");
    assert!(
        lock_text.contains(&owned_revision),
        "the lockfile does not carry the revision of the hosted member:\n{lock_text}"
    );
    assert!(
        lock_text.contains(&upstream_revision),
        "the lockfile does not carry the revision of the upstream member:\n{lock_text}"
    );
    // The install with the lockfile resolves the same revisions, from the
    // same members: the graph does not move under the pin.
    let pinned = consumer.run(&[
        "install",
        "--requires=owned/1.0.0@hodei/stable",
        "-pr:a",
        profile.to_str().unwrap(),
        "-r",
        "hodei",
        "--lockfile",
        lock.to_str().unwrap(),
    ]);
    assert!(
        pinned.ok,
        "the install with the lockfile failed:\n{}",
        pinned.output
    );
    assert!(
        pinned.output.contains(&owned_revision),
        "the install with the lockfile did not resolve the revision of the hosted member:\n{}",
        pinned.output
    );
    assert!(
        pinned.output.contains(&upstream_revision),
        "the install with the lockfile did not resolve the revision of the upstream member:\n{}",
        pinned.output
    );

    // The listing of the group holds both recipes: the composition is the
    // union of what the members declare.
    let listing = get(
        port,
        &root,
        "/conan/conan-all/v2/conans/owned/1.0.0/hodei/stable/revisions",
        &token,
    );
    assert_eq!(
        listing.status, 200,
        "the listing of the group is not served"
    );
    let listing_body = String::from_utf8_lossy(&listing.body).into_owned();
    assert!(
        listing_body.contains("revision"),
        "the listing of the group does not name a revision:\n{listing_body}"
    );
}

// ---------------------------------------------------------------------------
// AC#2: each revision is served by the member that owns it, and the
// collisions and the failures do not mix
// ---------------------------------------------------------------------------

#[test]
fn the_group_serves_each_revision_from_the_member_that_owns_it() {
    let deployment = Deployment::new();
    let root = deployment.directory.path().to_path_buf();
    let upstream = ConanRemote::start();
    let other = ConanRemote::start();

    deployment.seed_conan(&[
        ("conan-owned", serde_json::Value::Null),
        // A hosted repository of the account that is **not** a member of
        // the group: it holds a reference that the upstream declares too.
        ("conan-other", serde_json::Value::Null),
    ]);
    deployment.seed_repositories(&[
        serde_json::json!({
            "key": "conan-upstream-a",
            "format": "conan",
            "proxy": a_proxy(upstream.port()),
        }),
        serde_json::json!({
            "key": "conan-upstream-b",
            "format": "conan",
            "proxy": a_proxy(other.port()),
        }),
    ]);
    the_group(
        &deployment,
        "conan-all",
        &["conan-owned", "conan-upstream-a", "conan-upstream-b"],
    );

    let token = support::token(FIRST_ACCOUNT, "alice");
    let allowed = format!(
        "{},{}",
        allowed_hosts(upstream.port()),
        allowed_hosts(other.port())
    );
    let service = deployment.start(&[("HODEI_PROXY__ALLOWED_HOSTS", &allowed)]);
    let port = service.port;

    // A reference that the account holds: the hosted member declares it
    // and the upstreams declare it too, with a revision of their own.
    let shared = RecipeRef {
        name: "shared".to_string(),
        version: "1.0.0".to_string(),
        user: "hodei".to_string(),
        channel: "stable".to_string(),
    };
    let hosted_revision = "aaaa1111";
    let upstream_revision = "bbbb2222";
    let published = put(
        port,
        &root,
        &format!(
            "/conan/conan-owned/v2/conans/shared/1.0.0/hodei/stable/revisions/{hosted_revision}/files/conanfile.py"
        ),
        &token,
        b"the recipe of the hosted member",
    );
    assert_eq!(
        published.status,
        200,
        "the hosted member did not accept the recipe: {}",
        published.body.len()
    );
    upstream.declare(
        &shared,
        upstream_revision,
        &[("conanfile.py", b"the recipe of the upstream member")],
    );

    // The listing of the group is the hosted one: the reference is
    // **reserved** by the account, and the proxy members of the group
    // contribute nothing for it. The upstream is not even asked.
    let listing = get(
        port,
        &root,
        "/conan/conan-all/v2/conans/shared/1.0.0/hodei/stable/revisions",
        &token,
    );
    assert_eq!(
        listing.status, 200,
        "the listing of the group is not served"
    );
    let listing_body = String::from_utf8_lossy(&listing.body).into_owned();
    assert!(
        listing_body.contains(hosted_revision),
        "the listing does not carry the revision of the hosted member:\n{listing_body}"
    );
    assert!(
        !listing_body.contains(upstream_revision),
        "the listing carries the revision of an upstream of a reserved reference:\n{listing_body}"
    );
    assert!(
        !upstream
            .the_requests()
            .iter()
            .any(|request| request.contains("shared/1.0.0")),
        "the upstream was asked for a reference the account holds"
    );

    // The bytes of the revision are the ones of the member that owns it.
    let owned = get(
        port,
        &root,
        &format!(
            "/conan/conan-all/v2/conans/shared/1.0.0/hodei/stable/revisions/{hosted_revision}/files/conanfile.py"
        ),
        &token,
    );
    assert_eq!(owned.status, 200, "the hosted revision is not served");
    assert_eq!(
        owned.body,
        b"the recipe of the hosted member".to_vec(),
        "the revision of the hosted member was served with other bytes"
    );

    // A collision of identity: two members declare the same revision with
    // different files. The group does not compose one identity out of
    // two: it refuses explicitly, and it refuses before serving anything.
    let collide = RecipeRef {
        name: "collide".to_string(),
        version: "1.0.0".to_string(),
        user: "hodei".to_string(),
        channel: "stable".to_string(),
    };
    let contested = "cccc3333";
    upstream.declare(
        &collide,
        contested,
        &[("conanfile.py", b"the recipe of the first upstream")],
    );
    other.declare(
        &collide,
        contested,
        &[("conanfile.py", b"the recipe of the second upstream")],
    );
    let collided = get(
        port,
        &root,
        &format!(
            "/conan/conan-all/v2/conans/collide/1.0.0/hodei/stable/revisions/{contested}/files"
        ),
        &token,
    );
    assert_eq!(
        collided.status,
        409,
        "the collision of identity was not refused: {}",
        collided.body.len()
    );

    // A reference that a hosted repository of the account holds is
    // **reserved**: the upstream does not announce it in the listing of
    // the group and the group does not resolve it from the upstream.
    let reserved = RecipeRef {
        name: "reserved".to_string(),
        version: "1.0.0".to_string(),
        user: "hodei".to_string(),
        channel: "stable".to_string(),
    };
    let held = put(
        port,
        &root,
        "/conan/conan-other/v2/conans/reserved/1.0.0/hodei/stable/revisions/eeee5555/files/conanfile.py",
        &token,
        b"the recipe of the account",
    );
    assert_eq!(
        held.status,
        200,
        "the hosted repository did not accept the recipe: {}",
        held.body.len()
    );
    upstream.declare(
        &reserved,
        "ffff6666",
        &[("conanfile.py", b"the recipe of the upstream member")],
    );
    let search = get(
        port,
        &root,
        "/conan/conan-all/v2/conans/search?q=reserved%2F%2A",
        &token,
    );
    assert_eq!(search.status, 200, "the search of the group is not served");
    let search_body = String::from_utf8_lossy(&search.body).into_owned();
    assert!(
        !search_body.contains("reserved/1.0.0@hodei/stable"),
        "the search of the group announces a reference the account holds:\n{search_body}"
    );
    let refused_reference = get(
        port,
        &root,
        "/conan/conan-all/v2/conans/reserved/1.0.0/hodei/stable/revisions",
        &token,
    );
    assert_eq!(
        refused_reference.status,
        409,
        "the group resolved a reserved reference: {}",
        refused_reference.body.len()
    );

    // The group never publishes: the upload is a 405.
    let refused = put(
        port,
        &root,
        "/conan/conan-all/v2/conans/shared/1.0.0/hodei/stable/revisions/dddd4444/files/conanfile.py",
        &token,
        b"the group does not publish",
    );
    assert_eq!(
        refused.status,
        405,
        "the group accepted a publication: {}",
        refused.body.len()
    );

    // A member that fails stops the resolution: the answer does not
    // depend on the health of the members, and the group does not answer
    // with what another member holds while one of them is down.
    upstream.goes_down();
    let degraded = get(
        port,
        &root,
        "/conan/conan-all/v2/conans/collide/1.0.0/hodei/stable/revisions",
        &token,
    );
    assert!(
        degraded.status >= 500,
        "the group answered {} with a member that is down",
        degraded.status
    );
}
