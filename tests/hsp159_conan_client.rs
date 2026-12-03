//! Hosted and proxy Conan 2 of HSP-159 against the real client (`conan`).
//!
//! The venv's `conan` publishes a recipe with two profiles against the
//! real service, uploads it with `conan upload`, lists it from the
//! remote and resolves it with `conan install` in clean caches: the
//! revisions (rrev/prev), the `package_id` and the checksums are produced by the
//! client itself, not by this test. It requires `conan` 2.x: in `CONAN_BIN`
//! (the UAT venv) or on the `PATH`; without it, the suite **fails**
//! saying it is missing. Each run uses its own `CONAN_HOME`: nothing is
//! read or written outside the deployment directory.
//!
//! The spike's reference remote was `conan_server` 1.66 behind a
//! registry proxy (`target/uat/hsp159/spike-ref/`); the dialect
//! observed there is what this test demands of the service.
//!
//! The **proxy** case (HSP-366) resolves a precompiled package through a
//! repository in proxy mode: the upstream is a Conan 2 remote that this
//! file serves (filled by the client's own `conan upload`, so the bytes
//! and the revisions are the client's), and the service forwards the
//! dialect to it without running any recipe. The same client installs
//! through the proxy with the upstream answering and offline, with the
//! cache of the proxy and an empty cache of the client.

mod support;

use std::collections::HashMap;
use std::io::{Read as _, Write as _};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, Mutex};

use hodei_catalog::conan::{RecipeRef, Route};
use sha2::Digest as _;
use support::{Deployment, FIRST_ACCOUNT, SECOND_ACCOUNT};

/// Requires `conan` 2.x from the venv or the PATH, and returns its path.
fn the_conan_binary() -> String {
    if let Ok(path) = std::env::var("CONAN_BIN") {
        return path;
    }
    "conan".to_string()
}

fn require_conan() -> String {
    let binary = the_conan_binary();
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

/// The result of a client run.
struct Run {
    /// Whether the client finished successfully.
    ok: bool,
    /// What it said, on stdout and stderr.
    output: String,
}

impl Run {
    /// The text if it finished successfully, and a failure with everything else if not.
    fn expect(&self, what: &str) -> String {
        assert!(self.ok, "{what} failed:\n{}", self.output);
        self.output.clone()
    }
}

/// An isolated `conan`: its `CONAN_HOME`, its remote and its credential.
struct Client {
    /// The path of the executable.
    binary: String,
    /// The deployment directory.
    root: PathBuf,
    /// The `CONAN_HOME` of this cache.
    home: PathBuf,
}

impl Client {
    /// A clean cache with Hodei's remote and its credential.
    fn new(root: &Path, name: &str, port: u16, repository: &str, token: &str) -> Self {
        let home = root.join(format!("conan-home-{name}"));
        std::fs::create_dir_all(&home).expect("the conan home");
        let client = Self {
            binary: the_conan_binary(),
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
    /// case, where the client publishes what it has created.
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
            // `conan create` writes its generator scripts (`conanbuild.sh`,
            // `conanrun.sh`, ...) into the working directory: the deployment
            // directory, never the checkout the suite runs from.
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

    /// The package files in the cache, with their flavor to identify
    /// the `package_id` they serve.
    ///
    /// The cache stores `conan_package.tgz` in `{package}/d/` and the
    /// served files in `{package}/p/`, with `{package}` under `p/b/`
    /// when the binary was created by this client and under `p/` when it downloaded it.
    /// The relationship between the two is that of sibling directories, and it does not
    /// depend on the name: one client does not impose its own on the other.
    fn package_files(&self) -> Vec<(String, String)> {
        let mut found = Vec::new();
        let packages = self.home.join("p");
        the_walk_for_packages(&packages, &mut found);
        found.sort();
        found
    }
}

/// The search for the packages of a conan cache: each directory that
/// has `d/conan_package.tgz` and `p/flavor.txt` is a binary with its
/// content.
fn the_walk_for_packages(directory: &Path, found: &mut Vec<(String, String)>) {
    let Ok(entries) = std::fs::read_dir(directory) else {
        return;
    };
    for entry in entries {
        let entry = entry.expect("an entry");
        let path = entry.path();
        if path.is_dir() {
            the_walk_for_packages(&path, found);
        } else if path.file_name().and_then(|name| name.to_str()) == Some("conan_package.tgz") {
            let parent = path
                .parent()
                .expect("the d directory")
                .parent()
                .expect("the package");
            let flavor =
                std::fs::read_to_string(parent.join("p").join("flavor.txt")).unwrap_or_default();
            found.push((flavor, path.display().to_string()));
        }
    }
}

/// The sha256 of a file, as both caches verify it.
fn sha256_of(path: &str) -> String {
    let bytes = std::fs::read(path).expect("the file");
    format!("{:x}", sha2::Sha256::digest(&bytes))
}

/// The versioned identifiers that `conan list` prints: the
/// hexadecimal tokens of the listing (rrev and prev).
fn the_revisions_of_output(text: &str) -> Vec<String> {
    let mut found: Vec<String> = Vec::new();
    for line in text.lines() {
        for token in line.split_whitespace() {
            let token = token.trim_end_matches('#');
            let token = token
                .split('(')
                .next()
                .expect("a token has no parenthesis")
                .trim();
            let hex = token.chars().all(|c| c.is_ascii_hexdigit());
            if hex && token.len() >= 16 && token.len() <= 64 {
                found.push(token.to_string());
            }
        }
    }
    found.sort();
    found.dedup();
    found
}

/// The recipe with one `package_id` per flavor: the same recipe (same rrev)
/// produces two binaries that do not get mixed.
fn the_recipe(root: &Path) -> PathBuf {
    let directory = root.join("recipes/hello");
    std::fs::create_dir_all(&directory).expect("the recipe directory");
    let recipe = directory.join("conanfile.py");
    std::fs::write(
        &recipe,
        r#"
from conan import ConanFile
import os, shutil

class HelloConan(ConanFile):
    name = "hello"
    version = "1.0.0"
    settings = "os"
    options = {"flavor": [1, 2]}
    default_options = {"flavor": 1}

    def package(self):
        shutil.copy(os.path.join(self.recipe_folder, "conanfile.py"),
                    os.path.join(self.package_folder, "conanfile.py"))
        with open(os.path.join(self.package_folder, "flavor.txt"), "w") as f:
            f.write("flavor=%s" % self.options.flavor)
"#,
    )
    .expect("the recipe");
    directory
}

fn the_profile(root: &Path, name: &str, flavor: &str) -> PathBuf {
    let directory = root.join("profiles");
    std::fs::create_dir_all(&directory).expect("the profiles directory");
    let profile = directory.join(name);
    std::fs::write(
        &profile,
        format!("[settings]\nos=Linux\narch=x86_64\n\n[options]\nhello*:flavor={flavor}\n"),
    )
    .expect("the profile");
    profile
}

/// The catalog seeder: each suite brings it because the harness restarts
/// the suite binary to seed before starting the service.
#[test]
fn the_catalog_can_be_seeded() {
    support::seed_if_asked();
}

#[test]
fn the_conan_client_publishes_and_resolves_by_package_id() {
    require_conan();
    let deployment = Deployment::new();
    deployment.seed_conan(&[("conan-hosted", serde_json::Value::Null)]);
    let mut service = deployment.start(&[]);
    let port = service.port;
    let root = deployment.directory.path().to_path_buf();

    let token = support::token(FIRST_ACCOUNT, "alice");
    let author = Client::new(&root, "author", port, "conan-hosted", &token);
    let recipe = the_recipe(&root);
    let flavor_one = the_profile(&root, "flavor1", "1");
    let flavor_two = the_profile(&root, "flavor2", "2");

    // AC1: create with TWO profiles. The same recipe produces two package_ids
    // with their prevs; the recipe revision does not change.
    author
        .run(&[
            "create",
            recipe.to_str().unwrap(),
            "-pr:a",
            flavor_one.to_str().unwrap(),
            "--user=hodei",
            "--channel=stable",
        ])
        .expect("the create of flavor 1");
    author
        .run(&[
            "create",
            recipe.to_str().unwrap(),
            "-pr:a",
            flavor_two.to_str().unwrap(),
            "--user=hodei",
            "--channel=stable",
        ])
        .expect("the create of flavor 2");

    // AC2: the real upload against the remote. On upload, the client
    // packages each binary in the author's cache: that is where the
    // digests are left BEFORE anyone downloads them, which is what the other cache
    // has to receive byte for byte.
    author
        .run(&[
            "upload",
            "hello/1.0.0@hodei/stable",
            "-r",
            "hodei",
            "--confirm",
        ])
        .expect("the upload");
    let packages = author.package_files();
    assert_eq!(
        packages.len(),
        2,
        "two profiles produce two packages, found: {:?}",
        packages
    );
    let flavors: Vec<&str> = packages.iter().map(|(flavor, _)| flavor.as_str()).collect();
    assert!(
        flavors.contains(&"flavor=1") && flavors.contains(&"flavor=2"),
        "the two packages carry their own flavor: {:?}",
        flavors
    );
    let uploaded_digests: Vec<(String, String)> = packages
        .iter()
        .map(|(flavor, path)| (flavor.clone(), sha256_of(path)))
        .collect();

    // AC2: the remote's listing is consistent and the revisions are
    // preserved: the remote reports the same revisions as the local cache.
    // The client only lists revisions when the pattern asks for them (`#*`).
    let local = author
        .run(&["list", "hello/1.0.0@hodei/stable#*"])
        .expect("the local list");
    let remote = author
        .run(&["list", "hello/1.0.0@hodei/stable#*", "-r", "hodei"])
        .expect("the remote list");
    assert!(
        remote.contains("hello/1.0.0@hodei/stable"),
        "the remote lists the recipe: {}",
        remote
    );
    let remote_revisions = the_revisions_of_output(&remote);
    let local_revisions = the_revisions_of_output(&local);
    assert!(
        !remote_revisions.is_empty(),
        "the remote lists revisions (rrev and prev): {}",
        remote
    );
    assert_eq!(
        remote_revisions, local_revisions,
        "the remote says the same revisions the local cache says:\nremote:\n{}\nlocal:\n{}",
        remote, local
    );

    // AC2/AC4: the digest is verifiable and scoping is per account. Another
    // principal does not see what is not theirs: their listing of the same remote
    // finds nothing, because the repository lives in another account.
    let other = support::token(SECOND_ACCOUNT, "bob");
    let stranger = Client::new(&root, "stranger", port, "conan-hosted", &other);
    let stranger_list = stranger.run(&["list", "hello/*", "-r", "hodei"]);
    assert!(
        stranger_list.ok,
        "the listing of another principal answers, not an error: {}",
        stranger_list.output
    );
    assert!(
        !stranger_list.output.contains("hello/1.0.0"),
        "another principal does not see the recipe of the first account: {}",
        stranger_list.output
    );

    // AC1/AC3: resolve in a clean cache, BOTH profiles. Each
    // package_id receives ITS bytes: the flavor that is downloaded is the one the profile
    // asks for, and the digest matches the one that was uploaded.
    let consumer = Client::new(&root, "consumer", port, "conan-hosted", &token);
    consumer
        .run(&[
            "install",
            "--requires=hello/1.0.0@hodei/stable",
            "-pr:a",
            flavor_one.to_str().unwrap(),
            "-r",
            "hodei",
        ])
        .expect("the install of flavor 1");
    consumer
        .run(&[
            "install",
            "--requires=hello/1.0.0@hodei/stable",
            "-pr:a",
            flavor_two.to_str().unwrap(),
            "-r",
            "hodei",
        ])
        .expect("the install of flavor 2");
    let downloaded = consumer.package_files();
    assert_eq!(downloaded.len(), 2, "both packages land in the cache");
    for (flavor, path) in &downloaded {
        let digest = sha256_of(path);
        let expected = uploaded_digests
            .iter()
            .find(|(uploaded, _)| uploaded == flavor)
            .map(|(_, digest)| digest)
            .unwrap_or_else(|| panic!("the flavor {flavor} was uploaded"));
        assert_eq!(
            &digest, expected,
            "the bytes served for {flavor} are the bytes uploaded"
        );
    }

    // AC3: offline. The remote dies: the warm cache resolves without network and
    // the missing binary fails, without falling back to anything.
    support::stop(&mut service);
    let warm = consumer.run(&[
        "install",
        "--requires=hello/1.0.0@hodei/stable",
        "-pr:a",
        flavor_one.to_str().unwrap(),
        "-r",
        "hodei",
    ]);
    assert!(
        warm.ok,
        "the offline install of a warm cache works with the remote dead: {}",
        warm.output
    );
    // An asset is missing: the cache does not have the flavor 2 binary after
    // removing it, and the dead remote gives no alternative: the install fails.
    consumer
        .run(&["remove", "hello/1.0.0@hodei/stable:*", "-c"])
        .expect("the removal of the cached binaries");
    let missing = consumer.run(&[
        "install",
        "--requires=hello/1.0.0@hodei/stable",
        "-pr:a",
        flavor_two.to_str().unwrap(),
        "-r",
        "hodei",
    ]);
    assert!(
        !missing.ok,
        "the offline install without the binary fails instead of falling to anything: {}",
        missing.output
    );
    assert!(
        missing.output.contains("missing binary") || missing.output.contains("ERROR"),
        "the failure says why: {}",
        missing.output
    );
}

// ---------------------------------------------------------------------------
// The upstream of the proxy case: a Conan 2 remote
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
    seen_auth: Vec<Option<String>>,
    seen_headers: Vec<Vec<(String, String)>>,
    redirects_sent: usize,
    required_auth: Option<String>,
    redirect: Option<String>,
}

impl World {
    /// The segments that come right after a prefix, in the order they
    /// arrived: the revisions of a recipe, the package ids of a
    /// revision, the revisions of a package id.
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
/// It is the upstream of the proxy case, and it is filled by the **real
/// client**: the `conan upload` of the client puts its recipe and its
/// packages here, so the bytes the proxy serves are the bytes the client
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
        let world = Arc::new(Mutex::new(World::default()));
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

    /// The paths of the files the remote holds.
    fn the_paths(&self) -> Vec<String> {
        self.world.lock().expect("the world").order.clone()
    }

    /// The recipe revision and the package revisions the remote holds.
    fn the_identity(&self) -> (String, Vec<(String, String)>) {
        let world = self.world.lock().expect("the world");
        let mut revision = String::new();
        let mut packages: Vec<(String, String)> = Vec::new();
        for key in &world.order {
            let parts: Vec<&str> = key.split('/').collect();
            if parts.len() > 7 && parts[6] == "revisions" {
                revision = parts[7].to_string();
            }
            if parts.len() > 11 && parts[8] == "packages" && parts[10] == "revisions" {
                let package = (parts[9].to_string(), parts[11].to_string());
                if !packages.contains(&package) {
                    packages.push(package);
                }
            }
        }
        (revision, packages)
    }

    /// The digests of the packages the remote holds.
    fn the_digests(&self) -> Vec<String> {
        let world = self.world.lock().expect("the world");
        world
            .order
            .iter()
            .filter(|path| path.ends_with("conan_package.tgz"))
            .filter_map(|path| world.files.get(path))
            .map(|bytes| format!("{:x}", sha2::Sha256::digest(bytes)))
            .collect()
    }

    /// Replaces the bytes of a file the remote holds.
    ///
    /// An upstream that delivers **other** bytes for a revision it already
    /// published is in breach: that revision does not change, another one
    /// does.
    fn replace(&self, path: &str, bytes: &[u8]) {
        let mut world = self.world.lock().expect("the world");
        world.files.insert(path.to_string(), bytes.to_vec());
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
    authorization: Option<&str>,
    all_headers: Vec<(String, String)>,
) -> Vec<u8> {
    let (path, _query) = target.split_once('?').unwrap_or((target, ""));
    let mut held = world.lock().expect("the world of the upstream");
    held.seen.push(format!("{method} {target}"));
    held.seen_auth.push(authorization.map(str::to_owned));
    held.seen_headers.push(all_headers);
    if held
        .required_auth
        .as_deref()
        .is_some_and(|expected| Some(expected) != authorization)
    {
        return the_http(401, "text/plain", b"upstream denied", None);
    }
    if let Some(location) = held.redirect.clone() {
        held.redirects_sent += 1;
        return format!("HTTP/1.1 302 Found\r\nLocation: {location}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").into_bytes();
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
    let mut all_headers = Vec::new();
    for line in lines {
        if let Some((name, value)) = line.split_once(':') {
            let name = name.trim().to_ascii_lowercase();
            let value = value.trim().to_string();
            all_headers.push((name.clone(), value.clone()));
            headers.insert(name, value);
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
        headers.get("authorization").map(String::as_str),
        all_headers,
    );
    let _ = stream.write_all(&answer);
    let _ = stream.flush();
}

/// A raw HTTP exchange with the service: the status and the body.
struct Reply {
    status: u16,
    body: Vec<u8>,
}

fn request(port: u16, method: &str, path: &str, authorization: &str, body: &[u8]) -> Reply {
    let head = format!(
        "{method} {path} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nConnection: close\r\nAuthorization: {authorization}\r\nContent-Type: application/octet-stream\r\nContent-Length: {}\r\n\r\n",
        body.len()
    );
    let mut stream = TcpStream::connect(("127.0.0.1", port)).expect("the socket");
    stream
        .set_read_timeout(Some(std::time::Duration::from_secs(60)))
        .expect("the timeout");
    stream.write_all(head.as_bytes()).expect("the head");
    let _ = stream.write_all(body);
    let mut raw = Vec::new();
    let _ = stream.read_to_end(&mut raw);
    let split = raw
        .windows(4)
        .position(|window| window == b"\r\n\r\n")
        .unwrap_or_else(|| panic!("no HTTP head in {} bytes", raw.len()));
    let head = String::from_utf8_lossy(&raw[..split]).into_owned();
    let status = head
        .lines()
        .next()
        .and_then(|line| line.split(' ').nth(1))
        .and_then(|status| status.parse().ok())
        .expect("the status line");
    Reply {
        status,
        body: raw[split + 4..].to_vec(),
    }
}

// ---------------------------------------------------------------------------
// The proxy
// ---------------------------------------------------------------------------

/// The proxy case (HSP-366): the real client installs a precompiled
/// package through a repository in proxy mode.
///
/// The upstream is a Conan 2 remote that this file serves and that the
/// client's own `conan upload` fills: the bytes and the revisions the
/// proxy serves are the ones the client produced. The service forwards
/// the dialect of the client and it does not run any recipe.
#[test]
fn the_conan_client_installs_a_precompiled_package_through_the_proxy() {
    require_conan();
    let deployment = Deployment::new();
    let root = deployment.directory.path().to_path_buf();
    let upstream = ConanRemote::start();

    // The proxy repository: the upstream is the remote of the fixture and
    // the scope says which assets may be requested at all.
    deployment.seed_repositories(&[serde_json::json!({
        "key": "conan-proxy",
        "format": "conan",
        "proxy": {
            "upstream": {
                "id": "lab",
                "url": format!("{}/", upstream.origin()),
                "scopes": ["recipes/", "packages/", "documents/conan/"],
                "max_bytes": 4_194_304,
            },
            "cache": { "ttl": { "content_secs": 0, "metadata_secs": 0 } },
        },
    })]);

    let token = support::token(FIRST_ACCOUNT, "alice");
    let allowed = format!("127.0.0.1:{};private;http", upstream.port());
    let mut service = deployment.start(&[("HODEI_PROXY__ALLOWED_HOSTS", &allowed)]);
    let port = service.port;

    // The author: it creates the recipe with two profiles and uploads it
    // to the **upstream**, not to Hodei. The upstream holds what the
    // client produced.
    let author = Client::new(&root, "proxy-author", port, "conan-proxy", &token);
    author.add_remote("upstream", &upstream.origin());
    let recipe = the_recipe(&root);
    let flavor_one = the_profile(&root, "proxyflavor1", "1");
    let flavor_two = the_profile(&root, "proxyflavor2", "2");
    author
        .run(&[
            "create",
            recipe.to_str().unwrap(),
            "-pr:a",
            flavor_one.to_str().unwrap(),
            "--user=hodei",
            "--channel=stable",
        ])
        .expect("the create of flavor 1");
    author
        .run(&[
            "create",
            recipe.to_str().unwrap(),
            "-pr:a",
            flavor_two.to_str().unwrap(),
            "--user=hodei",
            "--channel=stable",
        ])
        .expect("the create of flavor 2");
    author
        .run(&[
            "upload",
            "hello/1.0.0@hodei/stable",
            "-r",
            "upstream",
            "--confirm",
        ])
        .expect("the upload to the upstream");

    let (revision, packages) = upstream.the_identity();
    assert!(
        !revision.is_empty(),
        "the upstream holds the recipe revision of the client"
    );
    assert_eq!(
        packages.len(),
        2,
        "the upstream holds one package per flavor: {packages:?}"
    );

    // The consumer: it installs the precompiled package through the
    // proxy, in a cache of its own that is empty. What the upstream
    // receives from now on is what the **proxy** asks for.
    let before_the_install = upstream.the_requests().len();
    let consumer = Client::new(&root, "proxy-consumer", port, "conan-proxy", &token);
    let install = consumer.run(&[
        "install",
        "--requires=hello/1.0.0@hodei/stable",
        "-pr:a",
        flavor_one.to_str().unwrap(),
        "-r",
        "hodei",
    ]);
    assert!(
        install.ok,
        "the install through the proxy failed:\n{}",
        install.output
    );
    // The identity is the upstream's: the recipe revision and the package
    // revision the client resolved are the ones the upstream declared.
    assert!(
        install.output.contains(&revision),
        "the recipe revision of the install is not the upstream's ({revision}):\n{}",
        install.output
    );
    // One profile installs one package: the one that the upstream holds
    // for that `package_id`, with the package revision that the upstream
    // declares for it.
    let installed: Vec<&(String, String)> = packages
        .iter()
        .filter(|(package_id, package_revision)| {
            install.output.contains(package_id) && install.output.contains(package_revision)
        })
        .collect();
    assert_eq!(
        installed.len(),
        1,
        "the install resolved one of the packages of the upstream: {packages:?}\n{}",
        install.output
    );
    // The bytes are the upstream's: the packages that land in the cache
    // are the very tarballs the upstream holds.
    let downloaded = consumer.package_files();
    assert_eq!(
        downloaded.len(),
        1,
        "one profile installs one package: {downloaded:?}"
    );
    let (flavor, path) = &downloaded[0];
    assert_eq!(flavor, "flavor=1", "the package is the one of the profile");
    let upstream_digests = upstream.the_digests();
    assert_eq!(
        upstream_digests.len(),
        2,
        "the upstream holds one tarball per flavor"
    );
    assert!(
        upstream_digests.contains(&sha256_of(path)),
        "the bytes served are not the bytes of the upstream"
    );
    // The listing of the upstream: the search and the revisions of the
    // recipe and of its packages reach the upstream through the proxy.
    let search = consumer.run(&["list", "hello/*", "-r", "hodei"]);
    assert!(
        search.ok,
        "the search through the proxy failed:\n{}",
        search.output
    );
    assert!(
        search.output.contains("hello/1.0.0@hodei/stable"),
        "the search does not say the recipe of the upstream:\n{}",
        search.output
    );
    let listing = consumer.run(&["list", "hello/1.0.0@hodei/stable#*", "-r", "hodei"]);
    assert!(
        listing.ok,
        "the listing of the revisions through the proxy failed:\n{}",
        listing.output
    );
    assert!(
        listing.output.contains(&revision),
        "the listing does not say the revision of the upstream:\n{}",
        listing.output
    );
    // The revisions of a package: the listing asks the upstream for them
    // through the proxy.
    let (package_id, package_revision) = packages[0].clone();
    let binaries = consumer.run(&[
        "list",
        &format!("hello/1.0.0@hodei/stable#{revision}:{package_id}#*"),
        "-r",
        "hodei",
    ]);
    assert!(
        binaries.ok,
        "the listing of the binaries through the proxy failed:\n{}",
        binaries.output
    );
    assert!(
        binaries.output.contains(&package_revision),
        "the listing does not say the package revision {package_revision} of the upstream:\n{}",
        binaries.output
    );

    // The proxy asked the upstream for the routes of the dialect and it
    // never published anything to it.
    let requests = upstream.the_requests();
    let asked = &requests[before_the_install..];
    assert!(
        asked
            .iter()
            .any(|request| request.ends_with("/v2/conans/hello/1.0.0/hodei/stable/latest")),
        "the proxy did not ask the upstream for the latest revision: {asked:?}"
    );
    assert!(
        asked
            .iter()
            .any(|request| request.ends_with("/files/conan_package.tgz")),
        "the proxy did not ask the upstream for the package: {asked:?}"
    );
    assert!(
        !asked.iter().any(|request| request.starts_with("PUT")),
        "the proxy published something to the upstream: {asked:?}"
    );

    // Offline: the upstream is not reachable and the cache of the client
    // is empty: the cache of the proxy serves what it verified.
    support::stop(&mut service);
    let mut service = deployment.start_on(
        port,
        &[
            ("HODEI_PROXY__ALLOWED_HOSTS", &allowed),
            ("HODEI_PROXY__OFFLINE", "true"),
        ],
    );
    let offline_consumer = Client::new(&root, "proxy-offline", port, "conan-proxy", &token);
    let offline = offline_consumer.run(&[
        "install",
        "--requires=hello/1.0.0@hodei/stable",
        "-pr:a",
        flavor_one.to_str().unwrap(),
        "-r",
        "hodei",
    ]);
    assert!(
        offline.ok,
        "the offline install through the proxy failed:\n{}",
        offline.output
    );
    let offline_packages = offline_consumer.package_files();
    assert_eq!(
        offline_packages.len(),
        1,
        "the offline install brought the package: {offline_packages:?}"
    );
    assert!(
        upstream_digests.contains(&sha256_of(&offline_packages[0].1)),
        "the offline bytes are not the bytes of the upstream"
    );

    // Back online: the upstream that changes the bytes of a revision it
    // already published is in breach. A revision does not change: another
    // one does, and the bytes of the other one are not served.
    support::stop(&mut service);
    let mut service = deployment.start_on(port, &[("HODEI_PROXY__ALLOWED_HOSTS", &allowed)]);
    let recipe_file = upstream
        .the_paths()
        .into_iter()
        .find(|path| path.ends_with("/files/conanfile.py"))
        .expect("the recipe file of the upstream");
    upstream.replace(
        &recipe_file,
        b"from conan import ConanFile\n# other bytes\n",
    );
    let breach = Client::new(&root, "proxy-breach", port, "conan-proxy", &token);
    let refused = breach.run(&[
        "install",
        "--requires=hello/1.0.0@hodei/stable",
        "-pr:a",
        flavor_one.to_str().unwrap(),
        "-r",
        "hodei",
    ]);
    assert!(
        !refused.ok,
        "the proxy served bytes that are not the ones of the revision:\n{}",
        refused.output
    );
    assert!(
        refused.output.contains("502"),
        "the refusal is not the one of the withheld content:\n{}",
        refused.output
    );

    // A revision that the upstream does not have is not served: the bytes
    // of another revision do not answer for it.
    let (package_id, _package_revision) = packages[0].clone();
    let unknown = request(
        port,
        "GET",
        &format!(
            "/conan/conan-proxy/v2/conans/hello/1.0.0/hodei/stable/revisions/{revision}/packages/{package_id}/revisions/00000000000000000000000000000000/files/conan_package.tgz"
        ),
        &format!("Bearer {token}"),
        b"",
    );
    assert_eq!(
        unknown.status, 404,
        "a revision that the upstream does not have is not served"
    );

    // The proxy does not publish: a `conan upload` against it is a 405.
    let write = request(
        port,
        "PUT",
        "/conan/conan-proxy/v2/conans/hello/1.0.0/hodei/stable/revisions/0123456789abcdef0123456789abcdef/files/conanfile.py",
        &format!("Bearer {token}"),
        b"from conan import ConanFile\n",
    );
    assert_eq!(
        write.status,
        405,
        "the proxy accepted a write: {}",
        String::from_utf8_lossy(&write.body)
    );
    support::stop(&mut service);
}

#[test]
fn the_proxy_keeps_two_real_recipe_revisions_separate() {
    require_conan();
    let deployment = Deployment::new();
    let root = deployment.directory.path().to_path_buf();
    let upstream = ConanRemote::start();
    deployment.seed_repositories(&[serde_json::json!({
        "key": "conan-proxy", "format": "conan",
        "proxy": {
            "upstream": { "id": "lab", "url": format!("{}/", upstream.origin()),
                "scopes": ["recipes/", "packages/", "documents/conan/"], "max_bytes": 4_194_304 },
            "cache": { "ttl": { "content_secs": 3600, "metadata_secs": 3600 } }
        }
    })]);
    let token = support::token(FIRST_ACCOUNT, "alice");
    let allowed = format!("127.0.0.1:{};private;http", upstream.port());
    let mut service = deployment.start(&[("HODEI_PROXY__ALLOWED_HOSTS", &allowed)]);
    let author = Client::new(
        &root,
        "revision-author",
        service.port,
        "conan-proxy",
        &token,
    );
    author.add_remote("upstream", &upstream.origin());
    let recipe = the_recipe(&root);
    let profile = the_profile(&root, "revision-profile", "1");
    for marker in ["first", "second"] {
        let file = recipe.join("conanfile.py");
        let mut contents = std::fs::read_to_string(&file).unwrap();
        contents.push_str(&format!("\n# revision {marker}\n"));
        std::fs::write(&file, contents).unwrap();
        author
            .run(&[
                "create",
                recipe.to_str().unwrap(),
                "-pr:a",
                profile.to_str().unwrap(),
                "--user=hodei",
                "--channel=stable",
            ])
            .expect("create revision");
        author
            .run(&[
                "upload",
                "hello/1.0.0@hodei/stable",
                "-r",
                "upstream",
                "--confirm",
            ])
            .expect("upload revision");
    }
    let base = "v2/conans/hello/1.0.0/hodei/stable";
    let files = upstream.world.lock().unwrap().files.clone();
    let revisions = upstream
        .world
        .lock()
        .unwrap()
        .the_segments_under(&format!("{base}/revisions/"));
    assert_eq!(
        revisions.len(),
        2,
        "two distinct real recipe revisions: {revisions:?}"
    );
    let mut ids = Vec::new();
    let mut package_revisions = Vec::new();
    let mut archives = Vec::new();
    for (index, revision) in revisions.iter().enumerate() {
        let prefix = format!("{base}/revisions/{revision}/packages/");
        let world = upstream.world.lock().unwrap();
        let packages = world.the_segments_under(&prefix);
        assert_eq!(packages.len(), 1);
        let id = &packages[0];
        let prevs = world.the_segments_under(&format!("{prefix}{id}/revisions/"));
        assert_eq!(prevs.len(), 1);
        let prev = &prevs[0];
        ids.push(id.clone());
        package_revisions.push(prev.clone());
        let package_prefix = format!("{prefix}{id}/revisions/{prev}/files/");
        drop(world);
        let consumer = Client::new(
            &root,
            &format!("revision-consumer-{index}"),
            service.port,
            "conan-proxy",
            &token,
        );
        let install = consumer.run(&[
            "install",
            &format!("--requires=hello/1.0.0@hodei/stable#{revision}"),
            "-pr:a",
            profile.to_str().unwrap(),
            "-r",
            "hodei",
        ]);
        assert!(install.ok, "pinned revision install: {}", install.output);
        assert!(
            install.output.contains(revision)
                && install.output.contains(id)
                && install.output.contains(prev),
            "resolved wrong identity: {}",
            install.output
        );
        let downloaded = consumer.package_files();
        assert_eq!(downloaded.len(), 1);
        let archive = files
            .get(&format!("{package_prefix}conan_package.tgz"))
            .expect("upstream archive");
        assert_eq!(std::fs::read(&downloaded[0].1).unwrap(), *archive);
        archives.push(format!("{:x}", sha2::Sha256::digest(archive)));
        for path in [
            format!("{base}/revisions/{revision}/files/conanmanifest.txt"),
            format!("{base}/revisions/{revision}/files/conanfile.py"),
            format!("{package_prefix}conanmanifest.txt"),
            format!("{package_prefix}conan_package.tgz"),
        ] {
            let expected = files
                .get(&path)
                .unwrap_or_else(|| panic!("missing upstream {path}"));
            let reply = request(
                service.port,
                "GET",
                &format!("/conan/conan-proxy/{path}"),
                &format!("Bearer {token}"),
                b"",
            );
            assert_eq!(reply.status, 200, "{path}");
            assert_eq!(&reply.body, expected, "bytes differ for {path}");
        }
    }
    assert_eq!(ids[0], ids[1], "same package ID under both RREVs");
    assert_ne!(archives[0], archives[1], "revision archives must differ");
    assert_ne!(package_revisions[0], package_revisions[1]);
    for index in 0..2 {
        let crossed = format!(
            "{base}/revisions/{}/packages/{}/revisions/{}/files/conan_package.tgz",
            revisions[index],
            ids[index],
            package_revisions[1 - index]
        );
        let reply = request(
            service.port,
            "GET",
            &format!("/conan/conan-proxy/{crossed}"),
            &format!("Bearer {token}"),
            b"",
        );
        assert_eq!(
            reply.status, 404,
            "crossed revision must not resolve: {crossed}"
        );
        let original = format!(
            "{base}/revisions/{}/packages/{}/revisions/{}/files/conan_package.tgz",
            revisions[index], ids[index], package_revisions[index]
        );
        let reply = request(
            service.port,
            "GET",
            &format!("/conan/conan-proxy/{original}"),
            &format!("Bearer {token}"),
            b"",
        );
        assert_eq!(reply.status, 200);
        assert_eq!(
            &reply.body,
            files.get(&original).unwrap(),
            "cached revision changed"
        );
    }

    let port = service.port;
    support::stop(&mut service);
    let requests_before_offline = upstream.the_requests().len();
    let mut service = deployment.start_on(
        port,
        &[
            ("HODEI_PROXY__ALLOWED_HOSTS", &allowed),
            ("HODEI_PROXY__OFFLINE", "true"),
        ],
    );
    for index in 0..2 {
        let consumer = Client::new(
            &root,
            &format!("offline-revision-{index}"),
            port,
            "conan-proxy",
            &token,
        );
        assert!(
            consumer.package_files().is_empty(),
            "consumer cache must start empty"
        );
        let install = consumer.run(&[
            "install",
            &format!("--requires=hello/1.0.0@hodei/stable#{}", revisions[index]),
            "-pr:a",
            profile.to_str().unwrap(),
            "-r",
            "hodei",
        ]);
        assert!(install.ok, "offline pinned install: {}", install.output);
        assert!(
            install.output.contains(&revisions[index])
                && install.output.contains(&ids[index])
                && install.output.contains(&package_revisions[index]),
            "wrong offline identity: {}",
            install.output
        );
        let packages = consumer.package_files();
        assert_eq!(packages.len(), 1);
        assert_eq!(sha256_of(&packages[0].1), archives[index]);
        for path in [
            format!(
                "{base}/revisions/{}/files/conanmanifest.txt",
                revisions[index]
            ),
            format!(
                "{base}/revisions/{}/packages/{}/revisions/{}/files/conanmanifest.txt",
                revisions[index], ids[index], package_revisions[index]
            ),
        ] {
            let reply = request(
                port,
                "GET",
                &format!("/conan/conan-proxy/{path}"),
                &format!("Bearer {token}"),
                b"",
            );
            assert_eq!(reply.status, 200, "offline {path}");
            assert_eq!(
                &reply.body,
                files.get(&path).unwrap(),
                "offline manifest {path}"
            );
        }
        println!(
            "offline RREV={} package_id={} PREV={} archive_sha256={}",
            revisions[index], ids[index], package_revisions[index], archives[index]
        );
    }
    assert_eq!(
        upstream.the_requests().len(),
        requests_before_offline,
        "offline resolution reached upstream"
    );
    support::stop(&mut service);
}

#[test]
fn conan_proxy_rejects_upstream_auth_and_forbidden_redirects() {
    let deployment = Deployment::new();
    let upstream = ConanRemote::start();
    let destination = ConanRemote::start();
    const SECRET: &str = "conan-upstream-test-secret";
    upstream.world.lock().unwrap().required_auth = Some(format!("Bearer {SECRET}"));
    let repo = |key: &str, credential: bool, cross_origin: bool| {
        let mut upstream_config = serde_json::json!({
            "id": "lab", "url": format!("{}/", upstream.origin()),
            "scopes": ["recipes/", "packages/", "documents/conan/"],
            "max_bytes": 4_194_304,
            "redirects": { "max": 3, "cross_origin": cross_origin }
        });
        if credential {
            upstream_config["credential_ref"] = serde_json::json!("env:CONAN_LAB_TOKEN");
        }
        serde_json::json!({ "key": key, "format": "conan", "proxy": {
            "upstream": upstream_config,
            "cache": { "ttl": { "content_secs": 0, "metadata_secs": 0 } }
        }})
    };
    deployment.seed_repositories(&[
        repo("conan-no-auth", false, true),
        repo("conan-auth", true, true),
        repo("conan-no-cross", true, false),
    ]);
    let allowed = format!("127.0.0.1:{};private;http", upstream.port());
    let mut service = deployment.start(&[
        ("HODEI_PROXY__ALLOWED_HOSTS", &allowed),
        ("HODEI_PROXY__ALLOWED_CREDENTIALS", "CONAN_LAB_TOKEN"),
        ("CONAN_LAB_TOKEN", SECRET),
    ]);
    let token = support::token(FIRST_ACCOUNT, "alice");
    let auth = format!("Bearer {token}");
    let path = "/v2/conans/hello/1.0.0/hodei/stable/latest";
    let get = |repo: &str| {
        request(
            service.port,
            "GET",
            &format!("/conan/{repo}{path}"),
            &auth,
            b"",
        )
    };

    let denied = get("conan-no-auth");
    assert_eq!(denied.status, 502, "upstream 401 must fail closed");
    assert!(!String::from_utf8_lossy(&denied.body).contains(SECRET));
    assert!(
        upstream.world.lock().unwrap().seen_auth.as_slice() == [None],
        "client credential must not reach upstream"
    );
    require_conan();
    let client = Client::new(
        deployment.directory.path(),
        "auth-negative",
        service.port,
        "conan-no-auth",
        &token,
    );
    let download = client.run(&["download", "hello/1.0.0@hodei/stable", "-r", "hodei"]);
    assert!(
        !download.ok && download.output.contains("502"),
        "real Conan must report upstream auth failure"
    );
    assert!(!download.output.contains(SECRET));

    let authorized = get("conan-auth");
    assert_eq!(
        authorized.status, 404,
        "credential reaches upstream; missing recipe remains 404"
    );
    assert!(
        upstream
            .world
            .lock()
            .unwrap()
            .seen_auth
            .last()
            .unwrap()
            .as_deref()
            == Some(format!("Bearer {SECRET}").as_str()),
        "upstream must receive its configured credential"
    );

    upstream.world.lock().unwrap().redirect = Some(format!(
        "{}/v2/conans/hello/1.0.0/hodei/stable/latest",
        destination.origin()
    ));
    let before_egress = upstream.world.lock().unwrap().redirects_sent;
    let blocked = get("conan-auth");
    assert_eq!(
        upstream.world.lock().unwrap().redirects_sent,
        before_egress + 1,
        "upstream must issue the 302 before the egress verdict"
    );
    assert_eq!(
        blocked.status, 502,
        "redirect to a port outside egress policy must be denied"
    );
    assert!(
        destination.the_requests().is_empty(),
        "egress policy was bypassed"
    );
    assert!(!String::from_utf8_lossy(&blocked.body).contains(SECRET));
    let port = service.port;
    support::stop(&mut service);
    let allowed_both = format!("{allowed},127.0.0.1:{};private;http", destination.port());
    let mut service = deployment.start_on(
        port,
        &[
            ("HODEI_PROXY__ALLOWED_HOSTS", &allowed_both),
            ("HODEI_PROXY__ALLOWED_CREDENTIALS", "CONAN_LAB_TOKEN"),
            ("CONAN_LAB_TOKEN", SECRET),
        ],
    );
    let before_cross_origin = upstream.world.lock().unwrap().redirects_sent;
    let forbidden = request(
        port,
        "GET",
        &format!("/conan/conan-no-cross{path}"),
        &auth,
        b"",
    );
    assert_eq!(
        upstream.world.lock().unwrap().redirects_sent,
        before_cross_origin + 1,
        "upstream must issue the 302 before the cross-origin verdict"
    );
    assert_eq!(
        forbidden.status, 502,
        "cross-origin redirect must be denied even when both ports are allowed"
    );
    assert!(
        destination.the_requests().is_empty(),
        "cross-origin policy was bypassed"
    );
    let before_allowed = upstream.world.lock().unwrap().redirects_sent;
    let followed = request(port, "GET", &format!("/conan/conan-auth{path}"), &auth, b"");
    assert_eq!(
        upstream.world.lock().unwrap().redirects_sent,
        before_allowed + 1,
        "positive control must issue the 302"
    );
    assert_eq!(
        followed.status, 404,
        "allowed redirect should reach the missing recipe"
    );
    let destination_world = destination.world.lock().unwrap();
    assert_eq!(
        destination_world.seen.len(),
        1,
        "positive control must reach the second origin"
    );
    assert!(
        destination_world.seen[0] == format!("GET {path}"),
        "redirect request target must contain only the intended path"
    );
    assert!(
        destination_world.seen_headers[0]
            .iter()
            .all(|(name, value)| {
                !matches!(
                    name.as_str(),
                    "authorization" | "proxy-authorization" | "cookie"
                ) && !name.contains(SECRET)
                    && !value.contains(SECRET)
                    && !name.contains(&token)
                    && !value.contains(&token)
            }),
        "redirect request headers must not carry credentials"
    );
    drop(destination_world);
    support::stop(&mut service);
}
