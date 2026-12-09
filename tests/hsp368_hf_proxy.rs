//! The proxy of models (HSP-368), against the real client and against the
//! wire.
//!
//! The venv's `hf` (`huggingface_hub` 1.x, which speaks httpx) downloads a
//! model through a **proxy** repository: it resolves the revision
//! (`/api/models/{repo}/revision/main`), reads the resolve metadata
//! (`302` with `X-Repo-Commit`/`X-Linked-Etag`/`X-Linked-Size` and a
//! relative `Location`) and downloads the blob streaming through the
//! `Location`.
//!
//! The upstream is a local hub that this file controls: it speaks the
//! dialect the real hub speaks (the revision document with the size and
//! the sha256 of each file, the resolve that redirects to a **CDN on
//! another origin**, and the bytes on the CDN). The redirection is the
//! interesting part: the proxy follows it **here**, under the egress
//! policy of the service, and the client never sees the address of the
//! CDN nor the credential of the upstream.
//!
//! What is measured:
//!
//! - **AC-1**: the real client downloads the model through the proxy, the
//!   etag of the blob is its sha256, the range is answered with a `206`,
//!   and a **second** download with a **clean** client and **without
//!   egress** is served from the cache of the proxy.
//! - **AC-2**: a redirection that the policy does not allow is not
//!   followed, a model outside the scopes is not resolved, the digest and
//!   the size that the upstream declares are checked, a private model
//!   needs the credential of the upstream, and neither the token of the
//!   client nor the credential of the upstream is exposed.
//! - **AC-3**: the capability of the format says exactly what is
//!   accredited: the proxy of models and nothing else.
//!
//! The service is a real process with a real catalog (a real Dgraph
//! namespace), a real byte store and a real Cedar.

mod support;

use std::collections::HashMap;
use std::io::{Read, Write};
use std::net::{Shutdown, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, Mutex};

use sha2::Digest as _;
use support::{Deployment, FIRST_ACCOUNT};

// ---------------------------------------------------------------------------
// The upstream
// ---------------------------------------------------------------------------

/// The commit the fixture's revisions declare.
///
/// It is the shape of the commit of the real hub: forty hexadecimal
/// characters, and the name that pins a revision.
const THE_COMMIT: &str = "71034c5d8bde858ff824298bdedc65515b97d2b9";

/// The token the service reads from the environment by reference: the
/// credential of the upstream.
const UPSTREAM_SECRET: &str = "hub-secret-value-7c1d";

/// The address the resolve of a hostile upstream redirects to: the
/// metadata address of the cloud, which no egress policy allows.
const THE_FORBIDDEN: &str = "http://169.254.169.254/latest/meta-data/";

/// The model whose document declares a sha256 that is not the one of the
/// bytes it serves.
const THE_LYING_MODEL: &str = "hodei/lying-model";

/// The model whose document declares a size that is not the one of the
/// bytes it serves.
const THE_SHORT_MODEL: &str = "hodei/short-model";

/// The model whose resolve redirects to the metadata address of the
/// cloud.
const THE_HOSTILE_MODEL: &str = "hodei/hostile-model";

/// A request that reached a fixture.
#[derive(Debug, Clone)]
struct Seen {
    /// The method of the request.
    method: String,
    /// The path of the request, without the query.
    path: String,
    /// The credential the request carried, if it carried one.
    authorization: Option<String>,
}

/// A file of the fixture's model.
struct File {
    /// The name of the file inside the model.
    name: String,
    /// The bytes of the file.
    bytes: Vec<u8>,
    /// The sha256 the upstream declares for it, when it declares one.
    ///
    /// The hub declares it for the files it keeps in LFS; the small
    /// ones it keeps in git only carry the git id of the blob, and that
    /// is not a sha256.
    declared: Option<String>,
}

/// The sha256 of some bytes, in lowercase hexadecimal.
fn sha256_of(bytes: &[u8]) -> String {
    format!("{:x}", sha2::Sha256::digest(bytes))
}

/// The files of the fixture's model: a `config.json` (a small file,
/// without a declared sha256) and a `model.safetensors` (in LFS, with
/// one).
fn the_model_files() -> Vec<File> {
    let config = b"{\n  \"model_type\": \"bert\",\n  \"hidden_size\": 128\n}\n".to_vec();
    // A legitimate safetensors: the header with its length and the
    // weights.
    let header =
        "{\"weights\":{\"dtype\":\"F32\",\"shape\":[256,1024],\"data_offsets\":[0,1048576]}}";
    let padding = (8 - (header.len() % 8)) % 8;
    let mut weights = Vec::new();
    weights.extend_from_slice(&((header.len() + padding) as u64).to_le_bytes());
    weights.extend_from_slice(header.as_bytes());
    weights.extend(std::iter::repeat_n(b' ', padding));
    weights.extend((0..1048576u32).map(|index| (index % 251) as u8));
    let declared = sha256_of(&weights);
    vec![
        File {
            name: "config.json".into(),
            bytes: config,
            declared: None,
        },
        File {
            name: "model.safetensors".into(),
            bytes: weights,
            declared: Some(declared),
        },
    ]
}

/// The state the fixture shares with its threads.
struct Hub {
    /// The port it listens on.
    port: u16,
    /// The requests it has seen.
    seen: Arc<Mutex<Vec<Seen>>>,
    /// The listener: dropping it stops the fixture from answering.
    listener: Arc<Mutex<Option<TcpListener>>>,
}

impl Hub {
    /// Starts a fixture that serves the hub's dialect.
    fn start(cdn_port: u16, gated: bool) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").expect("the fixture binds");
        let port = listener.local_addr().expect("the address").port();
        let seen = Arc::new(Mutex::new(Vec::new()));
        let log = Arc::clone(&seen);
        let accepting = Arc::new(Mutex::new(Some(listener)));
        let owned = Arc::clone(&accepting);
        let watcher = Arc::clone(&owned);
        std::thread::spawn(move || {
            loop {
                // The listener is **cloned** and the lock released before
                // accepting: a fixture that is stopped has to be able to
                // take the lock that the accept is not holding.
                let cloned = {
                    let guard = owned.lock().expect("the listener");
                    guard
                        .as_ref()
                        .and_then(|listener| listener.try_clone().ok())
                };
                let Some(cloned) = cloned else {
                    // The listener is gone: the fixture is stopped.
                    if watcher.lock().expect("the listener").is_none() {
                        break;
                    }
                    continue;
                };
                let Ok((stream, _)) = cloned.accept() else {
                    if watcher.lock().expect("the listener").is_none() {
                        break;
                    }
                    continue;
                };
                let log = Arc::clone(&log);
                let cdn = cdn_port;
                let gated = gated;
                std::thread::spawn(move || serve(stream, log, cdn, gated));
            }
        });
        Self {
            port,
            seen,
            listener: accepting,
        }
    }

    /// Stops the fixture: it does not answer anymore.
    fn stop(&self) {
        let mut guard = self.listener.lock().expect("the listener");
        *guard = None;
    }

    /// The requests the fixture has seen.
    fn requests(&self) -> Vec<Seen> {
        self.seen.lock().expect("the log").clone()
    }
}

/// Answers one request of the fixture.
fn serve(mut stream: TcpStream, log: Arc<Mutex<Vec<Seen>>>, cdn_port: u16, gated: bool) {
    let mut request = Vec::new();
    let mut buffer = [0u8; 1024];
    while !request.windows(4).any(|window| window == b"\r\n\r\n") {
        match stream.read(&mut buffer) {
            Ok(0) | Err(_) => return,
            Ok(read) => request.extend_from_slice(&buffer[..read]),
        }
    }
    let text = String::from_utf8_lossy(&request).into_owned();
    let mut lines = text.lines();
    let mut parts = lines.next().unwrap_or_default().split_whitespace();
    let method = parts.next().unwrap_or_default().to_string();
    let target = parts.next().unwrap_or("/").to_string();
    let path = target.split('?').next().unwrap_or("/").to_string();
    let authorization = lines.find_map(|line| {
        let (name, value) = line.split_once(':')?;
        name.eq_ignore_ascii_case("authorization")
            .then(|| value.trim().to_string())
    });
    log.lock().expect("the log").push(Seen {
        method: method.clone(),
        path: path.clone(),
        authorization: authorization.clone(),
    });

    // A private or gated model: the upstream answers with a challenge
    // when the credential is not the one it expects.
    let response = if gated
        && authorization.as_deref() != Some(format!("Bearer {UPSTREAM_SECRET}").as_str())
    {
        b"HTTP/1.1 401 Unauthorized\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".to_vec()
    } else {
        the_answer(&path, cdn_port)
    };
    let _ = stream.write_all(&response);
    let _ = stream.flush();
    let _ = stream.shutdown(Shutdown::Both);
}

/// The answer of the fixture for a path.
fn the_answer(path: &str, cdn_port: u16) -> Vec<u8> {
    let files = the_model_files();
    // The revision document of a model.
    if let Some((model, _rev)) = path
        .strip_prefix("/api/models/")
        .and_then(|rest| rest.split_once("/revision/"))
    {
        return the_revision_document(model, &files);
    }
    // The resolve of a file: a redirection to the CDN, on another
    // origin, the way the real hub delivers its blobs.
    if let Some((model, rest)) = path
        .strip_prefix("/hodei/")
        .and_then(|rest| rest.split_once("/resolve/"))
    {
        let owner = format!("hodei/{model}");
        let Some((_commit, name)) = rest.split_once('/') else {
            return not_found();
        };
        let Some(file) = files.iter().find(|file| file.name == name) else {
            return not_found();
        };
        if owner == "hodei/slow-model" && name == "config.json" {
            std::thread::sleep(std::time::Duration::from_secs(3));
        }
        if owner == "hodei/incomplete-model" && name == "model.safetensors" {
            return not_found();
        }
        if owner == THE_HOSTILE_MODEL {
            // A redirection to a network the egress policy does not
            // allow: it is not followed, and the client never learns
            // that it exists.
            return format!(
                "HTTP/1.1 302 Found\r\nX-Repo-Commit: {THE_COMMIT}\r\nLocation: {THE_FORBIDDEN}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
            )
            .into_bytes();
        }
        let digest = sha256_of(&file.bytes);
        return format!(
            "HTTP/1.1 302 Found\r\nX-Repo-Commit: {THE_COMMIT}\r\nX-Linked-Etag: \"{digest}\"\r\nX-Linked-Size: {}\r\nLocation: http://127.0.0.1:{cdn_port}/cdn-lfs/{digest}/{name}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
            file.bytes.len()
        )
        .into_bytes();
    }
    // The bytes, on the CDN.
    if let Some(rest) = path.strip_prefix("/cdn-lfs/") {
        let Some((digest, name)) = rest.split_once('/') else {
            return not_found();
        };
        let Some(file) = files.iter().find(|file| file.name == name) else {
            return not_found();
        };
        if sha256_of(&file.bytes) != digest {
            return not_found();
        }
        let mut out = format!(
            "HTTP/1.1 200 OK\r\nETag: \"{digest}\"\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            file.bytes.len()
        )
        .into_bytes();
        out.extend_from_slice(&file.bytes);
        return out;
    }
    not_found()
}

/// The revision document of a model, as the upstream declares it.
fn the_revision_document(model: &str, files: &[File]) -> Vec<u8> {
    let mut siblings = Vec::new();
    for file in files {
        let mut sibling = serde_json::json!({
            "rfilename": file.name,
            "size": file.bytes.len(),
            "blobId": "8d1395b12188a31e8a22acea211f312d818744e9",
        });
        if let Some(declared) = &file.declared {
            let declared = if model == THE_LYING_MODEL {
                // A sha256 that is not the one of the bytes: the proxy
                // has to check it and refuse what does not match.
                "0000000000000000000000000000000000000000000000000000000000000000".to_string()
            } else {
                declared.clone()
            };
            let size = if model == THE_SHORT_MODEL {
                file.bytes.len() - 1
            } else {
                file.bytes.len()
            };
            sibling["lfs"] = serde_json::json!({
                "sha256": declared,
                "size": size,
                "pointerSize": 131,
            });
            sibling["size"] = serde_json::json!(size);
        }
        siblings.push(sibling);
    }
    let document = serde_json::json!({
        "id": model,
        "sha": THE_COMMIT,
        "lastModified": "2026-12-01T10:00:37Z",
        "siblings": siblings,
    });
    let body = serde_json::to_vec(&document).expect("the document");
    let mut out = format!(
        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    )
    .into_bytes();
    out.extend_from_slice(&body);
    out
}

/// The answer of the fixture when it does not have what is asked.
fn not_found() -> Vec<u8> {
    b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".to_vec()
}

// ---------------------------------------------------------------------------
// The deployment
// ---------------------------------------------------------------------------

/// The egress list that authorizes the hub and its CDN.
fn allow(ports: &[u16]) -> String {
    ports
        .iter()
        .map(|port| format!("127.0.0.1:{port};private;http"))
        .collect::<Vec<_>>()
        .join(",")
}

/// The declaration of an upstream.
fn the_upstream_body(url: &str, scopes: &[&str], extra: serde_json::Value) -> serde_json::Value {
    let mut upstream = serde_json::json!({
        "id": "hub",
        "url": url,
        "scopes": scopes,
        "credential_ref": "env:LAB_TOKEN",
        "redirects": { "max": 3, "cross_origin": true },
    });
    for (key, value) in extra.as_object().expect("an object") {
        upstream[key] = value.clone();
    }
    upstream
}

/// The `proxy` settings of a repository, with the upstream they declare.
fn the_upstream(url: &str, scopes: &[&str], extra: serde_json::Value) -> serde_json::Value {
    serde_json::json!({ "upstream": the_upstream_body(url, scopes, extra) })
}

/// The laboratory: the fixtures and the deployment.
struct Lab {
    deployment: Deployment,
    /// The hub that serves the models.
    hub: Hub,
    /// The CDN the resolve of the hub redirects to.
    cdn: Hub,
    /// A hub that requires the credential of the upstream.
    gated: Hub,
}

impl Lab {
    /// A deployment with the fixtures up and the repositories that the
    /// suite needs.
    ///
    /// The repositories are declared with a function because the URL of
    /// the upstream is only known once the fixture has a port.
    fn new(build: impl FnOnce(&str, &str) -> Vec<(String, serde_json::Value)>) -> Self {
        let cdn = Hub::start(0, false);
        let hub = Hub::start(cdn.port, false);
        let gated = Hub::start(cdn.port, true);
        let deployment = Deployment::new();
        let repositories = build(
            &format!("http://127.0.0.1:{}/", hub.port),
            &format!("http://127.0.0.1:{}/", gated.port),
        );
        let borrowed: Vec<(&str, serde_json::Value)> = repositories
            .iter()
            .map(|(key, value)| (key.as_str(), value.clone()))
            .collect();
        deployment.seed_hf_proxies(&borrowed);
        Self {
            deployment,
            hub,
            cdn,
            gated,
        }
    }

    /// Starts the service with the egress authorized towards the fixtures,
    /// and the credential of the upstream in the environment.
    fn start(&self, extra: &[(&str, &str)]) -> support::Service {
        let allowed = allow(&[self.hub.port, self.cdn.port, self.gated.port]);
        let mut environment = vec![
            ("HODEI_PROXY__ALLOWED_HOSTS", allowed.as_str()),
            ("HODEI_PROXY__ALLOWED_CREDENTIALS", "LAB_TOKEN"),
            ("LAB_TOKEN", UPSTREAM_SECRET),
        ];
        environment.extend_from_slice(extra);
        self.deployment.start(&environment)
    }

    /// The base of the honest upstream, as the repositories declare it.
    fn the_upstream_url(&self) -> String {
        format!("http://127.0.0.1:{}/", self.hub.port)
    }
}

/// The raw response of the surface, by socket: status, lowercase headers
/// and body. The dialect's HEADs and GETs are checked this way, as they
/// arrive on the wire.
fn the_request(
    method: &str,
    port: u16,
    path: &str,
    token: &str,
    extra: &[(&str, &str)],
) -> (u16, HashMap<String, String>, Vec<u8>) {
    let mut request = format!(
        "{method} {path} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nAuthorization: Bearer {token}\r\n"
    );
    for (name, value) in extra {
        request.push_str(&format!("{name}: {value}\r\n"));
    }
    request.push_str("Connection: close\r\n\r\n");
    let mut stream = TcpStream::connect(("127.0.0.1", port)).expect("the socket");
    let _ = stream.write_all(request.as_bytes());
    let mut raw = Vec::new();
    let _ = stream.read_to_end(&mut raw);
    let text = String::from_utf8_lossy(&raw).into_owned();
    let split = text.find("\r\n\r\n");
    let (head, body) = match split {
        Some(index) => (text[..index].to_string(), raw[index + 4..].to_vec()),
        None => (text.to_string(), Vec::new()),
    };
    let mut lines = head.lines();
    let status_line = lines.next().unwrap_or_default().to_string();
    let status: u16 = status_line
        .split(' ')
        .nth(1)
        .and_then(|status| status.parse().ok())
        .unwrap_or_default();
    let mut headers = HashMap::new();
    for line in lines {
        if let Some((name, value)) = line.split_once(':') {
            headers.insert(name.trim().to_ascii_lowercase(), value.trim().to_string());
        }
    }
    (status, headers, body)
}

// ---------------------------------------------------------------------------
// The client
// ---------------------------------------------------------------------------

/// The toolchain with the real client.
const THE_TOOLCHAIN: &str = "/var/mnt/DiscoAgentic/tools/hf-toolchain/bin/hf";

/// The real client, without depending on the broken wrapper of the `PATH`.
///
/// The `hf` of the `PATH` is a wrapper whose interpreter has no
/// `huggingface_hub` at all: it fails with an import error, and a client
/// that cannot start is not a client. The toolchain of the machine carries
/// the pinned 1.x.
fn the_hf_binary() -> String {
    if let Ok(path) = std::env::var("HF_BIN") {
        return path;
    }
    if Path::new(THE_TOOLCHAIN).is_file() {
        return THE_TOOLCHAIN.to_string();
    }
    "hf".to_string()
}

/// The real client, or a failure that says which one it looked for.
fn require_hf() -> String {
    let binary = the_hf_binary();
    assert!(
        Path::new(&binary).is_file(),
        "the hf suite needs the real client (huggingface_hub 1.x) at {binary}: it is not there"
    );
    let version = Command::new(&binary)
        .arg("version")
        .output()
        .map(|output| String::from_utf8_lossy(&output.stdout).into_owned())
        .unwrap_or_default();
    assert!(
        version.lines().any(|line| line.trim().starts_with("1.")),
        "the hf suite pins the client huggingface_hub 1.x of the UAT venv, found: {version}"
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

/// An isolated `hf`: its cache `HF_HOME` and its `HOME`.
struct Client {
    /// The path of the executable.
    binary: String,
    /// The deployment directory.
    root: PathBuf,
    /// This client's cache.
    home: PathBuf,
}

impl Client {
    /// A clean cache. The endpoint and the credential go through the environment in
    /// each command: the dialect does not store the remote in a previous
    /// configuration.
    fn new(root: &Path, name: &str) -> Self {
        let home = root.join(format!("hf-home-{name}"));
        std::fs::create_dir_all(&home).expect("the hf home");
        Self {
            binary: the_hf_binary(),
            root: root.to_path_buf(),
            home,
        }
    }

    /// Runs `hf` with its isolated environment.
    fn run(&self, args: &[&str], endpoint: &str, token: &str) -> Run {
        let output = Command::new(&self.binary)
            .args(args)
            .env("HOME", &self.root)
            .env("HF_HOME", &self.home)
            // The classic route is the served dialect: without native xet, the
            // spike fixture's decision that this release replicates.
            .env("HF_HUB_DISABLE_XET", "1")
            .env("HF_HUB_DISABLE_TELEMETRY", "1")
            .env("HF_HUB_DISABLE_PROGRESS_BARS", "1")
            .env("HF_ENDPOINT", endpoint)
            .env("HF_TOKEN", token)
            .output()
            .expect("hf runs");
        let mut text = String::from_utf8_lossy(&output.stdout).into_owned();
        text.push_str(&String::from_utf8_lossy(&output.stderr));
        Run {
            ok: output.status.success(),
            output: text,
        }
    }

    /// `hf download`: the real resolution against the surface.
    fn download(&self, repo: &str, endpoint: &str, token: &str, extra: &[&str]) -> Run {
        let mut args = vec!["download", repo, "--quiet"];
        args.extend_from_slice(extra);
        self.run(&args, endpoint, token)
    }

    /// The installed snapshot of a model: the snapshots folder of its
    /// cache. The client names the model `models--{owner}--{name}`.
    fn the_snapshot_of(&self, repo: &str) -> PathBuf {
        let model_dir = self
            .home
            .join("hub")
            .join(format!("models--{}", repo.replace('/', "--")));
        let snapshots = model_dir.join("snapshots");
        let mut entries: Vec<PathBuf> = std::fs::read_dir(&snapshots)
            .expect("the snapshots of the download")
            .flatten()
            .map(|entry| entry.path())
            .collect();
        entries.sort();
        assert_eq!(entries.len(), 1, "one snapshot per download: {entries:?}");
        entries.remove(0)
    }
}

/// The sha256 of a file, as the protocol verifies it.
fn sha256_of_file(path: &Path) -> String {
    let bytes = std::fs::read(path).expect("the file");
    sha256_of(&bytes)
}

// ---------------------------------------------------------------------------
// The catalog seeder
// ---------------------------------------------------------------------------

/// The catalog seeder: each suite brings it because the harness restarts
/// the suite's binary to seed before starting the service.
#[test]
fn the_catalog_can_be_seeded() {
    support::seed_if_asked();
}

// ---------------------------------------------------------------------------
// AC-1: the real client downloads a model through the proxy
// ---------------------------------------------------------------------------

#[test]
fn the_real_client_downloads_a_model_through_the_proxy() {
    require_hf();
    let lab = Lab::new(|url, _gated| {
        vec![(
            "hf-proxy".to_string(),
            the_upstream(url, &["hodei/"], serde_json::json!({})),
        )]
    });
    let mut service = lab.start(&[]);
    let port = service.port;
    let root = lab.deployment.directory.path().to_path_buf();
    let endpoint = format!("http://127.0.0.1:{port}/hf/hf-proxy");
    let token = support::token(FIRST_ACCOUNT, "alice");
    let client = Client::new(&root, "consumer");

    // AC1: the revision document declares the **commit** the name
    // resolved to: the mutable revision is pinned, and what the client
    // downloads is the commit.
    let (status, _, body) = the_request(
        "GET",
        port,
        "/hf/hf-proxy/api/models/hodei/demo-model/revision/main",
        &token,
        &[],
    );
    assert_eq!(status, 200, "the revision document is served");
    let document: serde_json::Value = serde_json::from_slice(&body).expect("the revision document");
    assert_eq!(document["id"], "hodei/demo-model");
    assert_eq!(
        document["sha"], THE_COMMIT,
        "the revision the upstream moves is served as the commit it resolved to"
    );
    let siblings: Vec<&str> = document["siblings"]
        .as_array()
        .expect("the siblings")
        .iter()
        .filter_map(|sibling| sibling["rfilename"].as_str())
        .collect();
    assert!(
        siblings.contains(&"config.json"),
        "the siblings: {siblings:?}"
    );
    assert!(
        siblings.contains(&"model.safetensors"),
        "the siblings: {siblings:?}"
    );

    // AC1: the resolve by `HEAD` is a `302` with the headers of the
    // wire and a relative `Location` (a path, without scheme or host).
    let (status, headers, _) = the_request(
        "HEAD",
        port,
        "/hf/hf-proxy/hodei/demo-model/resolve/main/model.safetensors",
        &token,
        &[],
    );
    assert_eq!(status, 302, "the resolve redirects");
    assert_eq!(
        headers.get("x-repo-commit").map(String::as_str),
        Some(THE_COMMIT),
        "the commit travels in the header the client reads"
    );
    let weights = the_model_files()
        .into_iter()
        .find(|file| file.name == "model.safetensors")
        .expect("the weights");
    let digest = sha256_of(&weights.bytes);
    let etag = headers
        .get("x-linked-etag")
        .expect("the linked etag of the wire")
        .trim_matches('"')
        .to_string();
    assert_eq!(
        etag, digest,
        "the etag of the blob is the sha256 of the bytes that are served"
    );
    assert_eq!(
        headers.get("x-linked-size").map(String::as_str),
        Some(weights.bytes.len().to_string().as_str()),
        "the size of the blob travels too"
    );
    let location = headers.get("location").expect("the location").to_string();
    assert!(
        location.starts_with('/') && !location.contains("://"),
        "the location is a relative path, the shape the client follows: {location}"
    );
    assert!(
        location.contains(THE_COMMIT),
        "the location names the commit the revision was pinned to: {location}"
    );

    // AC1: the blob answers with the same metadata, and the range is
    // answered with a `206` that says which span it is.
    let (status, blob_headers, blob) = the_request("GET", port, &location, &token, &[]);
    assert_eq!(status, 200, "the blob is served");
    assert_eq!(
        blob_headers.get("etag").map(String::as_str),
        Some(format!("\"{digest}\"").as_str()),
        "the etag of the served bytes is their sha256"
    );
    assert_eq!(
        blob_headers.get("accept-ranges").map(String::as_str),
        Some("bytes"),
        "the blob says that it answers ranges"
    );
    assert_eq!(blob.len(), weights.bytes.len(), "the blob is whole");
    assert_eq!(
        sha256_of(&blob),
        digest,
        "the served bytes are the upstream's"
    );

    let (status, range_headers, range) =
        the_request("GET", port, &location, &token, &[("Range", "bytes=0-99")]);
    assert_eq!(status, 206, "a range is answered with a 206");
    assert_eq!(
        range_headers.get("content-range").map(String::as_str),
        Some(format!("bytes 0-99/{}", weights.bytes.len()).as_str()),
        "the range says which span it is"
    );
    assert_eq!(range.len(), 100, "the range is the span that was asked for");
    assert_eq!(
        sha256_of(&range),
        sha256_of(&weights.bytes[..100]),
        "the span is the beginning of the content"
    );

    // A range that does not start at the beginning reads its own span
    // and not the one that follows it.
    let (status, range_headers, range) = the_request(
        "GET",
        port,
        &location,
        &token,
        &[("Range", "bytes=1000-1099")],
    );
    assert_eq!(status, 206, "a range in the middle is answered with a 206");
    assert_eq!(
        range_headers.get("content-range").map(String::as_str),
        Some(format!("bytes 1000-1099/{}", weights.bytes.len()).as_str()),
        "the range says which span it is"
    );
    assert_eq!(range.len(), 100, "the range is the span that was asked for");
    assert_eq!(
        sha256_of(&range),
        sha256_of(&weights.bytes[1000..1100]),
        "the span is the one that was asked for"
    );

    // AC1: the client's real download, through the proxy.
    client
        .download("hodei/demo-model", &endpoint, &token, &[])
        .expect("the download");

    // What is installed is what the surface declared: the sha256 of the
    // installed file is the etag of the resolve, and the snapshot is
    // named by the commit the revision was pinned to.
    let snapshot = client.the_snapshot_of("hodei/demo-model");
    assert_eq!(
        sha256_of_file(&snapshot.join("model.safetensors")),
        digest,
        "the installed bytes are the ones the etag named"
    );
    assert_eq!(
        snapshot.file_name().and_then(|name| name.to_str()),
        Some(THE_COMMIT),
        "the client named the snapshot by the commit the surface declared"
    );

    // AC2: the credential that reached the upstream is the one the
    // repository declares, and the token of the client did not travel
    // there.
    let seen = lab.hub.requests();
    assert!(!seen.is_empty(), "the upstream was asked");
    assert!(
        seen.iter()
            .any(|request| request.method == "GET" && request.path.starts_with("/api/models/")),
        "the upstream was asked for the revision document: {seen:?}"
    );
    assert!(
        seen.iter()
            .any(|request| request.path.contains("/resolve/")),
        "the upstream was asked for the file: {seen:?}"
    );
    for request in &seen {
        assert_eq!(
            request.authorization.as_deref(),
            Some(format!("Bearer {UPSTREAM_SECRET}").as_str()),
            "the upstream saw the credential of the repository, and nothing else"
        );
    }
    assert!(
        !seen.iter().any(|request| request
            .authorization
            .as_deref()
            .is_some_and(|value| value.contains(&token))),
        "the token of the client did not travel to the upstream"
    );

    // AC2: the credential did not travel to the CDN either: the
    // redirection is followed under the egress policy, and the
    // credential stays in the origin it is for.
    assert!(
        !lab.cdn.requests().is_empty(),
        "the CDN served the bytes the hub redirected to"
    );
    for request in lab.cdn.requests() {
        assert_eq!(
            request.authorization, None,
            "the credential of the upstream did not travel to the CDN"
        );
    }

    // AC2: nothing of the upstream's address is exposed: what the client
    // reads names this surface and not the CDN.
    assert!(
        !blob_headers
            .values()
            .any(|value| value.contains(&format!("127.0.0.1:{}", lab.cdn.port))),
        "the address of the CDN is not in what the client reads"
    );
    let log = lab.deployment.the_log();
    assert!(
        !log.contains(UPSTREAM_SECRET),
        "the credential of the upstream is not in the log of the service"
    );
    assert!(
        !log.contains(&token),
        "the token of the client is not in the log of the service"
    );

    support::stop(&mut service);
}

// ---------------------------------------------------------------------------
// AC-1: the second download, with a clean client and without egress
// ---------------------------------------------------------------------------

#[test]
fn the_second_download_with_a_clean_client_and_without_egress_comes_from_the_cache() {
    require_hf();
    let lab = Lab::new(|url, _gated| {
        vec![(
            "hf-proxy".to_string(),
            the_upstream(url, &["hodei/"], serde_json::json!({})),
        )]
    });
    let mut service = lab.start(&[]);
    let port = service.port;
    let root = lab.deployment.directory.path().to_path_buf();
    let endpoint = format!("http://127.0.0.1:{port}/hf/hf-proxy");
    let token = support::token(FIRST_ACCOUNT, "alice");

    let first = Client::new(&root, "first");
    first
        .download("hodei/demo-model", &endpoint, &token, &[])
        .expect("the first download warms the cache of the proxy");
    let asked = lab.hub.requests().len();
    assert!(asked > 0, "the upstream was asked for the model");

    // The upstream is gone and the repository is offline: there is no
    // egress at all from now on.
    support::stop(&mut service);
    lab.hub.stop();
    lab.cdn.stop();
    lab.deployment.reconfigure_proxy(
        "hf-proxy",
        serde_json::json!({
            "upstream": the_upstream_body(&lab.the_upstream_url(), &["hodei/"], serde_json::json!({})),
            "cache": { "offline": true },
        }),
    );
    let mut service = lab.start(&[]);
    let port = service.port;
    let endpoint = format!("http://127.0.0.1:{port}/hf/hf-proxy");

    // A **clean** client: it has nothing cached, so everything it needs
    // comes from the proxy.
    let second = Client::new(&root, "second");
    second
        .download("hodei/demo-model", &endpoint, &token, &[])
        .expect("the second download comes from the cache of the proxy");
    let snapshot = second.the_snapshot_of("hodei/demo-model");
    let weights = the_model_files()
        .into_iter()
        .find(|file| file.name == "model.safetensors")
        .expect("the weights");
    assert_eq!(
        sha256_of_file(&snapshot.join("model.safetensors")),
        sha256_of(&weights.bytes),
        "the content served offline is the content of the upstream"
    );
    assert_eq!(
        lab.hub.requests().len(),
        asked,
        "the upstream was not asked again"
    );

    support::stop(&mut service);
}

#[test]
#[ignore = "starts an isolated Dgraph lab; run explicitly"]
fn isolated_incomplete_revision_lab() {
    let mut graph_lab = support::graph_lab::Lab::new("hsp368-ac2-v2");
    let graph = support::graph_lab::start_dgraph(&mut graph_lab);
    let output = Command::new(std::env::current_exe().expect("test binary"))
        .args(["--test-threads=1", "--nocapture"])
        .env(
            "HODEI_GRAPH_IT_ENDPOINT",
            format!("127.0.0.1:{}", graph.grpc_port),
        )
        .env(
            "HODEI_GRAPH_IT_ADMIN",
            format!("127.0.0.1:{}", graph.http_port),
        )
        .env("HODEI_GRAPH_IT_USER", support::graph_lab::DGRAPH_USER)
        .env(
            "HODEI_GRAPH_IT_PASSWORD",
            support::graph_lab::DGRAPH_PASSWORD,
        )
        .env("HODEI_REQUIRE_IT", "1")
        .output()
        .expect("child test runs");
    println!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(output.status.success(), "child test failed");
}

#[test]
fn revision_verification_obeys_the_process_concurrency_limit() {
    let lab = Lab::new(|url, _| {
        vec![(
            "hf-proxy".into(),
            the_upstream(url, &["hodei/"], serde_json::json!({})),
        )]
    });
    let mut service = lab.start(&[("HODEI_PROXY__MAX_CONCURRENT", "1")]);
    let port = service.port;
    let token = support::token(FIRST_ACCOUNT, "alice");
    let worker_token = token.clone();
    let first = std::thread::spawn(move || {
        the_request(
            "GET",
            port,
            "/hf/hf-proxy/api/models/hodei/slow-model/revision/main",
            &worker_token,
            &[],
        )
        .0
    });
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    while !lab
        .hub
        .requests()
        .iter()
        .any(|r| r.path.contains("/slow-model/resolve/") && r.path.ends_with("config.json"))
    {
        assert!(
            std::time::Instant::now() < deadline,
            "first verification did not reach the upstream"
        );
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    let (status, _, body) = the_request(
        "GET",
        port,
        "/hf/hf-proxy/api/models/hodei/demo-model/revision/main",
        &token,
        &[],
    );
    assert_eq!(status, 503);
    assert!(String::from_utf8_lossy(&body).contains("retry later"));
    assert_eq!(first.join().unwrap(), 200);
    let (status, _, _) = the_request(
        "GET",
        port,
        "/hf/hf-proxy/api/models/hodei/demo-model/revision/main",
        &token,
        &[],
    );
    assert_eq!(status, 200, "the permit is released after verification");
    support::stop(&mut service);
}

#[test]
fn a_real_client_does_not_complete_a_revision_with_a_missing_file() {
    require_hf();
    let lab = Lab::new(|url, _| {
        vec![(
            "hf-proxy".into(),
            the_upstream(url, &["hodei/"], serde_json::json!({})),
        )]
    });
    let mut service = lab.start(&[]);
    let endpoint = format!("http://127.0.0.1:{}/hf/hf-proxy", service.port);
    let token = support::token(FIRST_ACCOUNT, "alice");
    for revision in ["main", THE_COMMIT] {
        let path = format!("/hf/hf-proxy/api/models/hodei/incomplete-model/revision/{revision}");
        let (status, _, _) = the_request("GET", service.port, &path, &token, &[]);
        assert_eq!(status, 404, "missing file must prevent revision metadata");
    }
    let incomplete = Client::new(lab.deployment.directory.path(), "incomplete");
    assert!(
        !incomplete
            .download("hodei/incomplete-model", &endpoint, &token, &[])
            .ok
    );

    for revision in ["main", THE_COMMIT] {
        let path = format!("/hf/hf-proxy/api/models/hodei/demo-model/revision/{revision}");
        let (status, _, body) = the_request("GET", service.port, &path, &token, &[]);
        assert_eq!(status, 200, "complete revision must be available");
        let metadata: serde_json::Value = serde_json::from_slice(&body).expect("revision JSON");
        assert_eq!(metadata["sha"], THE_COMMIT);
        assert_eq!(metadata["siblings"].as_array().unwrap().len(), 2);
    }
    let complete = Client::new(lab.deployment.directory.path(), "complete");
    complete
        .download("hodei/demo-model", &endpoint, &token, &[])
        .expect("complete online download");
    for file in the_model_files() {
        assert_eq!(
            sha256_of_file(&complete.the_snapshot_of("hodei/demo-model").join(file.name)),
            sha256_of(&file.bytes)
        );
    }
    support::stop(&mut service);
    lab.hub.stop();
    lab.cdn.stop();
    let asked = lab.hub.requests().len();
    lab.deployment.reconfigure_proxy("hf-proxy", serde_json::json!({
        "upstream": the_upstream_body(&lab.the_upstream_url(), &["hodei/"], serde_json::json!({})),
        "cache": { "offline": true }
    }));
    let mut service = lab.start(&[]);
    let endpoint = format!("http://127.0.0.1:{}/hf/hf-proxy", service.port);
    for revision in ["main", THE_COMMIT] {
        let path = format!("/hf/hf-proxy/api/models/hodei/incomplete-model/revision/{revision}");
        let (status, _, _) = the_request("GET", service.port, &path, &token, &[]);
        assert_eq!(
            status, 503,
            "offline missing file must prevent revision metadata"
        );
        let path = format!("/hf/hf-proxy/api/models/hodei/demo-model/revision/{revision}");
        let (status, _, _) = the_request("GET", service.port, &path, &token, &[]);
        assert_eq!(
            status, 200,
            "complete revision must remain available offline"
        );
    }
    let clean = Client::new(lab.deployment.directory.path(), "incomplete-offline");
    assert!(
        !clean
            .download("hodei/incomplete-model", &endpoint, &token, &[])
            .ok
    );
    let clean_complete = Client::new(lab.deployment.directory.path(), "complete-offline");
    clean_complete
        .download("hodei/demo-model", &endpoint, &token, &[])
        .expect("complete offline download");
    for file in the_model_files() {
        assert_eq!(
            sha256_of_file(
                &clean_complete
                    .the_snapshot_of("hodei/demo-model")
                    .join(file.name)
            ),
            sha256_of(&file.bytes)
        );
    }
    assert_eq!(
        lab.hub.requests().len(),
        asked,
        "offline must not contact the hub"
    );
    support::stop(&mut service);
}

// ---------------------------------------------------------------------------
// AC-2: the negatives of the proxy
// ---------------------------------------------------------------------------

#[test]
fn a_redirection_that_the_policy_does_not_allow_is_not_followed() {
    let lab = Lab::new(|url, _gated| {
        vec![(
            "hf-proxy".to_string(),
            the_upstream(
                url,
                &["hodei/"],
                serde_json::json!({ "redirects": { "max": 3, "cross_origin": false } }),
            ),
        )]
    });
    let mut service = lab.start(&[]);
    let port = service.port;
    let token = support::token(FIRST_ACCOUNT, "alice");

    // The upstream redirects to its CDN, which is on another origin:
    // the repository does not allow it and the redirection is not
    // followed.
    let (status, _, _body) = the_request(
        "GET",
        port,
        "/hf/hf-proxy/api/models/hodei/demo-model/revision/main",
        &token,
        &[],
    );
    assert_eq!(status, 502, "the incomplete revision must be refused");

    let (status, _, body) = the_request(
        "GET",
        port,
        "/hf/hf-proxy/hodei/demo-model/resolve/main/model.safetensors",
        &token,
        &[],
    );
    assert_eq!(
        status,
        502,
        "the redirection that is not allowed is not followed: {}",
        String::from_utf8_lossy(&body)
    );
    let answer = String::from_utf8_lossy(&body).into_owned();
    assert!(
        !answer.contains("127.0.0.1"),
        "the answer does not name the address of the upstream: {answer}"
    );
    support::stop(&mut service);
}

#[test]
fn a_redirection_to_a_forbidden_network_is_not_followed() {
    let lab = Lab::new(|url, _gated| {
        vec![(
            "hf-proxy".to_string(),
            the_upstream(url, &["hodei/"], serde_json::json!({})),
        )]
    });
    let mut service = lab.start(&[]);
    let port = service.port;
    let token = support::token(FIRST_ACCOUNT, "alice");

    let (status, _, body) = the_request(
        "GET",
        port,
        "/hf/hf-proxy/hodei/hostile-model/resolve/main/model.safetensors",
        &token,
        &[],
    );
    assert_eq!(
        status,
        502,
        "the redirection to a network the egress refuses is not followed: {}",
        String::from_utf8_lossy(&body)
    );
    let answer = String::from_utf8_lossy(&body).into_owned();
    assert!(
        !answer.contains("169.254.169.254"),
        "the answer does not name the address that was refused: {answer}"
    );
    support::stop(&mut service);
}

#[test]
fn a_model_outside_the_scopes_is_not_resolved() {
    let lab = Lab::new(|url, _gated| {
        vec![(
            "hf-proxy".to_string(),
            the_upstream(url, &["other/"], serde_json::json!({})),
        )]
    });
    let mut service = lab.start(&[]);
    let port = service.port;
    let token = support::token(FIRST_ACCOUNT, "alice");

    let (status, _, _) = the_request(
        "GET",
        port,
        "/hf/hf-proxy/api/models/hodei/demo-model/revision/main",
        &token,
        &[],
    );
    assert_eq!(
        status, 404,
        "a model that is not in the scope of the upstream is not resolved"
    );
    assert!(
        lab.hub.requests().is_empty(),
        "the upstream was not even asked"
    );
    support::stop(&mut service);
}

#[test]
fn a_digest_or_a_size_that_does_not_match_is_not_served() {
    let lab = Lab::new(|url, _gated| {
        vec![(
            "hf-proxy".to_string(),
            the_upstream(url, &["hodei/"], serde_json::json!({})),
        )]
    });
    let mut service = lab.start(&[]);
    let port = service.port;
    let token = support::token(FIRST_ACCOUNT, "alice");

    for model in ["lying-model", "short-model", "hostile-model"] {
        let path = format!("/hf/hf-proxy/api/models/hodei/{model}/revision/main");
        let (status, _, _) = the_request("GET", port, &path, &token, &[]);
        assert_eq!(status, 502, "invalid file prevents successful metadata");
    }

    // The upstream declares a sha256 that is not the one of the bytes it
    // serves: the bytes are neither published nor served.
    let (status, _, body) = the_request(
        "GET",
        port,
        "/hf/hf-proxy/hodei/lying-model/resolve/main/model.safetensors",
        &token,
        &[],
    );
    assert_eq!(
        status,
        502,
        "a digest that does not match is not served: {}",
        String::from_utf8_lossy(&body)
    );

    // The upstream declares a size that is not the one of the bytes it
    // serves: the content is not the one the revision declared.
    let (status, _, body) = the_request(
        "GET",
        port,
        "/hf/hf-proxy/hodei/short-model/resolve/main/model.safetensors",
        &token,
        &[],
    );
    assert_eq!(
        status,
        502,
        "a size that does not match is not served: {}",
        String::from_utf8_lossy(&body)
    );
    support::stop(&mut service);
}

#[test]
fn a_private_model_needs_the_credential_of_the_upstream() {
    let lab = Lab::new(|_url, gated| {
        vec![
            (
                "hf-proxy".to_string(),
                serde_json::json!({ "upstream": {
                    "id": "hub",
                    "url": gated,
                    "scopes": ["hodei/"],
                    "credential_ref": "env:LAB_TOKEN",
                    "redirects": { "max": 3, "cross_origin": true },
                } }),
            ),
            (
                "hf-anonymous".to_string(),
                serde_json::json!({ "upstream": {
                    "id": "hub",
                    "url": gated,
                    "scopes": ["hodei/"],
                    "redirects": { "max": 3, "cross_origin": true },
                } }),
            ),
        ]
    });
    let mut service = lab.start(&[]);
    let port = service.port;
    let token = support::token(FIRST_ACCOUNT, "alice");

    // With the credential the repository declares, the private model is
    // resolved.
    let (status, _, body) = the_request(
        "GET",
        port,
        "/hf/hf-proxy/api/models/hodei/demo-model/revision/main",
        &token,
        &[],
    );
    assert_eq!(
        status,
        200,
        "the private model is resolved with the credential of the upstream: {}",
        String::from_utf8_lossy(&body)
    );

    assert!(lab.gated.requests().iter().any(|request| {
        request.path.contains("/resolve/")
            && request.authorization.as_deref()
                == Some(format!("Bearer {UPSTREAM_SECRET}").as_str())
    }));
    assert!(
        lab.cdn
            .requests()
            .iter()
            .all(|request| request.authorization.is_none())
    );

    // Without it, the upstream refuses and the answer does not say what
    // the upstream said.
    let (status, _, body) = the_request(
        "GET",
        port,
        "/hf/hf-anonymous/api/models/hodei/demo-model/revision/main",
        &token,
        &[],
    );
    assert_eq!(
        status,
        502,
        "without the credential the private model is not resolved: {}",
        String::from_utf8_lossy(&body)
    );
    let answer = String::from_utf8_lossy(&body).into_owned();
    assert!(
        !answer.to_lowercase().contains("bearer"),
        "the answer does not carry the challenge of the upstream: {answer}"
    );
    assert!(
        !answer.contains(UPSTREAM_SECRET),
        "the answer does not carry the credential of the upstream: {answer}"
    );
    support::stop(&mut service);
}

// ---------------------------------------------------------------------------
// AC-3: the capability says exactly what is accredited
// ---------------------------------------------------------------------------

#[test]
fn the_capability_of_the_format_says_exactly_what_is_accredited() {
    let lab = Lab::new(|url, _gated| {
        vec![(
            "hf-proxy".to_string(),
            the_upstream(url, &["hodei/"], serde_json::json!({})),
        )]
    });
    // The ring of signing keys: the hosted modality issues the URL of an
    // upload, and that URL is signed. Without the ring the cell is
    // declarable but degraded, and the answer says so.
    let ring = support::the_signing_ring();
    let extra: Vec<(&str, &str)> = ring
        .iter()
        .map(|(name, value)| (name.as_str(), value.as_str()))
        .collect();
    let mut service = lab.start(&extra);
    let port = service.port;
    let token = support::token(FIRST_ACCOUNT, "alice");

    let (status, _, body) = the_request("GET", port, "/api/v1/capabilities", &token, &[]);
    assert_eq!(status, 200, "the capabilities are served");
    let capabilities: serde_json::Value = serde_json::from_slice(&body).expect("the capabilities");
    let hf = capabilities["formats"]
        .as_array()
        .expect("the formats")
        .iter()
        .find(|format| format["name"] == "hf")
        .expect("the hf format is offered");
    assert_eq!(
        hf["modes"],
        serde_json::json!(["hosted", "proxy"]),
        "the hf format offers the hosted modality (the real client publishes \
         there) and the proxy of models"
    );
    let operations = hf["operations"].as_array().expect("the operations");
    assert_eq!(
        operations.len(),
        2,
        "the hf format offers two operations: the hosted and the proxy"
    );
    let hosted_of = |operations: &[serde_json::Value]| -> serde_json::Value {
        operations
            .iter()
            .find(|operation| operation["mode"] == "hosted")
            .expect("the hosted operation")
            .clone()
    };
    let proxy_of = |operations: &[serde_json::Value]| -> serde_json::Value {
        operations
            .iter()
            .find(|operation| operation["mode"] == "proxy")
            .expect("the proxy operation")
            .clone()
    };
    let proxy = proxy_of(operations);
    assert_eq!(proxy["dialect"], "hf-hub-proxy");
    assert_eq!(proxy["accreditation"], "native_client");
    assert_eq!(proxy["accredited_with_native_client"], true);
    assert_eq!(
        proxy["requires"],
        serde_json::json!(["proxy"]),
        "the proxy of models needs the egress of the service"
    );
    let hosted = hosted_of(operations);
    assert_eq!(hosted["dialect"], "hf-hub-hosted");
    assert_eq!(hosted["accreditation"], "native_client");
    assert_eq!(
        hosted["requires"],
        serde_json::json!(["signed_urls"]),
        "the hosted modality issues the URL of an upload, and that URL is signed"
    );

    // The hosted modality is declarable and served: the real client
    // publishes a model there. The seeded content is served by the same
    // dialect, and the group is not served.
    let declared = capabilities["declared_formats"]
        .as_array()
        .expect("the declared formats")
        .iter()
        .find(|format| format["name"] == "hf")
        .expect("the hf format is declared");
    let declared_operations = declared["operations"].as_array().expect("the operations");
    let hosted = hosted_of(declared_operations);
    assert_eq!(hosted["declarable"], true);
    assert_eq!(hosted["served"], true);
    assert_eq!(hosted["dialect"], "hf-hub-hosted");
    let group = declared["operations"]
        .as_array()
        .expect("the operations")
        .iter()
        .find(|operation| operation["mode"] == "group")
        .expect("the group operation");
    assert_eq!(group["declarable"], false);
    assert_eq!(group["dialect"], "hf-group-unsupported");

    support::stop(&mut service);
}
