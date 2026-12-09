//! The Ansible Galaxy **group** of HSP-376 against the real client
//! (`ansible-galaxy`).
//!
//! A group Galaxy repository is an ordered list of members (a hosted one
//! and a proxy one) behind one server. What the suite here demonstrates:
//!
//! # Precedence (the behavior the group documents)
//!
//! - The members are walked in the order the group's configuration
//!   declares, and that order **is the precedence**. A **collection
//!   version** belongs to the first member that declares it: its
//!   artifact, its digest, its dependencies and its signatures are
//!   served by that member and by no other.
//! - The listing of a collection is the **union** of what the members
//!   declare: a collection of the account and a collection of an
//!   upstream are both in it, and each version is served by its owner.
//! - A member that **fails** stops the resolution: the answer would
//!   otherwise depend on the health of the members, and a resolution
//!   that changes with the health of a member is a resolution that
//!   mixes.
//! - A version that two members declare with a **different identity** --a
//!   different digest or different signatures-- is a collision of
//!   identity and not a version: the group answers **409** instead of
//!   composing one identity out of two.
//! - A collection that a **hosted** repository of the account already
//!   holds is **reserved**: the proxy members contribute nothing for it.
//! - The group never publishes: `collection publish` against it is a
//!   **405**.
//!
//! # What the client itself decides
//!
//! `ansible-galaxy` resolves the collection, reads the dependencies the
//! version document declares and resolves them against the same server:
//! the suite never re-implements the client. The `ansible-galaxy`
//! binary is required in `GALAXY_BIN` (the UAT venv) or in the PATH:
//! without it, the suite **fails** saying it is missing. Each run uses
//! its own collections directory and its own `HOME`: nothing is read or
//! written outside the deployment directory.

mod support;

use std::io::{Read, Write};
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, Mutex};

use sha2::Digest as _;
use support::{Deployment, FIRST_ACCOUNT};

/// The toolchain with the real client.
const THE_TOOLCHAIN: &str = "/var/mnt/DiscoAgentic/venv-hsp367/bin/ansible-galaxy";

/// The real client, without depending on the `PATH`.
///
/// The client is not installed in the `PATH` of the machine: the suite
/// found nothing there and failed with an empty version, which says
/// nothing about the client. The venv of the laboratory carries the
/// pinned 2.19.
fn the_galaxy_binary() -> String {
    if let Ok(path) = std::env::var("GALAXY_BIN") {
        return path;
    }
    if Path::new(THE_TOOLCHAIN).is_file() {
        return THE_TOOLCHAIN.to_string();
    }
    "ansible-galaxy".to_string()
}

/// The real client, or a failure that says which one it looked for.
fn require_galaxy() -> String {
    let binary = the_galaxy_binary();
    assert!(
        Path::new(&binary).is_file(),
        "the galaxy group suite needs the real client (ansible-core 2.19.x) at {binary}: it is not there"
    );
    let version = Command::new(&binary)
        .arg("--version")
        .output()
        .map(|output| String::from_utf8_lossy(&output.stdout).into_owned())
        .unwrap_or_default();
    let line = version.lines().next().unwrap_or_default().to_string();
    assert!(
        line.starts_with("ansible-galaxy [core 2.19"),
        "the galaxy group suite pins the client ansible-core 2.19.x, found: {line}"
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

/// An isolated `ansible-galaxy`: its collections directory and its `HOME`.
struct Client {
    /// The path of the executable.
    binary: String,
    /// The collections directory of this cache.
    collections: PathBuf,
    /// The home of this cache: the client keeps its own cache of what
    /// the servers declared, and a cache that another run warmed would
    /// answer without asking.
    home: PathBuf,
}

impl Client {
    /// A clean cache. The server and the credential go in each command:
    /// the dialect does not keep the remote in a prior configuration.
    fn new(root: &Path, name: &str) -> Self {
        let collections = root.join(format!("collections-{name}"));
        let home = root.join(format!("home-{name}"));
        std::fs::create_dir_all(&collections).expect("the collections directory");
        std::fs::create_dir_all(&home).expect("the home directory");
        Self {
            binary: the_galaxy_binary(),
            collections,
            home,
        }
    }

    /// Runs `ansible-galaxy` with its isolated environment.
    fn run(&self, args: &[&str]) -> Run {
        let output = Command::new(&self.binary)
            .args(args)
            .env("HOME", &self.home)
            .env("ANSIBLE_COLLECTIONS_PATH", &self.collections)
            .env("ANSIBLE_GALAXY_SERVER_VALIDATE_CERTS", "false")
            .output()
            .expect("ansible-galaxy runs");
        let mut text = String::from_utf8_lossy(&output.stdout).into_owned();
        text.push_str(&String::from_utf8_lossy(&output.stderr));
        Run {
            ok: output.status.success(),
            output: text,
        }
    }

    /// `collection build`: the artifact that the client itself produces.
    fn build(&self, source: &Path, dist: &Path, file: &str) -> PathBuf {
        self.run(&[
            "collection",
            "build",
            source.to_str().unwrap(),
            "--output-path",
            dist.to_str().unwrap(),
        ])
        .expect("the build");
        let artifact = dist.join(file);
        assert!(artifact.is_file(), "the build produced the artifact");
        artifact
    }

    /// `collection publish`: the real upload against the galaxy surface.
    fn publish(&self, artifact: &Path, server: &str, token: &str) -> Run {
        self.run(&[
            "collection",
            "publish",
            artifact.to_str().unwrap(),
            "--server",
            server,
            "--api-key",
            token,
        ])
    }

    /// `collection install`: the real resolution against the surface.
    fn install(&self, requirement: &str, server: &str, token: &str) -> Run {
        self.run(&[
            "collection",
            "install",
            requirement,
            "--server",
            server,
            "--api-key",
            token,
            "-p",
            self.collections.to_str().unwrap(),
        ])
    }

    /// `collection verify`: the real comparison of what is installed against the
    /// served artifact.
    fn verify(&self, requirement: &str, server: &str, token: &str) -> Run {
        self.run(&[
            "collection",
            "verify",
            requirement,
            "--server",
            server,
            "--api-key",
            token,
            "-p",
            self.collections.to_str().unwrap(),
        ])
    }

    /// The installed directory of one collection of this client.
    fn installed(&self, namespace: &str, name: &str) -> PathBuf {
        self.collections
            .join("ansible_collections")
            .join(namespace)
            .join(name)
    }
}

/// The source code of a collection that the client builds.
///
/// The dependencies are the ones the `galaxy.yml` declares: the client
/// reads them from the version document of the installed collection and
/// resolves them against the same server.
fn the_collection_source(
    root: &Path,
    namespace: &str,
    name: &str,
    version: &str,
    dependencies: &str,
) -> PathBuf {
    let directory = root.join(format!("collections/{namespace}-{name}"));
    std::fs::create_dir_all(&directory).expect("the source directory");
    let mut galaxy = format!(
        "namespace: {namespace}\nname: {name}\nversion: {version}\nreadme: README.md\nauthors:\n  - hodei\nlicense:\n  - Apache-2.0\n"
    );
    if !dependencies.is_empty() {
        galaxy.push_str("dependencies:\n");
        galaxy.push_str(dependencies);
    }
    std::fs::write(directory.join("galaxy.yml"), galaxy).expect("the galaxy.yml");
    std::fs::write(
        directory.join("README.md"),
        format!("# the {namespace}.{name} collection\n"),
    )
    .expect("the readme");
    directory
}

/// The sha256 of a file, as the protocol verifies it.
fn sha256_of(path: &Path) -> String {
    let bytes = std::fs::read(path).expect("the file");
    format!("{:x}", sha2::Sha256::digest(&bytes))
}

/// The catalog seeder: each suite brings it because the harness restarts
/// the suite binary to seed before starting the service.
#[test]
fn the_catalog_can_be_seeded() {
    support::seed_if_asked();
}

// ---------------------------------------------------------------------------
// The upstream of the lab
// ---------------------------------------------------------------------------

/// A version of a collection, as a Galaxy server of the lab declares it.
struct Version {
    /// The version.
    version: String,
    /// The bytes of the artifact.
    bytes: Vec<u8>,
    /// The sha256 of the artifact.
    digest: String,
    /// The signatures the server declares.
    signatures: Vec<String>,
}

/// How the upstream of the lab declares the count of its listing.
///
/// The dialect knows two conventions and the lab serves both: the count
/// of the **total** of the collection (what a Galaxy server of the
/// collections API v3 declares) and the count of the **window** the page
/// serves (what this release serves). An upstream can also declare no
/// count at all.
#[derive(Clone, Copy, PartialEq)]
enum TheCount {
    /// The count is the total of the collection.
    Total,
    /// The count is the size of the window the page serves.
    Window,
    /// The upstream declares no count.
    None,
}

/// A collection of the lab, as a Galaxy server declares it.
struct Collection {
    /// The namespace.
    namespace: String,
    /// The name.
    name: String,
    /// The versions it holds.
    versions: Vec<Version>,
    /// How the upstream declares the count of the listing.
    count: TheCount,
    /// The count the upstream declares, when it declares one that does
    /// not describe the collection it serves: an upstream that announces
    /// more versions than it holds.
    declared_count: Option<usize>,
    /// The page size the upstream paginates with, when it is not the one
    /// the client asks for.
    page_size: Option<usize>,
    /// The size the upstream names in the page that follows, when it is
    /// not the size of the window it serves: the pagination of the
    /// upstream does not line up with what it serves.
    named_size: Option<usize>,
}

/// The bytes of an artifact that the lab serves, when the test does not
/// need a real collection: the listing of a collection does not read the
/// bytes of its versions, and a test that only reads listings does not
/// need the client that builds a collection.
fn the_artifact_of_the_lab(root: &Path, name: &str) -> PathBuf {
    let path = root.join(name);
    std::fs::write(&path, b"the bytes of a collection of the lab").expect("the artifact");
    path
}

/// The collection of the lab that holds one version of one artifact.
fn the_collection(namespace: &str, name: &str, artifact: &Path) -> Collection {
    let bytes = std::fs::read(artifact).expect("the artifact bytes");
    Collection {
        namespace: namespace.to_string(),
        name: name.to_string(),
        versions: vec![Version {
            version: "1.0.0".to_string(),
            digest: sha256_of(artifact),
            bytes,
            signatures: Vec::new(),
        }],
        count: TheCount::Total,
        declared_count: None,
        page_size: None,
        named_size: None,
    }
}

impl Collection {
    /// Adds a version to the collection, with the bytes of an artifact.
    fn with_version(mut self, version: &str, artifact: &Path) -> Self {
        self.versions.push(Version {
            version: version.to_string(),
            digest: sha256_of(artifact),
            bytes: std::fs::read(artifact).expect("the artifact bytes"),
            signatures: Vec::new(),
        });
        self
    }

    /// Adds the versions the collection holds, with the bytes of the
    /// first one: the listing of a collection does not read the bytes.
    fn with_versions(mut self, count: usize) -> Self {
        let bytes = self.versions[0].bytes.clone();
        let digest = self.versions[0].digest.clone();
        for index in 1..count {
            self.versions.push(Version {
                version: format!("1.{index}.0"),
                bytes: bytes.clone(),
                digest: digest.clone(),
                signatures: Vec::new(),
            });
        }
        self
    }

    /// The upstream declares the count as the size of the window it
    /// serves, and not as the total of the collection.
    fn with_window_count(mut self) -> Self {
        self.count = TheCount::Window;
        self
    }

    /// The upstream declares no count at all.
    fn without_count(mut self) -> Self {
        self.count = TheCount::None;
        self
    }

    /// The upstream paginates with a page size of its own, and not with
    /// the one the client asks for.
    fn with_page_size(mut self, size: usize) -> Self {
        self.page_size = Some(size);
        self
    }

    /// The upstream names the page that follows with a size of its own,
    /// and serves the window the client asks for: its pagination does
    /// not line up with what it serves.
    fn with_named_page_size(mut self, size: usize) -> Self {
        self.named_size = Some(size);
        self
    }
}

/// The collection of the lab whose listing is longer than what it
/// serves: the server declares two hundred and fifty versions and serves
/// one in every page.
fn the_long_collection(namespace: &str, name: &str, artifact: &Path) -> Collection {
    let mut collection = the_collection(namespace, name, artifact);
    collection.declared_count = Some(250);
    collection
}

/// The collection of the lab whose declared count does not square with
/// the versions it serves: the server says three and serves two.
///
/// A count that does not square with the entries is not the description
/// of the listing that was served: the listing that the group reads is
/// not the listing the upstream announces.
fn the_incoherent_collection(namespace: &str, name: &str, artifact: &Path) -> Collection {
    let mut collection = the_collection(namespace, name, artifact).with_version("2.0.0", artifact);
    collection.declared_count = Some(3);
    collection
}

/// The collection of the lab that serves an empty page while it says that
/// there are more versions: the server announces three and serves none.
fn the_empty_collection(namespace: &str, name: &str, count: usize) -> Collection {
    Collection {
        namespace: namespace.to_string(),
        name: name.to_string(),
        versions: Vec::new(),
        count: TheCount::Total,
        declared_count: Some(count),
        page_size: None,
        named_size: None,
    }
}

/// The collection of the lab that holds many versions, so that its
/// listing is more than one page.
fn the_paged_collection(
    namespace: &str,
    name: &str,
    artifact: &Path,
    versions: usize,
) -> Collection {
    the_collection(namespace, name, artifact).with_versions(versions)
}

/// The collection of the lab whose listing says nothing about how many
/// versions there are: the server declares no count and names no page
/// after the one it serves.
fn the_silent_collection(
    namespace: &str,
    name: &str,
    artifact: &Path,
    versions: usize,
) -> Collection {
    the_collection(namespace, name, artifact)
        .with_versions(versions)
        .without_count()
}

/// The collection of the lab that holds one version with a signature.
fn the_signed_collection(
    namespace: &str,
    name: &str,
    artifact: &Path,
    signature: &str,
) -> Collection {
    let mut collection = the_collection(namespace, name, artifact);
    collection.versions[0].signatures = vec![signature.to_string()];
    collection
}

/// A Galaxy server of the lab: it speaks the collections API v3.
///
/// It can be turned off and it can refuse: an upstream that does not
/// answer is an upstream that is gone, and an upstream that refuses is
/// an upstream that says no.
struct Upstream {
    /// The port it listens on.
    port: u16,
    /// Whether it still answers.
    alive: Arc<Mutex<bool>>,
    /// Whether it refuses what it is asked.
    refusing: Arc<Mutex<bool>>,
}

impl Upstream {
    /// Starts the server with the collections it holds.
    fn start(collections: Vec<Collection>) -> Self {
        let alive = Arc::new(Mutex::new(true));
        let refusing = Arc::new(Mutex::new(false));
        let is_alive = Arc::clone(&alive);
        let is_refusing = Arc::clone(&refusing);
        let base = Arc::new(Mutex::new(String::new()));
        let the_base = Arc::clone(&base);
        let port = start_server(move |request| {
            let (method, target) = request.split_once(' ').unwrap_or(("", ""));
            if !*is_alive.lock().expect("the alive flag") {
                return b"HTTP/1.1 503 Service Unavailable\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".to_vec();
            }
            if *is_refusing.lock().expect("the refusing flag") {
                return b"HTTP/1.1 403 Forbidden\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                    .to_vec();
            }
            let base = the_base.lock().expect("the base").clone();
            the_answer(method, target, &base, &collections)
        });
        *base.lock().expect("the base") = format!("http://127.0.0.1:{port}");
        Upstream {
            port,
            alive,
            refusing,
        }
    }

    /// The upstream is gone: it does not answer any more.
    fn kill(&self) {
        *self.alive.lock().expect("the alive flag") = false;
    }

    /// The upstream refuses what it is asked.
    fn refuse(&self) {
        *self.refusing.lock().expect("the refusing flag") = true;
    }
}

/// A server of the lab that answers with the given handler.
fn start_server(handler: impl Fn(&str) -> Vec<u8> + Send + Sync + 'static) -> u16 {
    let listener = TcpListener::bind(("127.0.0.1", 0)).expect("the server binds");
    let port = listener.local_addr().expect("the address").port();
    let handler = Arc::new(handler);
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { continue };
            let handler = Arc::clone(&handler);
            std::thread::spawn(move || {
                let mut buffer = [0u8; 8192];
                let mut read = Vec::new();
                loop {
                    match stream.read(&mut buffer) {
                        Ok(0) => break,
                        Ok(n) => {
                            read.extend_from_slice(&buffer[..n]);
                            if read.windows(4).any(|window| window == b"\r\n\r\n") {
                                break;
                            }
                        }
                        Err(_) => return,
                    }
                }
                let request = String::from_utf8_lossy(&read).into_owned();
                let Some((line, _rest)) = request.split_once("\r\n") else {
                    return;
                };
                let mut parts = line.split_whitespace();
                let method = parts.next().unwrap_or_default().to_string();
                let target = parts.next().unwrap_or_default().to_string();
                let answer = handler(&format!("{method} {target}"));
                let _ = stream.write_all(&answer);
                let _ = stream.flush();
            });
        }
    });
    port
}

/// A JSON answer of the lab.
fn json_answer(status: u16, document: &serde_json::Value) -> Vec<u8> {
    let body = document.to_string();
    let mut answer = format!(
        "HTTP/1.1 {status} OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    )
    .into_bytes();
    answer.extend_from_slice(body.as_bytes());
    answer
}

/// The bytes of an artifact answer of the lab.
fn bytes_answer(status: u16, bytes: &[u8]) -> Vec<u8> {
    let mut answer = format!(
        "HTTP/1.1 {status} OK\r\nContent-Type: application/octet-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        bytes.len()
    )
    .into_bytes();
    answer.extend_from_slice(bytes);
    answer
}

/// The answer of the lab to what the client asked.
fn the_answer(method: &str, target: &str, base: &str, collections: &[Collection]) -> Vec<u8> {
    // The path of the dialect ends with a slash, and the segments of the
    // grammar do not carry it. The query says the page that is asked for.
    let (path, query) = target.split_once('?').unwrap_or((target, ""));
    let segments: Vec<&str> = path.trim_matches('/').split('/').collect();
    let not_found =
        || b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".to_vec();
    match (method, segments.as_slice()) {
        ("GET", ["api"]) => json_answer(
            200,
            &serde_json::json!({ "available_versions": { "v3": "v3/" } }),
        ),
        ("GET", ["api", "v3", "collections", namespace, name]) => {
            let Some(collection) = the_one(collections, namespace, name) else {
                return not_found();
            };
            json_answer(
                200,
                &serde_json::json!({
                    "href": format!("{base}/api/v3/collections/{namespace}/{name}/"),
                    "namespace": { "name": collection.namespace },
                    "name": collection.name,
                    "created_at": "2024-01-01T00:00:00Z",
                    "updated_at": "2024-01-02T00:00:00Z",
                }),
            )
        }
        ("GET", ["api", "v3", "collections", namespace, name, "versions"]) => {
            let Some(collection) = the_one(collections, namespace, name) else {
                return not_found();
            };
            // The upstream serves **the window it is asked for**: the page
            // it names is the page it serves, and its pagination says
            // which pages are left.
            let (limit, offset) = the_page_of(query);
            let size = collection.page_size.unwrap_or(limit);
            let total = collection.versions.len();
            let start = offset.min(total);
            let end = (offset + size).min(total);
            let data: Vec<serde_json::Value> = collection.versions[start..end]
                .iter()
                .map(|version| {
                    serde_json::json!({
                        "href": format!(
                            "{base}/api/v3/collections/{namespace}/{name}/versions/{}/",
                            version.version
                        ),
                        "version": version.version,
                        "created_at": "2024-01-02T00:00:00Z",
                    })
                })
                .collect();
            let count = match collection.count {
                TheCount::Total => Some(collection.declared_count.unwrap_or(total)),
                TheCount::Window => Some(collection.declared_count.unwrap_or(data.len())),
                TheCount::None => None,
            };
            let mut meta = serde_json::Map::new();
            if let Some(count) = count {
                meta.insert("count".to_string(), serde_json::Value::from(count));
            }
            let next = if end < total {
                // The page that follows is the one the upstream names:
                // with a size of its own when it has one.
                let named = collection.named_size.unwrap_or(size);
                serde_json::Value::from(format!("?limit={named}&offset={}", offset + named))
            } else {
                serde_json::Value::Null
            };
            json_answer(
                200,
                &serde_json::json!({
                    "meta": serde_json::Value::Object(meta),
                    "links": { "next": next },
                    "data": data,
                }),
            )
        }
        (
            "GET",
            [
                "api",
                "v3",
                "collections",
                namespace,
                name,
                "versions",
                version,
            ],
        ) => {
            let Some(collection) = the_one(collections, namespace, name) else {
                return not_found();
            };
            let Some(version) = collection
                .versions
                .iter()
                .find(|held| held.version == *version)
            else {
                return not_found();
            };
            json_answer(
                200,
                &serde_json::json!({
                    "href": format!(
                        "{base}/api/v3/collections/{namespace}/{name}/versions/{}/",
                        version.version
                    ),
                    "namespace": { "name": collection.namespace },
                    "collection": { "name": collection.name },
                    "version": version.version,
                    "download_url": format!(
                        "{base}/api/v3/artifacts/collections/{namespace}/{name}/{}/",
                        version.version
                    ),
                    "artifact": {
                        "filename": format!("{namespace}-{name}-{}.tar.gz", version.version),
                        "sha256": version.digest,
                        "size": version.bytes.len(),
                    },
                    "metadata": { "dependencies": {}, "tags": [] },
                    "signatures": version
                        .signatures
                        .iter()
                        .map(|signature| {
                            serde_json::json!({
                                "signature": signature,
                                "signing_key": "the-key-of-the-lab",
                            })
                        })
                        .collect::<Vec<serde_json::Value>>(),
                }),
            )
        }
        (
            "GET",
            [
                "api",
                "v3",
                "artifacts",
                "collections",
                namespace,
                name,
                version,
            ],
        ) => {
            let Some(collection) = the_one(collections, namespace, name) else {
                return not_found();
            };
            let Some(version) = collection
                .versions
                .iter()
                .find(|held| held.version == *version)
            else {
                return not_found();
            };
            bytes_answer(200, &version.bytes)
        }
        _ => not_found(),
    }
}

/// The page the client asks for, as the upstream reads it.
///
/// The size of the page is the one of the client, and the offset is
/// where the page starts: the upstream serves that window and not
/// another one.
fn the_page_of(query: &str) -> (usize, usize) {
    let mut limit = 100usize;
    let mut offset = 0usize;
    for pair in query.split('&') {
        let Some((name, value)) = pair.split_once('=') else {
            continue;
        };
        let Ok(number) = value.parse::<usize>() else {
            continue;
        };
        match name {
            "limit" => limit = number.clamp(1, 100),
            "offset" => offset = number,
            _ => {}
        }
    }
    (limit, offset)
}

/// The collection of the lab with that namespace and name.
fn the_one<'a>(
    collections: &'a [Collection],
    namespace: &str,
    name: &str,
) -> Option<&'a Collection> {
    collections
        .iter()
        .find(|collection| collection.namespace == namespace && collection.name == name)
}

/// The proxy configuration of a member of the group.
fn a_proxy(port: u16) -> serde_json::Value {
    serde_json::json!({
        "upstream": {
            "id": "lab",
            "url": format!("http://127.0.0.1:{port}/"),
            "scopes": ["/"],
            "max_bytes": 10_485_760,
            "redirects": { "max": 3, "cross_origin": true },
        },
        "cache": { "ttl": { "metadata_secs": 300 }, "negative_secs": 0 },
    })
}

/// Whether the principal may reach the upstream of this port.
fn allowed_hosts(port: u16) -> String {
    format!("127.0.0.1:{port};private;http")
}

// ---------------------------------------------------------------------------
// The wire of the surface
// ---------------------------------------------------------------------------

/// The answer of the surface to a raw request.
struct Answer {
    /// The status code.
    status: u16,
    /// The headers, with their names in lower case.
    headers: Vec<(String, String)>,
    /// The body.
    body: String,
}

impl Answer {
    /// The value of a header, if the answer carries it.
    fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(header, _)| header == name)
            .map(|(_, value)| value.as_str())
    }
}

/// The document of a listing, as the group serves it.
fn page_document(answer: &Answer) -> serde_json::Value {
    serde_json::from_str(&answer.body).expect("the listing is a document")
}

/// The versions of a listing, with their date, in the order the listing
/// declares them.
///
/// The entries of a listing carry the version and its date and nothing
/// else, and the order of the listing is part of what it says.
fn the_entries_of(answer: &Answer) -> Vec<(String, String)> {
    page_document(answer)["data"]
        .as_array()
        .expect("the entries of the listing")
        .iter()
        .map(|entry| {
            (
                entry["version"].as_str().expect("the version").to_string(),
                entry["created_at"].as_str().expect("the date").to_string(),
            )
        })
        .collect()
}

/// A raw request against the galaxy surface.
///
/// The dialect authenticates with `Authorization: Token`, and what the
/// refusals are about is the status: the header
/// `x-hodei-resolved-from` is what says which member answered.
fn request(port: u16, method: &str, path: &str, token: &str) -> Answer {
    let mut stream = std::net::TcpStream::connect(("127.0.0.1", port)).expect("the socket");
    let head = format!(
        "{method} {path} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nAuthorization: Token {token}\r\nConnection: close\r\n\r\n"
    );
    stream.write_all(head.as_bytes()).expect("the request");
    let mut raw = Vec::new();
    stream.read_to_end(&mut raw).expect("the answer");
    let text = String::from_utf8_lossy(&raw).into_owned();
    let (head, body) = text.split_once("\r\n\r\n").unwrap_or((text.as_str(), ""));
    let mut lines = head.lines();
    let status = lines
        .next()
        .and_then(|line| line.split(' ').nth(1))
        .and_then(|code| code.parse().ok())
        .expect("the status line");
    let headers: Vec<(String, String)> = lines
        .filter_map(|line| {
            line.split_once(':')
                .map(|(name, value)| (name.trim().to_lowercase(), value.trim().to_string()))
        })
        .collect();
    let chunked = headers
        .iter()
        .any(|(name, value)| name == "transfer-encoding" && value.contains("chunked"));
    Answer {
        status,
        headers,
        body: if chunked {
            the_chunks(body)
        } else {
            body.to_string()
        },
    }
}

/// The body of a chunked answer, as the bytes it carries.
fn the_chunks(body: &str) -> String {
    let mut out = String::new();
    let mut rest = body;
    while let Some((size, tail)) = rest.split_once("\r\n") {
        let Ok(size) = usize::from_str_radix(size.trim(), 16) else {
            break;
        };
        if size == 0 || tail.len() < size {
            break;
        }
        out.push_str(&tail[..size]);
        rest = tail[size..].trim_start_matches("\r\n");
    }
    out
}

// ---------------------------------------------------------------------------
// AC#1: the real client installs its own collection and a dependency of
// it through one server
// ---------------------------------------------------------------------------

#[test]
fn the_galaxy_client_installs_an_own_collection_and_a_dependency_through_the_group() {
    require_galaxy();
    let deployment = Deployment::new();
    let root = deployment.directory.path().to_path_buf();
    let token = support::token(FIRST_ACCOUNT, "alice");

    // The two collections are the ones the client itself builds: the own
    // one, which declares a dependency, and the dependency.
    let author = Client::new(&root, "author");
    let own = author.build(
        &the_collection_source(
            &root,
            "hodei",
            "own",
            "1.0.0",
            "  external.dep: \"1.0.0\"\n",
        ),
        &root.join("dist"),
        "hodei-own-1.0.0.tar.gz",
    );
    let dependency = author.build(
        &the_collection_source(&root, "external", "dep", "1.0.0", ""),
        &root.join("dist"),
        "external-dep-1.0.0.tar.gz",
    );

    // The upstream of the lab holds the dependency: it is the member that
    // answers for it. It also declares the **own** collection with other
    // bytes: the collection that the account publishes is reserved, and
    // the proxy member does not answer for it.
    let upstream = Upstream::start(vec![
        // The dependency has two versions, so that the listing of the
        // group has a page after the first one.
        the_collection("external", "dep", &dependency).with_version("1.1.0", &dependency),
        the_collection("hodei", "own", &dependency),
    ]);

    deployment.seed_repositories(&[
        serde_json::json!({ "key": "galaxy-owned", "format": "galaxy" }),
        serde_json::json!({
            "key": "galaxy-upstream",
            "format": "galaxy",
            "proxy": a_proxy(upstream.port),
        }),
    ]);
    deployment.seed_groups_raw(&[serde_json::json!({
        "key": "galaxy-all",
        "members": ["galaxy-owned", "galaxy-upstream"],
        "format": "galaxy",
    })]);

    let allowed = allowed_hosts(upstream.port);
    let mut service = deployment.start(&[("HODEI_PROXY__ALLOWED_HOSTS", allowed.as_str())]);
    let port = service.port;

    // The own collection is published to the **hosted member**: the group
    // is never a publish surface.
    let hosted = format!("http://127.0.0.1:{port}/galaxy/galaxy-owned");
    author
        .publish(&own, &hosted, &token)
        .expect("the publish to the hosted member");

    // The client installs the own collection through the group, and the
    // dependency it declares is resolved against the same server: the
    // group, whose proxy member holds it.
    let server = format!("http://127.0.0.1:{port}/galaxy/galaxy-all");
    let consumer = Client::new(&root, "consumer");
    consumer
        .install("hodei.own:1.0.0", &server, &token)
        .expect("the install through the group");
    assert!(
        consumer
            .installed("hodei", "own")
            .join("MANIFEST.json")
            .is_file(),
        "the own collection is installed: {}",
        consumer.installed("hodei", "own").display()
    );
    assert!(
        consumer
            .installed("external", "dep")
            .join("MANIFEST.json")
            .is_file(),
        "the dependency of the own collection is installed: {}",
        consumer.installed("external", "dep").display()
    );

    // The verify compares what is installed with what the surface
    // serves: the bytes are the ones the client downloaded.
    let verified = consumer.verify("hodei.own:1.0.0", &server, &token);
    assert!(
        verified.ok && verified.output.contains("Successfully verified"),
        "the verify of the install through the group passes: {}",
        verified.output
    );

    // The provenance of each version: the own collection is answered by
    // the hosted member and the dependency by the proxy member, and each
    // version comes from one member and from no other.
    let own_version = request(
        port,
        "GET",
        "/galaxy/galaxy-all/api/v3/collections/hodei/own/versions/1.0.0/",
        &token,
    );
    assert_eq!(
        own_version.status, 200,
        "the own version is served by the group: {}",
        own_version.body
    );
    assert_eq!(
        own_version.header("x-hodei-resolved-from"),
        Some("galaxy-owned"),
        "the own version comes from the hosted member"
    );
    let own_digest = sha256_of(&own);
    assert!(
        own_version.body.contains(&own_digest),
        "the own version declares the digest of the published artifact: {}",
        own_version.body
    );
    // The upstream declares the own collection with other bytes: the
    // collection that the account publishes is **reserved**, and the proxy
    // member does not answer for it. Without the reservation the two
    // members would declare the same version with different identities,
    // and the answer would be a 409 instead of the version of the
    // account.
    assert!(
        !own_version.body.contains(&sha256_of(&dependency)),
        "the own version is not the one the upstream declares: {}",
        own_version.body
    );

    let dependency_version = request(
        port,
        "GET",
        "/galaxy/galaxy-all/api/v3/collections/external/dep/versions/1.0.0/",
        &token,
    );
    assert_eq!(
        dependency_version.status, 200,
        "the dependency is served by the group: {}",
        dependency_version.body
    );
    assert_eq!(
        dependency_version.header("x-hodei-resolved-from"),
        Some("galaxy-upstream"),
        "the dependency comes from the proxy member"
    );
    let dependency_digest = sha256_of(&dependency);
    assert!(
        dependency_version.body.contains(&dependency_digest),
        "the dependency declares the digest of the upstream artifact: {}",
        dependency_version.body
    );

    // The listing of the dependency is the listing of the group and not
    // the one of a member: its links are the group's, so that the client
    // stays here.
    let listing = request(
        port,
        "GET",
        "/galaxy/galaxy-all/api/v3/collections/external/dep/versions/",
        &token,
    );
    assert_eq!(
        listing.status, 200,
        "the listing is served: {}",
        listing.body
    );
    // The entries of a listing carry the version and its date, and the
    // order of the listing is part of what it says: the newest first.
    assert_eq!(
        the_entries_of(&listing),
        vec![
            ("1.1.0".to_string(), "2024-01-02T00:00:00Z".to_string()),
            ("1.0.0".to_string(), "2024-01-02T00:00:00Z".to_string()),
        ],
        "the listing holds the versions of the proxy member, newest first: {}",
        listing.body
    );
    let document = page_document(&listing);
    let href = document["data"][0]["href"]
        .as_str()
        .expect("the href of the entry");
    assert!(
        href.starts_with("/galaxy/galaxy-all/api/v3/collections/external/dep/versions/"),
        "the href of the listing is the group's: {href}"
    );
    assert_eq!(
        document["links"]["first"]
            .as_str()
            .expect("the first link of the listing"),
        "/galaxy/galaxy-all/api/v3/collections/external/dep/versions/?limit=100&offset=0",
        "the pagination of the listing is the group's"
    );
    // A page of one version leaves a page after it: the link that follows
    // is the group's too, and the client follows it here.
    let page = request(
        port,
        "GET",
        "/galaxy/galaxy-all/api/v3/collections/external/dep/versions/?limit=1&offset=0",
        &token,
    );
    assert_eq!(page.status, 200, "the page is served: {}", page.body);
    let page: serde_json::Value = serde_json::from_str(&page.body).expect("the page is a document");
    assert_eq!(
        page["links"]["next"]
            .as_str()
            .expect("the next link of the page"),
        "/galaxy/galaxy-all/api/v3/collections/external/dep/versions/?limit=1&offset=1",
        "the link that follows is the group's, and not the upstream's"
    );

    support::stop(&mut service);
    println!("HSP-376 the own collection and its dependency came from two members");
}

// ---------------------------------------------------------------------------
// AC#2: the collisions, the failures and the refusal to publish
// ---------------------------------------------------------------------------

#[test]
fn the_group_refuses_a_collision_and_does_not_fall_back_to_another_member() {
    require_galaxy();
    let deployment = Deployment::new();
    let root = deployment.directory.path().to_path_buf();
    let token = support::token(FIRST_ACCOUNT, "alice");

    // The artifacts the lab serves: the same collection with other bytes
    // is a collision of digest, and the same bytes with other signatures
    // is a collision of signature.
    let author = Client::new(&root, "author");
    let one = author.build(
        &the_collection_source(&root, "collide", "demo", "1.0.0", ""),
        &root.join("dist"),
        "collide-demo-1.0.0.tar.gz",
    );
    let other = author.build(
        &the_collection_source(&root, "collide", "other", "1.0.0", ""),
        &root.join("dist"),
        "collide-other-1.0.0.tar.gz",
    );

    // The first upstream holds the collection with the bytes of one
    // artifact; the second holds it with the bytes of another one. Both
    // hold the collection with the **same** identity: that one is not a
    // collision, and it belongs to the first member.
    let first = Upstream::start(vec![
        the_collection("collide", "demo", &one),
        the_collection("signed", "demo", &one),
        the_signed_collection("identical", "demo", &one, "a-signature-of-the-lab"),
    ]);
    let second = Upstream::start(vec![
        the_collection("collide", "demo", &other),
        the_signed_collection("signed", "demo", &one, "a-signature-of-the-lab"),
        the_signed_collection("identical", "demo", &one, "a-signature-of-the-lab"),
        // The collections of the members that fail and of the one that
        // refuses: the second member holds them too, so a group that
        // walked past the member that fails would answer with the bytes
        // of this one.
        the_collection("gone", "demo", &other),
        the_collection("denied", "demo", &other),
    ]);
    // The third one holds a collection that the second one holds too: it
    // is the member that fails, and the group must not answer with the
    // bytes of the other one.
    let failing = Upstream::start(vec![the_collection("gone", "demo", &one)]);
    // The fourth one refuses what it is asked.
    let refusing = Upstream::start(vec![the_collection("denied", "demo", &one)]);

    deployment.seed_repositories(&[
        serde_json::json!({
            "key": "galaxy-first",
            "format": "galaxy",
            "proxy": a_proxy(first.port),
        }),
        serde_json::json!({
            "key": "galaxy-second",
            "format": "galaxy",
            "proxy": a_proxy(second.port),
        }),
        serde_json::json!({
            "key": "galaxy-failing",
            "format": "galaxy",
            "proxy": a_proxy(failing.port),
        }),
        serde_json::json!({
            "key": "galaxy-refusing",
            "format": "galaxy",
            "proxy": a_proxy(refusing.port),
        }),
    ]);
    deployment.seed_groups_raw(&[serde_json::json!({
        "key": "galaxy-all",
        "members": [
            "galaxy-first",
            "galaxy-second",
            "galaxy-failing",
            "galaxy-refusing",
        ],
        "format": "galaxy",
    })]);

    let allowed = [
        allowed_hosts(first.port),
        allowed_hosts(second.port),
        allowed_hosts(failing.port),
        allowed_hosts(refusing.port),
    ]
    .join(",");
    let mut service = deployment.start(&[("HODEI_PROXY__ALLOWED_HOSTS", allowed.as_str())]);
    let port = service.port;

    // A version that two members declare with different bytes is a
    // collision of identity and not a version: the group refuses it
    // instead of composing one identity out of two.
    let collision = request(
        port,
        "GET",
        "/galaxy/galaxy-all/api/v3/collections/collide/demo/versions/1.0.0/",
        &token,
    );
    assert_eq!(
        collision.status, 409,
        "the group refuses a version that two members declare with different bytes: {}",
        collision.body
    );
    // The refusal names the two members whose declarations do not agree:
    // the answer says which members collide.
    assert!(
        collision.body.contains("galaxy-first") && collision.body.contains("galaxy-second"),
        "the refusal names the members that collide: {}",
        collision.body
    );

    // The signatures are part of the identity of a version: two members
    // that declare the same bytes with other signatures do not declare
    // the same version.
    let signatures = request(
        port,
        "GET",
        "/galaxy/galaxy-all/api/v3/collections/signed/demo/versions/1.0.0/",
        &token,
    );
    assert_eq!(
        signatures.status, 409,
        "the group refuses a version that two members declare with different signatures: {}",
        signatures.body
    );

    // The listing of a collection that two members declare with different
    // identities is **not** where the collision is refused: the entries
    // of a listing carry the version and its date only, and there is no
    // identity to contrast. The collision is refused where the identity
    // matters: in the version document and in the artifact.
    let listing = request(
        port,
        "GET",
        "/galaxy/galaxy-all/api/v3/collections/collide/demo/versions/",
        &token,
    );
    assert_eq!(
        listing.status, 200,
        "the listing of a collection with a collision is served: {}",
        listing.body
    );
    let document: serde_json::Value =
        serde_json::from_str(&listing.body).expect("the listing is a document");
    let entries = document["data"]
        .as_array()
        .expect("the entries of the listing")
        .len();
    assert_eq!(
        entries, 1,
        "the version is declared once, by the member that owns it: {}",
        listing.body
    );

    // Two members that declare the same version with the **same**
    // identity are not a collision: the version belongs to the first
    // member of the precedence, and it appears once in the listing.
    let identical = request(
        port,
        "GET",
        "/galaxy/galaxy-all/api/v3/collections/identical/demo/versions/1.0.0/",
        &token,
    );
    assert_eq!(
        identical.status, 200,
        "two members that declare the same identity are the same version: {}",
        identical.body
    );
    assert_eq!(
        identical.header("x-hodei-resolved-from"),
        Some("galaxy-first"),
        "the version belongs to the first member of the precedence"
    );
    let identical_listing = request(
        port,
        "GET",
        "/galaxy/galaxy-all/api/v3/collections/identical/demo/versions/",
        &token,
    );
    assert_eq!(
        identical_listing.status, 200,
        "the listing is served: {}",
        identical_listing.body
    );
    let document: serde_json::Value =
        serde_json::from_str(&identical_listing.body).expect("the listing is a document");
    let entries = document["data"]
        .as_array()
        .expect("the entries of the listing")
        .len();
    assert_eq!(
        entries, 1,
        "the version that two members declare with the same identity is listed once: {}",
        identical_listing.body
    );

    // A member that refuses stops the resolution too: a refusal is not
    // a miss, and the group does not walk past it. The member that
    // refuses is asked **while every member is alive**, and the second
    // member declares the same collection: if the refusal were a miss,
    // the answer would be the version of that member and not a 502.
    refusing.refuse();
    let denial = request(
        port,
        "GET",
        "/galaxy/galaxy-all/api/v3/collections/denied/demo/versions/1.0.0/",
        &token,
    );
    assert_eq!(
        denial.status, 502,
        "the group answers the refusal of a member instead of falling back: {}",
        denial.body
    );
    // The two failures are not the same failure: the answer says whether
    // the upstream refused the request or did not deliver it.
    assert!(
        denial.body.contains("the upstream refused the request"),
        "the answer says that the upstream refused the request: {}",
        denial.body
    );

    // A member that fails stops the resolution: the answer would
    // otherwise depend on the health of the members. The second member
    // declares the same collection, so a fallback would answer with its
    // version and not with the failure of the member that is gone.
    failing.kill();
    let failure = request(
        port,
        "GET",
        "/galaxy/galaxy-all/api/v3/collections/gone/demo/versions/1.0.0/",
        &token,
    );
    assert_eq!(
        failure.status, 502,
        "the group answers the failure of a member instead of falling back: {}",
        failure.body
    );
    assert!(
        failure.body.contains("the upstream did not deliver"),
        "the answer says that the upstream did not deliver: {}",
        failure.body
    );

    // The group does not publish: the client cannot upload into it, and
    // the surface says why with its status.
    let server = format!("http://127.0.0.1:{port}/galaxy/galaxy-all");
    let published = request(
        port,
        "POST",
        "/galaxy/galaxy-all/api/v3/artifacts/collections/",
        &token,
    );
    assert_eq!(
        published.status, 405,
        "a galaxy group does not publish collections: {}",
        published.body
    );
    let published = author.publish(&one, &server, &token);
    assert!(
        !published.ok,
        "a galaxy group does not publish collections: {}",
        published.output
    );

    support::stop(&mut service);
    println!("HSP-376 the collisions are refused and no member falls back");
}

// ---------------------------------------------------------------------------
// AC#2: a listing that cannot be read whole is not served
// ---------------------------------------------------------------------------

/// The listing of a member is read whole, and a listing that the group
/// cannot read whole is not served: the client would resolve against a
/// set of versions that is not the upstream's, and the resolution would
/// depend on how far the reading got.
///
/// The case drives the wire of the dialect and does not need the client.
#[test]
fn the_group_refuses_a_listing_that_it_cannot_read_whole() {
    let deployment = Deployment::new();
    let root = deployment.directory.path().to_path_buf();
    let token = support::token(FIRST_ACCOUNT, "alice");

    let artifact = the_artifact_of_the_lab(&root, "long-demo.tar.gz");

    // The upstream declares two hundred and fifty versions and serves
    // one in every page: the listing is longer than what the group
    // reads.
    let upstream = Upstream::start(vec![the_long_collection("long", "demo", &artifact)]);
    deployment.seed_repositories(&[serde_json::json!({
        "key": "galaxy-upstream",
        "format": "galaxy",
        "proxy": a_proxy(upstream.port),
    })]);
    deployment.seed_groups_raw(&[serde_json::json!({
        "key": "galaxy-all",
        "members": ["galaxy-upstream"],
        "format": "galaxy",
    })]);

    let allowed = allowed_hosts(upstream.port);
    let mut service = deployment.start(&[("HODEI_PROXY__ALLOWED_HOSTS", allowed.as_str())]);
    let port = service.port;

    let listing = request(
        port,
        "GET",
        "/galaxy/galaxy-all/api/v3/collections/long/demo/versions/",
        &token,
    );
    assert_eq!(
        listing.status, 502,
        "the group does not serve a listing that it cannot read whole: {}",
        listing.body
    );

    support::stop(&mut service);
    println!("HSP-376 the listing that cannot be read whole is not served");
}

// ---------------------------------------------------------------------------
// AC#2: a listing whose declared count does not square with what it serves
// ---------------------------------------------------------------------------

/// The count the upstream declares and the entries its pages carry have to
/// be the same listing.
///
/// The group reads the listing of a member whole, and what it reads is
/// contrasted with what the upstream announces: an upstream that
/// announces **more** versions than it serves describes a listing that
/// this group did not read whole, and a listing that the group cannot
/// read whole is not served.
///
/// The case drives the wire of the dialect and does not need the client.
#[test]
fn the_group_refuses_a_listing_whose_count_does_not_square_with_what_it_serves() {
    let deployment = Deployment::new();
    let root = deployment.directory.path().to_path_buf();
    let token = support::token(FIRST_ACCOUNT, "alice");

    let artifact = the_artifact_of_the_lab(&root, "incoherent-demo.tar.gz");

    // The upstream declares three versions and serves two, and the other
    // collection announces three versions and serves an empty page.
    let upstream = Upstream::start(vec![
        the_incoherent_collection("incoherent", "demo", &artifact),
        the_empty_collection("empty", "demo", 3),
    ]);
    deployment.seed_repositories(&[serde_json::json!({
        "key": "galaxy-upstream",
        "format": "galaxy",
        "proxy": a_proxy(upstream.port),
    })]);
    deployment.seed_groups_raw(&[serde_json::json!({
        "key": "galaxy-all",
        "members": ["galaxy-upstream"],
        "format": "galaxy",
    })]);

    let allowed = allowed_hosts(upstream.port);
    let mut service = deployment.start(&[("HODEI_PROXY__ALLOWED_HOSTS", allowed.as_str())]);
    let port = service.port;

    // The count the upstream announces is three and the entries it
    // serves are two: the group does not serve a listing that is not the
    // one the upstream announces.
    let incoherent = request(
        port,
        "GET",
        "/galaxy/galaxy-all/api/v3/collections/incoherent/demo/versions/",
        &token,
    );
    assert_eq!(
        incoherent.status, 502,
        "the group does not serve a listing whose count does not square with what the upstream serves: {}",
        incoherent.body
    );
    assert!(
        incoherent.body.contains("cannot read whole"),
        "the answer says that the listing could not be read whole: {}",
        incoherent.body
    );

    // The upstream announces more versions and serves an empty page: the
    // listing cannot be read whole either.
    let empty = request(
        port,
        "GET",
        "/galaxy/galaxy-all/api/v3/collections/empty/demo/versions/",
        &token,
    );
    assert_eq!(
        empty.status, 502,
        "the group does not serve a listing the upstream cuts with an empty page: {}",
        empty.body
    );

    support::stop(&mut service);
    println!("HSP-376 the listing whose count does not square is not served");
}

// ---------------------------------------------------------------------------
// AC#2: the count of the upstream means two things, and the listing is
// served under both
// ---------------------------------------------------------------------------

/// The count that an upstream declares means two things in the dialect:
/// the **total** of the collection (what a Galaxy server of the
/// collections API v3 declares) and the **size of the window** the page
/// serves (what this release serves).
///
/// The group reads the listing of a member whole under both
/// conventions, and it refuses it only when the upstream announces
/// **more** versions than the group read: a count that is smaller than
/// what was read is the window of a page and not a contradiction.
#[test]
fn the_group_serves_a_listing_of_several_pages_under_both_count_conventions() {
    let deployment = Deployment::new();
    let root = deployment.directory.path().to_path_buf();
    let token = support::token(FIRST_ACCOUNT, "alice");

    let artifact = the_artifact_of_the_lab(&root, "paged-demo.tar.gz");

    // The upstream holds a hundred and fifty versions, and the listing is
    // two pages with the size the group asks for. One collection declares
    // the total of the collection and the other the size of the window
    // it serves: the two conventions of the count.
    let upstream = Upstream::start(vec![
        the_paged_collection("total", "demo", &artifact, 150),
        the_paged_collection("window", "demo", &artifact, 150).with_window_count(),
    ]);
    deployment.seed_repositories(&[serde_json::json!({
        "key": "galaxy-upstream",
        "format": "galaxy",
        "proxy": a_proxy(upstream.port),
    })]);
    deployment.seed_groups_raw(&[serde_json::json!({
        "key": "galaxy-all",
        "members": ["galaxy-upstream"],
        "format": "galaxy",
    })]);

    let allowed = allowed_hosts(upstream.port);
    let mut service = deployment.start(&[("HODEI_PROXY__ALLOWED_HOSTS", allowed.as_str())]);
    let port = service.port;

    for namespace in ["total", "window"] {
        // The first page of the listing: the group serves the window it
        // composes, and the link that follows is the group's.
        let page = request(
            port,
            "GET",
            &format!("/galaxy/galaxy-all/api/v3/collections/{namespace}/demo/versions/"),
            &token,
        );
        assert_eq!(
            page.status, 200,
            "the listing of {namespace} is served under its count convention: {}",
            page.body
        );
        let entries = the_entries_of(&page);
        assert_eq!(
            entries.len(),
            100,
            "the first page of {namespace} holds the window the group asks for: {}",
            page.body
        );
        let next = page_document(&page)["links"]["next"]
            .as_str()
            .expect("the link that follows")
            .to_string();
        assert!(
            next.starts_with(&format!(
                "/galaxy/galaxy-all/api/v3/collections/{namespace}/demo/versions/"
            )),
            "the link that follows is the group's: {next}"
        );

        // The second page: the upstream declared a hundred and fifty
        // versions and the group read all of them.
        let second = request(port, "GET", &next, &token);
        assert_eq!(
            second.status, 200,
            "the second page of {namespace} is served: {}",
            second.body
        );
        let entries = the_entries_of(&second);
        assert_eq!(
            entries.len(),
            50,
            "the second page of {namespace} holds what was left: {}",
            second.body
        );
        assert!(
            page_document(&second)["links"]["next"].is_null(),
            "the last page of {namespace} names no page after it: {}",
            second.body
        );
    }

    support::stop(&mut service);
    println!("HSP-376 the listing of several pages is served under both count conventions");
}

// ---------------------------------------------------------------------------
// AC#2: a listing without evidence that it ends is not served
// ---------------------------------------------------------------------------

/// An upstream that says nothing about how many versions there are, and
/// names no page after the one it serves, leaves the group without any
/// evidence that the listing ends there.
///
/// A page that is **full** is not the end of a listing: the group cannot
/// know that there are no more, and a listing it cannot prove whole is
/// not served. A page that is **short** is the last one by the convention
/// of the pagination, and it is served.
#[test]
fn the_group_refuses_a_listing_without_evidence_that_it_ends() {
    let deployment = Deployment::new();
    let root = deployment.directory.path().to_path_buf();
    let token = support::token(FIRST_ACCOUNT, "alice");

    let artifact = the_artifact_of_the_lab(&root, "silent-demo.tar.gz");

    // The upstream declares no count and names no page: the first
    // collection fills the page the group asks for and the second one
    // does not.
    let upstream = Upstream::start(vec![
        the_silent_collection("silent", "demo", &artifact, 100),
        the_silent_collection("short", "demo", &artifact, 2),
    ]);
    deployment.seed_repositories(&[serde_json::json!({
        "key": "galaxy-upstream",
        "format": "galaxy",
        "proxy": a_proxy(upstream.port),
    })]);
    deployment.seed_groups_raw(&[serde_json::json!({
        "key": "galaxy-all",
        "members": ["galaxy-upstream"],
        "format": "galaxy",
    })]);

    let allowed = allowed_hosts(upstream.port);
    let mut service = deployment.start(&[("HODEI_PROXY__ALLOWED_HOSTS", allowed.as_str())]);
    let port = service.port;

    // The page is full and the upstream says nothing: the group cannot
    // know that there are no more versions, and it does not serve a
    // listing it cannot prove whole.
    let silent = request(
        port,
        "GET",
        "/galaxy/galaxy-all/api/v3/collections/silent/demo/versions/",
        &token,
    );
    assert_eq!(
        silent.status, 502,
        "the group does not serve a listing it cannot prove whole: {}",
        silent.body
    );
    assert!(
        silent
            .body
            .contains("does not say whether the listing ends"),
        "the answer says why the listing was refused: {}",
        silent.body
    );

    // The page is short: it is the last one by the convention of the
    // pagination, and the listing is served.
    let short = request(
        port,
        "GET",
        "/galaxy/galaxy-all/api/v3/collections/short/demo/versions/",
        &token,
    );
    assert_eq!(
        short.status, 200,
        "the group serves a listing whose last page is short: {}",
        short.body
    );
    assert_eq!(
        the_entries_of(&short).len(),
        2,
        "the listing holds the versions the short page carried: {}",
        short.body
    );

    support::stop(&mut service);
    println!("HSP-376 the listing without evidence that it ends is not served");
}

// ---------------------------------------------------------------------------
// AC#2: the pages the group asks for do not overlap
// ---------------------------------------------------------------------------

/// The pagination is the upstream's: the group asks for the page the
/// upstream names, with its size and its offset, so that the windows it
/// asks for never overlap and never leave a hole.
///
/// An upstream whose pagination does not line up with what it serves is
/// an upstream the group cannot read whole, and the group says so.
#[test]
fn the_group_follows_the_page_that_the_upstream_names() {
    let deployment = Deployment::new();
    let root = deployment.directory.path().to_path_buf();
    let token = support::token(FIRST_ACCOUNT, "alice");

    let artifact = the_artifact_of_the_lab(&root, "paging-demo.tar.gz");

    // The upstream paginates with pages of ten versions and names the
    // page that follows with that size: "?limit=10&offset=10". The third
    // collection names a page that does not continue the one it served.
    let upstream = Upstream::start(vec![
        the_paged_collection("paged", "demo", &artifact, 25).with_page_size(10),
        the_paged_collection("window", "demo", &artifact, 25)
            .with_page_size(10)
            .with_window_count(),
        the_paged_collection("broken", "demo", &artifact, 150).with_named_page_size(10),
    ]);
    deployment.seed_repositories(&[serde_json::json!({
        "key": "galaxy-upstream",
        "format": "galaxy",
        "proxy": a_proxy(upstream.port),
    })]);
    deployment.seed_groups_raw(&[serde_json::json!({
        "key": "galaxy-all",
        "members": ["galaxy-upstream"],
        "format": "galaxy",
    })]);

    let allowed = allowed_hosts(upstream.port);
    let mut service = deployment.start(&[("HODEI_PROXY__ALLOWED_HOSTS", allowed.as_str())]);
    let port = service.port;

    for namespace in ["paged", "window"] {
        // The group followed the pages the upstream named, with the size
        // it named: every version is served, and none twice.
        let listing = request(
            port,
            "GET",
            &format!("/galaxy/galaxy-all/api/v3/collections/{namespace}/demo/versions/"),
            &token,
        );
        assert_eq!(
            listing.status, 200,
            "the listing the upstream paginates is served: {}",
            listing.body
        );
        let entries = the_entries_of(&listing);
        assert_eq!(
            entries.len(),
            25,
            "the group read every page of the listing: {}",
            listing.body
        );
        let mut versions: Vec<&str> = entries
            .iter()
            .map(|(version, _)| version.as_str())
            .collect();
        versions.sort_unstable();
        versions.dedup();
        assert_eq!(
            versions.len(),
            25,
            "the windows the group asked for do not overlap: {}",
            listing.body
        );
    }

    // The upstream names a page that does not continue the one it served:
    // the group refuses the listing instead of reading it twice.
    let broken = request(
        port,
        "GET",
        "/galaxy/galaxy-all/api/v3/collections/broken/demo/versions/",
        &token,
    );
    assert_eq!(
        broken.status, 502,
        "the group does not read a listing whose pages do not line up: {}",
        broken.body
    );
    assert!(
        broken
            .body
            .contains("does not continue the listing this group read"),
        "the answer says that the pages do not line up: {}",
        broken.body
    );

    support::stop(&mut service);
    println!("HSP-376 the pages the group asks for do not overlap");
}

// ---------------------------------------------------------------------------
// AC#2: a full page that the upstream named is served
// ---------------------------------------------------------------------------

/// An upstream that says nothing about how many versions there are leaves
/// the group without evidence that the listing ends where the page it
/// served ends —**unless** the page is one the upstream **named**: a page
/// the upstream enumerated and pointed at is the end of what it enumerated.
///
/// The two collections of the upstream are the two sides of that rule: the
/// last page of one of them is full and **named** by the upstream, and the
/// only page of the other one is full and **asked for by the group itself**.
///
/// The case drives the wire of the dialect and does not need the client.
#[test]
fn the_group_serves_a_full_page_that_the_upstream_named() {
    let deployment = Deployment::new();
    let root = deployment.directory.path().to_path_buf();
    let token = support::token(FIRST_ACCOUNT, "alice");

    let artifact = the_artifact_of_the_lab(&root, "named-demo.tar.gz");

    // Neither collection declares a count. The first one holds two
    // hundred versions in two full pages, and the upstream names the
    // second one; the second one holds a hundred versions in one full
    // page, and nobody names it.
    let upstream = Upstream::start(vec![
        the_silent_collection("named", "demo", &artifact, 200),
        the_silent_collection("unnamed", "demo", &artifact, 100),
    ]);
    deployment.seed_repositories(&[serde_json::json!({
        "key": "galaxy-upstream",
        "format": "galaxy",
        "proxy": a_proxy(upstream.port),
    })]);
    deployment.seed_groups_raw(&[serde_json::json!({
        "key": "galaxy-all",
        "members": ["galaxy-upstream"],
        "format": "galaxy",
    })]);

    let allowed = allowed_hosts(upstream.port);
    let mut service = deployment.start(&[("HODEI_PROXY__ALLOWED_HOSTS", allowed.as_str())]);
    let port = service.port;

    // The last page of the listing is full and the upstream named it: the
    // group serves the listing instead of refusing it.
    let named = request(
        port,
        "GET",
        "/galaxy/galaxy-all/api/v3/collections/named/demo/versions/",
        &token,
    );
    assert_eq!(
        named.status, 200,
        "the group serves a listing whose last full page the upstream named: {}",
        named.body
    );
    // The listing was read whole: the pages the group serves hold every
    // version the upstream holds.
    assert_eq!(
        the_entries_of(&named).len(),
        100,
        "the first page of the listing is the window the group asks for: {}",
        named.body
    );
    let mut served = the_entries_of(&named).len();
    let mut next = page_document(&named)["links"]["next"]
        .as_str()
        .expect("the link that follows")
        .to_string();
    while !next.is_empty() {
        let page = request(port, "GET", &next, &token);
        assert_eq!(
            page.status, 200,
            "the page that follows is served: {}",
            page.body
        );
        served += the_entries_of(&page).len();
        next = page_document(&page)["links"]["next"]
            .as_str()
            .unwrap_or_default()
            .to_string();
    }
    assert_eq!(
        served, 200,
        "the group read the listing whole, the two pages of the upstream: {served}"
    );

    // The only page of the other listing is full and the group asked for
    // it on its own: the group cannot prove that it ends there, and it
    // refuses the listing.
    let unnamed = request(
        port,
        "GET",
        "/galaxy/galaxy-all/api/v3/collections/unnamed/demo/versions/",
        &token,
    );
    assert_eq!(
        unnamed.status, 502,
        "the group does not serve a full page that it asked for on its own: {}",
        unnamed.body
    );
    assert!(
        unnamed
            .body
            .contains("does not say whether the listing ends"),
        "the answer says why the listing was refused: {}",
        unnamed.body
    );

    support::stop(&mut service);
    println!("HSP-376 the full page that the upstream named is served");
}

// ---------------------------------------------------------------------------
// AC#2: a nested group is flattened into its leaves
// ---------------------------------------------------------------------------

/// A group can hold other groups, and a nested group does not change what
/// is served: it is flattened into its leaves, and the group that is
/// consulted decides the reservation of the namespace and the precedence.
///
/// The case drives the wire of the dialect and does not need the client.
#[test]
fn the_group_flattens_a_nested_group_into_its_leaves() {
    let deployment = Deployment::new();
    let root = deployment.directory.path().to_path_buf();
    let token = support::token(FIRST_ACCOUNT, "alice");

    let artifact = the_artifact_of_the_lab(&root, "nested-demo.tar.gz");

    // The leaf holds a long listing: two hundred and fifty versions in
    // three pages. The group that is consulted has to read it whole, and
    // the group that is nested in the middle does not make it harder.
    let upstream = Upstream::start(vec![the_paged_collection("nested", "demo", &artifact, 250)]);
    deployment.seed_repositories(&[serde_json::json!({
        "key": "galaxy-leaf",
        "format": "galaxy",
        "proxy": a_proxy(upstream.port),
    })]);
    // The outer group holds the inner one, and the inner one holds the
    // leaf.
    deployment.seed_groups_raw(&[
        serde_json::json!({
            "key": "galaxy-inner",
            "members": ["galaxy-leaf"],
            "format": "galaxy",
        }),
        serde_json::json!({
            "key": "galaxy-outer",
            "members": ["galaxy-inner"],
            "format": "galaxy",
        }),
    ]);

    let allowed = allowed_hosts(upstream.port);
    let mut service = deployment.start(&[("HODEI_PROXY__ALLOWED_HOSTS", allowed.as_str())]);
    let port = service.port;

    // The listing of the group that holds a nested group is the listing
    // of the leaves of that nested group: it is served, and not refused.
    let mut page = request(
        port,
        "GET",
        "/galaxy/galaxy-outer/api/v3/collections/nested/demo/versions/",
        &token,
    );
    assert_eq!(
        page.status, 200,
        "the listing of a group that holds a nested group is served: {}",
        page.body
    );
    // What answers is the **leaf**: the nested group is not a member of
    // its own, it is flattened into the leaves it holds.
    assert_eq!(
        page.header("x-hodei-resolved-from"),
        Some("galaxy-leaf"),
        "the leaf of the nested group is what answers"
    );

    // The whole listing is served: the group read every page of the leaf.
    let mut served = 0usize;
    loop {
        served += the_entries_of(&page).len();
        let Some(next) = page_document(&page)["links"]["next"]
            .as_str()
            .map(str::to_string)
        else {
            break;
        };
        page = request(port, "GET", &next, &token);
        assert_eq!(
            page.status, 200,
            "the page that follows is served: {}",
            page.body
        );
    }
    assert_eq!(
        served, 250,
        "the listing of the group that holds a nested group holds every version of the leaf"
    );

    support::stop(&mut service);
    println!("HSP-376 a nested group is flattened into its leaves");
}

// ---------------------------------------------------------------------------
// AC#2: the count the group publishes is the size of the window it serves
// ---------------------------------------------------------------------------

/// The `meta.count` that the group publishes is the **size of the window it
/// served**, and not the total of the collection it composes.
///
/// The dialect `ansible-galaxy-v3` reads that field as the total of the
/// collection, and this release publishes it with the convention of the
/// window —the same one its *hosted* surface uses—. The client
/// `ansible-galaxy` 2.19.x does not read the field, and the case fixes the
/// value that the group publishes so that the contract is not implicit.
///
/// The case drives the wire of the dialect and does not need the client.
#[test]
fn the_group_publishes_the_size_of_the_window_it_serves() {
    let deployment = Deployment::new();
    let root = deployment.directory.path().to_path_buf();
    let token = support::token(FIRST_ACCOUNT, "alice");

    let artifact = the_artifact_of_the_lab(&root, "counted-demo.tar.gz");

    // The member holds three versions of one collection.
    let upstream = Upstream::start(vec![
        the_collection("counted", "demo", &artifact)
            .with_version("1.1.0", &artifact)
            .with_version("1.2.0", &artifact),
    ]);
    deployment.seed_repositories(&[serde_json::json!({
        "key": "galaxy-upstream",
        "format": "galaxy",
        "proxy": a_proxy(upstream.port),
    })]);
    deployment.seed_groups_raw(&[serde_json::json!({
        "key": "galaxy-all",
        "members": ["galaxy-upstream"],
        "format": "galaxy",
    })]);

    let allowed = allowed_hosts(upstream.port);
    let mut service = deployment.start(&[("HODEI_PROXY__ALLOWED_HOSTS", allowed.as_str())]);
    let port = service.port;

    // A window of one version: the count the group publishes is the size
    // of the window it served, and not the total of the collection.
    let window = request(
        port,
        "GET",
        "/galaxy/galaxy-all/api/v3/collections/counted/demo/versions/?limit=1",
        &token,
    );
    assert_eq!(
        window.status, 200,
        "the window of the listing is served: {}",
        window.body
    );
    assert_eq!(
        the_entries_of(&window).len(),
        1,
        "the window holds the one version that was asked for: {}",
        window.body
    );
    assert_eq!(
        page_document(&window)["meta"]["count"].as_u64(),
        Some(1),
        "the count the group publishes is the size of the window it served: {}",
        window.body
    );
    assert!(
        page_document(&window)["links"]["next"].is_string(),
        "the window names the page that follows: {}",
        window.body
    );

    // The whole listing: the count is then the size of the window too,
    // which is the whole collection.
    let whole = request(
        port,
        "GET",
        "/galaxy/galaxy-all/api/v3/collections/counted/demo/versions/",
        &token,
    );
    assert_eq!(
        whole.status, 200,
        "the whole listing is served: {}",
        whole.body
    );
    assert_eq!(
        the_entries_of(&whole).len(),
        3,
        "the whole listing holds the three versions of the member: {}",
        whole.body
    );
    assert_eq!(
        page_document(&whole)["meta"]["count"].as_u64(),
        Some(3),
        "the count the group publishes is the size of the window it served: {}",
        whole.body
    );

    support::stop(&mut service);
    println!("HSP-376 the count the group publishes is the size of the window it serves");
}
